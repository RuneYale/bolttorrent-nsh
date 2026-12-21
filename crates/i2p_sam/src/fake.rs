//! An in-process SAM bridge and an I2P tracker for tests (feature `fake`).
//!
//! The bridge speaks enough SAM v3 for our client: HELLO, SESSION CREATE (STYLE=STREAM, a
//! TRANSIENT or a given destination), STREAM CONNECT / ACCEPT, NAMING LOOKUP (ME, `.b32.i2p`,
//! host names added with `add_server`), DEST GENERATE and PING. A STREAM CONNECT to another
//! session's destination is piped to one of that session's pending STREAM ACCEPTs; one to a
//! server name is piped to a local TCP address (like an I2P server tunnel).

use std::{
    collections::{HashMap, HashSet, VecDeque},
    net::SocketAddr,
    sync::Arc,
    time::Duration,
};

use anyhow::Context;
use parking_lot::Mutex;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Notify,
};
use tokio_util::sync::CancellationToken;

use crate::{
    codec::{Destination, b64_encode, destination_len, hash_of_b32_name},
    proto::{Line, read_line, write_line},
};

/// A new random destination (Ed25519 key certificate) and its private key, in Base64.
pub fn generate_destination() -> (Destination, String) {
    let mut d = vec![0u8; 384];
    rand::fill(&mut d[..]);
    d.extend_from_slice(&[5, 0, 4, 0, 7, 0, 0]);
    let mut private = d.clone();
    let mut keys = vec![0u8; 256 + 32];
    rand::fill(&mut keys[..]);
    private.extend_from_slice(&keys);
    (
        Destination::from_bytes(d).expect("valid"),
        b64_encode(&private),
    )
}

struct FakeSession {
    dest: Destination,
    options: String,
    acceptors: Arc<Mutex<VecDeque<TcpStream>>>,
    arrived: Arc<Notify>,
    closed: CancellationToken,
}

#[derive(Default)]
struct Inner {
    sessions: Mutex<HashMap<String, FakeSession>>,
    hosts: Mutex<HashMap<String, Destination>>,
    servers: Mutex<HashMap<[u8; 32], SocketAddr>>,
    /// Every command line received, for checks.
    log: Mutex<Vec<String>>,
    /// Destinations that refuse connections (a peer that is down).
    unreachable: Mutex<HashSet<[u8; 32]>>,
}

pub struct FakeSamBridge {
    addr: SocketAddr,
    inner: Arc<Inner>,
    stop: CancellationToken,
}

impl Drop for FakeSamBridge {
    fn drop(&mut self) {
        self.stop.cancel();
        for s in self.inner.sessions.lock().values() {
            s.closed.cancel();
        }
    }
}

impl FakeSamBridge {
    pub async fn start() -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let inner = Arc::new(Inner::default());
        let stop = CancellationToken::new();
        tokio::spawn({
            let inner = inner.clone();
            let stop = stop.clone();
            async move {
                loop {
                    let (sock, _) = tokio::select! {
                        r = listener.accept() => match r {
                            Ok(x) => x,
                            Err(_) => continue,
                        },
                        _ = stop.cancelled() => break,
                    };
                    let inner = inner.clone();
                    let stop = stop.clone();
                    tokio::spawn(async move {
                        tokio::select! {
                            r = serve(inner, sock) => {
                                if let Err(e) = r {
                                    tracing::debug!("fake SAM: {e:#}");
                                }
                            }
                            _ = stop.cancelled() => {}
                        }
                    });
                }
            }
        });
        Ok(Self { addr, inner, stop })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// A host name whose streams go to a local TCP server; returns its destination.
    pub fn add_server(&self, name: &str, target: SocketAddr) -> Destination {
        let (dest, _) = generate_destination();
        self.inner
            .hosts
            .lock()
            .insert(name.to_ascii_lowercase(), dest.clone());
        self.inner.servers.lock().insert(dest.hash(), target);
        dest
    }

    /// Drops every session, as a router restart does.
    pub fn drop_sessions(&self) {
        let sessions: Vec<FakeSession> =
            self.inner.sessions.lock().drain().map(|(_, s)| s).collect();
        for s in sessions {
            s.closed.cancel();
        }
    }

    /// Destinations of the sessions now up.
    pub fn session_destinations(&self) -> Vec<Destination> {
        self.inner
            .sessions
            .lock()
            .values()
            .map(|s| s.dest.clone())
            .collect()
    }

    /// The options each session was created with (the rest of SESSION CREATE after ID).
    pub fn session_options(&self) -> Vec<String> {
        self.inner
            .sessions
            .lock()
            .values()
            .map(|s| s.options.clone())
            .collect()
    }

