//! Helpers shared by the end-to-end tests: a fake tracker, a fake DNS server, a tiny HTTP
//! server, local peers and the loopback pseudo-adapter standing in for the VPN adapter.
#![allow(dead_code)]

use std::{
    collections::HashMap,
    net::{SocketAddr, SocketAddrV4},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use librqbit::{
    AddTorrent, AddTorrentOptions, CreateTorrentOptions, ListenerMode, ListenerOptions,
    ManagedTorrent, Session, SessionOptions, create_torrent, dualstack::list_adapters,
    spawn_utils::BlockingSpawner,
};
use parking_lot::Mutex;
use bolttorrent_core::{
    AdapterInfo, AdapterProbe, AddRequest, Config, Engine, IntakeLink, Kind, Link, Source,
    SystemProbe, TorrentRow, store::Store,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

// ---- fake tracker ------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Announce {
    pub info_hash: String,
    pub left: u64,
    pub event: Option<String>,
    pub port: u16,
    pub from: SocketAddr,
}

pub type TrackerPeers = Arc<Mutex<HashMap<String, SocketAddrV4>>>;

pub struct FakeTracker {
    pub addr: SocketAddr,
    pub log: Arc<Mutex<Vec<Announce>>>,
    pub fail: Arc<Mutex<Option<String>>>,
    pub peers: TrackerPeers,
    /// The announce interval the tracker asks for, seconds (2 unless changed).
    pub interval_secs: Arc<std::sync::atomic::AtomicU64>,
}

pub fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let hex = std::str::from_utf8(&b[i + 1..i + 3]).unwrap();
                out.push(u8::from_str_radix(hex, 16).unwrap());
                i += 3;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    out
}

impl FakeTracker {
    pub async fn start() -> Self {
        Self::start_on([127, 0, 0, 1].into()).await
    }

