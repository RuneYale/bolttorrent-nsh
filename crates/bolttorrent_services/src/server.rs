//! A small HTTP server on 127.0.0.1 only: streams for the in-window player and outside players
//! (with seeking), playlists, and — when the user turns it on — a local API like rqbit's.
//! Nothing here listens on the adapter or the LAN.

use std::{
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
};

use anyhow::Context;
use bolttorrent_core::{AddRequest, Kind, Source};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
};

use crate::{state::AppState, wire};

/// Who may use a listener: the player listener needs the random token in the path; the API
/// listener serves rqbit's paths too.
#[derive(Clone, Copy, PartialEq)]
enum Door {
    Player,
    Api,
}

#[derive(Clone)]
pub struct Streams {
    pub port: u16,
    pub token: String,
}

impl Streams {
    pub fn stream_url(&self, hash: &str, index: usize) -> String {
        format!(
            "http://127.0.0.1:{}/t/{}/stream/{hash}/{index}",
            self.port, self.token
        )
    }
}

pub fn token() -> String {
    use std::hash::{BuildHasher, Hasher};
    (0..2)
        .map(|i| {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u32(i);
            format!("{:016x}", h.finish())
        })
        .collect()
}

/// Starts the player listener on a random loopback port.
pub async fn start_player(
    state: Arc<AppState>,
    token: String,
) -> anyhow::Result<(u16, JoinHandle<()>)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let port = listener.local_addr()?.port();
    Ok((
        port,
        tokio::spawn(serve(listener, state, Door::Player, token)),
    ))
}

/// Reserve a new port before committing the settings or stopping the old listener.
pub async fn bind_api(port: u16) -> anyhow::Result<TcpListener> {
    TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
        .await
        .with_context(|| format!("Port 127.0.0.1:{port} is in use"))
}

pub fn start_api(state: Arc<AppState>, listener: TcpListener, token: String) -> JoinHandle<()> {
    state
        .rt
        .clone()
        .spawn(serve(listener, state, Door::Api, token))
}

async fn serve(listener: TcpListener, state: Arc<AppState>, door: Door, token: String) {
    loop {
        let Ok((stream, peer)) = listener.accept().await else {
            // A persistent resource error must not spin on the runtime thread.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            continue;
        };
        if !peer.ip().is_loopback() {
            continue;
        }
        let (state, token) = (state.clone(), token.clone());
        tokio::spawn(async move {
            if let Err(e) = handle(stream, &state, door, &token).await {
                tracing::debug!("local http: {e:#}");
            }
        });
    }
}

struct Request {
    method: String,
    path: String,
    range: Option<(u64, Option<u64>)>,
    body: Vec<u8>,
    host_ok: bool,
    /// Set when a browser sent the request on behalf of a web page.
    from_page: bool,
}

/// Only our own names, with an optional port: never a lookalike such as localhost.example.com.
fn local_host(value: &str) -> bool {
    let (host, port) = if let Some(rest) = value.strip_prefix('[') {
        let Some((host, tail)) = rest.split_once(']') else {
            return false;
        };
        match tail {
            "" => (host, None),
            t => match t.strip_prefix(':') {
                Some(p) => (host, Some(p)),
                None => return false,
            },
        }
    } else {
        match value.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (value, None),
        }
    };
    port.is_none_or(|p| p.parse::<u16>().is_ok())
        && matches!(
            host.to_ascii_lowercase().as_str(),
            "127.0.0.1" | "localhost" | "::1"
        )
}

async fn read_request(stream: &mut BufReader<TcpStream>) -> anyhow::Result<Request> {
    let mut line = String::new();
    stream.read_line(&mut line).await?;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let path = parts.next().unwrap_or("/").to_owned();
    let mut range = None;
    let mut length = 0usize;
    let mut host_ok = false;
    let mut from_page = false;
    loop {
        let mut h = String::new();
        if stream.read_line(&mut h).await? == 0 || h == "\r\n" || h == "\n" {
            break;
        }
        let Some((k, v)) = h.split_once(':') else {
            continue;
        };
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
        match k.as_str() {
            "range" => {
                if let Some(r) = v.strip_prefix("bytes=") {
                    let (a, b) = r.split_once('-').unwrap_or((r, ""));
                    if let Ok(a) = a.parse() {
                        range = Some((a, b.parse().ok()));
                    }
                }
            }
            "content-length" => length = v.parse().unwrap_or(0).min(1 << 20),
            // a page on another site cannot reach us through DNS rebinding
            "host" => host_ok = local_host(v),
            "origin" => from_page = true,
            "sec-fetch-site" => from_page |= v != "none" && v != "same-origin",
            _ => {}
        }
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await?;
    Ok(Request {
        method,
        path,
        range,
        body,
        host_ok,
        from_page,
    })
}

async fn reply(
    stream: &mut BufReader<TcpStream>,
    status: &str,
    ctype: &str,
    body: &[u8],
) -> anyhow::Result<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let s = stream.get_mut();
    s.write_all(head.as_bytes()).await?;
    s.write_all(body).await?;
    Ok(())
}