    /// The command lines received so far.
    pub fn log(&self) -> Vec<String> {
        self.inner.log.lock().clone()
    }

    pub fn set_unreachable(&self, dest: &Destination) {
        self.inner.unreachable.lock().insert(dest.hash());
    }
}

fn find_by_dest(inner: &Inner, hash: &[u8; 32]) -> Option<Destination> {
    if let Some(s) = inner
        .sessions
        .lock()
        .values()
        .find(|s| s.dest.hash() == *hash)
    {
        return Some(s.dest.clone());
    }
    inner
        .hosts
        .lock()
        .values()
        .find(|d| d.hash() == *hash)
        .cloned()
}

async fn serve(inner: Arc<Inner>, mut sock: TcpStream) -> anyhow::Result<()> {
    let hello = read_line(&mut sock).await?;
    inner.log.lock().push(hello.clone());
    let l = Line::parse(&hello);
    if !l.is("HELLO", "VERSION") {
        write_line(
            &mut sock,
            "HELLO REPLY RESULT=I2P_ERROR MESSAGE=\"HELLO first\"",
        )
        .await?;
        return Ok(());
    }
    let version = if l.get("MAX").is_some_and(|m| m.starts_with("3.3")) {
        "3.3"
    } else {
        "3.1"
    };
    write_line(
        &mut sock,
        &format!("HELLO REPLY RESULT=OK VERSION={version}"),
    )
    .await?;

    // The session this socket created, if it is a control socket.
    let mut own: Option<(String, Destination, CancellationToken)> = None;
    loop {
        let line = match &own {
            Some((_, _, closed)) => {
                let closed = closed.clone();
                tokio::select! {
                    l = read_line(&mut sock) => l,
                    _ = closed.cancelled() => return Ok(()),
                }
            }
            None => read_line(&mut sock).await,
        };
        let line = match line {
            Ok(l) => l,
            Err(_) => {
                if let Some((id, _, _)) = own {
                    inner.sessions.lock().remove(&id);
                }
                return Ok(());
            }
        };
        inner.log.lock().push(line.clone());
        let cmd = Line::parse(&line);
        if cmd.words.first().is_some_and(|w| w == "PING") {
            write_line(&mut sock, &line.replacen("PING", "PONG", 1)).await?;
        } else if cmd.is("SESSION", "CREATE") {
            let id = cmd.get("ID").unwrap_or_default().to_owned();
            if inner.sessions.lock().contains_key(&id) {
                write_line(&mut sock, "SESSION STATUS RESULT=DUPLICATED_ID").await?;
                continue;
            }
            let (dest, private) = match cmd.get("DESTINATION") {
                Some("TRANSIENT") | None => generate_destination(),
                Some(p) => match Destination::from_private_b64(p) {
                    Ok(d) => (d, p.to_owned()),
                    Err(_) => {
                        write_line(&mut sock, "SESSION STATUS RESULT=INVALID_KEY").await?;
                        continue;
                    }
                },
            };
            let options = line
                .split_once(&format!("ID={id}"))
                .map(|(_, rest)| rest.trim().to_owned())
                .unwrap_or_default();
            let closed = CancellationToken::new();
            inner.sessions.lock().insert(
                id.clone(),
                FakeSession {
                    dest: dest.clone(),
                    options,
                    acceptors: Default::default(),
                    arrived: Default::default(),
                    closed: closed.clone(),
                },
            );
            write_line(
                &mut sock,
                &format!("SESSION STATUS RESULT=OK DESTINATION={private}"),
            )
            .await?;
            own = Some((id, dest, closed));
        } else if cmd.is("NAMING", "LOOKUP") {
            let name = cmd.get("NAME").unwrap_or_default().to_ascii_lowercase();
            let found = if name == "me" {
                own.as_ref().map(|(_, d, _)| d.clone())
            } else if let Some(hash) = hash_of_b32_name(&name) {
                find_by_dest(&inner, &hash)
            } else if let Ok(d) = Destination::from_b64(&name) {
                Some(d)
            } else {
                inner.hosts.lock().get(&name).cloned()
            };
            let reply = match found {
                Some(d) => format!("NAMING REPLY RESULT=OK NAME={name} VALUE={}", d.to_b64()),
                None => format!("NAMING REPLY RESULT=KEY_NOT_FOUND NAME={name}"),
            };
            write_line(&mut sock, &reply).await?;
        } else if cmd.is("DEST", "GENERATE") {
            let (d, p) = generate_destination();
            write_line(
                &mut sock,
                &format!("DEST REPLY PUB={} PRIV={p}", d.to_b64()),
            )
            .await?;
        } else if cmd.is("STREAM", "ACCEPT") {
            let id = cmd.get("ID").unwrap_or_default();
            let target = inner
                .sessions
                .lock()
                .get(id)
                .map(|s| (s.acceptors.clone(), s.arrived.clone()));
            let Some((queue, arrived)) = target else {
                write_line(&mut sock, "STREAM STATUS RESULT=INVALID_ID").await?;
                return Ok(());
            };
            write_line(&mut sock, "STREAM STATUS RESULT=OK").await?;
            queue.lock().push_back(sock);
            arrived.notify_waiters();
            return Ok(());
        } else if cmd.is("STREAM", "CONNECT") {
            let id = cmd.get("ID").unwrap_or_default().to_owned();
            let from = inner.sessions.lock().get(&id).map(|s| s.dest.clone());
            let Some(from) = from else {
                write_line(&mut sock, "STREAM STATUS RESULT=INVALID_ID").await?;
                return Ok(());
            };
            let to = match cmd.get("DESTINATION").map(Destination::from_b64) {
                Some(Ok(d)) => d,
                _ => {
                    write_line(&mut sock, "STREAM STATUS RESULT=INVALID_KEY").await?;
                    return Ok(());
                }
            };
            return connect(&inner, sock, from, to).await;
        } else {
            write_line(
                &mut sock,
                "SESSION STATUS RESULT=I2P_ERROR MESSAGE=\"unknown command\"",
            )
            .await?;
        }
    }
}