    pub async fn start_on(ip: std::net::IpAddr) -> Self {
        let listener = TcpListener::bind((ip, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let fail = Arc::new(Mutex::new(None));
        let peers = TrackerPeers::default();
        let interval_secs = Arc::new(std::sync::atomic::AtomicU64::new(2));
        let (l2, f2, p2, i2) = (
            log.clone(),
            fail.clone(),
            peers.clone(),
            interval_secs.clone(),
        );
        tokio::spawn(async move {
            loop {
                let Ok((conn, _)) = listener.accept().await else {
                    return;
                };
                let interval = i2.load(Ordering::SeqCst);
                tokio::spawn(handle_announce(
                    conn,
                    l2.clone(),
                    f2.clone(),
                    p2.clone(),
                    interval,
                ));
            }
        });
        Self {
            addr,
            log,
            fail,
            peers,
            interval_secs,
        }
    }

    pub fn set_peer(&self, hash: &str, port: u16) {
        self.peers.lock().insert(
            hash.to_owned(),
            SocketAddrV4::new([127, 0, 0, 1].into(), port),
        );
    }

    pub fn url(&self) -> String {
        format!("http://{}/announce", self.addr)
    }

    pub fn announces_for(&self, hash: &str) -> Vec<Announce> {
        self.log
            .lock()
            .iter()
            .filter(|a| a.info_hash == hash)
            .cloned()
            .collect()
    }
}

pub async fn handle_announce(
    mut s: TcpStream,
    log: Arc<Mutex<Vec<Announce>>>,
    fail: Arc<Mutex<Option<String>>>,
    peers: TrackerPeers,
    interval_secs: u64,
) {
    let from = s.peer_addr().unwrap();
    let mut buf = vec![0u8; 8192];
    let mut n = 0;
    loop {
        let Ok(r) = s.read(&mut buf[n..]).await else {
            return;
        };
        if r == 0 {
            return;
        }
        n += r;
        if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let head = String::from_utf8_lossy(&buf[..n]).into_owned();
    let target = head
        .lines()
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .unwrap_or("");
    let query = target.split_once('?').map(|x| x.1).unwrap_or("");
    let mut ann = Announce {
        info_hash: String::new(),
        left: u64::MAX,
        event: None,
        port: 0,
        from,
    };
    for pair in query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        match k {
            "info_hash" => {
                ann.info_hash = percent_decode(v)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect()
            }
            "left" => ann.left = v.parse().unwrap_or(u64::MAX),
            "event" => ann.event = Some(v.to_owned()),
            "port" => ann.port = v.parse().unwrap_or(0),
            _ => {}
        }
    }
    let peer = peers.lock().get(&ann.info_hash).copied();
    log.lock().push(ann);
    let mut body = match fail.lock().clone() {
        Some(msg) => format!("d14:failure reason{}:{}e", msg.len(), msg).into_bytes(),
        None => {
            let mut body =
                format!("d8:completei1e10:incompletei0e8:intervali{interval_secs}e5:peers")
                    .into_bytes();
            if let Some(peer) = peer {
                body.extend_from_slice(b"6:");
                body.extend_from_slice(&peer.ip().octets());
                body.extend_from_slice(&peer.port().to_be_bytes());
            } else {
                body.extend_from_slice(b"0:");
            }
            body.push(b'e');
            body
        }
    };
    let mut resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\n",
        body.len(),
    ).into_bytes();
    resp.append(&mut body);
    let _ = s.write_all(&resp).await;
    let _ = s.shutdown().await;
}

// ---- helpers -----------------------------------------------------------------------------

pub fn loopback_adapter_name() -> String {
    list_adapters()
        .unwrap()
        .into_iter()
        .find(|a| a.up && a.ipv4.iter().any(|ip| ip.is_loopback()))
        .map(|a| a.name)
        .expect("a loopback adapter")
}

/// Pseudo-random but reproducible bytes.
pub fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E3779B97F4A7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

pub struct Release {
    /// The folder that holds `Release.2026`.
    pub parent: PathBuf,
    pub torrent: Vec<u8>,
    pub info_hash: String,
    pub files: Vec<(PathBuf, Vec<u8>)>,
}

pub async fn make_release(root: &Path, tracker_url: &str) -> Release {
    let parent = root.join("releases");
    let dir = parent.join("Release.2026");
    let mut files = Vec::new();
    for (i, (rel, len)) in [
        ("a.bin", 700_000usize),
        ("sub/b.bin", 1_300_000),
        ("notes.txt", 4_000),
    ]
    .into_iter()
    .enumerate()
    {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let data = noise(i as u64 + 1, len);
        std::fs::write(&path, &data).unwrap();
        files.push((PathBuf::from(rel), data));
    }
    let spawner = BlockingSpawner::new(2);
    let created = create_torrent(
        &dir,
        CreateTorrentOptions {
            name: None,
            trackers: vec![tracker_url.to_owned()],
            piece_length: Some(256 * 1024),
            ..Default::default()
        },
        &spawner,
    )
    .await
    .unwrap();
    let info_hash = created.as_info().info_hash.as_string();
    Release {
        parent,
        torrent: created.as_bytes().unwrap().to_vec(),
        info_hash,
        files,
    }
}

pub struct FakeProbe {
    pub up: AtomicBool,
    pub real: SystemProbe,
}

impl FakeProbe {
    pub fn new(name: &str, up: bool) -> Arc<Self> {
        Arc::new(Self {
            up: AtomicBool::new(up),
            real: SystemProbe::new(name),
        })
    }
}

impl AdapterProbe for FakeProbe {
    fn probe(&self) -> Result<AdapterInfo, String> {
        if self.up.load(Ordering::SeqCst) {
            self.real.probe()
        } else {
            Err("Test adapter is down".to_owned())
        }
    }

