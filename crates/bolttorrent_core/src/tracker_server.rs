//! The embedded tracker (qBittorrent's "Enable embedded tracker"): a small HTTP BitTorrent
//! tracker (BEP 3, compact peers of BEP 23 and BEP 7, scrape) on a port of its own.
//!
//! It is Intake's: it listens on the regular network (on Intake's adapter when Intake has
//! one) and refuses a connection that came in on Air's adapter. Peers are kept in memory
//! only; a peer that has not announced for two intervals is forgotten. A peer's address is
//! the one it connected from: the `ip` parameter is ignored, so nobody can point the swarm
//! at a third party.

use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tracing::{debug, trace};

/// The interval given to clients.
pub const INTERVAL: Duration = Duration::from_secs(1800);
const MIN_INTERVAL: Duration = Duration::from_secs(60);
/// Peers silent for this long are forgotten.
const EXPIRY: Duration = Duration::from_secs(3600);
const MAX_REQUEST: usize = 8 * 1024;
const EXPIRE_EVERY: Duration = Duration::from_secs(60);
const MAX_TORRENTS: usize = 100_000;
const MAX_PEERS_PER_TORRENT: usize = 5_000;
/// In all torrents together.
const MAX_PEERS: usize = 100_000;
/// Of one torrent: one host could fill it alone with made-up peer ids.
const MAX_PEERS_PER_IP: usize = 50;
const DEFAULT_NUMWANT: usize = 50;
const MAX_NUMWANT: usize = 200;

#[derive(Clone, Copy, Debug)]
struct Peer {
    addr: SocketAddr,
    seed: bool,
    last: Instant,
}

#[derive(Default)]
struct Swarm {
    peers: HashMap<[u8; 20], Peer>,
    /// "completed" events seen.
    downloaded: u64,
}

impl Swarm {
    fn counts(&self) -> (usize, usize) {
        let seeds = self.peers.values().filter(|p| p.seed).count();
        (seeds, self.peers.len() - seeds)
    }
}

#[derive(Default)]
struct Swarms {
    /// By info hash.
    by_hash: HashMap<[u8; 20], Swarm>,
    /// In all of them.
    peers: usize,
    /// When the silent peers were looked for.
    expired: Option<Instant>,
}

impl Swarms {
    /// Forgets the silent peers, once a minute: every torrent is walked for it.
    fn expire(&mut self, now: Instant) {
        if self
            .expired
            .is_some_and(|t| now.saturating_duration_since(t) < EXPIRE_EVERY)
        {
            return;
        }
        self.expired = Some(now);
        for s in self.by_hash.values_mut() {
            s.peers
                .retain(|_, p| now.saturating_duration_since(p.last) < EXPIRY);
        }
        self.by_hash.retain(|_, s| !s.peers.is_empty());
        self.peers = self.by_hash.values().map(|s| s.peers.len()).sum();
    }
}

/// The swarms the tracker knows.
#[derive(Default)]
pub struct TrackerState {
    swarms: Mutex<Swarms>,
}

/// One announce, as read from the query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Announce {
    pub info_hash: [u8; 20],
    pub peer_id: [u8; 20],
    pub port: u16,
    pub left: Option<u64>,
    pub event: Option<String>,
    pub compact: bool,
    pub no_peer_id: bool,
    pub numwant: usize,
}

impl TrackerState {
    /// Torrents and peers known now (after dropping the expired ones).
    pub fn counts(&self) -> (usize, usize) {
        let mut swarms = self.swarms.lock();
        swarms.expire(Instant::now());
        (swarms.by_hash.len(), swarms.peers)
    }

