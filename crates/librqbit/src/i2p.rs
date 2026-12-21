//! BoltTorrent: I2P in a session, as libtorrent does it for qBittorrent (SAM v3 bridge).
//!
//! * One SAM session per librqbit session (`I2pRuntime`), with a persistent destination.
//! * I2P peers travel through the engine as stand-in addresses in 240.0.0.0/4
//!   (`i2p_sam::addr`): the connector opens a SAM stream for them, the I2P acceptor hands
//!   incoming streams to the same check as TCP ones. The peer protocol is unchanged; there is
//!   no MSE over I2P (I2P is encrypted end to end), as in libtorrent.
//! * `.i2p` HTTP trackers are asked over SAM streams with our destination as `ip=` and a fake
//!   `port=6881`; their I2P answers (32-byte hashes, or whole destinations) become stand-in
//!   addresses. `.i2p` names never go to DNS.
//! * Mixed mode (libtorrent's `allow_i2p_mixed`) off: a torrent whose trackers are all `.i2p`
//!   uses only I2P peers (no DHT, LSD, PEX of IP peers), the others only IP peers. On: both.
//! * I2P PEX (`i2p_pex`, libtorrent 2.1): ut_pex with 32-byte hashes, to I2P peers only.

use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use librqbit_core::hash_id::Id20;

use anyhow::{Context, bail};
use buffers::ByteBuf;
use futures::future::BoxFuture;
use tokio::{io::AsyncWriteExt, net::TcpStream};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use url::Url;

pub use i2p_sam::{
    Destination, SamStatus as I2pStatus, TunnelOptions as I2pTunnelOptions,
    addr::{b32_of, is_i2p as is_i2p_addr, is_i2p_ip, short_b32_of},
    is_i2p_host,
};

use crate::{listen::Accept, stream_connect::ConnectionKind, vectored_traits::AsyncReadVectored};

/// I2P settings of a session (qBittorrent's names and defaults).
#[derive(Clone, Debug)]
pub struct I2pOptions {
    pub sam_host: String,
    pub sam_port: u16,
    pub tunnel: I2pTunnelOptions,
    /// Our private key; None = a new address at each start.
    pub key_file: Option<PathBuf>,
    /// I2P and IP peers for every torrent.
    pub mixed_mode: bool,
    /// Exchange I2P peers (`i2p_pex`).
    pub pex: bool,
}

impl Default for I2pOptions {
    fn default() -> Self {
        Self {
            sam_host: "127.0.0.1".to_owned(),
            sam_port: 7656,
            tunnel: Default::default(),
            key_file: None,
            mixed_mode: false,
            pex: true,
        }
    }
}

/// Our id of the `i2p_pex` extended message (libtorrent's).
pub(crate) const MY_EXTENDED_I2P_PEX: u8 = 9;
/// I2P peers per I2P PEX message (libtorrent's `max_peer_entries`).
pub(crate) const I2P_PEX_MAX_PEERS: usize = 50;
/// Fake port sent to I2P trackers (the I2P BitTorrent spec): our real one stays unknown.
const I2P_ANNOUNCE_PORT: u16 = 6881;
/// Largest answer taken from an I2P tracker.
const MAX_TRACKER_RESPONSE: usize = 4 * 1024 * 1024;
/// Streams accepted at once when the bridge allows it (SAM 3.2+).
const PARALLEL_ACCEPTS: usize = 4;

#[derive(Debug)]
pub(crate) struct I2pRuntime {
    pub sam: Arc<i2p_sam::SamManager>,
    pub mixed: bool,
    pub pex: bool,
    /// Our peer ID towards I2P trackers and peers: the session's client prefix with its own
    /// random part, so our I2P address can't be linked to our IP by the peer ID.
    pub peer_id: Id20,
}

/// A peer ID for I2P from the session's one: the same client prefix (8 bytes, Azureus
/// style), a new random rest.
pub(crate) fn i2p_peer_id(clearnet: Id20) -> Id20 {
    librqbit_core::peer_id::generate_peer_id(&clearnet.0[..8])
}

