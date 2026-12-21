//! Tracker network access that goes through one network adapter only.
//!
//! The system resolver cannot be pinned to an adapter, nor `reqwest` on Windows, so for
//! "bind to adapter" mode trackers get their own small HTTP client and DNS client built
//! on sockets that are bound to the adapter (see `BindDevice`). Nothing here ever falls
//! back to the default route: when the adapter is gone, connecting fails.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, bail};
use bytes::Bytes;
use futures::future::BoxFuture;
use http_body_util::{BodyExt, Full, Limited};
use hyper_util::rt::TokioIo;
use librqbit_dualstack_sockets::{BindDevice, BindOpts, ConnectOpts, UdpSocket, tcp_connect};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    time::timeout,
};
use tracker_comms::{HttpResponse, TrackerNet};
use url::{Host, Url};

use crate::stream_connect::SocksProxyConfig;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const DNS_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_BODY: usize = 4 * 1024 * 1024;
const MAX_REDIRECTS: usize = 3;

#[derive(Debug, Clone)]
pub(crate) struct BoundTrackerNet {
    device: BindDevice,
    dns_servers: Vec<SocketAddr>,
    user_agent: String,
    proxy: Option<SocksProxyConfig>,
    /// Announces (`TrackerNet::http_get`) accept an HTTPS certificate that does not check out.
    /// Other requests (a .torrent link, UPnP) always check it.
    insecure_tracker_tls: bool,
}

impl BoundTrackerNet {
    #[allow(dead_code)]
    pub fn new(
        device: BindDevice,
        dns_servers: Vec<SocketAddr>,
        user_agent: String,
        proxy: Option<SocksProxyConfig>,
    ) -> Arc<Self> {
        Self::new_with_tracker_tls(device, dns_servers, user_agent, proxy, false)
    }

    pub fn new_with_tracker_tls(
        device: BindDevice,
        dns_servers: Vec<SocketAddr>,
        user_agent: String,
        proxy: Option<SocksProxyConfig>,
        insecure_tracker_tls: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            device,
            dns_servers,
            user_agent,
            proxy,
            insecure_tracker_tls,
        })
    }
}

impl BoundTrackerNet {
    /// GET with explicit limits on the body size and the number of redirects followed.
    pub async fn get_limited(
        &self,
        url: Url,
        max_body: usize,
        max_redirects: usize,
    ) -> anyhow::Result<HttpResponse> {
        self.get_limited_tls(url, max_body, max_redirects, false)
            .await
    }

    async fn get_limited_tls(
        &self,
        url: Url,
        max_body: usize,
        max_redirects: usize,
        insecure_tls: bool,
    ) -> anyhow::Result<HttpResponse> {
        let mut url = url;
        for _ in 0..=max_redirects {
            let (status, location, body) = self
                .request_once(
                    &url,
                    http::Method::GET,
                    http::HeaderMap::new(),
                    Bytes::new(),
                    max_body,
                    insecure_tls,
                )
                .await?;
            if matches!(status, 301 | 302 | 303 | 307 | 308)
                && let Some(loc) = location
            {
                url = url.join(&loc).context("bad redirect location")?;
                continue;
            }
            return Ok(HttpResponse { status, body });
        }
        bail!("too many redirects")
    }