async fn connect(
    inner: &Arc<Inner>,
    mut sock: TcpStream,
    from: Destination,
    to: Destination,
) -> anyhow::Result<()> {
    let hash = to.hash();
    if inner.unreachable.lock().contains(&hash) {
        write_line(&mut sock, "STREAM STATUS RESULT=CANT_REACH_PEER").await?;
        return Ok(());
    }
    let server = inner.servers.lock().get(&hash).copied();
    if let Some(target) = server {
        let mut out = TcpStream::connect(target)
            .await
            .context("fake SAM: server tunnel")?;
        write_line(&mut sock, "STREAM STATUS RESULT=OK").await?;
        let _ = tokio::io::copy_bidirectional(&mut sock, &mut out).await;
        return Ok(());
    }
    // Wait a little for the target session to post a STREAM ACCEPT.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let target = inner
            .sessions
            .lock()
            .values()
            .find(|s| s.dest.hash() == hash)
            .map(|s| (s.acceptors.clone(), s.arrived.clone()));
        let Some((queue, arrived)) = target else {
            write_line(&mut sock, "STREAM STATUS RESULT=CANT_REACH_PEER").await?;
            return Ok(());
        };
        let waiting = arrived.notified();
        let acceptor = queue.lock().pop_front();
        if let Some(mut acc) = acceptor {
            // An acceptor whose client went away is skipped.
            if write_line(
                &mut acc,
                &format!("{} FROM_PORT=0 TO_PORT=0", from.to_b64()),
            )
            .await
            .is_err()
            {
                continue;
            }
            write_line(&mut sock, "STREAM STATUS RESULT=OK").await?;
            let _ = tokio::io::copy_bidirectional(&mut sock, &mut acc).await;
            return Ok(());
        }
        if tokio::time::timeout_at(deadline, waiting).await.is_err() {
            write_line(&mut sock, "STREAM STATUS RESULT=TIMEOUT").await?;
            return Ok(());
        }
    }
}

/// What the fake I2P tracker saw in one announce.
#[derive(Clone, Debug)]
pub struct SeenAnnounce {
    pub info_hash: Vec<u8>,
    /// The `ip=` value as sent (Base64 destination with `.i2p`).
    pub ip: Option<String>,
    pub port: Option<String>,
    pub compact: bool,
    /// The request's header lines, lower-cased.
    pub headers: Vec<String>,
    /// The `peer_id=` value, decoded.
    pub peer_id: Vec<u8>,
}

/// An HTTP tracker for I2P peers, reached through `FakeSamBridge::add_server`. It keys peers
/// by the destination in `ip=`, and answers compact (32-byte hashes) or with whole
/// destinations (`compact=0`).
pub struct FakeI2pTracker {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<SeenAnnounce>>>,
    stop: CancellationToken,
}

impl Drop for FakeI2pTracker {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl FakeI2pTracker {
    pub async fn start() -> anyhow::Result<Self> {
        Self::start_with(false).await
    }