/// A request that gets no more than a reason: the status and the words. Anything else that goes
/// wrong ends the connection.
#[derive(Debug)]
struct Refused(&'static str, String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.0, self.1)
    }
}

impl std::error::Error for Refused {}

const BAD_REQUEST: &str = "400 Bad Request";
const NOT_FOUND: &str = "404 Not Found";
const CONFLICT: &str = "409 Conflict";

/// Makes an error the answer to the request.
fn or_refuse<T>(status: &'static str, r: anyhow::Result<T>) -> anyhow::Result<T> {
    r.map_err(|e| {
        let why = bolttorrent_core::status::sanitize(&format!("{e:#}"));
        anyhow::Error::new(Refused(status, why))
    })
}

async fn json(stream: &mut BufReader<TcpStream>, v: &impl serde::Serialize) -> anyhow::Result<()> {
    reply(
        stream,
        "200 OK",
        "application/json",
        &serde_json::to_vec(v)?,
    )
    .await
}

fn mime(name: &str) -> &'static str {
    let Some((_, ext)) = name.rsplit_once('.') else {
        return "application/octet-stream";
    };
    let ext = ext.to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "ts" | "m2ts" => "video/mp2t",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "m4a" | "aac" => "audio/mp4",
        "ogg" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        _ => "application/octet-stream",
    }
}

pub fn is_media(name: &str) -> bool {
    mime(name) != "application/octet-stream"
}

/// A playlist of a torrent's playable files, for VLC and similar players.
pub fn playlist(
    state: &AppState,
    hash: &str,
    url: impl Fn(usize) -> String,
) -> anyhow::Result<String> {
    let files = state.engine.files(hash)?;
    let mut out = String::from("#EXTM3U\n");
    for f in files
        .iter()
        .filter(|f| f.included && is_media(f.path.last().map(String::as_str).unwrap_or("")))
    {
        let name = f.path.last().cloned().unwrap_or_default();
        out.push_str(&format!("#EXTINF:-1,{name}\n{}\n", url(f.index)));
    }
    Ok(out)
}

/// Counts a file being sent to a player, until it is dropped.
struct Playing<'a>(&'a std::sync::atomic::AtomicUsize);

impl<'a> Playing<'a> {
    fn start(n: &'a std::sync::atomic::AtomicUsize) -> Self {
        n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Playing(n)
    }
}

impl Drop for Playing<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

async fn stream_file(
    stream: &mut BufReader<TcpStream>,
    state: &AppState,
    hash: &str,
    index: usize,
    range: Option<(u64, Option<u64>)>,
    head_only: bool,
) -> anyhow::Result<()> {
    let name = or_refuse(NOT_FOUND, state.engine.files(hash))?
        .into_iter()
        .find(|f| f.index == index)
        .and_then(|f| f.path.last().cloned());
    let name = or_refuse(NOT_FOUND, name.context("The torrent has no file with this number"))?;
    // it is there but cannot be read now: still being checked, no session
    let (mut file, len) = or_refuse(CONFLICT, state.engine.stream(hash, index))?;
    let (start, end) = match range {
        Some((a, b)) if a < len && b.is_none_or(|b| b >= a) => {
            (a, b.unwrap_or(len - 1).min(len - 1))
        }
        Some(_) => {
            let s = stream.get_mut();
            s.write_all(format!("HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{len}\r\nContent-Length: 0\r\n\r\n").as_bytes())
                .await?;
            return Ok(());
        }
        None => (0, len.saturating_sub(1)),
    };
    let count = if len == 0 { 0 } else { end - start + 1 };
    let status = if range.is_some() {
        "206 Partial Content"
    } else {
        "200 OK"
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {}\r\nAccept-Ranges: bytes\r\nContent-Length: {count}\r\n{}Connection: close\r\n\r\n",
        mime(&name),
        if range.is_some() {
            format!("Content-Range: bytes {start}-{end}/{len}\r\n")
        } else {
            String::new()
        },
    );
    let s = stream.get_mut();
    s.write_all(head.as_bytes()).await?;
    if head_only || count == 0 {
        return Ok(());
    }
    let _playing = Playing::start(&state.playing);
    file.seek(std::io::SeekFrom::Start(start)).await?;
    let mut limited = file.take(count);
    // While a piece is missing the stream waits for it and the copy would not notice a closed
    // connection; watching the read side ends it (and drops the stream) when the player hangs up.
    let (mut rd, mut wr) = s.split();
    let mut probe = [0u8; 1];
    tokio::select! {
        r = tokio::io::copy(&mut limited, &mut wr) => { r?; }
        _ = rd.read(&mut probe) => {}
    }
    Ok(())
}