    pub(crate) async fn connect_proxy<'a>(
        &self,
        target: impl tokio_socks::IntoTargetAddr<'a>,
    ) -> anyhow::Result<tokio::net::TcpStream> {
        let proxy = self
            .proxy
            .as_ref()
            .context("missing SOCKS proxy configuration")?;
        let ips = resolve_host(&self.device, &self.dns_servers, &proxy.host).await?;
        let stream = connect_any(&self.device, &ips, proxy.port).await?;
        let negotiate = async {
            if let Some((username, password)) = proxy.username_password.as_ref() {
                tokio_socks::tcp::Socks5Stream::connect_with_password_and_socket(
                    stream, target, username, password,
                )
                .await
            } else {
                tokio_socks::tcp::Socks5Stream::connect_with_socket(stream, target).await
            }
        };
        Ok(timeout(CONNECT_TIMEOUT, negotiate)
            .await
            .context("SOCKS handshake timed out")??
            .into_inner())
    }

    async fn request_once(
        &self,
        url: &Url,
        method: http::Method,
        headers: http::HeaderMap,
        body: Bytes,
        max_body: usize,
        insecure_tls: bool,
    ) -> anyhow::Result<(u16, Option<String>, Vec<u8>)> {
        let https = match url.scheme() {
            "http" => false,
            "https" => true,
            s => bail!("unsupported tracker scheme {s}"),
        };
        let host = url.host().context("tracker URL has no host")?;
        let port = url
            .port_or_known_default()
            .context("tracker URL has no port")?;
        let tls_host = url
            .host_str()
            .context("tracker URL has no host")?
            .trim_matches(['[', ']']);
        let stream = if let (Some(proxy), Host::Domain(name)) = (&self.proxy, &host)
            && proxy.remote_dns
        {
            self.connect_proxy((*name, port)).await?
        } else {
            let ips = match &host {
                Host::Domain(name) => resolve_host(&self.device, &self.dns_servers, name).await?,
                Host::Ipv4(ip) => vec![IpAddr::V4(*ip)],
                Host::Ipv6(ip) => vec![IpAddr::V6(*ip)],
            };
            if self.proxy.is_some() {
                let mut last_err = anyhow::anyhow!("no addresses to connect to");
                let mut connected = None;
                for ip in ips {
                    match self.connect_proxy(SocketAddr::new(ip, port)).await {
                        Ok(stream) => {
                            connected = Some(stream);
                            break;
                        }
                        Err(e) => last_err = e,
                    }
                }
                connected.ok_or(last_err)?
            } else {
                connect_any(&self.device, &ips, port).await?
            }
        };

        let host_header = match url.port() {
            Some(p) => format!("{host}:{p}"),
            None => host.to_string(),
        };
        let path_and_query = match url.query() {
            Some(q) => format!("{}?{}", url.path(), q),
            None => url.path().to_owned(),
        };
        let mut req = http::Request::builder()
            .method(method)
            .uri(path_and_query)
            .header(http::header::HOST, host_header);
        // An empty name (anonymous mode) sends no User-Agent at all.
        if !self.user_agent.is_empty() {
            req = req.header(http::header::USER_AGENT, self.user_agent.as_str());
        }
        let mut req = req
            .header(http::header::ACCEPT, "*/*")
            .header(http::header::CONNECTION, "close")
            .body(Full::new(body))?;
        req.headers_mut().extend(headers);

        async fn exchange<S>(
            io: S,
            req: http::Request<Full<Bytes>>,
            max_body: usize,
        ) -> anyhow::Result<(u16, Option<String>, Vec<u8>)>
        where
            S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
        {
            let (mut sender, conn) =
                hyper::client::conn::http1::handshake(TokioIo::new(io)).await?;
            let conn_task = tokio::spawn(async move {
                let _ = conn.await;
            });
            let resp = timeout(REQUEST_TIMEOUT, sender.send_request(req))
                .await
                .context("tracker request timed out")??;
            let status = resp.status().as_u16();
            let location = resp
                .headers()
                .get(http::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let body = timeout(
                REQUEST_TIMEOUT,
                Limited::new(resp.into_body(), max_body).collect(),
            )
            .await
            .context("tracker response timed out")?
            .map_err(|e| anyhow::anyhow!("error reading tracker response: {e}"))?
            .to_bytes();
            conn_task.abort();
            Ok((status, location, body.to_vec()))
        }

        if https {
            #[cfg(windows)]
            let connecting = {
                let connector = tokio_native_tls::TlsConnector::from(
                    native_tls::TlsConnector::builder()
                        .danger_accept_invalid_certs(insecure_tls)
                        .build()
                        .context("error creating TLS connector")?,
                );
                async move { connector.connect(tls_host, stream).await }
            };
            // The system's own check would ask for missing certificates past the adapter.
            #[cfg(target_os = "macos")]
            let connecting = crate::tls_roots::connect(tls_host, stream, insecure_tls)?;
            let tls = timeout(CONNECT_TIMEOUT, connecting)
                .await
                .context("TLS handshake timed out")?
                .context("TLS handshake failed")?;
            exchange(tls, req, max_body).await
        } else {
            exchange(stream, req, max_body).await
        }
    }
}