    fn look_at(&self, name: &str) {
        self.real.look_at(name);
    }
}

pub fn test_config(dir: &Path) -> Config {
    let cfg = Config {
        interface: loopback_adapter_name(),
        listen_port: 0,
        check_interval_ms: 100,
        data_dir: Some(dir.join("bolttorrent-data")),
        ..Default::default()
    };
    let mut store = Store::load(cfg.data_dir().join("seeds.json")).unwrap();
    store.settings.intake_dht = false;
    store.settings.intake_lsd = false;
    store.settings.intake_upnp = false;
    store.save().unwrap();
    cfg
}

pub async fn wait_until<F: FnMut() -> bool>(what: &str, secs: u64, mut cond: F) {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for: {what}");
}

pub async fn wait_link(engine: &Engine) {
    let end = Instant::now() + Duration::from_secs(15);
    while Instant::now() < end {
        if engine.snapshot().link.is_up() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the link did not come up: {:?}", engine.snapshot().link);
}

pub fn intake_port(engine: &Engine) -> u16 {
    let IntakeLink::Up {
        listen_port: Some(port),
    } = engine.snapshot().intake_link
    else {
        panic!(
            "Intake is not listening: {:?}",
            engine.snapshot().intake_link
        );
    };
    port
}

pub fn init_logs() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "bolttorrent_core=debug,warn".into()),
        )
        .with_test_writer()
        .try_init();
}

pub fn write_torrent(dir: &Path, rel: &Release) -> PathBuf {
    let p = dir.join("Release.2026.torrent");
    std::fs::write(&p, &rel.torrent).unwrap();
    p
}

pub fn read_all(dir: &Path, rel: &Release) -> Vec<Vec<u8>> {
    rel.files
        .iter()
        .map(|(p, _)| std::fs::read(dir.join("Release.2026").join(p)).unwrap())
        .collect()
}

pub struct SingleTorrent {
    pub source_file: PathBuf,
    pub torrent_file: PathBuf,
    pub hash: String,
    pub len: u64,
}

pub async fn make_single(root: &Path, sequence: u32, tracker: &FakeTracker) -> SingleTorrent {
    let source_file = root.join(format!("payload-{sequence}.bin"));
    let data = noise(u64::from(sequence), 800_000);
    std::fs::write(&source_file, &data).unwrap();
    let created = create_torrent(
        &source_file,
        CreateTorrentOptions {
            name: None,
            trackers: vec![tracker.url()],
            piece_length: Some(64 * 1024),
            ..Default::default()
        },
        &BlockingSpawner::new(2),
    )
    .await
    .unwrap();
    let torrent_file = root.join(format!("payload-{sequence}.torrent"));
    std::fs::write(&torrent_file, created.as_bytes().unwrap()).unwrap();
    SingleTorrent {
        source_file,
        torrent_file,
        hash: created.as_info().info_hash.as_string(),
        len: data.len() as u64,
    }
}

pub fn local_peer_options() -> SessionOptions {
    SessionOptions {
        dht: None,
        disable_trackers: true,
        disable_local_service_discovery: true,
        ipv4_only: true,
        listen: Some(ListenerOptions {
            mode: ListenerMode::TcpOnly,
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            ipv4_only: true,
            ..Default::default()
        }),
        ..Default::default()
    }
}