    /// With only_first, every announce hears only of the first peer that announced (the
    /// others have to find each other another way, such as PEX).
    pub async fn start_with(only_first: bool) -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let seen: Arc<Mutex<Vec<SeenAnnounce>>> = Default::default();
        let swarms: Arc<Mutex<HashMap<Vec<u8>, Vec<Destination>>>> = Default::default();
        let stop = CancellationToken::new();
        tokio::spawn({
            let seen = seen.clone();
            let stop = stop.clone();
            async move {
                loop {
                    let sock = tokio::select! {
                        r = listener.accept() => match r { Ok((s, _)) => s, Err(_) => continue },
                        _ = stop.cancelled() => break,
                    };
                    let seen = seen.clone();
                    let swarms = swarms.clone();
                    tokio::spawn(async move {
                        if let Err(e) = tracker_request(sock, seen, swarms, only_first).await {
                            tracing::debug!("fake I2P tracker: {e:#}");
                        }
                    });
                }
            }
        });
        Ok(Self { addr, seen, stop })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn seen(&self) -> Vec<SeenAnnounce> {
        self.seen.lock().clone()
    }
}

fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Some(v) = std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    out
}

fn bencode_bytes(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(format!("{}:", b.len()).as_bytes());
    out.extend_from_slice(b);
}

async fn tracker_request(
    mut sock: TcpStream,
    seen: Arc<Mutex<Vec<SeenAnnounce>>>,
    swarms: Arc<Mutex<HashMap<Vec<u8>, Vec<Destination>>>>,
    only_first: bool,
) -> anyhow::Result<()> {
    let mut req = Vec::new();
    let mut buf = [0u8; 4096];
    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = sock.read(&mut buf).await?;
        anyhow::ensure!(n > 0, "closed before the request ended");
        req.extend_from_slice(&buf[..n]);
        anyhow::ensure!(req.len() < 64 * 1024, "request too long");
    }
    let text = String::from_utf8_lossy(&req).into_owned();
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let headers: Vec<String> = lines
        .take_while(|l| !l.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    let target = request_line.split_whitespace().nth(1).unwrap_or("/");
    let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
    let mut params: HashMap<String, String> = HashMap::new();
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            params.insert(k.to_owned(), v.to_owned());
        }
    }
    let info_hash = percent_decode(params.get("info_hash").map(String::as_str).unwrap_or(""));
    let ip = params
        .get("ip")
        .map(|v| String::from_utf8_lossy(&percent_decode(v)).into_owned());
    let compact = params.get("compact").is_none_or(|c| c != "0");
    seen.lock().push(SeenAnnounce {
        info_hash: info_hash.clone(),
        ip: ip.clone(),
        port: params.get("port").cloned(),
        compact,
        headers,
        peer_id: percent_decode(params.get("peer_id").map(String::as_str).unwrap_or("")),
    });

    let me = ip.as_deref().and_then(|ip| Destination::from_b64(ip).ok());
    let others: Vec<Destination> = {
        let mut swarms = swarms.lock();
        let list = swarms.entry(info_hash).or_default();
        if let Some(me) = &me
            && !list.contains(me)
        {
            list.push(me.clone());
        }
        let shown = if only_first {
            &list[..list.len().min(1)]
        } else {
            &list[..]
        };
        shown
            .iter()
            .filter(|d| Some(*d) != me.as_ref())
            .cloned()
            .collect()
    };

    let mut body = Vec::new();
    body.extend_from_slice(b"d8:completei0e10:incompletei");
    body.extend_from_slice(others.len().to_string().as_bytes());
    body.extend_from_slice(b"e8:intervali30e5:peers");
    if compact {
        let hashes: Vec<u8> = others.iter().flat_map(|d| d.hash()).collect();
        bencode_bytes(&mut body, &hashes);
    } else {
        body.push(b'l');
        for d in &others {
            body.extend_from_slice(b"d2:ip");
            bencode_bytes(&mut body, format!("{}.i2p", d.to_b64()).as_bytes());
            body.extend_from_slice(b"4:porti6881ee");
        }
        body.push(b'e');
    }
    body.push(b'e');
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    sock.write_all(head.as_bytes()).await?;
    sock.write_all(&body).await?;
    sock.shutdown().await?;
    Ok(())
}

/// The first destination at the start of a private key in Base64 (for tests).
pub fn destination_of_private(private: &str) -> Option<Destination> {
    let bytes = crate::codec::b64_decode(private).ok()?;
    let len = destination_len(&bytes)?;
    Destination::from_bytes(bytes[..len].to_vec()).ok()
}
