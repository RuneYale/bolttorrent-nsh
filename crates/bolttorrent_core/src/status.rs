//! What the UI shows. Plain data, cheap to clone, no references into the engine.

use std::{net::SocketAddr, path::PathBuf, time::SystemTime};

use serde::{Deserialize, Serialize};

use crate::{
    adapter::AdapterInfo,
    store::{AirHour, CopyMark, EngineSettings, FilePriority, Kind, PauseReason},
};

#[derive(Debug, Clone)]
pub enum Link {
    /// The engine is checking the adapter or starting the session.
    Starting { reason: String },
    /// The adapter is missing or the session could not start: nothing is being sent.
    Waiting { reason: String },
    /// Air goes through this adapter.
    Up {
        adapter: AdapterInfo,
        listen: Option<SocketAddr>,
    },
}

impl Link {
    pub fn is_up(&self) -> bool {
        matches!(self, Link::Up { .. })
    }

    pub fn is_starting(&self) -> bool {
        matches!(self, Link::Starting { .. })
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum IntakeLink {
    Starting { reason: String },
    Error { reason: String },
    Up { listen_port: Option<u16> },
}

impl IntakeLink {
    pub fn is_up(&self) -> bool {
        matches!(self, Self::Up { .. })
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
pub enum SeedState {
    /// The adapter is not available, so the torrent is not running.
    #[default]
    WaitingAdapter,
    /// The Intake session is starting or could not start.
    WaitingNetwork,
    /// Checking the files against the torrent (recheck). `fraction` is 0.0..=1.0.
    Checking {
        fraction: f32,
    },
    /// The files are on their way to another folder: neither seeding nor downloading
    /// meanwhile. `fraction` is 0.0..=1.0.
    Moving {
        fraction: f32,
    },
    /// Announced to the tracker with everything on disk: this is "seeding".
    Seeding,
    Downloading,
    Queued,
    Paused,
    Done,
    /// The check failed or files do not match; see `TorrentRow::error`.
    Error,
}

#[derive(Debug, Clone)]
pub struct TrackerRow {
    /// Host only: tracker URLs carry a personal key which must not be shown.
    pub host: String,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
    /// Seconds since the last successful announce.
    pub last_ok_secs: Option<u64>,
    /// Seconds until the next announce, estimated from the last successful response.
    pub next_announce_secs: Option<u64>,
    pub error: Option<String>,
    /// False until the first announce was tried.
    pub contacted: bool,
    /// The tracker's warning message on its last successful answer.
    pub warning: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PeerRow {
    /// Share of the torrent's pieces this peer has, 0.0..=1.0. None while unknown.
    pub progress: Option<f32>,
    /// Bytes per second we upload to this peer, from the change of its upload counter.
    pub up_bps: u64,
}

/// One peer of a torrent, for the detailed peer list (`Engine::peers`).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct PeerDetail {
    /// "1.2.3.4:51413".
    pub addr: String,
    /// The client's name from its extended handshake (or decoded from its peer id).
    pub client: Option<String>,
    /// "tcp" or "utp" while connected.
    pub conn_kind: Option<String>,
    /// The connection is RC4-encrypted (MSE) while connected.
    pub encrypted: bool,
    /// "live", "connecting", "queued", "dead" or "not_needed".
    pub state: String,
    /// Share of the torrent's pieces this peer has, 0.0..=1.0, as in `PeerRow`.
    pub progress: Option<f32>,
    /// Received from this peer since it was first seen in this session.
    pub downloaded_bytes: u64,
    /// Sent to this peer since it was first seen in this session.
    pub uploaded_bytes: u64,
    /// From the change of the counters since the previous `peers()` call for this torrent.
    pub down_bps: u64,
    pub up_bps: u64,
    /// qBittorrent's flags ("D U I E H P"; `peer_facts::flags`); empty while not connected.
    pub flags: String,
    /// Of the pieces we lack, the share this peer has; None while unknown.
    pub relevance: Option<f32>,
    /// The files of the pieces moving with this peer now (their names).
    pub files: Vec<String>,
    /// How much of what the peer holds we sent it (qBittorrent 5.3).
    pub contribution: f32,
    /// Two letters (ISO 3166) of the peer's country, when "resolve peer countries" is on.
    pub country: Option<String>,
    /// The peer's host name, when "resolve peer host names" is on (Intake only).
    pub host: Option<String>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ConnStat {
    pub attempts: u64,
    pub successes: u64,
    pub errors: u64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DhtStats {
    /// Nodes in the routing tables (IPv4 and IPv6).
    pub nodes: u32,
    /// Queries waiting for an answer.
    pub outstanding_requests: u32,
    /// UDP port of Intake's DHT, or Air's if only Air has DHT.
    pub port: u16,
}

/// Totals across the running sessions (`Engine::session_stats`).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct SessionStats {
    /// Sum of the running sessions' lifetimes.
    pub uptime_secs: u64,
    /// Received and sent in the current session.
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
    pub peers_live: u32,
    pub peers_connecting: u32,
    pub peers_queued: u32,
    pub peers_seen: u32,
    pub peers_dead: u32,
    pub peers_not_needed: u32,
    /// Outgoing connection attempts.
    pub tcp: ConnStat,
    pub utp: ConnStat,
    pub incoming: u64,
    pub blocked_incoming: u64,
    pub blocked_outgoing: u64,
    /// None when DHT is off.
    pub dht: Option<DhtStats>,
    /// Downloaded and thrown away this session: pieces that failed their check, chunks that
    /// came after another peer finished the piece.
    pub wasted_bytes: u64,
    /// Our requests to peers that got their answer, and how long they waited in all.
    pub requests_answered: u64,
    pub request_latency_ms_total: u64,
    /// Disk jobs (chunk reads and writes) waiting or running, and their size.
    pub io_queued_jobs: u64,
    pub io_queued_bytes: u64,
    /// Disk jobs that started, and how long they waited for a place in all.
    pub io_started_jobs: u64,
    pub io_wait_us_total: u64,
    /// Tracker announces sent and not answered yet.
    pub announces_in_flight: u32,
    /// Everything sent and received since BoltTorrent kept its days (the daily totals).
    pub all_time_up: u64,
    pub all_time_down: u64,
}

#[derive(Debug, Default, Clone)]
pub struct TorrentRow {
    pub info_hash: String,
    /// `display_name` if set, else the torrent's own name.
    pub name: String,
    /// The torrent's own name.
    pub original_name: String,
    pub display_name: Option<String>,
    pub up_limit_kib: Option<u32>,
    pub down_limit_kib: Option<u32>,
    pub peer_limit: Option<u32>,
    pub seed_time_limit_mins: Option<u32>,
    /// Time spent seeding so far.
    pub seeding_secs: u64,
    /// Ignores the queues until paused.
    pub forced: bool,
    pub category: Option<String>,
    pub tags: Vec<String>,
    pub state: SeedState,
    pub total_bytes: u64,
    /// Everything uploaded since the torrent was added (kept across restarts).
    pub uploaded_bytes: u64,
    pub up_speed_bps: u64,
    /// Swarm size according to the trackers.
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
    /// Peers connected right now.
    pub peers_connected: u32,
    pub peers: Vec<PeerRow>,
    /// The folder the files are read from.
    pub folder: PathBuf,
    pub error: Option<String>,
    pub trackers: Vec<TrackerRow>,
    pub kind: Kind,
    pub added_unix: u64,
    pub queue_pos: Option<u32>,
    pub selected_bytes: u64,
    pub progress_bytes: u64,
    pub downloaded_bytes: u64,
    pub down_speed_bps: u64,
    pub eta_secs: Option<u64>,
    pub finished: bool,
    /// Just finished, and its files wait for their turn to move to the folder they stay in.
    pub move_waits: bool,
    pub finished_unix: Option<u64>,
    pub ratio_limit: Option<f32>,
    pub pause_reason: Option<PauseReason>,
    pub first_copy_unix: Option<u64>,
    pub copy_marks: Vec<CopyMark>,
    pub up_hours: Vec<u64>,
    /// BEP 16 super seeding is switched on (it acts while every piece is here).
    pub super_seeding: bool,
    /// Web seeds (BEP 19) listed in the .torrent file; Intake downloads from them.
    pub web_seeds: u32,
    /// Distributed copies among the connected peers (qBittorrent's Availability); None while
    /// the torrent is not running.
    pub availability: Option<f32>,
    /// Intake: pieces in order (qBittorrent's "Download in sequential order").
    pub sequential: bool,
    /// Intake: the first and last pieces of each file first.
    pub first_last_pieces: bool,
    /// Intake: downloading in the folder for incomplete downloads; moves here when finished.
    pub final_folder: Option<PathBuf>,
    /// The torrent's own choice for each share limit (global, none or its own value).
    /// `ratio_limit` and `seed_time_limit_mins` are the limits in effect.
    pub share: crate::share::SeedLimits,
    /// The inactive seeding time limit in effect, minutes.
    pub inactive_limit_mins: Option<u32>,
    /// Seconds seeding without uploading.
    pub idle_secs: u64,
    /// Seconds an unfinished, running download has received nothing (it has no peers, or none
    /// of them sends). Kept across restarts; 0 once a byte comes, or it is paused, queued,
    /// checked again or finished.
    pub stalled_secs: u64,
    /// Seconds since the torrent last started running in this session; 0 while it does not.
    /// What the swarm says is worth little in the first minutes.
    pub running_secs: u64,
    /// Chosen pieces that neither we nor any connected peer have; None while it is not running.
    pub lone_pieces: Option<u32>,
    /// What happens at the limits (in effect).
    pub share_action: crate::share::ShareAction,
    /// Automatic torrent management: the folder follows the category.
    pub auto_tmm: bool,
    /// BEP 52: the v2 info hash (64 hex digits) of a v2 or hybrid torrent.
    pub info_hash_v2: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub link: Link,
    pub intake_link: IntakeLink,
    pub air_reach: AirReach,
    pub torrents: Vec<TorrentRow>,
    pub total_up_speed_bps: u64,
    pub total_down_speed_bps: u64,
    pub settings: EngineSettings,
    pub sample: Option<Sample>,
    pub events_rev: u64,
    pub updated: SystemTime,
    /// One-line message about the last problem that is not tied to one torrent.
    pub notice: Option<String>,
    /// IP ranges of the loaded blocklist (`settings.blocklist`); 0 when none is loaded.
    pub blocklist_count: usize,
}

impl Snapshot {
    pub fn empty(reason: &str) -> Self {
        Self {
            link: Link::Waiting {
                reason: reason.to_owned(),
            },
            intake_link: IntakeLink::Starting {
                reason: "Starting the download session".to_owned(),
            },
            air_reach: AirReach::default(),
            torrents: Vec::new(),
            total_up_speed_bps: 0,
            total_down_speed_bps: 0,
            settings: EngineSettings::default(),
            sample: None,
            events_rev: 0,
            updated: SystemTime::now(),
            notice: None,
            blocklist_count: 0,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, Serialize)]
pub struct AirReach {
    pub incoming: u64,
    pub private_address: bool,
    pub up_since_unix: Option<u64>,
    /// The last 24 clock hours, oldest first; the last is the current one so far. None: before
    /// BoltTorrent counted them.
    pub hours: [Option<AirHour>; 24],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    pub at_unix: u64,
    /// Both networks together.
    pub up: u64,
    /// Air's part of `up`.
    pub air_up: u64,
    pub down: u64,
    pub disk: u64,
}

/// Bytes moved, a value a step, oldest first; the last step is the one `end_unix` is in.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct History {
    pub end_unix: u64,
    /// Seconds in a step (`ChartSpan::step`): 1 in the half hour.
    pub step: u64,
    /// For how many seconds of each step BoltTorrent ran; 0: closed, asleep, or not counted yet.
    pub secs: Vec<u32>,
    pub up: Vec<u64>,
    /// Air's part of `up`.
    pub air_up: Vec<u64>,
    pub down: Vec<u64>,
    pub disk: Vec<u64>,
    /// The fastest ten seconds of each step, bytes a second; empty in the half hour, where every
    /// second is there.
    pub peak_up: Vec<u64>,
    pub peak_air_up: Vec<u64>,
    pub peak_down: Vec<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowShare {
    pub info_hash: String,
    pub name: String,
    /// Air's torrent, though it may have left the list since.
    pub air: bool,
    pub up: u64,
    pub down: u64,
    pub peers_max: u32,
}

/// Who moved the most comes first.
pub(crate) fn largest_first(shares: &mut [WindowShare]) {
    shares.sort_unstable_by(|a, b| {
        b.up.saturating_add(b.down)
            .cmp(&a.up.saturating_add(a.down))
            .then_with(|| a.info_hash.cmp(&b.info_hash))
    });
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub at_unix: u64,
    pub kind: EventKind,
    #[serde(default)]
    pub scope: Option<Kind>,
    pub info_hash: Option<String>,
    pub name: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventKind {
    AdapterLost,
    AdapterBack,
    PortFallback,
    SessionError,
    TrackerError,
    CheckDone,
    DownloadDone,
    FirstCopy,
    Copies,
    Upload,
    RatioReached,
    Added,
    Removed,
    TorrentError,
}

#[derive(Debug, Clone)]
pub struct FileRow {
    pub index: usize,
    pub path: Vec<String>,
    pub length: u64,
    pub have_bytes: u64,
    pub included: bool,
    /// Skip when not included.
    pub priority: FilePriority,
}

/// One tracker of a torrent, for the tracker list (`Engine::trackers`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackerListRow {
    /// Position in the list.
    pub index: usize,
    /// The address itself in a number; `Engine::remove_tracker` takes it.
    pub id: u64,
    /// The URL with its personal key masked.
    pub url: String,
    pub tier: u32,
}

/// A tracker taken off a torrent, with its place in the list (`Engine::restore_tracker`). The
/// address is whole, personal key and all: it is never shown or logged.
#[derive(Clone)]
pub struct RemovedTracker {
    pub entry: crate::store::TrackerEntry,
    pub at: usize,
}

/// What the .torrent file says about itself (`Engine::torrent_info`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentInfo {
    pub comment: Option<String>,
    pub created_by: Option<String>,
    pub creation_unix: Option<u64>,
    pub piece_length: u32,
    pub pieces: u32,
    pub private: bool,
    /// BEP 52: the v2 info hash (64 hex digits) of a v2 or hybrid torrent.
    pub info_hash_v2: Option<String>,
}

/// Removes the personal keys of the links inside `text` (trackers put them after `?` or make them
/// a part of the path) and shortens the text to its first line.
pub fn sanitize(text: &str) -> String {
    let first = text.lines().next().unwrap_or("").trim();
    let mut out = String::with_capacity(first.len());
    let mut rest = first;
    while let Some((start, scheme_end)) = next_link(rest) {
        let end = rest[start..]
            .find(|c: char| c.is_whitespace() || matches!(c, ')' | '"' | '\'' | '>'))
            .map_or(rest.len(), |n| start + n);
        out.push_str(&rest[..scheme_end]);
        out.push_str(&without_keys(&rest[scheme_end..end]));
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// The next link of a kind that can carry a key: where it starts and where its scheme ends.
fn next_link(text: &str) -> Option<(usize, usize)> {
    ["http://", "https://", "udp://", "ws://", "wss://", "magnet:"]
        .iter()
        .filter_map(|scheme| {
            let start = text
                .as_bytes()
                .windows(scheme.len())
                .position(|w| w.eq_ignore_ascii_case(scheme.as_bytes()))?;
            Some((start, start + scheme.len()))
        })
        // `https://` and not the `s://` another scheme may find later in the same link.
        .min_by_key(|&(start, end)| (start, std::cmp::Reverse(end)))
}

/// A link without its scheme: the query and the sign-in go, and so do the parts of the path
/// that look like keys. A magnet keeps its first field, the hash.
fn without_keys(link: &str) -> String {
    if let Some(magnet) = link.strip_prefix('?') {
        return match magnet.split_once('&') {
            Some((first, _)) => format!("?{first}&…"),
            None => link.to_owned(),
        };
    }
    let (base, query) = match link.split_once('?') {
        Some((base, _)) => (base, "?…"),
        None => (link, ""),
    };
    let mut parts = base.split('/');
    let host = parts.next().unwrap_or_default();
    let mut out = match host.rsplit_once('@') {
        Some((_, host)) => format!("…@{host}"),
        None => host.to_owned(),
    };
    for part in parts {
        out.push('/');
        out.push_str(if looks_like_key(part) { "…" } else { part });
    }
    out.push_str(query);
    out
}

/// 16 or more letters and digits mixed, or a long hex number (a UUID's dashes do not count).
fn looks_like_key(part: &str) -> bool {
    let all = |test: fn(&u8) -> bool| part.bytes().all(|b| test(&b));
    let hex = part.bytes().filter(u8::is_ascii_hexdigit).count();
    part.len() >= 16
        && (hex >= 16 && all(|b| b.is_ascii_hexdigit() || *b == b'-')
            || all(u8::is_ascii_alphanumeric)
                && part.bytes().any(|b| b.is_ascii_digit())
                && part.bytes().any(|b| b.is_ascii_alphabetic()))
}

pub fn host_of(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| sanitize(url))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn personal_key_is_removed_from_errors() {
        let e = "error sending request for url (http://bt.example.org/ann?uk=SECRETKEY123&info_hash=x): timed out\nCaused by: ...";
        let s = sanitize(e);
        assert!(!s.contains("SECRETKEY123"), "{s}");
        assert!(s.contains("http://bt.example.org/ann?…"), "{s}");
        assert!(!s.contains("Caused by"), "{s}");
    }

    #[test]
    fn personal_keys_are_masked_wherever_trackers_put_them() {
        const KEY: &str = "0123456789abcdef0123456789abcdef";
        for (link, shown) in [
            (format!("https://t.example/{KEY}/announce"), "https://t.example/…/announce"),
            (format!("http://t.example:8080/announce/{KEY}"), "http://t.example:8080/announce/…"),
            ("https://t.example/aB3dE5gH7jK9mN1p/ann".to_owned(), "https://t.example/…/ann"),
            (
                "https://t.example/550e8400-e29b-41d4-a716-446655440000/ann".to_owned(),
                "https://t.example/…/ann",
            ),
            (format!("udp://t.example:2710/{KEY}"), "udp://t.example:2710/…"),
            (format!("udp://t.example:2710/ann?key={KEY}"), "udp://t.example:2710/ann?…"),
            (format!("wss://t.example/{KEY}?x={KEY}"), "wss://t.example/…?…"),
            (format!("https://me:{KEY}@t.example/ann"), "https://…@t.example/ann"),
            (
                format!("magnet:?xt=urn:btih:{KEY}01234567&tr=https%3A%2F%2Ft.example%2F{KEY}"),
                "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&…",
            ),
        ] {
            assert_eq!(sanitize(&link), shown);
            let error = format!("request for ({link}): timed out, then {link}");
            assert_eq!(
                sanitize(&error),
                format!("request for ({shown}): timed out, then {shown}")
            );
        }
        // Nothing here is a key.
        for plain in [
            "http://bt.t-example.org/ann",
            "udp://tracker.opentrackr.org:1337/announce",
            "https://example.org/releases/ubuntu-24.04.1-desktop-amd64.iso.torrent",
            "https://example.org/announcementsoftheyear/x",
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567",
            "The magnet: link has no hash",
            "httpd failed",
            "",
        ] {
            assert_eq!(sanitize(plain), plain);
        }
    }

    #[test]
    fn older_events_have_no_scope() {
        let event: Event = serde_json::from_str(
            r#"{"at_unix":1,"kind":"AdapterLost","text":"Adapter unavailable"}"#,
        )
        .unwrap();
        assert_eq!(event.scope, None);
    }

    #[test]
    fn starting_is_not_a_failure() {
        let starting = Link::Starting {
            reason: "Checking adapter…".to_owned(),
        };
        assert!(starting.is_starting());
        assert!(!starting.is_up());
        let waiting = Snapshot::empty("Startup failed").link;
        assert!(!waiting.is_starting());
        assert!(!waiting.is_up());
    }

    #[test]
    fn host_only() {
        assert_eq!(host_of("http://bt.example.org/ann?uk=KEY"), "bt.example.org");
        assert_eq!(
            host_of("udp://tracker.opentrackr.org:1337/announce"),
            "tracker.opentrackr.org"
        );
    }
}
