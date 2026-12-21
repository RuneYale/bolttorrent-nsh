//! One long-lived SAM session (STYLE=STREAM) with its tunnels, as libtorrent keeps one:
//! streams out to peers and trackers, incoming streams, name lookups. If the bridge goes away
//! (the router restarts), the session is made again with the same destination, after 2 s,
//! then up to every 60 s.
//!
//! Every socket here is a plain TCP connection to the configured SAM host (loopback or the
//! LAN): nothing of a session bound to a network adapter is used.

use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};

use anyhow::{Context, bail};
use parking_lot::Mutex;
use tokio::{net::TcpStream, sync::watch};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::{
    codec::{Destination, b32_name, hash_of_b32_name},
    proto::{Line, quote, read_line, write_line},
};

/// How long a reply to HELLO, a lookup or a STREAM command may take.
const REPLY_TIMEOUT: Duration = Duration::from_secs(60);
/// Creating a session builds tunnels: it may take a while on a fresh router.
const SESSION_TIMEOUT: Duration = Duration::from_secs(180);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const FIRST_RETRY: Duration = Duration::from_secs(2);
const LAST_RETRY: Duration = Duration::from_secs(60);
/// Names looked up and kept (b32 hashes and host names).
const MAX_CACHED_NAMES: usize = 4096;

/// I2CP tunnel options of the session (qBittorrent's Advanced settings, libtorrent's
/// `i2p_*` settings; the defaults are theirs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TunnelOptions {
    pub inbound_quantity: u8,
    pub outbound_quantity: u8,
    pub inbound_length: u8,
    pub outbound_length: u8,
    pub inbound_length_variance: i8,
    pub outbound_length_variance: i8,
}

impl Default for TunnelOptions {
    fn default() -> Self {
        Self {
            inbound_quantity: 3,
            outbound_quantity: 3,
            inbound_length: 3,
            outbound_length: 3,
            inbound_length_variance: 0,
            outbound_length_variance: 0,
        }
    }
}

impl TunnelOptions {
    /// The options of SESSION CREATE, as libtorrent sends them.
    pub fn sam_args(&self) -> String {
        format!(
            "inbound.quantity={} outbound.quantity={} inbound.length={} outbound.length={} \
             inbound.lengthVariance={} outbound.lengthVariance={}",
            self.inbound_quantity,
            self.outbound_quantity,
            self.inbound_length,
            self.outbound_length,
            self.inbound_length_variance,
            self.outbound_length_variance
        )
    }
}

#[derive(Clone, Debug)]
pub struct SamConfig {
    pub host: String,
    pub port: u16,
    pub tunnel: TunnelOptions,
    /// Where our private key is kept, so the destination (and the b32 address) stays the same
    /// across restarts. None = a new destination each time.
    pub key_file: Option<PathBuf>,
}

/// What the session is doing, for the settings page.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SamStatus {
    pub connected: bool,
    /// Our address (`….b32.i2p`), once known.
    pub b32: Option<String>,
    /// The SAM version the bridge speaks.
    pub version: Option<String>,
    /// Why there is no session now.
    pub error: Option<String>,
}

#[derive(Debug)]
struct Live {
    id: String,
    version: String,
    dest: Destination,
}

pub struct SamManager {
    cfg: SamConfig,
    live: watch::Sender<Option<Arc<Live>>>,
    status: Mutex<SamStatus>,
    names: Mutex<HashMap<String, Destination>>,
    cancel: CancellationToken,
}

impl std::fmt::Debug for SamManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SamManager")
            .field("host", &self.cfg.host)
            .field("port", &self.cfg.port)
            .finish()
    }
}

impl SamManager {
    /// Starts keeping a session; it stops when `cancel` fires.
    pub fn start(cfg: SamConfig, cancel: CancellationToken) -> Arc<Self> {
        let (live, _) = watch::channel(None);
        let this = Arc::new(Self {
            cfg,
            live,
            status: Mutex::new(SamStatus::default()),
            names: Default::default(),
            cancel,
        });
        tokio::spawn(this.clone().run());
        this
    }