    /// Records an announce from `from` and answers it (bencoded).
    pub fn announce(&self, a: &Announce, from: IpAddr, now: Instant) -> Vec<u8> {
        let from = from.to_canonical();
        let mut swarms = self.swarms.lock();
        swarms.expire(now);
        let swarms = &mut *swarms;
        let known = swarms.by_hash.get(&a.info_hash);
        let new_peer = !known.is_some_and(|s| s.peers.contains_key(&a.peer_id));
        let stopped = a.event.as_deref() == Some("stopped");
        if known.is_none() && swarms.by_hash.len() >= MAX_TORRENTS
            || new_peer && !stopped && swarms.peers >= MAX_PEERS
        {
            return failure("the tracker is full");
        }
        let swarm = swarms.by_hash.entry(a.info_hash).or_default();
        match a.event.as_deref() {
            Some("stopped") => {
                if swarm.peers.remove(&a.peer_id).is_some() {
                    swarms.peers -= 1;
                }
            }
            event => {
                if event == Some("completed") {
                    swarm.downloaded += 1;
                }
                if new_peer {
                    let of_ip = swarm.peers.values().filter(|p| p.addr.ip() == from);
                    if swarm.peers.len() >= MAX_PEERS_PER_TORRENT
                        || of_ip.count() >= MAX_PEERS_PER_IP
                    {
                        return failure("too many peers in this torrent");
                    }
                    swarms.peers += 1;
                }
                swarm.peers.insert(
                    a.peer_id,
                    Peer {
                        addr: SocketAddr::new(from, a.port),
                        seed: a.left == Some(0),
                        last: now,
                    },
                );
            }
        }
        let (complete, incomplete) = swarm.counts();
        let others: Vec<(&[u8; 20], &Peer)> = swarm
            .peers
            .iter()
            .filter(|(id, _)| **id != a.peer_id)
            .take(a.numwant)
            .collect();

        let mut out = Vec::new();
        out.push(b'd');
        bkey(&mut out, "complete");
        bint(&mut out, complete as u64);
        bkey(&mut out, "incomplete");
        bint(&mut out, incomplete as u64);
        bkey(&mut out, "interval");
        bint(&mut out, INTERVAL.as_secs());
        bkey(&mut out, "min interval");
        bint(&mut out, MIN_INTERVAL.as_secs());
        if a.compact {
            let mut v4 = Vec::new();
            let mut v6 = Vec::new();
            for (_, p) in &others {
                match p.addr {
                    SocketAddr::V4(s) => {
                        v4.extend_from_slice(&s.ip().octets());
                        v4.extend_from_slice(&s.port().to_be_bytes());
                    }
                    SocketAddr::V6(s) => {
                        v6.extend_from_slice(&s.ip().octets());
                        v6.extend_from_slice(&s.port().to_be_bytes());
                    }
                }
            }
            bkey(&mut out, "peers");
            bbytes(&mut out, &v4);
            if !v6.is_empty() {
                bkey(&mut out, "peers6");
                bbytes(&mut out, &v6);
            }
        } else {
            bkey(&mut out, "peers");
            out.push(b'l');
            for (id, p) in &others {
                out.push(b'd');
                bkey(&mut out, "ip");
                bbytes(&mut out, p.addr.ip().to_string().as_bytes());
                if !a.no_peer_id {
                    bkey(&mut out, "peer id");
                    bbytes(&mut out, &id[..]);
                }
                bkey(&mut out, "port");
                bint(&mut out, u64::from(p.addr.port()));
                out.push(b'e');
            }
            out.push(b'e');
        }
        out.push(b'e');
        out
    }

    /// Answers a scrape for `hashes` (all known torrents when empty).
    pub fn scrape(&self, hashes: &[[u8; 20]], now: Instant) -> Vec<u8> {
        let mut swarms = self.swarms.lock();
        swarms.expire(now);
        let swarms = &swarms.by_hash;
        let mut keys: Vec<[u8; 20]> = if hashes.is_empty() {
            swarms.keys().copied().take(1000).collect()
        } else {
            hashes.to_vec()
        };
        keys.sort();
        keys.dedup();
        let mut out = b"d5:filesd".to_vec();
        for h in keys {
            let Some(s) = swarms.get(&h) else { continue };
            let (complete, incomplete) = s.counts();
            bbytes(&mut out, &h);
            out.push(b'd');
            bkey(&mut out, "complete");
            bint(&mut out, complete as u64);
            bkey(&mut out, "downloaded");
            bint(&mut out, s.downloaded);
            bkey(&mut out, "incomplete");
            bint(&mut out, incomplete as u64);
            out.push(b'e');
        }
        out.extend_from_slice(b"ee");
        out
    }
}

fn bkey(out: &mut Vec<u8>, k: &str) {
    bbytes(out, k.as_bytes());
}