impl I2pRuntime {
    pub fn start(opts: I2pOptions, cancel: CancellationToken, clearnet_peer_id: Id20) -> Arc<Self> {
        let sam = i2p_sam::SamManager::start(
            i2p_sam::SamConfig {
                host: opts.sam_host,
                port: opts.sam_port,
                tunnel: opts.tunnel,
                key_file: opts.key_file,
            },
            cancel,
        );
        Arc::new(Self {
            sam,
            mixed: opts.mixed_mode,
            pex: opts.pex,
            peer_id: i2p_peer_id(clearnet_peer_id),
        })
    }

    /// A stream to the I2P peer behind a stand-in address.
    pub async fn connect(&self, addr: SocketAddr) -> anyhow::Result<TcpStream> {
        let known = i2p_sam::addr::lookup(&addr).context("unknown I2P peer")?;
        let dest = match known.destination {
            Some(d) => d,
            None => {
                let d = self.sam.resolve_hash(&known.hash).await?;
                i2p_sam::addr::remember(&d);
                d
            }
        };
        let s = self.sam.connect(&dest).await?;
        let _ = s.set_nodelay(true);
        Ok(s)
    }
}

/// Which peers a torrent may use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PeerNet {
    /// IP peers only (no I2P, or an IP torrent with mixed mode off).
    Ip,
    /// I2P peers only: no DHT, LSD or IP trackers.
    I2pOnly,
    /// Both (mixed mode).
    Both,
}

impl PeerNet {
    pub fn allows(self, addr: &SocketAddr) -> bool {
        match self {
            PeerNet::Ip => !is_i2p_addr(addr),
            PeerNet::I2pOnly => is_i2p_addr(addr),
            PeerNet::Both => true,
        }
    }

    /// DHT, LSD, PEX of IP peers and IP trackers.
    pub fn ip(self) -> bool {
        self != PeerNet::I2pOnly
    }

    pub fn i2p(self) -> bool {
        self != PeerNet::Ip
    }
}

pub fn is_i2p_tracker(url: &Url) -> bool {
    url.host_str().is_some_and(is_i2p_host)
}

/// Torrents whose trackers are all `.i2p` are I2P torrents. `mixed`: None with I2P off,
/// else the mixed mode.
pub(crate) fn peer_net<'a>(
    mixed: Option<bool>,
    trackers: impl IntoIterator<Item = &'a Url>,
) -> PeerNet {
    match mixed {
        None => PeerNet::Ip,
        Some(true) => PeerNet::Both,
        Some(false) => {
            let mut any = false;
            for t in trackers {
                if !is_i2p_tracker(t) {
                    return PeerNet::Ip;
                }
                any = true;
            }
            if any { PeerNet::I2pOnly } else { PeerNet::Ip }
        }
    }
}

/// Incoming I2P streams. A few STREAM ACCEPTs wait at once (one with a SAM 3.1 bridge).
pub(crate) struct I2pAcceptor {
    rx: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<(TcpStream, Destination)>>,
}

impl I2pAcceptor {
    pub fn start(rt: &Arc<I2pRuntime>, cancel: CancellationToken) -> Self {
        let (tx, rx) = tokio::sync::mpsc::channel(PARALLEL_ACCEPTS);
        let sam = rt.sam.clone();
        tokio::spawn(async move {
            let n = tokio::select! {
                parallel = sam.parallel_accepts() => if parallel { PARALLEL_ACCEPTS } else { 1 },
                _ = cancel.cancelled() => return,
            };
            for _ in 0..n {
                let sam = sam.clone();
                let tx = tx.clone();
                let cancel = cancel.clone();
                tokio::spawn(async move {
                    loop {
                        let got = tokio::select! {
                            r = sam.accept() => r,
                            _ = cancel.cancelled() => return,
                        };
                        match got {
                            Ok(stream) => {
                                if tx.send(stream).await.is_err() {
                                    return;
                                }
                            }
                            Err(e) => {
                                debug!("I2P accept: {e:#}");
                                tokio::select! {
                                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                                    _ = cancel.cancelled() => return,
                                }
                            }
                        }
                    }
                });
            }
        });
        Self {
            rx: tokio::sync::Mutex::new(rx),
        }
    }
}

impl Accept for I2pAcceptor {
    const KIND: ConnectionKind = ConnectionKind::I2p;