pub async fn serve(torrent: &SingleTorrent, tracker: &FakeTracker) -> Arc<Session> {
    let session = Session::new_with_opts(
        torrent.source_file.parent().unwrap().to_owned(),
        local_peer_options(),
    )
    .await
    .unwrap();
    let handle = session
        .add_torrent(
            AddTorrent::from_bytes(std::fs::read(&torrent.torrent_file).unwrap()),
            Some(AddTorrentOptions {
                overwrite: true,
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), handle.wait_until_completed())
        .await
        .unwrap()
        .unwrap();
    tracker.set_peer(&torrent.hash, session.listen_addr().unwrap().port());
    session
}

pub async fn start_fetch(
    engine: &Engine,
    torrent: &SingleTorrent,
    directory: PathBuf,
) -> (Arc<Session>, Arc<ManagedTorrent>) {
    let listen = match (row(engine, &torrent.hash).kind, &engine.snapshot().link) {
        (Kind::Intake, _) => ([127, 0, 0, 1], intake_port(engine)).into(),
        (
            Kind::Air,
            Link::Up {
                listen: Some(addr), ..
            },
        ) => *addr,
        _ => panic!("Air is not listening"),
    };
    let session = Session::new_with_opts(directory, local_peer_options())
        .await
        .unwrap();
    let handle = session
        .add_torrent(
            AddTorrent::from_bytes(std::fs::read(&torrent.torrent_file).unwrap()),
            Some(AddTorrentOptions {
                initial_peers: Some(vec![listen]),
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    (session, handle)
}

pub async fn fetch(engine: &Engine, torrent: &SingleTorrent, directory: PathBuf) {
    let (session, handle) = start_fetch(engine, torrent, directory).await;
    tokio::time::timeout(Duration::from_secs(20), handle.wait_until_completed())
        .await
        .unwrap()
        .unwrap();
    session.stop().await;
}

pub fn intake(source: Source, folder: PathBuf) -> AddRequest {
    AddRequest {
        source,
        kind: Kind::Intake,
        folder,
        only_files: None,
        start_paused: false,
        ratio_limit: Some(2.0),
        opts: Default::default(),
    }
}

pub fn row(engine: &Engine, hash: &str) -> TorrentRow {
    engine
        .snapshot()
        .torrents
        .iter()
        .find(|r| r.info_hash == hash)
        .unwrap()
        .clone()
}

// ---- fake DNS server ---------------------------------------------------------------------

/// Where the fake DNS servers listen: an address of their own, so nothing they answer can leave
/// the machine. A Mac has one loopback address only.
pub const DNS_HOST: &str = if cfg!(target_os = "macos") { "127.0.0.1" } else { "127.0.0.53" };

/// Answers every A query with 127.0.0.1 (AAAA queries get no records) and records the names
/// asked.
pub struct FakeDns {
    pub addr: SocketAddr,
    pub queries: Arc<Mutex<Vec<String>>>,
}

impl FakeDns {
    pub async fn start() -> Self {
        let dns = tokio::net::UdpSocket::bind((DNS_HOST, 0)).await.unwrap();
        let addr = dns.local_addr().unwrap();
        let queries = Arc::new(Mutex::new(Vec::<String>::new()));
        let q2 = queries.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 512];
            loop {
                let Ok((n, from)) = dns.recv_from(&mut buf).await else {
                    return;
                };
                if n < 17 {
                    continue;
                }
                // Name labels start at offset 12; the question ends with type and class.
                let mut pos = 12;
                let mut name = String::new();
                while pos < n && buf[pos] != 0 {
                    let l = buf[pos] as usize;
                    name.push_str(std::str::from_utf8(&buf[pos + 1..pos + 1 + l]).unwrap());
                    name.push('.');
                    pos += 1 + l;
                }
                let qtype = u16::from_be_bytes([buf[pos + 1], buf[pos + 2]]);
                q2.lock().push(format!("{name} type {qtype}"));
                let question_end = pos + 5;
                let mut reply = buf[..question_end].to_vec();
                reply[2] = 0x81;
                reply[3] = 0x80;
                if qtype == 1 {
                    reply[7] = 1; // one answer
                    reply.extend_from_slice(&[
                        0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 127, 0, 0, 1,
                    ]);
                }
                let _ = dns.send_to(&reply, from).await;
            }
        });
        Self { addr, queries }
    }

    /// Whether an A query for `name` arrived.
    pub fn asked(&self, name: &str) -> bool {
        let prefix = format!("{name}. type 1");
        self.queries.lock().iter().any(|q| q.starts_with(&prefix))
    }
}

// ---- tiny HTTP server --------------------------------------------------------------------

#[derive(Clone)]
pub enum HttpReply {
    Body(Vec<u8>),
    Redirect(String),
    /// A file that honours `Range: bytes=a-b` (206), as a web seed must.
    File(Vec<u8>),
}

/// The `Range: bytes=a-b` of a request head, inclusive.
fn range_of(head: &str) -> Option<(usize, usize)> {
    let line = head
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("range:"))?;
    let (from, to) = line.split_once('=')?.1.trim().split_once('-')?;
    Some((from.parse().ok()?, to.parse().ok()?))
}