fn bbytes(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(b.len().to_string().as_bytes());
    out.push(b':');
    out.extend_from_slice(b);
}

fn bint(out: &mut Vec<u8>, n: u64) {
    out.push(b'i');
    out.extend_from_slice(n.to_string().as_bytes());
    out.push(b'e');
}

fn failure(reason: &str) -> Vec<u8> {
    let mut out = vec![b'd'];
    bkey(&mut out, "failure reason");
    bbytes(&mut out, reason.as_bytes());
    out.push(b'e');
    out
}

/// %-decodes a query value into raw bytes (an info hash is binary).
fn unescape(v: &[u8]) -> Vec<u8> {
    let hex = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    let mut out = Vec::with_capacity(v.len());
    let mut i = 0;
    while i < v.len() {
        match v[i] {
            b'%' if i + 2 < v.len() => match (hex(v[i + 1]), hex(v[i + 2])) {
                (Some(h), Some(l)) => {
                    out.push(h << 4 | l);
                    i += 3;
                    continue;
                }
                _ => out.push(b'%'),
            },
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    out
}

/// The query's pairs, keys as text, values as raw bytes.
fn query_pairs(query: &[u8]) -> Vec<(String, Vec<u8>)> {
    query
        .split(|&c| c == b'&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = match p.iter().position(|&c| c == b'=') {
                Some(i) => (&p[..i], &p[i + 1..]),
                None => (p, &p[p.len()..]),
            };
            (
                String::from_utf8_lossy(&unescape(k)).into_owned(),
                unescape(v),
            )
        })
        .collect()
}

fn id20(v: &[u8]) -> Option<[u8; 20]> {
    v.try_into().ok()
}

/// Reads an announce query; the error is the "failure reason".
pub fn parse_announce(query: &[u8]) -> Result<Announce, &'static str> {
    let mut info_hash = None;
    let mut peer_id = None;
    let mut port = None;
    let mut left = None;
    let mut event = None;
    let mut compact = true;
    let mut no_peer_id = false;
    let mut numwant = DEFAULT_NUMWANT;
    for (k, v) in query_pairs(query) {
        let text = || String::from_utf8_lossy(&v).into_owned();
        match k.as_str() {
            "info_hash" => info_hash = Some(id20(&v).ok_or("invalid info_hash")?),
            "peer_id" => peer_id = Some(id20(&v).ok_or("invalid peer_id")?),
            "port" => port = Some(text().parse::<u16>().map_err(|_| "invalid port")?),
            "left" => left = text().parse::<u64>().ok(),
            "event" => {
                let e = text();
                if !e.is_empty() && e != "empty" {
                    event = Some(e);
                }
            }
            "compact" => compact = text() != "0",
            "no_peer_id" => no_peer_id = text() == "1",
            "numwant" => {
                numwant = text()
                    .parse::<usize>()
                    .map_or(DEFAULT_NUMWANT, |n| n.min(MAX_NUMWANT))
            }
            _ => {}
        }
    }
    let port = port.ok_or("missing port")?;
    if port == 0 {
        return Err("invalid port");
    }
    Ok(Announce {
        info_hash: info_hash.ok_or("missing info_hash")?,
        peer_id: peer_id.ok_or("missing peer_id")?,
        port,
        left,
        event,
        compact,
        no_peer_id,
        numwant,
    })
}

/// Who may not use the tracker: a connection that arrived on this local address (Air's).
pub type RefuseLocal = Arc<dyn Fn(IpAddr) -> bool + Send + Sync>;

/// Serves the tracker on `listener` until the task is dropped or aborted.
pub async fn serve(listener: TcpListener, state: Arc<TrackerState>, refuse_local: RefuseLocal) {
    loop {
        let (stream, from) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                debug!("embedded tracker: accept failed: {e}");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let state = state.clone();
        let refuse_local = refuse_local.clone();
        tokio::spawn(async move {
            // Checked here, not in the accept loop: it may ask Windows for Air's address.
            if stream
                .local_addr()
                .is_ok_and(|local| refuse_local(local.ip().to_canonical()))
            {
                trace!(%from, "embedded tracker: refused a connection on Air's adapter");
                return;
            }
            if let Err(e) = handle(stream, from, &state).await {
                trace!(%from, "embedded tracker: {e:#}");
            }
        });
    }
}