    async fn accept(
        &self,
    ) -> anyhow::Result<(
        SocketAddr,
        (
            impl AsyncReadVectored + Send + 'static,
            impl tokio::io::AsyncWrite + Unpin + Send + 'static,
        ),
    )> {
        let mut rx = self.rx.lock().await;
        let (stream, addr) = loop {
            let (stream, dest) = rx.recv().await.context("I2P stopped")?;
            // every stand-in of this peer belongs to peers with whole destinations: the
            // stream is dropped (an error here would pause accepting for everyone)
            match i2p_sam::addr::remember(&dest) {
                Some(addr) => break (stream, addr),
                None => debug!("I2P accept: no stand-in address free for {}", dest.b32()),
            }
        };
        drop(rx);
        let _ = stream.set_nodelay(true);
        let (r, w) = stream.into_split();
        Ok((addr, (r, w)))
    }
}

/// Tracker access with `.i2p` trackers over SAM. With I2P off they are not asked at all:
/// their names must not reach a DNS server.
pub(crate) struct I2pTrackerNet {
    pub inner: Arc<dyn tracker_comms::TrackerNet>,
    pub i2p: Option<Arc<I2pRuntime>>,
}

impl tracker_comms::TrackerNet for I2pTrackerNet {
    fn http_get(
        &self,
        url: Url,
    ) -> BoxFuture<'static, anyhow::Result<tracker_comms::HttpResponse>> {
        if !is_i2p_tracker(&url) {
            return self.inner.http_get(url);
        }
        let i2p = self.i2p.clone();
        Box::pin(async move {
            let Some(rt) = i2p else {
                bail!(
                    "{} is an I2P tracker and I2P is off",
                    url.host_str().unwrap_or_default()
                );
            };
            i2p_http_get(&rt, url).await
        })
    }

    fn resolve(&self, host: String) -> BoxFuture<'static, anyhow::Result<Vec<std::net::IpAddr>>> {
        if is_i2p_host(&host) {
            return Box::pin(async move { bail!("{host} is an I2P name, not looked up in DNS") });
        }
        self.inner.resolve(host)
    }
}

/// The announce URL for an I2P tracker: our destination as `ip=` (with `.i2p`, for older
/// trackers), the fake port and our I2P peer ID, in place of whatever the session put there.
pub(crate) fn i2p_announce_url(mut url: Url, ours: &Destination, peer_id: &Id20) -> Url {
    let Some(query) = url.query() else {
        return url;
    };
    let mut parts: Vec<String> = query
        .split('&')
        .filter(|p| {
            let key = p.split('=').next().unwrap_or_default();
            !key.eq_ignore_ascii_case("ip")
                && !key.eq_ignore_ascii_case("port")
                && !key.eq_ignore_ascii_case("peer_id")
        })
        .map(str::to_owned)
        .collect();
    parts.push(format!("peer_id={}", urlencoding::encode_binary(&peer_id.0)));
    parts.push(format!("port={I2P_ANNOUNCE_PORT}"));
    parts.push(format!(
        "ip={}",
        urlencoding::encode(&format!("{}.i2p", ours.to_b64()))
    ));
    url.set_query(Some(&parts.join("&")));
    url
}

async fn i2p_http_get(rt: &I2pRuntime, url: Url) -> anyhow::Result<tracker_comms::HttpResponse> {
    let host = url.host_str().context("no host")?.to_owned();
    let ours = match rt.sam.our_destination() {
        Some(d) => d,
        None => bail!("no I2P session yet"),
    };
    let is_announce = url.query().is_some_and(|q| q.contains("info_hash="));
    let url = if is_announce {
        i2p_announce_url(url, &ours, &rt.peer_id)
    } else {
        url
    };
    let dest = rt.sam.lookup(&host).await?;
    let work = async {
        let mut s = rt.sam.connect(&dest).await?;
        let mut target = url.path().to_owned();
        if let Some(q) = url.query() {
            target.push('?');
            target.push_str(q);
        }
        // No User-Agent and nothing else that tells about us.
        let req = format!(
            "GET {target} HTTP/1.1\r\nHost: {host}\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n"
        );
        s.write_all(req.as_bytes()).await?;
        let mut raw = Vec::new();
        let mut buf = [0u8; 16 * 1024];
        loop {
            let n = tokio::io::AsyncReadExt::read(&mut s, &mut buf).await?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
            if raw.len() > MAX_TRACKER_RESPONSE {
                bail!("the I2P tracker's answer is too large");
            }
        }
        anyhow::Ok(raw)
    };
    let raw = tokio::time::timeout(Duration::from_secs(120), work)
        .await
        .map_err(|_| anyhow::anyhow!("the I2P tracker did not answer in 2 minutes"))??;
    let (status, body) = parse_http_response(&raw)?;
    let body = if status == 200 && is_announce {
        rewrite_i2p_peers(&body).unwrap_or(body)
    } else {
        body
    };
    Ok(tracker_comms::HttpResponse { status, body })
}