/// Serves fixed replies by path on 127.0.0.1 and records (path, client address) of each hit.
pub struct FakeHttp {
    pub addr: SocketAddr,
    pub hits: Arc<Mutex<Vec<(String, SocketAddr)>>>,
}

impl FakeHttp {
    pub async fn start(routes: Vec<(&str, HttpReply)>) -> Self {
        let routes: Arc<HashMap<String, HttpReply>> = Arc::new(
            routes
                .into_iter()
                .map(|(path, reply)| (path.to_owned(), reply))
                .collect(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(Mutex::new(Vec::new()));
        let h2 = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut conn, from)) = listener.accept().await else {
                    return;
                };
                let routes = routes.clone();
                let hits = h2.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let mut n = 0;
                    loop {
                        let Ok(r) = conn.read(&mut buf[n..]).await else {
                            return;
                        };
                        if r == 0 {
                            return;
                        }
                        n += r;
                        if buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let head = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let path = head
                        .lines()
                        .next()
                        .and_then(|l| l.split(' ').nth(1))
                        .unwrap_or("")
                        .to_owned();
                    hits.lock().push((path.clone(), from));
                    let mut resp = match routes.get(&path) {
                        Some(HttpReply::Body(body)) => {
                            let mut r = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/x-bittorrent\r\nConnection: close\r\n\r\n",
                                body.len()
                            )
                            .into_bytes();
                            r.extend_from_slice(body);
                            r
                        }
                        Some(HttpReply::File(data)) => match range_of(&head) {
                            Some((from, to)) if from <= to && to < data.len() => {
                                let mut r = format!(
                                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {from}-{to}/{}\r\nConnection: close\r\n\r\n",
                                    to - from + 1,
                                    data.len()
                                )
                                .into_bytes();
                                r.extend_from_slice(&data[from..=to]);
                                r
                            }
                            _ => b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_vec(),
                        },
                        Some(HttpReply::Redirect(to)) => format!(
                            "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                        .into_bytes(),
                        None => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_vec(),
                    };
                    let _ = conn.write_all(&resp).await;
                    resp.clear();
                    let _ = conn.shutdown().await;
                });
            }
        });
        Self { addr, hits }
    }
}

// ---- peers bound to the loopback adapter -------------------------------------------------

/// A second client whose sockets are all bound to the loopback adapter, like the engine's.
pub fn bound_peer_options(mode: ListenerMode, enable_tcp: bool) -> SessionOptions {
    SessionOptions {
        dht: None,
        disable_trackers: true,
        disable_local_service_discovery: true,
        ipv4_only: true,
        bind_device_name: Some(loopback_adapter_name()),
        listen: Some(ListenerOptions {
            mode,
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            ipv4_only: true,
            ..Default::default()
        }),
        connect: Some(librqbit::ConnectionOptions {
            enable_tcp,
            ..Default::default()
        }),
        ..Default::default()
    }
}

// ---- socket table of this process --------------------------------------------------------

/// "TCP <state> <local> -> <remote>" and "UDP <local>" lines for every socket of this process.
#[cfg(target_os = "macos")]
pub fn socket_table() -> Vec<String> {
    let out = std::process::Command::new("/usr/sbin/lsof")
        .args(["-nP", "-a", "-i", "-F", "PtnT", "-p"])
        .arg(std::process::id().to_string())
        .output()
        .expect("lsof");
    let state = |s: &str| match s {
        "LISTEN" => "Listen".to_owned(),
        "ESTABLISHED" => "Established".to_owned(),
        "SYN_SENT" => "SynSent".to_owned(),
        "CLOSE_WAIT" => "CloseWait".to_owned(),
        other => other.to_owned(),
    };
    // One field a line; a socket begins with its descriptor ("f12").
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut table = Vec::new();
    for socket in text.split("\nf").skip(1) {
        let field = |key: &str| {
            let mut lines = socket.lines().skip(1);
            lines.find_map(|l| l.strip_prefix(key)).unwrap_or_default().to_owned()
        };
        let any = if field("t") == "IPv6" { "::" } else { "0.0.0.0" };
        let name = field("n");
        let (local, remote) = name.split_once("->").unwrap_or((&name, "*:0"));
        let addr = |a: &str| a.replace('*', any).replace(['[', ']'], "");
        if field("P") == "TCP" {
            let st = state(&field("TST="));
            table.push(format!("TCP {st} {} -> {}", addr(local), addr(remote)));
        } else {
            table.push(format!("UDP {}", addr(local)));
        }
    }
    table
}