impl librqbit_upnp::UpnpHttp for BoundTrackerNet {
    fn request(
        &self,
        request: reqwest::Request,
    ) -> BoxFuture<'static, anyhow::Result<(u16, String)>> {
        let net = self.clone();
        Box::pin(async move {
            let body = request
                .body()
                .and_then(reqwest::Body::as_bytes)
                .unwrap_or_default();
            let (status, _, response) = net
                .request_once(
                    request.url(),
                    request.method().clone(),
                    request.headers().clone(),
                    Bytes::copy_from_slice(body),
                    MAX_BODY,
                    false,
                )
                .await?;
            Ok((status, String::from_utf8_lossy(&response).into_owned()))
        })
    }
}

impl TrackerNet for BoundTrackerNet {
    fn http_get(&self, url: Url) -> BoxFuture<'static, anyhow::Result<HttpResponse>> {
        let net = self.clone();
        Box::pin(async move {
            net.get_limited_tls(url, MAX_BODY, MAX_REDIRECTS, net.insecure_tracker_tls)
                .await
        })
    }

    fn resolve(&self, host: String) -> BoxFuture<'static, anyhow::Result<Vec<IpAddr>>> {
        let device = self.device.clone();
        let dns = self.dns_servers.clone();
        Box::pin(async move { resolve_host(&device, &dns, &host).await })
    }
}

/// DHT bootstrap names are resolved by the same adapter-bound DNS client as tracker names.
impl dht::BootstrapResolver for BoundTrackerNet {
    fn resolve(&self, host: String) -> BoxFuture<'static, anyhow::Result<Vec<IpAddr>>> {
        TrackerNet::resolve(self, host)
    }
}

/// Connects to the first reachable address, bound to the adapter.
async fn connect_any(
    device: &BindDevice,
    ips: &[IpAddr],
    port: u16,
) -> anyhow::Result<tokio::net::TcpStream> {
    let mut last_err = None;
    for ip in ips {
        let addr = SocketAddr::new(*ip, port);
        match timeout(
            CONNECT_TIMEOUT,
            tcp_connect(
                addr,
                ConnectOpts {
                    bind_device: Some(device),
                    ..Default::default()
                },
            ),
        )
        .await
        {
            Ok(Ok(s)) => return Ok(s),
            Ok(Err(e)) => last_err = Some(anyhow::Error::new(e)),
            Err(_) => last_err = Some(anyhow::anyhow!("connect to {addr} timed out")),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("no addresses to connect to")))
}

// ---- DNS over the adapter -------------------------------------------------------------

const QTYPE_A: u16 = 1;
const QTYPE_AAAA: u16 = 28;

async fn resolve_host(
    device: &BindDevice,
    dns: &[SocketAddr],
    host: &str,
) -> anyhow::Result<Vec<IpAddr>> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![ip]);
    }
    let host = host.trim_end_matches('.');
    let mut ips = Vec::new();
    let mut last_err = None;
    let mut qtypes = Vec::new();
    if device.ipv4().is_some() {
        qtypes.push(QTYPE_A);
    }
    if device.ipv6().is_some() {
        qtypes.push(QTYPE_AAAA);
    }
    for server in dns {
        for qtype in &qtypes {
            match query(device, *server, host, *qtype).await {
                Ok(mut found) => ips.append(&mut found),
                Err(e) => last_err = Some(e),
            }
        }
        if !ips.is_empty() {
            return Ok(ips);
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("no DNS server configured")))
        .with_context(|| format!("could not resolve {host} through the adapter"))
}

fn build_query(id: u16, host: &str, qtype: u16) -> anyhow::Result<Vec<u8>> {
    let mut q = Vec::with_capacity(32 + host.len());
    q.extend_from_slice(&id.to_be_bytes());
    q.extend_from_slice(&0x0100u16.to_be_bytes()); // recursion desired
    q.extend_from_slice(&1u16.to_be_bytes()); // one question
    q.extend_from_slice(&[0; 6]); // no answer, authority or additional records
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 {
            bail!("invalid hostname {host:?}");
        }
        q.push(u8::try_from(label.len()).context("DNS label too large")?);
        q.extend_from_slice(label.as_bytes());
    }
    q.push(0);
    q.extend_from_slice(&qtype.to_be_bytes());
    q.extend_from_slice(&1u16.to_be_bytes()); // class IN
    Ok(q)
}