/// Status and body of an HTTP/1.x response (Content-Length, chunked or until close).
pub(crate) fn parse_http_response(raw: &[u8]) -> anyhow::Result<(u16, Vec<u8>)> {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("no HTTP header in the I2P tracker's answer")?;
    let head = std::str::from_utf8(&raw[..end]).context("HTTP header is not text")?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .context("bad HTTP status line")?;
    let mut chunked = false;
    let mut length = None;
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            let (k, v) = (k.trim(), v.trim());
            if k.eq_ignore_ascii_case("transfer-encoding") && v.eq_ignore_ascii_case("chunked") {
                chunked = true;
            } else if k.eq_ignore_ascii_case("content-length") {
                length = v.parse::<usize>().ok();
            }
        }
    }
    let rest = &raw[end + 4..];
    let body = if chunked {
        let mut out = Vec::new();
        let mut at = rest;
        loop {
            let line_end = at
                .windows(2)
                .position(|w| w == b"\r\n")
                .context("bad chunk")?;
            let size_text = std::str::from_utf8(&at[..line_end])?;
            let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
                .context("bad chunk size")?;
            at = &at[line_end + 2..];
            if size == 0 {
                break;
            }
            anyhow::ensure!(at.len() >= size, "chunk cut short");
            out.extend_from_slice(&at[..size]);
            at = at.get(size + 2..).unwrap_or_default();
        }
        out
    } else if let Some(n) = length {
        rest.get(..n).context("body cut short")?.to_vec()
    } else {
        rest.to_vec()
    };
    Ok((status, body))
}

/// An I2P tracker's announce answer with its peers turned into stand-in addresses, as a
/// compact `peers` string the usual parser takes. None if it is not an answer with peers.
pub(crate) fn rewrite_i2p_peers(body: &[u8]) -> Option<Vec<u8>> {
    use bencode::BencodeValue;
    // Declared first: the answer's dictionary borrows it at the end.
    let mut compact = Vec::new();
    let value = bencode::dyn_from_bytes::<ByteBuf>(body).ok()?;
    let BencodeValue::Dict(mut dict) = value else {
        return None;
    };
    let peers = dict.remove(b"peers".as_slice())?;
    dict.remove(b"peers6".as_slice());
    let mut push = |addr: SocketAddr| {
        if let SocketAddr::V4(a) = addr {
            compact.extend_from_slice(&a.ip().octets());
            compact.extend_from_slice(&a.port().to_be_bytes());
        }
    };
    match peers {
        BencodeValue::Bytes(b) => {
            for hash in b.0.as_chunks::<32>().0 {
                if let Some(addr) = i2p_sam::addr::remember_hash(*hash) {
                    push(addr);
                }
            }
        }
        BencodeValue::List(list) => {
            for item in list {
                let BencodeValue::Dict(p) = item else {
                    continue;
                };
                let Some(BencodeValue::Bytes(ip)) = p.get(b"ip".as_slice()) else {
                    continue;
                };
                match std::str::from_utf8(ip.0).map(Destination::from_b64) {
                    Ok(Ok(d)) => {
                        if let Some(addr) = i2p_sam::addr::remember(&d) {
                            push(addr);
                        }
                    }
                    _ => debug!("I2P tracker: a peer that is not a destination, skipped"),
                }
            }
        }
        _ => {}
    }
    dict.insert(ByteBuf(b"peers"), BencodeValue::Bytes(ByteBuf(&compact)));
    let mut out = Vec::new();
    if let Err(e) = bencode::bencode_serialize_to_writer(BencodeValue::Dict(dict), &mut out) {
        warn!("I2P tracker answer: {e:#}");
        return None;
    }
    Some(out)
}