async fn handle(
    stream: TcpStream,
    state: &Arc<AppState>,
    door: Door,
    token: &str,
) -> anyhow::Result<()> {
    let mut stream = BufReader::new(stream);
    let req = read_request(&mut stream).await?;
    let head_only = req.method == "HEAD";
    let done = answer(&mut stream, req, state, door, token).await;
    match done.as_ref().err().and_then(|e| e.downcast_ref::<Refused>()) {
        Some(Refused(status, why)) => {
            tracing::debug!("local http: {status}: {why}");
            let why = if head_only { "" } else { why };
            reply(&mut stream, status, "text/plain; charset=utf-8", why.as_bytes()).await
        }
        None => done,
    }
}

async fn answer(
    stream: &mut BufReader<TcpStream>,
    req: Request,
    state: &Arc<AppState>,
    door: Door,
    token: &str,
) -> anyhow::Result<()> {
    if !req.host_ok {
        return reply(stream, "403 Forbidden", "text/plain", b"forbidden").await;
    }
    let path = req.path.split('?').next().unwrap_or("/").to_owned();
    let seg: Vec<&str> = path.trim_matches('/').split('/').collect();
    let get = req.method == "GET" || req.method == "HEAD";
    let head_only = req.method == "HEAD";

    // the player's paths: /t/<token>/stream/<hash>/<idx>, /t/<token>/playlist/<hash>.m3u8
    if seg.first() == Some(&"t") && seg.get(1) == Some(&token) && get {
        match &seg[2..] {
            ["stream", hash, idx] => {
                let idx: usize = or_refuse(BAD_REQUEST, idx.parse().context("Invalid file index"))?;
                return stream_file(stream, state, hash, idx, req.range, head_only).await;
            }
            ["playlist", name] => {
                let hash = name.trim_end_matches(".m3u8");
                let streams = state.streams.lock().clone();
                let streams = or_refuse(CONFLICT, streams.context("Player is not ready yet"))?;
                let body =
                    or_refuse(NOT_FOUND, playlist(state, hash, |i| streams.stream_url(hash, i)))?;
                return reply(stream, "200 OK", "audio/x-mpegurl", body.as_bytes()).await;
            }
            _ => {}
        }
    }
    if door != Door::Api {
        return reply(stream, "404 Not Found", "text/plain", b"not found").await;
    }
    if req.from_page {
        return reply(
            stream,
            "403 Forbidden",
            "text/plain",
            b"requests from web pages are not accepted",
        )
        .await;
    }

    // rqbit-style API on 127.0.0.1
    match (req.method.as_str(), seg.as_slice()) {
        ("GET", [""]) => {
            json(
                stream,
                &serde_json::json!({
                    "server": "bolttorrent",
                    "apis": {
                        "GET /torrents": "list torrents",
                        "GET /torrents/{hash}": "torrent details",
                        "GET /torrents/{hash}/stream/{file_idx}": "stream a file, Range supported",
                        "GET /torrents/{hash}/playlist": "playlist for players",
                        "GET /torrents/playlist": "playlist of everything playable",
                        "GET /stats": "session stats",
                        "GET /metrics": "Prometheus metrics",
                        "POST /torrents": "add: body is a magnet, an http(s) link or a local .torrent path (to Intake)",
                        "POST /torrents/{hash}/pause": "pause",
                        "POST /torrents/{hash}/start": "resume",
                        "POST /torrents/{hash}/forget": "remove from the list, keep files",
                        "POST /torrents/{hash}/delete": "remove with files (downloads only)",
                    }
                }),
            )
            .await
        }
        ("GET", ["torrents"]) => {
            let snapshot = wire::snapshot(
                &state.engine.snapshot(),
                state.quiet_upload_bps,
                state.engine.network(),
                |t| state.content_hint(t),
            );
            json(stream, &snapshot).await
        }
        ("GET", ["torrents", "playlist"]) => {
            let snap = state.engine.snapshot();
            let mut out = String::from("#EXTM3U\n");
            let port = state.settings.lock().api_port;
            for t in &snap.torrents {
                if let Ok(p) = playlist(state, &t.info_hash, |i| format!("http://127.0.0.1:{port}/torrents/{}/stream/{i}", t.info_hash)) {
                    out.push_str(p.trim_start_matches("#EXTM3U\n"));
                }
            }
            reply(stream, "200 OK", "audio/x-mpegurl", out.as_bytes()).await
        }
        ("GET", ["torrents", hash]) => {
            let snap = state.engine.snapshot();
            let t = snap.torrents.iter().find(|t| t.info_hash == *hash);
            let t = or_refuse(NOT_FOUND, t.context("Torrent not found"))?;
            json(stream, &wire::torrent(t, state.content_hint(t))).await
        }
        ("GET" | "HEAD", ["torrents", hash, "stream", idx]) => {
            let idx: usize = or_refuse(BAD_REQUEST, idx.parse().context("Invalid file index"))?;
            stream_file(stream, state, hash, idx, req.range, head_only).await
        }
        ("GET", ["torrents", hash, "playlist"]) => {
            let port = state.settings.lock().api_port;
            let body = playlist(state, hash, |i| format!("http://127.0.0.1:{port}/torrents/{hash}/stream/{i}"));
            let body = or_refuse(NOT_FOUND, body)?;
            reply(stream, "200 OK", "audio/x-mpegurl", body.as_bytes()).await
        }
        ("GET", ["stats"]) => json(stream, &wire::stats(&state.engine.session_stats())).await,
        ("GET", ["metrics"]) => {
            let s = state.engine.session_stats();
            let snap = state.engine.snapshot();
            let mut m = String::new();
            m.push_str(&format!("bolttorrent_uploaded_bytes {}\nbolttorrent_downloaded_bytes {}\n", s.uploaded_bytes, s.downloaded_bytes));
            m.push_str(&format!("bolttorrent_upload_speed_bps {}\nbolttorrent_download_speed_bps {}\n", snap.total_up_speed_bps, snap.total_down_speed_bps));
            m.push_str(&format!("bolttorrent_peers_live {}\nbolttorrent_uptime_seconds {}\n", s.peers_live, s.uptime_secs));
            m.push_str(&format!("bolttorrent_adapter_up {}\n", u8::from(snap.link.is_up())));
            for t in &snap.torrents {
                m.push_str(&format!(
                    "bolttorrent_torrent_uploaded_bytes{{hash=\"{}\"}} {}\nbolttorrent_torrent_up_bps{{hash=\"{}\"}} {}\nbolttorrent_torrent_down_bps{{hash=\"{}\"}} {}\n",
                    t.info_hash, t.uploaded_bytes, t.info_hash, t.up_speed_bps, t.info_hash, t.down_speed_bps
                ));
            }
            reply(stream, "200 OK", "text/plain; version=0.0.4", m.as_bytes()).await
        }
        ("POST", ["torrents"]) => {
            let text = String::from_utf8_lossy(&req.body).trim().to_owned();
            let source = if text.starts_with("magnet:") {
                Source::Magnet(text)
            } else if text.starts_with("http://") || text.starts_with("https://") {
                Source::Url(text)
            } else {
                Source::File(PathBuf::from(text))
            };
            let folder = PathBuf::from(state.settings.lock().download_dir.clone());
            let settings = state.engine.snapshot().settings.clone();
            // an empty body, a file that is not there, a torrent that is in the list already
            let status = match &source {
                Source::File(path) if !path.is_file() => BAD_REQUEST,
                _ => CONFLICT,
            };
            let hash = state
                .engine
                .add_request(AddRequest {
                    source,
                    kind: Kind::Intake,
                    folder,
                    only_files: None,
                    // "Do not start the download automatically" applies here too.
                    start_paused: settings.adding.start_paused,
                    ratio_limit: settings.default_ratio_limit,
                    opts: Default::default(),
                })
                .await;
            let hash = or_refuse(status, hash)?;
            json(stream, &serde_json::json!({ "info_hash": hash })).await
        }
        ("POST", ["torrents", hash, action]) => {
            let r = match *action {
                "pause" => state.engine.set_paused(hash, true).await,
                "start" => state.engine.set_paused(hash, false).await,
                "forget" => state.engine.remove(hash, false).await,
                "delete" => state.engine.remove_unattended(hash, true).await,
                _ => return reply(stream, "404 Not Found", "text/plain", b"not found").await,
            };
            match r {
                Ok(()) => json(stream, &serde_json::json!({ "ok": true })).await,
                Err(e) => reply(stream, "400 Bad Request", "text/plain; charset=utf-8", format!("{e:#}").as_bytes()).await,
            }
        }
        _ => reply(stream, "404 Not Found", "text/plain", b"not found").await,
    }
}

#[cfg(test)]
mod tests {
    use super::local_host;

    #[test]
    fn only_our_own_host_names() {
        for ok in [
            "127.0.0.1",
            "127.0.0.1:3030",
            "localhost:3030",
            "LOCALHOST",
            "[::1]:3030",
            "[::1]",
        ] {
            assert!(local_host(ok), "{ok}");
        }
        for bad in [
            "localhost.attacker.example:3030",
            "127.0.0.1.attacker.example",
            "evil.com",
            "[::1]x",
            "127.0.0.1:notaport",
            "",
        ] {
            assert!(!local_host(bad), "{bad}");
        }
    }
}