/// Returns the offset just after a (possibly compressed) name.
fn skip_name(msg: &[u8], mut pos: usize) -> anyhow::Result<usize> {
    loop {
        let len = *msg.get(pos).context("truncated DNS name")?;
        if len & 0xC0 == 0xC0 {
            return Ok(pos + 2);
        }
        if len == 0 {
            return Ok(pos + 1);
        }
        pos += 1 + len as usize;
    }
}

fn parse_response(msg: &[u8], id: u16) -> anyhow::Result<(bool, Vec<IpAddr>)> {
    if msg.len() < 12 {
        bail!("short DNS response");
    }
    if u16::from_be_bytes([msg[0], msg[1]]) != id {
        bail!("DNS response id mismatch");
    }
    let flags = u16::from_be_bytes([msg[2], msg[3]]);
    let truncated = flags & 0x0200 != 0;
    let rcode = flags & 0x000F;
    if rcode != 0 {
        bail!("DNS server answered with error code {rcode}");
    }
    let qd = u16::from_be_bytes([msg[4], msg[5]]) as usize;
    let an = u16::from_be_bytes([msg[6], msg[7]]) as usize;
    let mut pos = 12;
    for _ in 0..qd {
        pos = skip_name(msg, pos)? + 4;
    }
    let mut out = Vec::new();
    for _ in 0..an {
        pos = skip_name(msg, pos)?;
        let hdr = msg.get(pos..pos + 10).context("truncated DNS record")?;
        let rtype = u16::from_be_bytes([hdr[0], hdr[1]]);
        let rdlen = u16::from_be_bytes([hdr[8], hdr[9]]) as usize;
        pos += 10;
        let rdata = msg.get(pos..pos + rdlen).context("truncated DNS rdata")?;
        match (rtype, rdlen) {
            (QTYPE_A, 4) => out.push(IpAddr::V4(Ipv4Addr::new(
                rdata[0], rdata[1], rdata[2], rdata[3],
            ))),
            (QTYPE_AAAA, 16) => {
                let mut b = [0u8; 16];
                b.copy_from_slice(rdata);
                out.push(IpAddr::V6(Ipv6Addr::from(b)));
            }
            _ => {}
        }
        pos += rdlen;
    }
    Ok((truncated, out))
}

async fn query(
    device: &BindDevice,
    target: SocketAddr,
    host: &str,
    qtype: u16,
) -> anyhow::Result<Vec<IpAddr>> {
    let id: u16 = rand::random();
    let q = build_query(id, host, qtype)?;
    let server = target.ip();

    let local: SocketAddr = if target.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let sock = UdpSocket::bind_udp(
        local,
        BindOpts {
            request_dualstack: false,
            device: Some(device),
            ..Default::default()
        },
    )?;
    let mut last_err = anyhow::anyhow!("no DNS reply");
    let mut buf = vec![0u8; 1500];
    for _ in 0..3 {
        sock.send_to(&q, target).await?;
        match timeout(DNS_TIMEOUT, async {
            loop {
                let (n, from) = sock.recv_from(&mut buf).await?;
                if from.ip() == server {
                    return Ok::<_, std::io::Error>(n);
                }
            }
        })
        .await
        {
            Ok(Ok(n)) => {
                let (truncated, ips) = parse_response(&buf[..n], id)?;
                if truncated {
                    return query_tcp(device, target, &q, id).await;
                }
                return Ok(ips);
            }
            Ok(Err(e)) => last_err = e.into(),
            Err(_) => last_err = anyhow::anyhow!("DNS query to {server} timed out"),
        }
    }
    Err(last_err)
}