    pub fn status(&self) -> SamStatus {
        self.status.lock().clone()
    }

    /// Our destination while a session is up.
    pub fn our_destination(&self) -> Option<Destination> {
        self.live.borrow().as_ref().map(|l| l.dest.clone())
    }

    async fn run(self: Arc<Self>) {
        let mut retry = FIRST_RETRY;
        loop {
            let opened = tokio::select! {
                r = self.open() => r,
                _ = self.cancel.cancelled() => break,
            };
            match opened {
                Ok((control, live)) => {
                    info!(
                        "I2P: SAM session {} is up, our address {}",
                        live.id,
                        live.dest.b32()
                    );
                    let status = SamStatus {
                        connected: true,
                        b32: Some(live.dest.b32()),
                        version: Some(live.version.clone()),
                        error: None,
                    };
                    self.live.send_replace(Some(Arc::new(live)));
                    *self.status.lock() = status;
                    retry = FIRST_RETRY;
                    let why = self.keep(control).await;
                    self.live.send_replace(None);
                    if self.cancel.is_cancelled() {
                        break;
                    }
                    warn!("I2P: the SAM session ended: {why:#}");
                    let mut st = self.status.lock();
                    st.connected = false;
                    st.error = Some(format!("the SAM bridge closed the session: {why:#}"));
                }
                Err(e) => {
                    debug!("I2P: no SAM session: {e:#}");
                    let mut st = self.status.lock();
                    st.connected = false;
                    st.error = Some(format!("{e:#}"));
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(retry) => {}
                _ = self.cancel.cancelled() => break,
            }
            retry = (retry * 2).min(LAST_RETRY);
        }
        self.live.send_replace(None);
        let mut st = self.status.lock();
        st.connected = false;
    }

    /// HELLO on a new connection to the bridge.
    async fn hello(&self) -> anyhow::Result<(TcpStream, String)> {
        let addr = (self.cfg.host.as_str(), self.cfg.port);
        let mut s = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
            .await
            .map_err(|_| anyhow::anyhow!("the SAM bridge does not answer"))?
            .with_context(|| {
                format!(
                    "cannot connect to the SAM bridge at {}:{}",
                    self.cfg.host, self.cfg.port
                )
            })?;
        let _ = s.set_nodelay(true);
        write_line(&mut s, "HELLO VERSION MIN=3.1 MAX=3.3").await?;
        let reply = reply(&mut s, REPLY_TIMEOUT).await?;
        reply
            .expect_ok("HELLO", "REPLY")
            .context("the SAM bridge refused HELLO")?;
        let version = reply.get("VERSION").unwrap_or("3.1").to_owned();
        Ok((s, version))
    }

    fn read_key(&self) -> Option<String> {
        let path = self.cfg.key_file.as_ref()?;
        let text = std::fs::read_to_string(path).ok()?;
        let text = text.trim();
        (!text.is_empty()).then(|| text.to_owned())
    }

    fn save_key(&self, private: &str) {
        let Some(path) = self.cfg.key_file.as_ref() else {
            return;
        };
        if let Err(e) = write_private(path, private) {
            warn!("I2P: cannot save the key to {}: {e:#}", path.display());
        }
    }

    /// Sets a key the bridge refused aside (kept next to it) so that a new one is made.
    fn set_key_aside(&self) {
        if let Some(path) = self.cfg.key_file.as_ref() {
            let bad = path.with_extension("bad");
            let _ = std::fs::remove_file(&bad);
            if let Err(e) = std::fs::rename(path, &bad) {
                warn!("I2P: cannot set the refused key aside: {e}");
            }
        }
    }

    async fn open(&self) -> anyhow::Result<(TcpStream, Live)> {
        let (mut s, version) = self.hello().await?;
        let id = format!("bolttorrent-{:08x}", rand::random::<u32>());
        let stored = self.read_key();
        let destination = match &stored {
            Some(key) => key.clone(),
            None => "TRANSIENT SIGNATURE_TYPE=7".to_owned(),
        };
        let cmd = format!(
            "SESSION CREATE STYLE=STREAM ID={id} DESTINATION={destination} \
             i2cp.leaseSetEncType=4,0 {}",
            self.cfg.tunnel.sam_args()
        );
        write_line(&mut s, &cmd).await?;
        let status = reply(&mut s, SESSION_TIMEOUT).await?;
        if let Err(e) = status.expect_ok("SESSION", "STATUS") {
            if stored.is_some() && status.result() == Some("INVALID_KEY") {
                warn!("I2P: the SAM bridge refused our saved key; a new address will be made");
                self.set_key_aside();
            }
            return Err(e).context("the SAM bridge refused the session");
        }
        let private = match (status.get("DESTINATION"), stored.as_deref()) {
            (Some(p), _) if !p.is_empty() => p.to_owned(),
            (_, Some(stored)) => stored.to_owned(),
            _ => bail!("the SAM bridge gave no destination"),
        };
        let dest = match Destination::from_private_b64(&private) {
            Ok(d) => d,
            Err(_) => {
                write_line(&mut s, "NAMING LOOKUP NAME=ME").await?;
                let r = reply(&mut s, REPLY_TIMEOUT).await?;
                r.expect_ok("NAMING", "REPLY")?;
                Destination::from_b64(r.get("VALUE").context("no VALUE")?)?
            }
        };
        if stored.as_deref() != Some(private.as_str()) {
            self.save_key(&private);
        }
        Ok((s, Live { id, version, dest }))
    }

    /// Holds the control socket: the session lives as long as it is open. Answers PING.
    async fn keep(&self, mut control: TcpStream) -> anyhow::Error {
        loop {
            let line = tokio::select! {
                l = read_line(&mut control) => l,
                _ = self.cancel.cancelled() => return anyhow::anyhow!("stopped"),
            };
            match line {
                Ok(l) => {
                    let parsed = Line::parse(&l);
                    if parsed
                        .words
                        .first()
                        .is_some_and(|w| w.eq_ignore_ascii_case("PING"))
                    {
                        let rest = l.trim_start()[4..].trim();
                        let pong = if rest.is_empty() {
                            "PONG".to_owned()
                        } else {
                            format!("PONG {rest}")
                        };
                        if let Err(e) = write_line(&mut control, &pong).await {
                            return e.into();
                        }
                    } else {
                        debug!("I2P: SAM said {l:?}");
                    }
                }
                Err(e) => return e.into(),
            }
        }
    }

    async fn ready(&self, wait: Option<Duration>) -> anyhow::Result<Arc<Live>> {
        let mut rx = self.live.subscribe();
        let ready = rx.wait_for(Option::is_some);
        let got = match wait {
            Some(wait) => match tokio::time::timeout(wait, ready).await {
                Ok(r) => r,
                Err(_) => {
                    let why = self.status.lock().error.clone();
                    bail!(
                        "no I2P session{}",
                        why.map(|w| format!(": {w}")).unwrap_or_default()
                    )
                }
            },
            None => ready.await,
        };
        let live = got.map_err(|_| anyhow::anyhow!("I2P stopped"))?;
        Ok(live.clone().expect("waited for Some"))
    }

    /// A stream to a destination (the peer protocol or HTTP goes over it as is).
    pub async fn connect(&self, dest: &Destination) -> anyhow::Result<TcpStream> {
        let live = self.ready(Some(Duration::from_secs(30))).await?;
        let (mut s, _) = self.hello().await?;
        write_line(
            &mut s,
            &format!(
                "STREAM CONNECT ID={} DESTINATION={} SILENT=false",
                live.id,
                dest.to_b64()
            ),
        )
        .await?;
        // No time limit of our own here: the caller's connect timeout applies.
        let r = Line::parse(&read_line(&mut s).await?);
        r.expect_ok("STREAM", "STATUS")
            .with_context(|| format!("I2P connect to {}", dest.b32()))?;
        Ok(s)
    }

    /// Waits for the next incoming stream (while there is no session, for one to come up).
    pub async fn accept(&self) -> anyhow::Result<(TcpStream, Destination)> {
        let live = self.ready(None).await?;
        let (mut s, _) = self.hello().await?;
        write_line(
            &mut s,
            &format!("STREAM ACCEPT ID={} SILENT=false", live.id),
        )
        .await?;
        let r = reply(&mut s, REPLY_TIMEOUT).await?;
        r.expect_ok("STREAM", "STATUS").context("STREAM ACCEPT")?;
        let first = tokio::select! {
            l = read_line(&mut s) => l?,
            _ = self.cancel.cancelled() => bail!("I2P stopped"),
        };
        // "<destination> FROM_PORT=n TO_PORT=n": the destination may end in '=' padding,
        // so it is the first word as it is.
        let dest = first
            .split_whitespace()
            .next()
            .context("empty line from STREAM ACCEPT")?;
        let dest = Destination::from_b64(dest).context("bad destination from STREAM ACCEPT")?;
        Ok((s, dest))
    }

    /// Whether the bridge allows more than one STREAM ACCEPT at a time (SAM 3.2 and later).
    pub async fn parallel_accepts(&self) -> bool {
        match self.ready(None).await {
            Ok(live) => version_at_least(&live.version, 3, 2),
            Err(_) => false,
        }
    }

    /// The destination of a name: `….b32.i2p` or an address-book host name.
    pub async fn lookup(&self, name: &str) -> anyhow::Result<Destination> {
        let key = name.trim().to_ascii_lowercase();
        if let Some(d) = self.names.lock().get(&key) {
            return Ok(d.clone());
        }
        self.ready(Some(Duration::from_secs(30))).await?;
        let (mut s, _) = self.hello().await?;
        write_line(&mut s, &format!("NAMING LOOKUP NAME={}", quote(&key))).await?;
        let r = reply(&mut s, REPLY_TIMEOUT).await?;
        r.expect_ok("NAMING", "REPLY")
            .with_context(|| format!("I2P name lookup of {key}"))?;
        let dest = Destination::from_b64(r.get("VALUE").context("no VALUE in NAMING REPLY")?)?;
        if let Some(hash) = hash_of_b32_name(&key)
            && hash != dest.hash()
        {
            bail!("the SAM bridge returned another destination for {key}");
        }
        let mut names = self.names.lock();
        if names.len() >= MAX_CACHED_NAMES {
            names.clear();
        }
        names.insert(key, dest.clone());
        Ok(dest)
    }

    /// The destination of a peer known by its hash.
    pub async fn resolve_hash(&self, hash: &[u8; 32]) -> anyhow::Result<Destination> {
        self.lookup(&b32_name(hash)).await
    }
}

async fn reply(s: &mut TcpStream, wait: Duration) -> anyhow::Result<Line> {
    let line = tokio::time::timeout(wait, read_line(s))
        .await
        .map_err(|_| anyhow::anyhow!("the SAM bridge did not answer in time"))?
        .context("the SAM bridge closed the connection")?;
    Ok(Line::parse(&line))
}

fn version_at_least(v: &str, major: u32, minor: u32) -> bool {
    let mut parts = v.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    let (a, b) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    (a, b) >= (major, minor)
}

/// Writes the private key: a temporary file, flushed, then renamed over the old one.
fn write_private(path: &std::path::Path, private: &str) -> anyhow::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(private.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tunnel_options_as_libtorrent_sends_them() {
        let t = TunnelOptions {
            inbound_length_variance: 2,
            outbound_length_variance: -3,
            ..Default::default()
        };
        assert_eq!(
            t.sam_args(),
            "inbound.quantity=3 outbound.quantity=3 inbound.length=3 outbound.length=3 \
             inbound.lengthVariance=2 outbound.lengthVariance=-3"
        );
    }

    #[test]
    fn versions() {
        assert!(version_at_least("3.3", 3, 2));
        assert!(version_at_least("3.2", 3, 2));
        assert!(!version_at_least("3.1", 3, 2));
        assert!(version_at_least("4.0", 3, 2));
        assert!(!version_at_least("", 3, 2));
    }

    #[test]
    fn private_key_file_is_replaced_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("i2p.key");
        write_private(&path, "first").unwrap();
        write_private(&path, "second").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second");
        assert!(!path.with_extension("tmp").exists());
    }
}