/// "TCP <state> <local> -> <remote>" and "UDP <local>" lines for every socket of this process.
#[cfg(windows)]
pub fn socket_table() -> Vec<String> {
    use std::os::windows::process::CommandExt;
    let pid = std::process::id();
    // "no sockets" and "nothing matched" must differ from "the query failed": the WMI provider
    // behind Get-NetTCPConnection sometimes answers "Call cancelled" for minutes
    let script = format!(
        "$ErrorActionPreference = 'Stop'; \
         @(Get-NetTCPConnection | Where-Object OwningProcess -eq {pid}) | \
         ForEach-Object {{ 'TCP ' + $_.State + ' ' + $_.LocalAddress + ':' + $_.LocalPort + ' -> ' + $_.RemoteAddress + ':' + $_.RemotePort }}; \
         @(Get-NetUDPEndpoint | Where-Object OwningProcess -eq {pid}) | \
         ForEach-Object {{ 'UDP ' + $_.LocalAddress + ':' + $_.LocalPort }}"
    );
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()
        .expect("powershell");
    if !out.status.success() {
        return netstat_table(pid);
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The same lines as `socket_table`, read from `netstat -ano` (no WMI). netstat does not list
/// TCP sockets that are only bound, which no audit here relies on.
#[cfg(windows)]
fn netstat_table(pid: u32) -> Vec<String> {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new("netstat")
        .args(["-ano"])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()
        .expect("netstat");
    // "[::]:445" -> ":::445", the way Get-NetTCPConnection prints it
    let addr = |s: &str| match s.strip_prefix('[').and_then(|r| r.split_once("]:")) {
        Some((host, port)) => format!("{host}:{port}"),
        None => s.to_owned(),
    };
    let state = |s: &str| match s {
        "LISTENING" => "Listen".to_owned(),
        "ESTABLISHED" => "Established".to_owned(),
        "TIME_WAIT" => "TimeWait".to_owned(),
        "CLOSE_WAIT" => "CloseWait".to_owned(),
        "SYN_SENT" => "SynSent".to_owned(),
        "SYN_RECEIVED" => "SynReceived".to_owned(),
        "FIN_WAIT_1" => "FinWait1".to_owned(),
        "FIN_WAIT_2" => "FinWait2".to_owned(),
        "LAST_ACK" => "LastAck".to_owned(),
        other => other.to_owned(),
    };
    let pid = pid.to_string();
    let mut table: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            match f.as_slice() {
                ["TCP", local, remote, st, p] if *p == pid => Some(format!(
                    "TCP {} {} -> {}",
                    state(st),
                    addr(local),
                    addr(remote)
                )),
                ["UDP", local, _, p] if *p == pid => Some(format!("UDP {}", addr(local))),
                _ => None,
            }
        })
        .collect();
    // One socket for both kinds of address is listed by netstat twice, by Get-NetUDPEndpoint once,
    // as "::". Its second line goes, the first stays for the audits to judge.
    let both: Vec<String> = table
        .iter()
        .filter_map(|l| l.strip_prefix("UDP :::"))
        .map(|port| format!("UDP 0.0.0.0:{port}"))
        .collect();
    table.retain(|l| !both.contains(l));
    table
}

/// The local "host:port" of a `socket_table` line.
pub fn local_addr_of(line: &str) -> &str {
    line.split_whitespace()
        .nth(if line.starts_with("TCP") { 2 } else { 1 })
        .unwrap()
}

/// The local host of a `socket_table` line, without the port.
pub fn local_host_of(line: &str) -> &str {
    local_addr_of(line).rsplit_once(':').unwrap().0
}
