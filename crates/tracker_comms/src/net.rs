//! The network access trackers need: HTTP GET and hostname lookup.
//!
//! Everything the tracker code sends goes through this trait, so a client can route
//! tracker traffic (including DNS) through one network adapter, which the default
//! implementation cannot do.

use std::{net::IpAddr, time::Duration};

use futures::future::BoxFuture;
use url::Url;

/// The longest an HTTP announce may take in all, and the longest answer (the same as of the
/// client bound to an adapter).
const HTTP_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });
const MAX_BODY: usize = 4 * 1024 * 1024;

pub struct HttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

pub trait TrackerNet: Send + Sync + 'static {
    /// GET the URL (following a few redirects) and return status and body.
    fn http_get(&self, url: Url) -> BoxFuture<'static, anyhow::Result<HttpResponse>>;
    /// Resolve a hostname to IP addresses.
    fn resolve(&self, host: String) -> BoxFuture<'static, anyhow::Result<Vec<IpAddr>>>;
}

/// Lets at most `limit` HTTP announces of a session run at once (libtorrent's
/// `max_concurrent_http_announces`); the others wait their turn. Lookups are not limited.
pub struct LimitedTrackerNet {
    inner: std::sync::Arc<dyn TrackerNet>,
    permits: std::sync::Arc<tokio::sync::Semaphore>,
}

impl LimitedTrackerNet {
    pub fn new(inner: std::sync::Arc<dyn TrackerNet>, limit: usize) -> Self {
        Self {
            inner,
            permits: std::sync::Arc::new(tokio::sync::Semaphore::new(limit.max(1))),
        }
    }
}

impl TrackerNet for LimitedTrackerNet {
    fn http_get(&self, url: Url) -> BoxFuture<'static, anyhow::Result<HttpResponse>> {
        let inner = self.inner.clone();
        let permits = self.permits.clone();
        Box::pin(async move {
            let _permit = permits.acquire_owned().await?;
            inner.http_get(url).await
        })
    }

    fn resolve(&self, host: String) -> BoxFuture<'static, anyhow::Result<Vec<IpAddr>>> {
        self.inner.resolve(host)
    }
}

/// Default: reqwest plus the system resolver.
pub struct SystemTrackerNet {
    client: reqwest::Client,
}

impl SystemTrackerNet {
    pub fn new(client: reqwest::Client) -> Self {
        Self { client }
    }
}

impl TrackerNet for SystemTrackerNet {
    fn http_get(&self, url: Url) -> BoxFuture<'static, anyhow::Result<HttpResponse>> {
        let client = self.client.clone();
        Box::pin(async move {
            // BoltTorrent: reqwest has no limits of its own. A tracker that took the connection and
            // never answered held this announce, and its place among the session's, for ever.
            let mut response = client.get(url).timeout(HTTP_TIMEOUT).send().await?;
            let status = response.status().as_u16();
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await? {
                if body.len() + chunk.len() > MAX_BODY {
                    anyhow::bail!("the answer is longer than {MAX_BODY} bytes");
                }
                body.extend_from_slice(&chunk);
            }
            Ok(HttpResponse { status, body })
        })
    }

    fn resolve(&self, host: String) -> BoxFuture<'static, anyhow::Result<Vec<IpAddr>>> {
        Box::pin(async move {
            Ok(tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .map(|a| a.ip())
                .collect())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serves `head` and then zeros without an end, or nothing more.
    async fn server(head: &'static [u8], endless: bool) -> Url {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/announce", l.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let _ = s.read(&mut [0u8; 4096]).await;
            let _ = s.write_all(head).await;
            while endless && s.write_all(&[b'0'; 65536]).await.is_ok() {}
            std::future::pending::<()>().await;
        });
        Url::parse(&url).unwrap()
    }

    #[tokio::test]
    async fn a_tracker_that_never_ends_its_answer_is_given_up() {
        let net = SystemTrackerNet::new(reqwest::Client::new());
        let wait = Duration::from_secs(20);
        let silent = server(b"", false).await;
        let r = tokio::time::timeout(wait, net.http_get(silent)).await;
        assert!(r.expect("no time limit").is_err());
        let endless = server(b"HTTP/1.1 200 OK\r\n\r\n", true).await;
        let r = tokio::time::timeout(wait, net.http_get(endless)).await;
        assert!(r.expect("no limit of size").is_err());
        let good = server(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nde", false).await;
        let r = tokio::time::timeout(wait, net.http_get(good)).await;
        assert_eq!(r.unwrap().unwrap().body, b"de");
    }
}