async fn handle(
    mut stream: TcpStream,
    from: SocketAddr,
    state: &TrackerState,
) -> anyhow::Result<()> {
    let mut buf = Vec::with_capacity(1024);
    let read = async {
        let mut chunk = [0u8; 1024];
        loop {
            let n = stream.read(&mut chunk).await?;
            if n == 0 {
                anyhow::bail!("closed before the request ended");
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                return Ok(());
            }
            if buf.len() > MAX_REQUEST {
                anyhow::bail!("request too large");
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), read).await??;
    let line_end = buf.iter().position(|&c| c == b'\r').unwrap_or(buf.len());
    let mut parts = buf[..line_end].split(|&c| c == b' ');
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    let (path, query) = match target.iter().position(|&c| c == b'?') {
        Some(i) => (&target[..i], &target[i + 1..]),
        None => (target, &target[target.len()..]),
    };
    let now = Instant::now();
    let (status, body) = if method != b"GET" {
        ("405 Method Not Allowed", failure("only GET is supported"))
    } else if path == b"/announce" {
        let body = match parse_announce(query) {
            Ok(a) => state.announce(&a, from.ip(), now),
            Err(why) => failure(why),
        };
        ("200 OK", body)
    } else if path == b"/scrape" {
        let hashes: Vec<[u8; 20]> = query_pairs(query)
            .into_iter()
            .filter(|(k, _)| k == "info_hash")
            .filter_map(|(_, v)| id20(&v))
            .collect();
        ("200 OK", state.scrape(&hashes, now))
    } else {
        ("404 Not Found", failure("unknown path; use /announce"))
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&body).await?;
    stream.shutdown().await.ok();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn esc(b: &[u8]) -> String {
        b.iter().map(|c| format!("%{c:02X}")).collect()
    }

    fn q(hash: u8, peer: u8, port: u16, left: u64, extra: &str) -> Vec<u8> {
        format!(
            "info_hash={}&peer_id={}&port={port}&uploaded=0&downloaded=0&left={left}{extra}",
            esc(&[hash; 20]),
            esc(&[peer; 20])
        )
        .into_bytes()
    }

    #[test]
    fn reads_an_announce() {
        let a = parse_announce(&q(1, 2, 6881, 0, "&event=started&compact=1&numwant=999")).unwrap();
        assert_eq!(a.info_hash, [1; 20]);
        assert_eq!(a.peer_id, [2; 20]);
        assert_eq!((a.port, a.left, a.numwant), (6881, Some(0), MAX_NUMWANT));
        assert_eq!(a.event.as_deref(), Some("started"));
        assert!(a.compact);
        assert_eq!(parse_announce(b"info_hash=abc"), Err("invalid info_hash"));
        assert_eq!(
            parse_announce(format!("info_hash={}", esc(&[1; 20])).as_bytes()),
            Err("missing port")
        );
        assert_eq!(unescape(b"a%2"), b"a%2");
        assert_eq!(unescape(b"%41%4a+"), b"AJ ");
    }

    #[test]
    fn compact_and_dict_answers_and_expiry() {
        let st = TrackerState::default();
        let t0 = Instant::now();
        let seeder: IpAddr = "10.0.0.1".parse().unwrap();
        let leecher: IpAddr = "2001:db8::2".parse().unwrap();
        st.announce(&parse_announce(&q(1, 1, 1111, 0, "")).unwrap(), seeder, t0);
        let answer = st.announce(
            &parse_announce(&q(1, 2, 2222, 50, "")).unwrap(),
            leecher,
            t0,
        );
        // The leecher gets the seeder, not itself.
        let mut want =
            b"d8:completei1e10:incompletei1e8:intervali1800e12:min intervali60e5:peers6:".to_vec();
        want.extend_from_slice(&[10, 0, 0, 1, 0x04, 0x57]);
        want.push(b'e');
        assert_eq!(answer, want);

        let answer = st.announce(
            &parse_announce(&q(1, 1, 1111, 0, "&compact=0")).unwrap(),
            seeder,
            t0,
        );
        let text = String::from_utf8_lossy(&answer);
        assert!(
            text.contains("5:peersld2:ip11:2001:db8::27:peer id20:"),
            "{text}"
        );
        assert!(text.contains("4:porti2222e"), "{text}");
        let answer = st.announce(
            &parse_announce(&q(1, 1, 1111, 0, "&compact=1")).unwrap(),
            seeder,
            t0,
        );
        assert!(String::from_utf8_lossy(&answer).contains("5:peers0:6:peers618:"));

        let scrape = st.scrape(&[[1; 20]], t0);
        let mut want = b"d5:filesd20:".to_vec();
        want.extend_from_slice(&[1; 20]);
        want.extend_from_slice(b"d8:completei1e10:downloadedi0e10:incompletei1ee");
        want.extend_from_slice(b"ee");
        assert_eq!(scrape, want);
        assert_eq!(st.counts(), (1, 2));

        // "stopped" leaves the swarm; silence for an hour does too.
        st.announce(
            &parse_announce(&q(1, 2, 2222, 50, "&event=stopped")).unwrap(),
            leecher,
            t0,
        );
        assert_eq!(st.counts(), (1, 1));
        let later = t0 + EXPIRY + Duration::from_secs(1);
        let answer = st.announce(
            &parse_announce(&q(2, 9, 9999, 5, "")).unwrap(),
            seeder,
            later,
        );
        assert!(String::from_utf8_lossy(&answer).contains("8:completei0e10:incompletei1e"));
        let swarms = st.swarms.lock();
        assert!(!swarms.by_hash.contains_key(&[1; 20]));
        assert_eq!(swarms.peers, 1);
    }

    /// One host cannot fill the tracker, and peers are counted right through it all.
    #[test]
    fn a_host_gets_a_few_places_in_a_torrent() {
        let st = TrackerState::default();
        let now = Instant::now();
        let from = |n: u8| IpAddr::from([10, 0, 0, n]);
        let announce = |peer: u8, ip: u8, extra: &str| {
            let a = parse_announce(&q(1, peer, 6881, 5, extra)).unwrap();
            let answer = st.announce(&a, from(ip), now);
            !String::from_utf8_lossy(&answer).contains("failure reason")
        };
        let taken = (0..200).filter(|&peer| announce(peer, 1, "")).count();
        assert_eq!(taken, MAX_PEERS_PER_IP);
        assert!(announce(0, 1, ""), "a known peer announces on");
        assert!(announce(201, 2, ""), "another host has its own places");
        assert_eq!(st.counts(), (1, MAX_PEERS_PER_IP + 1));
        assert!(announce(0, 1, "&event=stopped"));
        assert!(announce(0, 1, "&event=stopped"));
        assert_eq!(st.counts(), (1, MAX_PEERS_PER_IP));
        assert!(announce(202, 1, ""), "its place is free again");
    }

    #[tokio::test]
    async fn answers_over_http_and_refuses_air() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(TrackerState::default());
        let refuse: RefuseLocal = Arc::new(|_| false);
        let task = tokio::spawn(serve(listener, state.clone(), refuse));
        let get = |target: String| async move {
            let mut s = TcpStream::connect(addr).await.unwrap();
            s.write_all(format!("GET {target} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut out = Vec::new();
            s.read_to_end(&mut out).await.unwrap();
            out
        };
        let q = String::from_utf8(q(7, 7, 7777, 0, "")).unwrap();
        let out = get(format!("/announce?{q}")).await;
        let text = String::from_utf8_lossy(&out);
        assert!(text.starts_with("HTTP/1.1 200 OK"), "{text}");
        assert!(text.ends_with("5:peers0:e"), "{text}");
        let out = get("/nothing".into()).await;
        assert!(String::from_utf8_lossy(&out).starts_with("HTTP/1.1 404"));
        assert_eq!(state.counts(), (1, 1));
        task.abort();

        // A connection that arrives on a refused local address gets nothing.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let refuse: RefuseLocal = Arc::new(|ip| ip.is_loopback());
        let task = tokio::spawn(serve(listener, Arc::new(TrackerState::default()), refuse));
        let mut s = TcpStream::connect(addr).await.unwrap();
        s.write_all(b"GET /announce HTTP/1.1\r\n\r\n").await.ok();
        let mut out = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut out)).await;
        assert!(out.is_empty());
        task.abort();
    }
}