async fn query_tcp(
    device: &BindDevice,
    target: SocketAddr,
    q: &[u8],
    id: u16,
) -> anyhow::Result<Vec<IpAddr>> {
    let mut s = timeout(
        CONNECT_TIMEOUT,
        tcp_connect(
            target,
            ConnectOpts {
                bind_device: Some(device),
                ..Default::default()
            },
        ),
    )
    .await
    .context("DNS TCP connect timed out")??;
    let mut framed = u16::try_from(q.len())
        .context("DNS query too large")?
        .to_be_bytes()
        .to_vec();
    framed.extend_from_slice(q);
    s.write_all(&framed).await?;
    let mut len = [0u8; 2];
    timeout(DNS_TIMEOUT, s.read_exact(&mut len)).await??;
    let mut msg = vec![0u8; u16::from_be_bytes(len) as usize];
    timeout(DNS_TIMEOUT, s.read_exact(&mut msg)).await??;
    Ok(parse_response(&msg, id)?.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A certificate names addresses where more about it can be had: its issuer's certificate,
    /// its revocation. Windows fetched the first by itself over the regular network, so a tracker
    /// could see the address Air hides. macOS does the same. Nobody may be asked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn checking_a_certificate_asks_nobody_outside_the_adapter() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;
        use tokio_rustls::rustls::{self, pki_types::PrivateKeyDer};

        fn der(tag: u8, content: &[u8]) -> Vec<u8> {
            let mut out = vec![tag, u8::try_from(content.len()).unwrap()];
            out.extend_from_slice(content);
            out
        }
        let outside = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/ca.crt", outside.local_addr().unwrap());
        let asked = Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = outside.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                let no = b"HTTP/1.1 404 No\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = s.read(&mut [0u8; 2048]).await;
                let _ = s.write_all(no).await;
            }
        });

        // A server that does not send its issuer's certificate.
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let mut ca = rcgen::CertificateParams::new(vec![]).unwrap();
        ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca.distinguished_name
            .push(rcgen::DnType::CommonName, format!("Test issuer of {url}"));
        let ca = ca.self_signed(&ca_key).unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let mut leaf = rcgen::CertificateParams::new(vec!["127.0.0.1".to_owned()]).unwrap();
        let access: Vec<u8> = [1u8, 2]
            .into_iter()
            .flat_map(|method| {
                let oid = [0x2b, 6, 1, 5, 5, 7, 0x30, method];
                der(0x30, &[der(6, &oid), der(0x86, url.as_bytes())].concat())
            })
            .collect();
        leaf.custom_extensions
            .push(rcgen::CustomExtension::from_oid_content(
                &[1, 3, 6, 1, 5, 5, 7, 1, 1],
                der(0x30, &access),
            ));
        leaf.crl_distribution_points
            .push(rcgen::CrlDistributionPoint {
                uris: vec![url.clone()],
            });
        let leaf = leaf.signed_by(&key, &ca, &ca_key).unwrap();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.der().clone()],
            PrivateKeyDer::Pkcs8(key.serialize_der().into()),
        )
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let tracker = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tracker_url = format!("https://{}/announce", tracker.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((s, _)) = tracker.accept().await {
                let Ok(mut s) = acceptor.accept(s).await else {
                    continue;
                };
                let _ = s.read(&mut [0u8; 2048]).await;
                let ok = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nde";
                let _ = s.write_all(ok).await;
                let _ = s.shutdown().await;
            }
        });

        let device = librqbit_dualstack_sockets::list_adapters()
            .unwrap()
            .into_iter()
            .find(|a| a.ipv4.iter().any(|ip| ip.is_loopback()))
            .unwrap();
        let device = BindDevice::new_from_name(&device.name).unwrap();
        for insecure in [false, true] {
            let net = BoundTrackerNet::new_with_tracker_tls(
                device.clone(),
                vec![],
                "test".to_owned(),
                None,
                insecure,
            );
            let url = Url::parse(&tracker_url).unwrap();
            let answer = TrackerNet::http_get(&*net, url).await;
            assert_eq!(answer.is_ok(), insecure, "{:?}", answer.err());

            // The session's other client: Intake's trackers behind a proxy, web seeds.
            let client = crate::session::http_client_builder()
                .no_proxy()
                .danger_accept_invalid_certs(insecure)
                .build()
                .unwrap();
            let answer = client.get(&tracker_url).send().await;
            assert_eq!(answer.is_ok(), insecure, "{:?}", answer.err());
        }
        assert_eq!(asked.load(Ordering::SeqCst), 0, "asked outside the adapter");
    }

    #[test]
    fn query_roundtrip_parses_a_records_with_compression() {
        let q = build_query(0x1234, "bt.example.org", QTYPE_A).unwrap();
        // Build a reply: header + the question + one A answer using a name pointer.
        let mut r = q.clone();
        r[2] = 0x81;
        r[3] = 0x80;
        r[6] = 0;
        r[7] = 1;
        r.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 10, 1, 2, 3]);
        let (trunc, ips) = parse_response(&r, 0x1234).unwrap();
        assert!(!trunc);
        assert_eq!(ips, vec![IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3))]);
        assert!(parse_response(&r, 0x9999).is_err());
    }
}