/// The body of an I2P PEX message: `added` (32-byte hashes), `added.f` (one 0 per peer) and
/// `dropped`, keys in bencode order.
pub(crate) fn i2p_pex_message(added: &[[u8; 32]], dropped: &[[u8; 32]]) -> Vec<u8> {
    fn bytes(out: &mut Vec<u8>, b: &[u8]) {
        out.extend_from_slice(b.len().to_string().as_bytes());
        out.push(b':');
        out.extend_from_slice(b);
    }
    let added_bytes: Vec<u8> = added.iter().flatten().copied().collect();
    let dropped_bytes: Vec<u8> = dropped.iter().flatten().copied().collect();
    let mut out = Vec::new();
    out.push(b'd');
    bytes(&mut out, b"added");
    bytes(&mut out, &added_bytes);
    bytes(&mut out, b"added.f");
    bytes(&mut out, &vec![0u8; added.len()]);
    bytes(&mut out, b"dropped");
    bytes(&mut out, &dropped_bytes);
    out.push(b'e');
    out
}

/// The hashes an I2P PEX message adds (libtorrent ignores `dropped` and the flags too).
pub(crate) fn i2p_pex_added(msg: &bencode::BencodeValue<ByteBuf<'_>>) -> Vec<[u8; 32]> {
    let bencode::BencodeValue::Dict(d) = msg else {
        return Vec::new();
    };
    match d.get(b"added".as_slice()) {
        Some(bencode::BencodeValue::Bytes(b)) => b.0.as_chunks::<32>().0.to_vec(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dest(seed: u8) -> Destination {
        let mut d: Vec<u8> = (0..=255u8).cycle().take(384).map(|i| i ^ seed).collect();
        d.extend_from_slice(&[5, 0, 4, 0, 7, 0, 0]);
        Destination::from_bytes(d).unwrap()
    }

    #[test]
    fn torrents_with_only_i2p_trackers_are_i2p_torrents() {
        let i2p: Url = "http://tracker2.postman.i2p/announce.php".parse().unwrap();
        let b32: Url = "http://abc.b32.i2p/a".parse().unwrap();
        let ip: Url = "udp://tracker.example.org:6969/announce".parse().unwrap();
        assert_eq!(peer_net(Some(false), [&i2p, &b32]), PeerNet::I2pOnly);
        assert_eq!(peer_net(Some(false), [&i2p, &ip]), PeerNet::Ip);
        assert_eq!(peer_net(Some(false), []), PeerNet::Ip);
        assert_eq!(peer_net(None, [&i2p]), PeerNet::Ip);
        assert_eq!(peer_net(Some(true), [&ip]), PeerNet::Both);

        let peer: SocketAddr = "1.2.3.4:5".parse().unwrap();
        let i2p_peer = i2p_sam::addr::stand_in(&[7; 32]);
        assert!(PeerNet::Ip.allows(&peer) && !PeerNet::Ip.allows(&i2p_peer));
        assert!(!PeerNet::I2pOnly.allows(&peer) && PeerNet::I2pOnly.allows(&i2p_peer));
        assert!(PeerNet::Both.allows(&peer) && PeerNet::Both.allows(&i2p_peer));
        assert!(!PeerNet::I2pOnly.ip() && PeerNet::Both.ip() && !PeerNet::Ip.i2p());
    }

    #[test]
    fn announce_url_gets_our_destination_and_a_fake_port() {
        let ours = dest(1);
        let url: Url =
            "http://tracker.i2p/a?info_hash=%01%02&peer_id=x&port=51413&ip=1.2.3.4&compact=1"
                .parse()
                .unwrap();
        let i2p_id = i2p_peer_id(Id20::new(*b"-rQ9100-abcdefghijkl"));
        assert_eq!(&i2p_id.0[..8], b"-rQ9100-");
        assert_ne!(&i2p_id.0[8..], b"abcdefghijkl");
        let out = i2p_announce_url(url, &ours, &i2p_id);
        let q = out.query().unwrap();
        assert!(!q.contains("51413") && !q.contains("1.2.3.4"), "{q}");
        // Our I2P peer ID, not the session's.
        let ids: Vec<_> = q.split('&').filter_map(|p| p.strip_prefix("peer_id=")).collect();
        assert_eq!(ids.len(), 1);
        assert_eq!(urlencoding::decode_binary(ids[0].as_bytes()).into_owned(), i2p_id.0.to_vec());
        assert!(q.contains("port=6881"));
        assert!(q.contains("info_hash=%01%02"));
        let ip = q.split('&').find_map(|p| p.strip_prefix("ip=")).unwrap();
        let ip = urlencoding::decode(ip).unwrap();
        assert!(ip.ends_with(".i2p"));
        assert_eq!(Destination::from_b64(&ip).unwrap(), ours);
    }

    #[test]
    fn compact_and_dict_i2p_answers_become_stand_in_peers() {
        let (a, b) = (dest(10), dest(20));
        let mut body = b"d8:intervali1800e5:peers64:".to_vec();
        body.extend_from_slice(&a.hash());
        body.extend_from_slice(&b.hash());
        body.push(b'e');
        let out = rewrite_i2p_peers(&body).unwrap();
        let peers = compact_peers(&out);
        assert_eq!(
            peers,
            vec![
                i2p_sam::addr::stand_in(&a.hash()),
                i2p_sam::addr::stand_in(&b.hash())
            ]
        );
        assert_eq!(i2p_sam::addr::lookup(&peers[1]).unwrap().hash, b.hash());

        // Non-compact: whole destinations, with ".i2p", and a fake port.
        let ip = format!("{}.i2p", a.to_b64());
        let body = format!(
            "d8:intervali1800e5:peersld2:ip{}:{}4:porti6881eed2:ip3:bad4:porti1eeee",
            ip.len(),
            ip
        );
        let out = rewrite_i2p_peers(body.as_bytes()).unwrap();
        let peers = compact_peers(&out);
        assert_eq!(peers, vec![i2p_sam::addr::stand_in(&a.hash())]);
        assert_eq!(
            i2p_sam::addr::lookup(&peers[0]).unwrap().destination,
            Some(a.clone())
        );

        // An answer without peers is left alone; a failure is not an answer with peers.
        assert!(rewrite_i2p_peers(b"d14:failure reason3:bade").is_none());
        assert!(rewrite_i2p_peers(b"not bencode").is_none());
    }

    fn compact_peers(body: &[u8]) -> Vec<SocketAddr> {
        let v = bencode::dyn_from_bytes::<ByteBuf>(body).unwrap();
        let bencode::BencodeValue::Dict(d) = v else {
            panic!()
        };
        assert!(d.contains_key(b"interval".as_slice()));
        let Some(bencode::BencodeValue::Bytes(b)) = d.get(b"peers".as_slice()) else {
            panic!()
        };
        b.0.as_chunks::<6>()
            .0
            .iter()
            .map(|c| SocketAddr::from(([c[0], c[1], c[2], c[3]], u16::from_be_bytes([c[4], c[5]]))))
            .collect()
    }

    #[test]
    fn http_answers() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhelloEXTRA";
        assert_eq!(parse_http_response(raw).unwrap(), (200, b"hello".to_vec()));
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nhel\r\n2;x=y\r\nlo\r\n0\r\n\r\n";
        assert_eq!(parse_http_response(raw).unwrap(), (200, b"hello".to_vec()));
        let raw = b"HTTP/1.0 404 Not Found\r\n\r\nnope";
        assert_eq!(parse_http_response(raw).unwrap(), (404, b"nope".to_vec()));
        assert!(parse_http_response(b"garbage").is_err());
    }

    #[test]
    fn i2p_pex_messages() {
        let (a, b) = ([1u8; 32], [2u8; 32]);
        let msg = i2p_pex_message(&[a, b], &[]);
        let v = bencode::dyn_from_bytes::<ByteBuf>(&msg).unwrap();
        assert_eq!(i2p_pex_added(&v), vec![a, b]);
        let bencode::BencodeValue::Dict(d) = &v else {
            panic!()
        };
        let Some(bencode::BencodeValue::Bytes(f)) = d.get(b"added.f".as_slice()) else {
            panic!()
        };
        assert_eq!(f.0, &[0, 0]);
        // Keys in order, as bencode wants.
        assert!(msg.starts_with(b"d5:added64:"));
        let msg = i2p_pex_message(&[], &[a]);
        let v = bencode::dyn_from_bytes::<ByteBuf>(&msg).unwrap();
        assert!(i2p_pex_added(&v).is_empty());
        // A message with a bad length keeps only whole hashes.
        let v =
            bencode::dyn_from_bytes::<ByteBuf>(b"d5:added33:123456789012345678901234567890123e")
                .unwrap();
        assert_eq!(i2p_pex_added(&v).len(), 1);
    }
}
