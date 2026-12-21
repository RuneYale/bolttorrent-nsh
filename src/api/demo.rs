//! A pretend engine for working on the window and for screenshots: ui/src/app/api/mock.ts in
//! Rust. It moves like the real one: speeds drift, downloads finish, the queue advances, the
//! adapter can drop. The torrents and live graphs use the seeded generator from mock.ts, and
//! the Statistics page has its own year of daily traffic.
//!
//! Scenario (`--scenario`): normal | lost | empty | starting | firstday | young | noadapter | troubles |
//! unwell | plain | few | miles.
//! `--reach none`: nobody reached Air.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Weak},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, bail};
use chrono::{Datelike as _, TimeZone as _};
use futures_timer::Delay;
use parking_lot::Mutex;

use super::{Backend, BackendEvent, Batch, Call, TorrentMeta, ready, types::*};

mod qb;
use qb::{demo_peer_extra, demo_piece_availability};
mod i2p;
mod troubles;
#[path = "demo_limits.rs"]
mod limits;
#[path = "demo_update.rs"]
mod update;
#[path = "demo_window.rs"]
mod window;
#[path = "demo_health.rs"]
mod health;
#[path = "demo_miles.rs"]
mod miles;
#[path = "demo_trend.rs"]
mod trend;
#[path = "demo_search.rs"]
mod search_plugins;

const GB: f64 = 1024.0 * 1024.0 * 1024.0;
const MB: f64 = 1024.0 * 1024.0;
/// Seconds of history kept: half an hour.
const SPAN: usize = 1800;
const DL: &str = "D:\\Downloads";

// What the real engine says, word for word (bolttorrent_core, librqbit), so the window shows the
// demo's texts the way it shows the engine's.
/// `AdapterProbe::probe` when the adapter is gone.
const NO_ADAPTER: &str = "Adapter \"TorrentVPN\" not found";
/// The demo's adapter, as its config.toml would name it.
const DEMO_ADAPTER: &str = "TorrentVPN";
/// `build_session` when the saved port is taken.
const PORT_MOVED: &str = "Air port 51413 is reserved or in use. Using port 50122.";
/// librqbit, an Air torrent whose files were moved or deleted (2.0 of 2.4 GB still match).
const FILES_GONE: &str = "The files do not match the torrent: verified 2147483648 of 2576980377 bytes (83.3%). This torrent is set to seed only. Choose the folder with the complete original files and check again";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Scenario {
    #[default]
    Normal,
    /// The adapter is gone (for 95 s already).
    Lost,
    /// No torrents, no history.
    Empty,
    /// The engine is still looking for the adapter.
    Starting,
    /// The torrents of Normal, but the daily history is today's alone (the first day).
    FirstDay,
    /// The torrents of Normal with twelve days of history behind them.
    Young,
    /// A first start without an adapter: Empty, and config.toml's default adapter is not
    /// there («Адаптер не выбран», the hints of round 13).
    NoAdapter,
    /// The torrents of Normal with troubles of every kind (round 14, «Что починить»): Air's
    /// port moved and nobody connects, a dead tracker and a silent one, files gone, a full disk.
    Troubles,
    /// Nobody gets into Air since its port moved, and three downloads are in trouble
    /// (`demo_health.rs`).
    Unwell,
    /// As most people have it: downloads and seeds on the regular network, no VPN adapter and
    /// no Air.
    Plain,
    /// Four seeds whose long names differ only at the end, and nothing else (round 25: how the
    /// owner's own list looks).
    Few,
    /// Torrents all along the road of copies, 0× to 34 000× (`demo_miles.rs`).
    Miles,
}

impl Scenario {
    pub fn parse(s: &str) -> Option<Scenario> {
        match s {
            "normal" => Some(Scenario::Normal),
            "lost" => Some(Scenario::Lost),
            "empty" => Some(Scenario::Empty),
            "starting" => Some(Scenario::Starting),
            "firstday" => Some(Scenario::FirstDay),
            "young" => Some(Scenario::Young),
            "noadapter" => Some(Scenario::NoAdapter),
            "troubles" => Some(Scenario::Troubles),
            "unwell" => Some(Scenario::Unwell),
            "plain" => Some(Scenario::Plain),
            "few" => Some(Scenario::Few),
            "miles" => Some(Scenario::Miles),
            _ => None,
        }
    }

    /// No torrents and no history yet.
    fn empty(self) -> bool {
        matches!(self, Scenario::Empty | Scenario::NoAdapter)
    }
}

/// What the demo address of the React window chose for the engine itself.
#[derive(Clone, Debug, Default)]
pub struct DemoOptions {
    pub scenario: Scenario,
    /// `reach=none`: Air's session has had no incoming connection.
    pub reach_none: bool,
    /// The app settings' theme (`theme=` of the address).
    pub theme: ThemePref,
}

#[cfg(test)]
thread_local! {
    /// The answer of the demo's `Backend::moves_running` in a test.
    pub static MOVES_RUNNING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

// ---- seeded randomness --------------------------------------------------------------------

/// mulberry32, exactly as mock.ts has it (32-bit wrapping arithmetic of `Math.imul`).
struct Rng(u32);

impl Rng {
    fn new(seed: u32) -> Self {
        Rng(seed)
    }

    /// A number in 0..1.
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x6d2b_79f5);
        let s = self.0;
        let mut t = (s ^ (s >> 15)).wrapping_mul(1 | s);
        t = t.wrapping_add((t ^ (t >> 7)).wrapping_mul(61 | t)) ^ t;
        (t ^ (t >> 14)) as f64 / 4_294_967_296.0
    }

    /// `Math.floor(rand() * n)`.
    fn below(&mut self, n: f64) -> f64 {
        (self.next() * n).floor()
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ---- made-up torrents ---------------------------------------------------------------------

struct MockFile {
    path: Vec<String>,
    length: u64,
}

#[derive(Default)]
struct Hist {
    up: Vec<f64>,
    down: Vec<f64>,
    peers: Vec<u32>,
}

struct MockTorrent {
    t: Torrent,
    files: Vec<MockFile>,
    only: Option<HashSet<u32>>,
    /// Target speeds the live values drift around.
    up_base: f64,
    down_base: f64,
    pieces: u32,
    hist: Hist,
}

impl Clone for MockTorrent {
    fn clone(&self) -> Self {
        MockTorrent {
            t: self.t.clone(),
            files: self
                .files
                .iter()
                .map(|f| MockFile {
                    path: f.path.clone(),
                    length: f.length,
                })
                .collect(),
            only: self.only.clone(),
            up_base: self.up_base,
            down_base: self.down_base,
            pieces: self.pieces,
            hist: Hist {
                up: self.hist.up.clone(),
                down: self.hist.down.clone(),
                peers: self.hist.peers.clone(),
            },
        }
    }
}

const HOSTS_PUBLIC: [&str; 3] = [
    "tracker.opentrackr.org",
    "open.stealth.si",
    "tracker.torrent.eu.org",
];
// A private tracker of the demo; example.org, so no real site is named in pictures.
const HOSTS_PRIVATE: [&str; 3] = ["bt.example.org", "bt2.example.org", "retracker.local"];

fn trackers_for(r: &mut Rng, private: bool, n: usize, broken: bool) -> Vec<Tracker> {
    let hosts = if private { HOSTS_PRIVATE } else { HOSTS_PUBLIC };
    hosts[..n]
        .iter()
        .enumerate()
        .map(|(i, &host)| {
            if host == "retracker.local" || (broken && i == 0) {
                Tracker {
                    host: host.to_owned(),
                    seeders: None,
                    leechers: None,
                    last_ok_secs: None,
                    next_announce_secs: Some((900.0 - r.below(600.0)) as u64),
                    error: Some(if host == "retracker.local" {
                        // Normal outside the ISP's network.
                        "error looking up hostname retracker.local: No such host is known. \
                         (os error 11001)"
                            .to_owned()
                    } else {
                        "tracker timed out after 20 s".to_owned()
                    }),
                    contacted: true,
                    warning: None,
                }
            } else {
                let seeders = 4.0 + r.below(60.0);
                let leechers = r.below(18.0);
                let last_ok = r.below(1500.0);
                let next = 60.0 + r.below(1700.0);
                Tracker {
                    host: host.to_owned(),
                    seeders: Some(seeders as u32),
                    leechers: Some(leechers as u32),
                    last_ok_secs: Some(last_ok as u64),
                    next_announce_secs: Some(next as u64),
                    error: None,
                    contacted: true,
                    // A tracker that answers with a warning (the tracker filter's "Warning").
                    warning: (host == "bt2.example.org")
                        .then(|| "Please update your client to the latest version".to_owned()),
                }
            }
        })
        .collect()
}

fn peers_for(r: &mut Rng, n: u32, up_total: f64) -> Vec<Peer> {
    let mut out = Vec::with_capacity(n as usize);
    let mut left = up_total;
    for i in 0..n {
        let share = if i == n - 1 {
            left
        } else {
            (left * (0.3 + r.next() * 0.4)).floor()
        };
        left -= share;
        out.push(Peer {
            progress: Some((r.next() * 0.95).min(0.99) as f32),
            up_bps: share.max(0.0) as u64,
        });
    }
    out.sort_by_key(|p| std::cmp::Reverse(p.up_bps));
    out
}

fn files_for(r: &mut Rng, name: &str, total: f64, content: ContentHint) -> Vec<MockFile> {
    let ext = match content {
        ContentHint::Video => "mkv",
        ContentHint::Audio => "flac",
        ContentHint::Image => "cr3",
        ContentHint::Disk => "iso",
        ContentHint::Book => "pdf",
        _ => "zip",
    };
    if content == ContentHint::Disk && total < 7.0 * GB {
        let file = format!(
            "{}.iso",
            name.split_whitespace()
                .collect::<Vec<_>>()
                .join("-")
                .to_lowercase()
        );
        return vec![MockFile {
            path: vec![file],
            length: total as u64,
        }];
    }
    let n = match content {
        ContentHint::Image => 24,
        ContentHint::Audio => 14,
        _ => 8,
    };
    let mut files = Vec::with_capacity(n + 1);
    let mut left = total;
    for i in 0..n {
        let len = if i == n - 1 {
            left
        } else {
            ((total / n as f64) * (0.6 + r.next() * 0.8)).floor()
        };
        left -= len;
        let dir = match content {
            ContentHint::Image => (2019 + (i % 5)).to_string(),
            ContentHint::Audio => format!("CD{}", 1 + (i % 2)),
            _ => String::new(),
        };
        let file = format!("{:02} — part {}.{ext}", i + 1, i + 1);
        let path = if dir.is_empty() {
            vec![name.to_owned(), file]
        } else {
            vec![name.to_owned(), dir, file]
        };
        files.push(MockFile {
            path,
            length: len.max(1.0) as u64,
        });
    }
    files.push(MockFile {
        path: vec![name.to_owned(), "readme.txt".to_owned()],
        length: 2400,
    });
    files
}

fn make_hash(r: &mut Rng, n: &mut u32) -> String {
    *n += 1;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let h: String = (0..40)
        .map(|_| HEX[r.below(16.0) as usize] as char)
        .collect();
    format!("{}{:02}", &h[..38], n)
}

fn contains_any(s: &str, words: &[&str]) -> bool {
    let s = s.to_lowercase();
    words.iter().any(|w| s.contains(w))
}

struct Seed {
    name: &'static str,
    kind: Kind,
    size: f64,
    content: ContentHint,
    private: bool,
    /// Air: copies given away; intake: share downloaded.
    amount: f64,
    up: Option<f64>,
    down: Option<f64>,
    state: Option<StateName>,
    ratio: Option<f32>,
    queue: Option<u32>,
    pause: Option<PauseReason>,
    error: Option<&'static str>,
    peers: Option<u32>,
    seeders: Option<u32>,
    folder: String,
    ago_days: u64,
    finished_ago: Option<u64>,
}

impl Seed {
    fn new(name: &'static str, kind: Kind, size: f64, content: ContentHint, amount: f64) -> Self {
        Seed {
            name,
            kind,
            size,
            content,
            private: false,
            amount,
            up: None,
            down: None,
            state: None,
            ratio: None,
            queue: None,
            pause: None,
            error: None,
            peers: None,
            seeders: None,
            folder: DL.to_owned(),
            ago_days: 0,
            finished_ago: None,
        }
    }
}

fn seeds() -> Vec<Seed> {
    use ContentHint::*;
    use Kind::*;
    use StateName as S;
    let air = |name, size, content, amount, folder: &str, ago_days| Seed {
        folder: folder.to_owned(),
        ago_days,
        ..Seed::new(name, Air, size, content, amount)
    };
    let intake = |name, size, content, amount, ago_days| Seed {
        ago_days,
        ratio: Some(2.0),
        ..Seed::new(name, Intake, size, content, amount)
    };
    vec![
        Seed {
            up: Some(1.9 * MB),
            peers: Some(5),
            ..air(
                "Blender Open Movies 4K",
                64.0 * GB,
                Video,
                3.6,
                "E:\\Video\\Blender Open Movies 4K",
                210,
            )
        },
        Seed {
            private: true,
            up: Some(0.9 * MB),
            peers: Some(3),
            seeders: Some(1),
            ..air(
                "MIT 18.01 Calculus lectures, 2024",
                23.4 * GB,
                Video,
                1.4,
                "E:\\Study\\Calculus 2024",
                95,
            )
        },
        Seed {
            private: true,
            up: Some(0.6 * MB),
            peers: Some(2),
            ..air(
                "Photo archive 2019–2023 (RAW)",
                182.0 * GB,
                Image,
                0.38,
                "F:\\Photos\\Archive",
                40,
            )
        },
        Seed {
            up: Some(0.31 * MB),
            peers: Some(4),
            ..air(
                "Ubuntu 24.04.1 Desktop amd64",
                5.8 * GB,
                Disk,
                12.2,
                "E:\\ISO",
                300,
            )
        },
        Seed {
            private: true,
            up: Some(0.0),
            peers: Some(0),
            ..air(
                "Moby-Dick, audiobook (LibriVox)",
                1.1 * GB,
                Audio,
                0.6,
                "E:\\Books\\Audio",
                12,
            )
        },
        Seed {
            up: Some(0.12 * MB),
            peers: Some(1),
            ..air(
                "Debian 12.8 DVD 1–3",
                11.9 * GB,
                Disk,
                1.02,
                "E:\\ISO\\Debian",
                3,
            )
        },
        Seed {
            private: true,
            state: Some(S::Checking),
            ..air(
                "Live recordings, 2025",
                7.6 * GB,
                Audio,
                0.0,
                "E:\\Music\\Live",
                0,
            )
        },
        Seed {
            state: Some(S::Error),
            error: Some(FILES_GONE),
            ..air(
                "Shareware games",
                2.4 * GB,
                Archive,
                0.2,
                "E:\\Games\\DOS",
                60,
            )
        },
        Seed {
            down: Some(4.8 * MB),
            up: Some(0.2 * MB),
            queue: Some(0),
            peers: Some(22),
            ..intake("Arch Linux 2026.12.01", 1.3 * GB, Disk, 0.64, 0)
        },
        Seed {
            down: Some(2.1 * MB),
            up: Some(0.05 * MB),
            queue: Some(1),
            peers: Some(9),
            ..intake("OpenStreetMap — Europe extract", 3.9 * GB, Archive, 0.22, 0)
        },
        Seed {
            down: Some(1.2 * MB),
            queue: Some(2),
            peers: Some(6),
            ..intake("Kdenlive — editing lessons", 6.2 * GB, Video, 0.07, 0)
        },
        Seed {
            state: Some(S::Queued),
            queue: Some(3),
            pause: Some(PauseReason::Queue),
            ..intake("Fedora Workstation 43 Live", 2.4 * GB, Disk, 0.0, 0)
        },
        Seed {
            state: Some(S::Paused),
            queue: Some(4),
            pause: Some(PauseReason::Manual),
            ..intake("Freesound — nature sounds", 0.9 * GB, Audio, 0.41, 1)
        },
        Seed {
            up: Some(0.7 * MB),
            state: Some(S::Seeding),
            finished_ago: Some(3600 * 20),
            peers: Some(3),
            ..intake("Sintel 4K", 4.4 * GB, Video, 1.0, 2)
        },
        Seed {
            state: Some(S::Done),
            pause: Some(PauseReason::Ratio),
            finished_ago: Some(3600 * 70),
            ..intake("Big Buck Bunny 60fps", 0.85 * GB, Video, 1.0, 4)
        },
        Seed {
            up: Some(0.25 * MB),
            state: Some(S::Seeding),
            finished_ago: Some(300),
            peers: Some(2),
            ..intake("Godot 4.5 — demo projects", 1.7 * GB, App, 1.0, 0)
        },
    ]
}

/// The torrents of `Scenario::Few`.
fn few() -> Vec<Seed> {
    let of = |name, size: f64, copies, up: f64, peers, ago_days| Seed {
        up: Some(up * MB),
        peers: Some(peers),
        ago_days,
        folder: "E:\\Releases".to_owned(),
        ..Seed::new(name, Kind::Air, size * GB, ContentHint::App, copies)
    };
    vec![
        of("field-recorder-7-29-0-win64-installer-setup.exe", 1.7, 35.2, 0.0, 0, 4),
        of("field-recorder-7-29-0-win64-installer.exe", 1.7, 41.3, 0.9, 2, 7),
        of("node-composer-2026-33230-win64-installer-setup.exe", 2.6, 21.4, 2.3, 17, 10),
        of("node-composer-2026-33230-macos-universal-repack.dmg", 0.72, 31.1, 0.0, 0, 10),
    ]
}

fn make_torrent(r: &mut Rng, hash_n: &mut u32, s: &Seed, now: u64) -> MockTorrent {
    let files = files_for(r, s.name, s.size, s.content);
    let total: u64 = files.iter().map(|f| f.length).sum();
    let total_f = total as f64;
    let intake = s.kind == Kind::Intake;
    let progress = if intake && s.amount < 1.0 {
        (total_f * s.amount).floor()
    } else {
        total_f
    };
    let finished_ago = s.finished_ago.filter(|&a| a > 0);
    let uploaded = if intake {
        if s.state == Some(StateName::Done) {
            total_f * 2.0
        } else if let Some(ago) = finished_ago {
            total_f * if ago > 3000 { 0.71 } else { 0.08 }
        } else {
            (progress * 0.05).floor()
        }
    } else {
        (total_f * s.amount).floor()
    };
    let state = s.state.unwrap_or(if intake && s.amount < 1.0 {
        StateName::Downloading
    } else {
        StateName::Seeding
    });
    let peers_n = s.peers.unwrap_or(0);
    let running = matches!(state, StateName::Seeding | StateName::Downloading);
    let up = if running { s.up.unwrap_or(0.0) } else { 0.0 };
    let checking = state == StateName::Checking;

    let info_hash = make_hash(r, hash_n);
    let seeders = if s.private {
        3.0 + r.below(20.0)
    } else {
        20.0 + r.below(400.0)
    };
    let leechers = r.below(30.0);
    let peers = peers_for(r, peers_n, up);
    let trackers = trackers_for(r, s.private, 3, s.state == Some(StateName::Error));

    let category = if !intake {
        None
    } else if contains_any(s.name, &["linux", "fedora", "arch", "debian", "godot"]) {
        Some("Linux".to_owned())
    } else if s.content == ContentHint::Video {
        Some(crate::i18n::L("Video", "Видео").to_owned())
    } else {
        None
    };
    // BEP 52: the Fedora image is a hybrid v1 + v2 torrent in the demo.
    let info_hash_v2 = s
        .name
        .contains("Fedora")
        .then(|| {
            // A hybrid's v2 hash is unrelated to its v1 hash (a pure v2 one starts with it).
            let rev: String = info_hash.chars().rev().collect();
            format!("{rev}{}", &info_hash[..24])
        });
    let t = Torrent {
        info_hash,
        name: s.name.to_owned(),
        kind: s.kind,
        state,
        check_fraction: checking.then_some(0.42),
        total_bytes: total,
        selected_bytes: total,
        progress_bytes: if checking {
            (total_f * 0.42).floor() as u64
        } else {
            progress as u64
        },
        uploaded_bytes: uploaded as u64,
        downloaded_bytes: if intake { progress as u64 } else { 0 },
        up_bps: up as u64,
        down_bps: if state == StateName::Downloading {
            s.down.unwrap_or(0.0) as u64
        } else {
            0
        },
        eta_secs: None,
        seeders: Some(s.seeders.unwrap_or(seeders as u32)),
        leechers: Some(leechers as u32),
        peers_connected: peers_n,
        peers,
        folder: if intake {
            format!("{}\\{}", s.folder, s.name)
        } else {
            s.folder.clone()
        },
        error: s.error.map(str::to_owned),
        trackers,
        added_unix: now.saturating_sub(s.ago_days * 86400 + 3600),
        finished: intake && s.amount >= 1.0,
        finished_unix: s.finished_ago.map(|a| now.saturating_sub(a)),
        queue_pos: (intake && s.amount < 1.0).then(|| s.queue.unwrap_or(0)),
        ratio_limit: intake.then(|| s.ratio.unwrap_or(2.0)),
        pause_reason: s.pause,
        first_copy_unix: (!intake && s.amount >= 1.0).then(|| now.saturating_sub(86400 * 2)),
        content: s.content,
        up_limit_kib: None,
        down_limit_kib: None,
        peer_limit: None,
        seed_time_limit_mins: None,
        seeding_secs: match finished_ago {
            Some(ago) if intake => ago,
            _ => 86400 * s.ago_days,
        },
        forced: false,
        category,
        tags: if s.private {
            vec!["private".to_owned()]
        } else {
            Vec::new()
        },
        display_name: None,
        original_name: s.name.to_owned(),
        super_seeding: false,
        web_seeds: if contains_any(s.name, &["linux", "fedora", "debian", "arch"]) {
            2
        } else {
            0
        },
        copy_marks: Vec::new(),
        up_hours: Vec::new(),
        availability: matches!(state, StateName::Seeding | StateName::Downloading)
            .then(|| (peers_n as f32 * 0.45 * 100.).round() / 100. + 0.37),
        // The editing lessons are watched while they come in: pieces in order.
        sequential: s.name.starts_with("Kdenlive"),
        first_last_pieces: s.name.starts_with("Kdenlive"),
        final_folder: None,
        share: limits::demo_share(intake, s.ratio),
        inactive_limit_mins: None,
        idle_secs: 0,
        stalled_secs: 0,
        running_secs: 0,
        lone_pieces: None,
        share_action: ShareAction::Stop,
        auto_tmm: false,
        info_hash_v2,
    };
    let mut t = t;
    // The milestones passed, spread over the days since it was added (the oldest before the
    // dates were kept), and a day of hourly upload shaped like its speed.
    let copies = if total > 0 {
        t.uploaded_bytes as f64 / total as f64
    } else {
        0.
    };
    let reached: Vec<u32> = copy_milestones()
        .take_while(|&m| copies >= f64::from(m))
        .collect();
    let span = now.saturating_sub(t.added_unix).max(3600);
    let spread = |i: usize| t.added_unix + span * (i as u64 + 1) / (reached.len() as u64 + 1);
    // The first copy keeps the torrent's own date only while it comes before the next mark:
    // the milestones read in the order they were passed.
    let next_mark = if reached.len() > 1 { spread(1) } else { now };
    let first = t
        .first_copy_unix
        .filter(|&at| at < next_mark)
        .unwrap_or_else(|| spread(0));
    if t.first_copy_unix.is_some() && reached.first() == Some(&1) {
        // As the engine keeps them: the torrent's date and its first mark are one moment.
        t.first_copy_unix = Some(first);
    }
    t.copy_marks = reached
        .iter()
        .enumerate()
        .map(|(i, &m)| CopyMark {
            copies: m,
            at_unix: if m == 1 {
                Some(first)
            } else if i == 1 && reached.len() > 3 {
                None
            } else {
                Some(spread(i))
            },
        })
        .collect();
    if t.uploaded_bytes > 0 {
        let mut r = Rng::new(total as u32 ^ 0x9e37);
        let per_hour = s.up.unwrap_or(0.0) * 3600.0;
        let quiet_base = (t.uploaded_bytes as f64 / 400.0).min(400.0 * MB);
        t.up_hours = (0..24)
            .map(|h| {
                let wave = 0.55 + 0.45 * ((h as f64 / 24.0) * std::f64::consts::TAU + 1.3).sin();
                let v = if per_hour > 0.0 {
                    per_hour * wave * (0.6 + 0.8 * r.next())
                } else if (17..22).contains(&h) && r.next() > 0.25 {
                    quiet_base * wave * r.next()
                } else {
                    0.0
                };
                v as u64
            })
            .collect();
    }
    MockTorrent {
        t,
        files,
        only: None,
        up_base: s.up.unwrap_or(0.0),
        down_base: s.down.unwrap_or(0.0),
        pieces: (total_f / (4.0 * MB)).round().clamp(64.0, 4000.0) as u32,
        hist: Hist::default(),
    }
}

/// A slow random walk with a couple of waves: looks like a real day of seeding.
fn smooth(r: &mut Rng, n: usize, scale: f64, phase: f64) -> Vec<f64> {
    let mut out = Vec::with_capacity(n);
    let mut v = 0.6;
    for i in 0..n {
        v += (r.next() - 0.5) * 0.05;
        v = f64::clamp(v, 0.45, 1.05);
        let x = i as f64;
        let wave = 0.75 + 0.25 * (x / 180.0 + phase).sin() + 0.12 * (x / 37.0 + phase * 2.0).sin();
        let burst = if r.next() < 0.004 { 0.6 } else { 0.0 };
        out.push((scale * (v * wave + burst) * (0.92 + r.next() * 0.16)).max(0.0));
    }
    out
}

/// `sum || 1` of the mock: a divisor that is never zero.
fn or_one(s: f64) -> f64 {
    if s == 0.0 { 1.0 } else { s }
}

fn push_capped<T>(a: &mut Vec<T>, v: T) {
    a.push(v);
    if a.len() > SPAN {
        a.remove(0);
    }
}

/// `encodeURIComponent`.
fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

const LOGS: [(LogLevel, &str, &str); 5] = [
    (
        LogLevel::Debug,
        "librqbit::peer_connection",
        "203.0.113.7:51413: handshake ok, client qBittorrent 5.0.3",
    ),
    (
        LogLevel::Info,
        "librqbit::torrent_state",
        "Arch Linux 2026.12.01: piece 412 verified",
    ),
    (
        LogLevel::Debug,
        "tracker_comms",
        "announce tracker.opentrackr.org: event=none, left=0",
    ),
    (
        LogLevel::Warn,
        "librqbit::peer_connection",
        "198.51.100.3:6881: connection reset by peer",
    ),
    (
        LogLevel::Info,
        "bolttorrent_core::engine",
        "queue: a slot is free, starting Fedora Workstation 43 Live",
    ),
];

/// A made-up day's traffic by hour over its first `hours` hours: seeding all day with the
/// evening busiest (weekends from noon), downloads mostly at night and in the evening. The
/// hours add up to `up` and `down` exactly.
fn demo_hours(
    r: &mut Rng,
    up: u64,
    down: u64,
    weekend: bool,
    hours: usize,
) -> bolttorrent_core::DayHours {
    let up_weight = |h: usize| match h {
        0..=1 => 0.9,
        2..=6 => 0.45,
        7..=11 => {
            if weekend {
                0.9
            } else {
                0.6
            }
        }
        12..=17 => {
            if weekend {
                1.5
            } else {
                0.85
            }
        }
        18..=19 => 1.5,
        20..=22 => 2.3,
        _ => 1.6,
    };
    let down_weight = |h: usize| match h {
        1..=5 => 2.4,
        19..=23 => 1.1,
        _ => 0.25,
    };
    let mut spread = |total: u64, weight: &dyn Fn(usize) -> f64| {
        let shares: Vec<f64> = (0..hours.clamp(1, 24))
            .map(|h| weight(h) * (0.7 + r.next() * 0.6))
            .collect();
        let sum: f64 = shares.iter().sum();
        let mut row = [0u64; 24];
        let mut given = 0;
        for (h, share) in shares.iter().enumerate() {
            row[h] = (total as f64 * share / sum) as u64;
            given += row[h];
        }
        row[shares.len() - 1] += total - given;
        row
    };
    bolttorrent_core::DayHours {
        up: spread(up, &up_weight),
        down: spread(down, &down_weight),
    }
}

// ---- the engine's state ---------------------------------------------------------------------

struct HistF {
    end_unix: u64,
    up: Vec<f64>,
    air_up: Vec<f64>,
    down: Vec<f64>,
    disk: Vec<f64>,
}

/// Torrents of the demo's qBittorrent.
const DEMO_QB: usize = 87;

struct State {
    /// Tests: no snapshot goes out, as while the engine restarts a session.
    #[cfg(test)]
    quiet: bool,
    /// Tests: the next call fails with this.
    #[cfg(test)]
    refuse: Option<String>,
    opts: DemoOptions,
    /// The import from qBittorrent: how far it is, and whether it is over.
    qb_at: Option<usize>,
    qb_imported: bool,
    r: Rng,
    hash_n: u32,
    now: u64,
    started: u64,
    torrents: Vec<MockTorrent>,
    link: Link,
    /// Intake runs on the regular network: the adapter coming and going never touches it.
    intake_link: IntakeLink,
    hist: HistF,
    /// The longer spans of the chart (`demo_trend.rs`).
    trend: bolttorrent_core::trend::Trend,
    log: Vec<EngineEvent>,
    events_rev: u64,
    days: Vec<DayTotal>,
    settings: EngineSettings,
    app: AppSettings,
    sess_up: f64,
    sess_down: f64,
    log_lines: Vec<LogLine>,
    creating: Option<(u64, u64)>,
    /// `cancel_create` was asked for while the made-up creation runs.
    create_cancelled: bool,
    lost_since: Option<u64>,
    previews: HashMap<String, MockTorrent>,
    prio: HashMap<String, HashMap<u32, Priority>>,
    extra_trackers: HashMap<String, Vec<String>>,
    /// Trackers taken off with their state, by their address: "Undo" puts them back.
    gone_trackers: HashMap<String, Tracker>,
    assoc: Associations,
    feeds: Vec<RssFeed>,
    rss_list: Vec<RssItem>,
    rules: Vec<RssRule>,
    idx: Vec<Indexer>,
    tx: async_channel::Sender<BackendEvent>,
    rss_options: RssOptions,
    rss_folders: Vec<String>,
    alerts: Alerts,
    /// The networks whose session is paused (`demo_window.rs`), as the engine keeps them.
    paused_sessions: Vec<Kind>,
    update: UpdateView,
}

/// An event noted while the torrents are borrowed, logged right after.
struct Pending {
    kind: EventKind,
    text: String,
    hash: String,
    name: String,
    scope: Kind,
}

impl State {
    fn new(opts: DemoOptions, tx: async_channel::Sender<BackendEvent>) -> Self {
        let now = unix_now();
        let scenario = opts.scenario;
        let mut st = State {
            #[cfg(test)]
            quiet: false,
            #[cfg(test)]
            refuse: None,
            qb_at: None,
            qb_imported: false,
            r: Rng::new(20261207),
            hash_n: 0,
            now,
            started: now,
            torrents: Vec::new(),
            link: Link::Up {
                adapter: "TorrentVPN".into(),
                address: "10.8.0.6".into(),
                listen_port: Some(51413),
            },
            intake_link: IntakeLink::Up {
                listen_port: Some(6881),
            },
            hist: HistF {
                end_unix: now,
                up: Vec::new(),
                air_up: Vec::new(),
                down: Vec::new(),
                disk: Vec::new(),
            },
            trend: Default::default(),
            log: Vec::new(),
            events_rev: 1,
            days: Vec::new(),
            settings: EngineSettings {
                max_active_downloads: 3,
                default_ratio_limit: Some(2.0),
                speed_mode: SpeedMode::Full,
                quiet_upload_bps: 256 * 1024,
                schedule_now: None,
                air_port_fixed: None,
                intake_port_fixed: None,
                upload_limit_kib: None,
                download_limit_kib: None,
                dht: false,
                utp: false,
                intake_dht: true,
                intake_utp: false,
                intake_lsd: true,
                intake_upnp: true,
                peer_limit_global: None,
                peer_limit_default: Some(128),
                max_active_seeds: None,
                default_seed_time_mins: None,
                move_completed_to: None,
                categories: vec![
                    Category {
                        name: "Linux".into(),
                        folder: Some("D:\\Downloads\\Linux".into()),
                    },
                    Category {
                        name: crate::i18n::L("Video", "Видео").into(),
                        folder: Some("E:\\Video".into()),
                    },
                ],
                blocklist: None,
                blocklist_count: 0,
                banned: Vec::new(),
                intake_proxy: None,
                air_encryption: Encryption::Prefer,
                intake_encryption: Encryption::Prefer,
                air_port: Some(51413),
                intake_port: Some(6881),
                air_port_lost: None,
                intake_port_lost: None,
                air_adapter: None,
                intake_adapter: None,
                preallocate: true,
                incomplete_folder: Some("D:\\Downloads\\Incomplete".into()),
                incomplete_ext: true,
                share: ShareSettings::default(),
                rules: PeerRules::default(),
                alt: AltSpeed::default(),
                // A list of excluded names, so the add dialog shows a file skipped by them.
                adding: AddingSettings {
                    excluded_names: vec!["*.txt".into(), "Thumbs.db".into()],
                    save_path: Some(DL.into()),
                    ..AddingSettings::default()
                },
                behaviour: Default::default(),
            },
            app: AppSettings {
                theme: opts.theme,
                after_done: AfterDone::Nothing,
                download_dir: DL.into(),
                interface: "TorrentVPN".into(),
                config_path: "C:\\Users\\you\\AppData\\Roaming\\bolttorrent\\config.toml".into(),
                data_dir: "C:\\Users\\you\\AppData\\Roaming\\bolttorrent".into(),
                watch_enabled: false,
                watch_dir: "D:\\Torrents\\New".into(),
                api_enabled: false,
                api_port: 3030,
                log_level: "info".into(),
                tray: false,
                start_minimized: false,
                start_with_windows: false,
                notify_done: true,
                keep_awake: true,
                disk_guard: true,
                disk_guard_min_gb: bolttorrent_services::DEFAULT_DISK_GUARD_MIN_GB,
                run_on_done: None,
                watch_dirs: Vec::new(),
                schedule: Schedule {
                    enabled: false,
                    from: "09:00".into(),
                    to: "18:00".into(),
                    days: vec![1, 2, 3, 4, 5],
                    up_kib: Some(512),
                    down_kib: None,
                },
                rss_refresh_mins: 30,
                notify_adapter: true,
                // On in the demo so the peer tables show what the settings add.
                resolve_peer_countries: true,
                resolve_peer_hosts: true,
                eta_seconds: false,
                // The log file on in the demo, so Settings → Log shows its options.
                behaviour: crate::api::WindowBehaviour {
                    log_file: bolttorrent_services::log_file::LogFileSettings {
                        enabled: true,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            },
            sess_up: 6.2 * GB,
            sess_down: 9.8 * GB,
            log_lines: Vec::new(),
            creating: None,
            create_cancelled: false,
            lost_since: None,
            previews: HashMap::new(),
            prio: HashMap::new(),
            extra_trackers: HashMap::new(),
            gone_trackers: HashMap::new(),
            assoc: Associations {
                torrent: false,
                magnet: false,
            },
            feeds: vec![
                RssFeed {
                    id: "f1".into(),
                    url: "https://distrowatch.com/news/torrents.xml".into(),
                    name: "DistroWatch torrents".into(),
                    enabled: true,
                    last_unix: None,
                    error: None,
                    items: 0,
                    folder: "Linux".into(),
                    unread: 0,
                    fails: 0,
                },
                RssFeed {
                    id: "f2".into(),
                    url: "https://archive.org/services/collection-rss.php?collection=opensource_movies".into(),
                    name: "Internet Archive films".into(),
                    enabled: true,
                    last_unix: None,
                    error: None,
                    items: 0,
                    folder: "Films".into(),
                    unread: 0,
                    fails: 0,
                },
                RssFeed {
                    id: "f3".into(),
                    url: "https://showrss.example/user/12345.rss".into(),
                    name: "Open Movie series".into(),
                    enabled: true,
                    last_unix: None,
                    error: None,
                    items: 0,
                    folder: "Films\\Series".into(),
                    unread: 0,
                    fails: 0,
                },
                RssFeed {
                    id: "f4".into(),
                    url: "https://tracker.example/rss/new".into(),
                    name: "Tracker news".into(),
                    enabled: true,
                    last_unix: None,
                    error: Some("could not connect to the server (connection refused)".into()),
                    items: 0,
                    folder: String::new(),
                    unread: 0,
                    fails: 3,
                },
            ],
            rss_list: Vec::new(),
            rules: vec![
                RssRule {
                    id: "r1".into(),
                    name: "Fedora releases".into(),
                    enabled: true,
                    feeds: vec!["f1".into()],
                    must_contain: "fedora".into(),
                    must_not_contain: "beta|rc".into(),
                    category: Some("Linux".into()),
                    syntax: 1,
                    ..Default::default()
                },
                RssRule {
                    id: "r2".into(),
                    name: "Open Movie series, season 1".into(),
                    enabled: true,
                    feeds: vec!["f3".into()],
                    must_contain: "open movie 1080p".into(),
                    must_not_contain: "x265|hevc".into(),
                    episode_filter: "1x1-;".into(),
                    smart_filter: true,
                    previously_matched: vec!["1x1".into(), "1x2".into()],
                    ignore_days: 0,
                    last_match: Some(now - 3 * 86_400),
                    tags: vec!["series".into(), "hd".into()],
                    content_layout: Some(ContentLayout::Subfolder),
                    syntax: 1,
                    ..Default::default()
                },
            ],
            idx: vec![Indexer {
                name: "Jackett".into(),
                url: "http://127.0.0.1:9117/api/v2.0/indexers/all/results/torznab".into(),
                api_key: String::new(),
                enabled: true,
            }],
            tx,
            opts,
            rss_options: RssOptions::default(),
            rss_folders: vec!["Linux".into(), "Films".into(), "Films\\Series".into()],
            alerts: Alerts {
                added: true,
                io_errors: true,
                run_on_added: Some("\"C:\\Tools\\added.cmd\" \"%N\" \"%L\" \"%G\"".into()),
                mail: Mail {
                    enabled: true,
                    from: "bolttorrent@example.org".into(),
                    to: "me@example.org, family@example.org".into(),
                    server: "smtp.example.org".into(),
                    security: MailSecurity::StartTls,
                    auth: true,
                    username: "me@example.org".into(),
                    password: Some(String::new()),
                },
                ..Default::default()
            },
            paused_sessions: Vec::new(),
            update: update::view(now),
        };

        if !scenario.empty() {
            let list = match scenario {
                Scenario::Few => few(),
                Scenario::Miles => miles::seeds(),
                _ => seeds(),
            };
            for s in list {
                let t = make_torrent(&mut st.r, &mut st.hash_n, &s, now);
                if scenario != Scenario::Plain || t.t.kind == Kind::Intake {
                    st.torrents.push(t);
                }
            }
        }
        match scenario {
            Scenario::Lost => {
                st.link = Link::Waiting {
                    reason: NO_ADAPTER.into(),
                    adapter: DEMO_ADAPTER.into(),
                };
                st.lost_since = Some(now - 95);
            }
            Scenario::Starting => {
                st.link = Link::Starting {
                    reason: "Starting session…".into(),
                    adapter: DEMO_ADAPTER.into(),
                };
            }
            // Never there: no loss to tell of.
            Scenario::NoAdapter | Scenario::Plain => {
                st.link = Link::Waiting {
                    reason: NO_ADAPTER.into(),
                    adapter: DEMO_ADAPTER.into(),
                };
            }
            _ => {}
        }

        if scenario == Scenario::Troubles {
            troubles::set(&mut st);
        }

        // 30 minutes of history, with the adapter gone for 40 seconds 14 minutes ago. The
        // made-up past ends where the live numbers start, so the graph has no jump at "now".
        let running =
            |t: &MockTorrent| matches!(t.t.state, StateName::Seeding | StateName::Downloading);
        let up_now: f64 = st
            .torrents
            .iter()
            .map(|t| if running(t) { t.up_base } else { 0.0 })
            .sum();
        let down_now: f64 = st
            .torrents
            .iter()
            .map(|t| {
                if t.t.state == StateName::Downloading {
                    t.down_base
                } else {
                    0.0
                }
            })
            .sum();
        let fit = |a: Vec<f64>, target: f64| -> Vec<f64> {
            let tail = a[a.len() - 90..].iter().sum::<f64>() / 90.0;
            let tail = if tail == 0.0 { 1.0 } else { tail };
            a.into_iter().map(|v| v * target / tail).collect()
        };
        let mut up = fit(smooth(&mut st.r, SPAN, MB, 0.4), up_now);
        let down_raw: Vec<f64> = smooth(&mut st.r, SPAN, MB, 2.1)
            .into_iter()
            .enumerate()
            .map(|(i, v)| if i < 260 { v * 0.2 } else { v })
            .collect();
        let down = fit(down_raw, down_now);
        let lost_at = SPAN - 840;
        for v in &mut up[lost_at..lost_at + 40] {
            *v *= 0.08;
        }
        for (j, v) in up[lost_at + 40..lost_at + 70].iter_mut().enumerate() {
            *v *= 0.08 + (0.92 * j as f64) / 30.0;
        }
        if scenario == Scenario::Lost {
            for v in &mut up[SPAN - 95..] {
                *v *= 0.08;
            }
        }
        let mut disk = Vec::with_capacity(SPAN);
        for i in 0..SPAN {
            disk.push(if i < 3 {
                0.0
            } else {
                down[i - 3] * (0.9 + st.r.next() * 0.15)
            });
        }

        // Per torrent: shares of the total that follow their speeds.
        let up_sum = or_one(st.torrents.iter().map(|t| t.up_base).sum());
        let down_sum = or_one(st.torrents.iter().map(|t| t.down_base).sum());
        for t in &mut st.torrents {
            t.hist.up = up.iter().map(|v| v * t.up_base / up_sum).collect();
            t.hist.down = down.iter().map(|v| v * t.down_base / down_sum).collect();
            t.hist.peers = vec![t.t.peers_connected; up.len()];
        }
        // Air's part: what its torrents gave, nothing while the adapter was gone.
        let mut air_up: Vec<f64> = (0..SPAN)
            .map(|i| {
                st.torrents
                    .iter()
                    .filter(|t| t.t.kind == Kind::Air)
                    .map(|t| t.hist.up[i])
                    .sum()
            })
            .collect();
        air_up[lost_at..lost_at + 40].fill(0.0);
        if scenario == Scenario::Lost {
            air_up[SPAN - 95..].fill(0.0);
        }
        st.hist = HistF {
            end_unix: now,
            up,
            air_up,
            down,
            disk,
        };

        if !scenario.empty() {
            let find = |st: &State, prefix: &str| {
                st.torrents
                    .iter()
                    .find(|t| t.t.name.starts_with(prefix))
                    .map(|t| (t.t.info_hash.clone(), t.t.name.clone(), t.t.kind))
            };
            let ev = |st: &mut State,
                      ago: u64,
                      kind: EventKind,
                      text: &str,
                      t: Option<(String, String, Kind)>| {
                let scope = t.as_ref().map(|t| t.2).unwrap_or(Kind::Air);
                let (info_hash, name) = match t {
                    Some((h, n, _)) => (Some(h), Some(n)),
                    None => (None, None),
                };
                st.log.push(EngineEvent {
                    at_unix: now - ago,
                    kind,
                    info_hash,
                    name,
                    text: text.to_owned(),
                    scope: Some(scope),
                });
            };
            let t = find(&st, "Debian");
            ev(
                &mut st,
                1650,
                EventKind::FirstCopy,
                "Uploaded one full copy",
                t,
            );
            ev(&mut st, 840, EventKind::AdapterLost, NO_ADAPTER, None);
            ev(
                &mut st,
                800,
                EventKind::AdapterBack,
                "Adapter available again",
                None,
            );
            ev(&mut st, 799, EventKind::PortFallback, PORT_MOVED, None);
            // The torrent in error said so when its files were checked (the chart's ✕).
            let t = find(&st, "Shareware");
            ev(&mut st, 1080, EventKind::TorrentError, FILES_GONE, t);
            let t = find(&st, "MIT");
            ev(
                &mut st,
                420,
                EventKind::TrackerError,
                "bt.example.org · tracker timed out after 20 s",
                t,
            );
            let t = find(&st, "Godot");
            ev(
                &mut st,
                300,
                EventKind::DownloadDone,
                "Download complete",
                t,
            );
            let t = find(&st, "Big Buck");
            ev(
                &mut st,
                120,
                EventKind::RatioReached,
                "Ratio limit reached",
                t,
            );
            let t = find(&st, "Live recordings");
            ev(&mut st, 40, EventKind::CheckDone, "File check complete", t);
            // Copy milestones and spells of uploading, for the details' journal.
            let t = find(&st, "Blender");
            ev(&mut st, 86400 * 9 + 3000, EventKind::Copies, "2", t.clone());
            let spell = |bytes: f64, secs: u64, peers: u32| {
                UploadSpell {
                    bytes: bytes as u64,
                    secs,
                    peers,
                }
                .text()
            };
            ev(
                &mut st,
                86400 + 5400,
                EventKind::Upload,
                &spell(41.0 * GB, 6 * 3600 + 1320, 9),
                t.clone(),
            );
            ev(
                &mut st,
                86400 * 2 + 600,
                EventKind::Upload,
                &spell(18.6 * GB, 3 * 3600 + 600, 6),
                t,
            );
            let t = find(&st, "Ubuntu");
            ev(
                &mut st,
                86400 * 4 + 7200,
                EventKind::Copies,
                "10",
                t.clone(),
            );
            ev(
                &mut st,
                3 * 3600,
                EventKind::Upload,
                &spell(2.4 * GB, 2 * 3600 + 900, 4),
                t,
            );
            // For the marks of the longer charts: the downloads that finished days ago, and one
            // long loss of the adapter.
            for (name, ago) in [("Sintel", 3600 * 20), ("Big Buck", 3600 * 70)] {
                let t = find(&st, name);
                ev(&mut st, ago, EventKind::DownloadDone, "Download complete", t);
            }
            const LONG_AGO: u64 = 86400 * 5 + 7000;
            ev(&mut st, LONG_AGO, EventKind::AdapterLost, NO_ADAPTER, None);
            ev(&mut st, LONG_AGO - 1500, EventKind::AdapterBack, "Adapter available again", None);
            let t = find(&st, "Moby");
            ev(
                &mut st,
                1320,
                EventKind::Upload,
                &spell(37.0 * MB, 240, 1),
                t,
            );
            let t = find(&st, "Debian");
            ev(
                &mut st,
                86400 + 600,
                EventKind::Upload,
                &spell(3.1 * GB, 4 * 3600, 3),
                t,
            );
            if scenario == Scenario::Lost {
                ev(&mut st, 95, EventKind::AdapterLost, NO_ADAPTER, None);
            }
            if scenario == Scenario::Plain {
                st.log.retain(|e| e.scope != Some(Kind::Air));
            }
            if scenario == Scenario::Miles {
                miles::set(&mut st);
            }
            st.log.sort_by_key(|e| std::cmp::Reverse(e.at_unix));
        }

        // The last 365 days, with exactly 23 consecutive upload days in the demo. The details
        // (Air's part, the hours, the peers) have a generator of their own, so the totals stay
        // what they were before the details came.
        let local_now = chrono::Local::now();
        let today = local_now.date_naive();
        let mut daily_rng = Rng::new(17);
        let mut detail_rng = Rng::new(29);
        let first = match scenario {
            Scenario::FirstDay => 0,
            Scenario::Young => 11,
            // No history: the engine has noted today, and nothing moved yet.
            _ if scenario.empty() => 0,
            _ => 364,
        };
        for d in (0..=first).rev() {
            let date = today - chrono::Days::new(d);
            let wd = date.weekday().num_days_from_sunday();
            let weekend = wd == 0 || wd == 6;
            let varied = daily_rng.next();
            let off = scenario.empty()
                || (d >= 23 && d != 25 && ((d - 23).is_multiple_of(28) || varied < 0.15));
            let up = if off {
                0.
            } else if d == 0 {
                18.4
            } else if d == 25 {
                36.
            } else {
                (if weekend { 8. } else { 5. }) * (0.25 + varied * 1.5)
            };
            let down = if d == 0 && !off {
                18.7
            } else {
                up * (0.08 + daily_rng.next() * 0.30)
            };
            let peak = (!off)
                .then_some(date.and_hms_opt(if d == 0 { 0 } else { 21 }, 40, 0))
                .flatten()
                .and_then(|time| chrono::Local.from_local_datetime(&time).earliest())
                .map(|time| DayPeak {
                    bytes_per_sec: (if d == 7 { 18.3 } else { 3. + varied * 12. } * MB) as u64,
                    at_unix: (time.timestamp() as u64).min(st.now),
                    kind: if d == 7 || !d.is_multiple_of(3) {
                        Kind::Air
                    } else {
                        Kind::Intake
                    },
                });
            let (up, down) = ((up * GB) as u64, (down * GB) as u64);
            let hours_so_far = if d == 0 {
                chrono::Timelike::hour(&local_now) as usize + 1
            } else {
                24
            };
            let moved = up > 0 || down > 0;
            st.days.push(DayTotal {
                date: date.format("%Y-%m-%d").to_string(),
                up,
                down,
                peak,
                air: moved.then(|| bolttorrent_core::UpDown {
                    up: (up as f64 * (0.52 + detail_rng.next() * 0.3)) as u64,
                    down: 0,
                }),
                hours: moved.then(|| demo_hours(&mut detail_rng, up, down, weekend, hours_so_far)),
                peers_max: if !moved {
                    0
                } else if d == 5 {
                    187
                } else {
                    (24. + varied * 70. + detail_rng.next() * 30. + if weekend { 25. } else { 0. })
                        as u32
                },
            });
        }

        let t0 = unix_ms().saturating_sub(60_000);
        let dos = format!("Shareware games: {FILES_GONE}");
        let lines = [
            (
                LogLevel::Info,
                "bolttorrent_desktop",
                concat!(
                    "BoltTorrent ",
                    env!("CARGO_PKG_VERSION"),
                    ", data in C:\\Users\\you\\AppData\\Roaming\\bolttorrent"
                ),
            ),
            (
                LogLevel::Info,
                "bolttorrent_core::engine",
                "TorrentVPN adapter found: 10.8.0.6",
            ),
            (
                LogLevel::Info,
                "librqbit::session",
                "listening on 10.8.0.6:51413 (TCP)",
            ),
            (
                LogLevel::Warn,
                "bolttorrent_core::engine",
                "Air port 51413 is unavailable: Only one usage of each socket address \
                 (protocol/network address/port) is normally permitted. (os error 10048)",
            ),
            (
                LogLevel::Info,
                "librqbit::torrent_state",
                "Blender Open Movies 4K: fastresume check, 0 pieces to recheck",
            ),
            (
                LogLevel::Info,
                "tracker_comms",
                "tracker.opentrackr.org: 53 seeders, 2 leechers, next announce in 30 min",
            ),
            (
                LogLevel::Warn,
                "tracker_comms",
                "bt.example.org: tracker timed out after 20 s",
            ),
            (
                LogLevel::Info,
                "librqbit::session",
                "Banned peer 192.0.2.4: incoming connection refused",
            ),
            (
                LogLevel::Info,
                "librqbit::torrent_state::live",
                "Banned peer 198.51.100.17: not connecting to it",
            ),
            (LogLevel::Error, "bolttorrent_core::engine", &dos),
        ];
        for (i, (level, target, text)) in lines.into_iter().enumerate() {
            st.log_lines.push(LogLine {
                at_ms: t0 + i as u64 * 3500,
                level,
                target: target.into(),
                text: text.into(),
            });
        }
        if scenario == Scenario::Unwell {
            st.make_unwell();
        }
        st.make_trend();
        st
    }

    // ---- simulation -----------------------------------------------------------------------

    fn up(&self) -> bool {
        self.link.is_up()
    }

    /// Whether a torrent's session is running: Air needs the adapter, Intake only the regular
    /// network.
    fn live(&self, kind: Kind) -> bool {
        match kind {
            Kind::Air => self.up(),
            Kind::Intake => self.intake_link.is_up(),
        }
    }

    fn tick(&mut self) {
        self.now += 1;
        let now = self.now;
        let mut up_all = 0.0;
        let mut air_up = 0.0;
        let mut down_all = 0.0;
        let mut active = 0;
        let mut queue: Vec<usize> = (0..self.torrents.len())
            .filter(|&i| self.torrents[i].t.kind == Kind::Intake && !self.torrents[i].t.finished)
            .collect();
        queue.sort_by_key(|&i| self.torrents[i].t.queue_pos.unwrap_or(0));
        for i in queue {
            let t = &mut self.torrents[i];
            if t.t.pause_reason == Some(PauseReason::Manual) {
                continue;
            }
            if active < self.settings.max_active_downloads {
                if t.t.state == StateName::Queued {
                    t.t.state = StateName::Downloading;
                    t.t.pause_reason = None;
                    t.down_base = (1.0 + self.r.next() * 4.0) * MB;
                    t.t.peers_connected = 4 + self.r.below(10.0) as u32;
                }
                active += 1;
            } else if t.t.state == StateName::Downloading {
                t.t.state = StateName::Queued;
                t.t.pause_reason = Some(PauseReason::Queue);
            }
        }
        let quiet_cap = if self.settings.speed_mode == SpeedMode::Quiet {
            f64::from(self.settings.quiet_up_kib()) * 1024.0
        } else {
            f64::INFINITY
        };
        let up_wanted = or_one(
            self.torrents
                .iter()
                .filter(|t| matches!(t.t.state, StateName::Seeding | StateName::Downloading))
                .map(|t| t.up_base)
                .sum(),
        );
        let up_scale = (quiet_cap / up_wanted).min(1.0);
        let (air_on, intake_on) = (self.up(), self.intake_link.is_up());
        let mut pending: Vec<Pending> = Vec::new();

        for t in &mut self.torrents {
            let on = match t.t.kind {
                Kind::Air => air_on,
                Kind::Intake => intake_on,
            };
            let running = on && matches!(t.t.state, StateName::Seeding | StateName::Downloading);
            let drift = 0.85 + self.r.next() * 0.3;
            t.t.up_bps = if running {
                (t.up_base * drift * up_scale).floor() as u64
            } else {
                0
            };
            t.t.down_bps = if on && t.t.state == StateName::Downloading {
                (t.down_base * drift).floor() as u64
            } else {
                0
            };
            let mut note = |t: &Torrent, kind, text: &str| {
                pending.push(Pending {
                    kind,
                    text: text.to_owned(),
                    hash: t.info_hash.clone(),
                    name: t.name.clone(),
                    scope: t.kind,
                })
            };
            if t.t.state == StateName::Checking && on {
                let f = (t.t.check_fraction.unwrap_or(0.0) as f64 + 0.004).min(1.0);
                t.t.check_fraction = Some(f as f32);
                t.t.progress_bytes = (t.t.total_bytes as f64 * f).floor() as u64;
                if f >= 1.0 {
                    t.t.state = StateName::Seeding;
                    t.t.check_fraction = None;
                    t.up_base = 0.4 * MB;
                    note(&t.t, EventKind::CheckDone, "File check complete");
                }
            }
            t.t.uploaded_bytes += t.t.up_bps;
            if t.t.down_bps > 0 {
                let need = t.t.selected_bytes.saturating_sub(t.t.progress_bytes);
                let got = need.min(t.t.down_bps);
                t.t.progress_bytes += got;
                t.t.downloaded_bytes += got;
                t.t.eta_secs = Some(
                    (t.t.selected_bytes.saturating_sub(t.t.progress_bytes))
                        .div_ceil(t.t.down_bps.max(1)),
                );
                if t.t.progress_bytes >= t.t.selected_bytes {
                    t.t.finished = true;
                    t.t.finished_unix = Some(now);
                    t.t.queue_pos = None;
                    t.t.state = StateName::Seeding;
                    t.t.down_bps = 0;
                    t.t.eta_secs = None;
                    t.up_base = 0.3 * MB;
                    note(&t.t, EventKind::DownloadDone, "Download complete");
                }
            } else {
                t.t.eta_secs = None;
            }
            if t.t.kind == Kind::Intake
                && t.t.finished
                && t.t.state == StateName::Seeding
                && let Some(limit) = t.t.ratio_limit
                && t.t.uploaded_bytes as f64 >= limit as f64 * t.t.selected_bytes as f64
            {
                t.t.state = StateName::Done;
                t.t.pause_reason = Some(PauseReason::Ratio);
                note(&t.t, EventKind::RatioReached, "Ratio limit reached");
            }
            if t.t.kind == Kind::Air
                && t.t.first_copy_unix.is_none()
                && t.t.uploaded_bytes >= t.t.total_bytes
            {
                t.t.first_copy_unix = Some(now);
                t.t.copy_marks.push(CopyMark {
                    copies: 1,
                    at_unix: Some(now),
                });
                note(&t.t, EventKind::FirstCopy, "Uploaded one full copy");
            }
            // The next milestone, marked and told as the engine does.
            let last = t.t.copy_marks.last().map_or(0, |m| m.copies);
            if last > 0
                && let Some(next) = copy_milestones().find(|&m| m > last)
                && t.t.uploaded_bytes >= u64::from(next) * t.t.selected_bytes
            {
                t.t.copy_marks.push(CopyMark {
                    copies: next,
                    at_unix: Some(now),
                });
                note(&t.t, EventKind::Copies, &next.to_string());
            }
            t.t.peers = if running {
                peers_for(&mut self.r, t.t.peers_connected, t.t.up_bps as f64)
            } else {
                Vec::new()
            };
            for tr in &mut t.t.trackers {
                if let Some(n) = tr.next_announce_secs {
                    tr.next_announce_secs = Some(if n > 0 { n - 1 } else { 1800 });
                }
            }
            up_all += t.t.up_bps as f64;
            if t.t.kind == Kind::Air {
                air_up += t.t.up_bps as f64;
            }
            down_all += t.t.down_bps as f64;
            push_capped(&mut t.hist.up, t.t.up_bps as f64);
            push_capped(&mut t.hist.down, t.t.down_bps as f64);
            push_capped(
                &mut t.hist.peers,
                if running { t.t.peers_connected } else { 0 },
            );
        }
        for p in pending {
            self.event_raw(p.kind, &p.text, Some((p.hash, p.name)), Some(p.scope));
        }
        self.sess_up += up_all;
        self.sess_down += down_all;
        if self.r.next() < 0.35 {
            let (level, target, text) = LOGS[self.r.below(LOGS.len() as f64) as usize];
            self.add_log(level, target, text.to_owned());
        }
        let prev_down = self.hist.down.last().copied().unwrap_or(0.0);
        push_capped(&mut self.hist.up, up_all);
        push_capped(&mut self.hist.air_up, air_up);
        push_capped(&mut self.hist.down, down_all);
        let disk = (prev_down * (0.92 + self.r.next() * 0.1)).floor();
        push_capped(&mut self.hist.disk, disk);
        self.hist.end_unix = now;
        self.trend_tick();
        if let Some(today) = self.days.last_mut() {
            today.up += up_all as u64;
            today.down += down_all as u64;
            if let Some(air) = &mut today.air {
                air.up += air_up as u64;
            }
        }
        self.emit();
    }

    fn event_raw(
        &mut self,
        kind: EventKind,
        text: &str,
        torrent: Option<(String, String)>,
        scope: Option<Kind>,
    ) {
        let (info_hash, name) = match torrent {
            Some((h, n)) => (Some(h), Some(n)),
            None => (None, None),
        };
        self.log.insert(
            0,
            EngineEvent {
                at_unix: self.now,
                kind,
                info_hash,
                name,
                text: text.to_owned(),
                scope: Some(scope.unwrap_or(Kind::Air)),
            },
        );
        self.events_rev += 1;
    }

    fn event(&mut self, kind: EventKind, text: &str, hash: &str) {
        let t = self
            .torrents
            .iter()
            .find(|t| t.t.info_hash == hash)
            .map(|t| (t.t.info_hash.clone(), t.t.name.clone(), t.t.kind));
        match t {
            Some((h, n, k)) => self.event_raw(kind, text, Some((h, n)), Some(k)),
            None => self.event_raw(kind, text, None, None),
        }
    }

    fn snap(&self) -> Snapshot {
        let last = |a: &Vec<f64>| a.last().copied().unwrap_or(0.0) as u64;
        Snapshot {
            link: self.link.clone(),
            intake_link: self.intake_link.clone(),
            air_reach: self.air_reach(),
            torrents: self
                .torrents
                .iter()
                .map(|t| {
                    let mut s = t.t.clone();
                    if !self.live(s.kind)
                        && matches!(
                            s.state,
                            StateName::Seeding | StateName::Downloading | StateName::Checking
                        )
                    {
                        s.state = match s.kind {
                            Kind::Air => StateName::WaitingAdapter,
                            Kind::Intake => StateName::WaitingNetwork,
                        };
                    }
                    s
                })
                .collect(),
            up_bps: self.torrents.iter().map(|t| t.t.up_bps).sum(),
            down_bps: self.torrents.iter().map(|t| t.t.down_bps).sum(),
            notice: (self.up() && !self.opts.scenario.empty())
                .then(|| PORT_MOVED.to_owned()),
            settings: self.settings.clone(),
            sample: Some(Sample {
                at_unix: self.hist.end_unix,
                up: last(&self.hist.up),
                air_up: last(&self.hist.air_up),
                down: last(&self.hist.down),
                disk: last(&self.hist.disk),
            }),
            events_rev: self.events_rev,
        }
    }

    fn emit(&self) {
        #[cfg(test)]
        if self.quiet {
            return;
        }
        let _ = self
            .tx
            .try_send(BackendEvent::Snapshot(Arc::new(self.snap())));
    }

    fn add_log(&mut self, level: LogLevel, target: &str, text: String) {
        let line = LogLine {
            at_ms: unix_ms(),
            level,
            target: target.to_owned(),
            text,
        };
        self.log_lines.push(line.clone());
        if self.log_lines.len() > 2000 {
            self.log_lines.remove(0);
        }
        let _ = self.tx.try_send(BackendEvent::Log(vec![line]));
    }

    fn find(&mut self, h: &str) -> anyhow::Result<&mut MockTorrent> {
        self.torrents
            .iter_mut()
            .find(|t| t.t.info_hash == h)
            .ok_or_else(|| anyhow!("No such torrent"))
    }

    fn history(&self) -> History {
        let round = |a: &Vec<f64>| a.iter().map(|v| v.round() as u64).collect();
        History {
            end_unix: self.hist.end_unix,
            step: 1,
            secs: vec![1; self.hist.up.len()],
            up: round(&self.hist.up),
            air_up: round(&self.hist.air_up),
            down: round(&self.hist.down),
            disk: round(&self.hist.disk),
            ..History::default()
        }
    }

    fn window(&self, from: u64, to: u64) -> Vec<WindowShare> {
        let end = self.hist.end_unix as i64;
        let last = SPAN as i64 - 1;
        let a = (last - (end - from as i64)).max(0);
        let b = (last - (end - to as i64)).min(last);
        let mut out = Vec::new();
        for t in &self.torrents {
            let (mut up, mut down, mut peers) = (0.0, 0.0, 0);
            for i in a..=b {
                let i = i as usize;
                up += t.hist.up.get(i).copied().unwrap_or(0.0);
                down += t.hist.down.get(i).copied().unwrap_or(0.0);
                peers = peers.max(t.hist.peers.get(i).copied().unwrap_or(0));
            }
            if up + down > 0.0 {
                out.push(WindowShare {
                    info_hash: t.t.info_hash.clone(),
                    name: t.t.name.clone(),
                    air: t.t.kind == Kind::Air,
                    up: up as u64,
                    down: down as u64,
                    peers_max: peers,
                });
            }
        }
        out.sort_by_key(|x| std::cmp::Reverse(x.up + x.down));
        out
    }

    fn files(&mut self, h: &str) -> anyhow::Result<Vec<FileRow>> {
        let prio = self.prio.get(h).cloned().unwrap_or_default();
        let t = self.find(h)?;
        let share = if t.t.selected_bytes > 0 {
            t.t.progress_bytes as f64 / t.t.selected_bytes as f64
        } else {
            0.0
        };
        Ok(t.files
            .iter()
            .enumerate()
            .map(|(index, f)| {
                let index = index as u32;
                let included = t.only.as_ref().is_none_or(|o| o.contains(&index));
                let have = if !included {
                    0
                } else if t.t.finished || t.t.kind == Kind::Air {
                    f.length
                } else {
                    (f.length as f64 * (share * (0.6 + (index % 3) as f64 * 0.3)).min(1.0)).floor()
                        as u64
                };
                FileRow {
                    index,
                    path: f.path.clone(),
                    length: f.length,
                    have_bytes: have.min(f.length),
                    included,
                    priority: if included {
                        prio.get(&index).copied().unwrap_or(Priority::Normal)
                    } else {
                        Priority::Skip
                    },
                }
            })
            .collect())
    }

    fn haves(&mut self, h: &str) -> anyhow::Result<Haves> {
        let t = self.find(h)?;
        let pieces = t.pieces;
        let mut bits = vec![0u8; pieces.div_ceil(8) as usize];
        let share = if t.t.kind == Kind::Air || t.t.finished {
            1.0
        } else {
            t.t.progress_bytes as f64 / t.t.selected_bytes.max(1) as f64
        };
        let mut r = Rng::new(pieces);
        for i in 0..pieces {
            // Downloads fill in runs, not uniformly: more at the start, some islands later.
            let bias = 1.0 - i as f64 / pieces as f64;
            if r.next() < share * (0.55 + bias * 0.9) {
                bits[(i >> 3) as usize] |= 0x80 >> (i & 7);
            }
        }
        Ok(Haves { bits, pieces })
    }

    fn preview(&mut self, source: &Source, air_folder: Option<String>) -> Preview {
        let link = !matches!(source, Source::File(_));
        let key = source.key().to_owned();
        if !self.previews.contains_key(&key) {
            let base = if link {
                "Wikipedia — article dump, December 2026".to_owned()
            } else {
                let leaf = key.rsplit(['\\', '/']).next().unwrap_or("torrent");
                match leaf.len().checked_sub(8) {
                    Some(cut) if leaf[cut..].eq_ignore_ascii_case(".torrent") => {
                        leaf[..cut].to_owned()
                    }
                    _ => leaf.to_owned(),
                }
            };
            let content = if contains_any(&base, &["iso", "linux", "ubuntu", "fedora", "debian"]) {
                ContentHint::Disk
            } else if contains_any(&base, &["flac", "mp3", "музык", "audio"]) {
                ContentHint::Audio
            } else {
                ContentHint::Video
            };
            let size = if link {
                22.0
            } else {
                3.0 + self.r.next() * 18.0
            } * GB;
            let name: &'static str = Box::leak(base.into_boxed_str());
            let seed = Seed::new(name, Kind::Intake, size, content, 0.0);
            let t = make_torrent(&mut self.r, &mut self.hash_n, &seed, self.now);
            self.previews.insert(key.clone(), t);
        }
        let t = &self.previews[&key];
        let files: Vec<PreviewFile> = t
            .files
            .iter()
            .enumerate()
            .map(|(i, f)| PreviewFile {
                index: i as u32,
                path: f.path.clone(),
                length: f.length,
            })
            .collect();
        let air = air_folder.map(|folder| {
            let empty = contains_any(&folder, &["пуст", "empty"]);
            AirCheck {
                files_total: files.len() as u32,
                files_found: if empty { 0 } else { files.len() as u32 },
                missing: if empty {
                    files.iter().map(|f| f.path.join(std::path::MAIN_SEPARATOR_STR)).collect()
                } else {
                    Vec::new()
                },
                wrong_size: Vec::new(),
                folder,
            }
        });
        Preview {
            info_hash: t.t.info_hash.clone(),
            name: t.t.name.clone(),
            total_bytes: t.t.total_bytes,
            private: false,
            tracker_hosts: t.t.trackers.iter().map(|x| x.host.clone()).collect(),
            files,
            already: None,
            air,
            select_only: None,
            info_hash_v2: t.t.info_hash_v2.clone(),
        }
    }

    fn add(&mut self, req: AddRequest) -> anyhow::Result<String> {
        let key = req.source.key().to_owned();
        let Some(mut t) = self.previews.remove(&key) else {
            bail!("Preview the torrent first");
        };
        t.t.kind = req.kind;
        t.hist = Hist {
            up: vec![0.0; self.hist.up.len()],
            down: vec![0.0; self.hist.down.len()],
            peers: vec![0; self.hist.up.len()],
        };
        t.only = req.only_files.map(|o| o.into_iter().collect());
        t.t.selected_bytes = match &t.only {
            Some(only) => t
                .files
                .iter()
                .enumerate()
                .filter(|(i, _)| only.contains(&(*i as u32)))
                .map(|(_, f)| f.length)
                .sum(),
            None => t.t.total_bytes,
        };
        t.t.added_unix = self.now;
        if req.kind == Kind::Air {
            t.t.folder = req.folder;
            t.t.state = StateName::Checking;
            t.t.check_fraction = Some(0.0);
            t.t.progress_bytes = 0;
            t.t.ratio_limit = None;
            t.t.queue_pos = None;
        } else {
            let a = &self.settings.adding;
            t.t.auto_tmm = req.opts.auto_tmm.unwrap_or(a.auto_tmm);
            t.t.category = req.opts.category.clone();
            let base = match (&t.t.category, t.t.auto_tmm) {
                (Some(c), true) => self
                    .settings
                    .categories
                    .iter()
                    .find(|x| &x.name == c)
                    .and_then(|x| x.folder.clone())
                    .unwrap_or_else(|| req.folder.clone()),
                _ => req.folder.clone(),
            };
            t.t.folder = match req.opts.layout.unwrap_or(a.content_layout) {
                ContentLayout::NoSubfolder => base,
                _ => format!("{base}\\{}", t.t.name),
            };
            t.t.state = if req.start_paused {
                StateName::Paused
            } else {
                StateName::Queued
            };
            t.t.pause_reason = Some(if req.start_paused {
                PauseReason::Manual
            } else {
                PauseReason::Queue
            });
            t.t.ratio_limit = req.ratio_limit;
            if req
                .opts
                .add_to_top
                .unwrap_or(self.settings.adding.add_to_top)
            {
                for x in &mut self.torrents {
                    if let Some(q) = &mut x.t.queue_pos {
                        *q += 1;
                    }
                }
                t.t.queue_pos = Some(0);
            } else {
                t.t.queue_pos = Some(
                    self.torrents
                        .iter()
                        .filter_map(|x| x.t.queue_pos)
                        .max()
                        .map_or(0, |m| m + 1),
                );
            }
        }
        let hash = t.t.info_hash.clone();
        self.torrents.push(t);
        self.event(EventKind::Added, "Torrent added", &hash);
        self.emit();
        Ok(hash)
    }

    /// `Engine::set_paused_many` on the made-up list.
    fn set_paused_many(&mut self, hashes: &[String], paused: bool) -> Batch {
        let several = hashes.len() > 1;
        let some_held = self
            .torrents
            .iter()
            .any(|t| t.t.state == StateName::Paused && hashes.contains(&t.t.info_hash));
        let mut batch = Batch::default();
        for h in hashes {
            let done = self.find(h).is_ok_and(|t| t.t.state == StateName::Done);
            if several && done && (paused || some_held) {
                continue;
            }
            if done && !paused {
                batch.unlimited.push(h.clone());
            }
            match self.set_paused(h, paused) {
                Ok(()) => batch.done.push(h.clone()),
                Err(e) => batch.failed.push((h.clone(), format!("{e:#}"))),
            }
        }
        batch
    }

    /// `Engine::pause_all` on the made-up list.
    fn pause_all(&mut self, kind: Option<Kind>, paused: bool) -> Batch {
        use StateName::{Done, Error, Paused};
        let hashes = self
            .torrents
            .iter()
            .filter(|t| kind.is_none_or(|k| t.t.kind == k))
            .filter(|t| match paused {
                true => !matches!(t.t.state, Paused | Done | Error),
                false => t.t.state == Paused,
            })
            .map(|t| t.t.info_hash.clone());
        let hashes: Vec<String> = hashes.collect();
        self.set_paused_many(&hashes, paused)
    }

    /// One call after another on the made-up list, with the answer of a batch.
    fn each(
        &mut self,
        hashes: Vec<String>,
        mut act: impl FnMut(&mut Self, &str) -> anyhow::Result<()>,
    ) -> Batch {
        let mut batch = Batch::default();
        for h in hashes {
            match act(self, &h) {
                Ok(()) => batch.done.push(h),
                Err(e) => batch.failed.push((h, format!("{e:#}"))),
            }
        }
        batch
    }

    fn set_torrent_meta(&mut self, edit: TorrentMeta) -> anyhow::Result<()> {
        let t = self.find(&edit.hash)?;
        let name = edit.name.map(|n| n.trim().to_owned());
        t.t.display_name = name.filter(|n| !n.is_empty());
        t.t.name = t.t.display_name.clone().unwrap_or_else(|| t.t.original_name.clone());
        t.t.category = edit.category;
        t.t.tags = edit.tags;
        self.emit();
        Ok(())
    }

    fn set_paused(&mut self, h: &str, paused: bool) -> anyhow::Result<()> {
        let t = self.find(h)?;
        if !paused {
            t.t.error = None;
        }
        if paused {
            t.t.state = StateName::Paused;
            t.t.pause_reason = Some(PauseReason::Manual);
        } else if t.t.kind == Kind::Intake && !t.t.finished {
            t.t.state = StateName::Queued;
            t.t.pause_reason = Some(PauseReason::Queue);
        } else {
            if t.t.state == StateName::Done {
                t.t.ratio_limit = None;
            }
            t.t.state = StateName::Seeding;
            t.t.pause_reason = None;
            if t.up_base == 0.0 {
                t.up_base = 0.2 * MB;
            }
        }
        self.emit();
        Ok(())
    }

    fn recheck(&mut self, h: &str) -> anyhow::Result<()> {
        let t = self.find(h)?;
        t.t.state = StateName::Checking;
        t.t.check_fraction = Some(0.0);
        t.t.error = None;
        self.emit();
        Ok(())
    }

    fn remove(&mut self, h: &str, delete_files: bool) -> anyhow::Result<()> {
        let t = self.find(h)?;
        if delete_files && t.t.kind == Kind::Air {
            bail!("Files of Air torrents are never deleted");
        }
        let (hash, name, kind) = (t.t.info_hash.clone(), t.t.name.clone(), t.t.kind);
        self.torrents.retain(|x| x.t.info_hash != h);
        self.event_raw(
            EventKind::Removed,
            "Torrent removed",
            Some((hash, name)),
            Some(kind),
        );
        self.emit();
        Ok(())
    }

    fn set_files(&mut self, h: &str, files: Vec<u32>) -> anyhow::Result<()> {
        let t = self.find(h)?;
        let only: HashSet<u32> = files.into_iter().collect();
        t.t.selected_bytes = t
            .files
            .iter()
            .enumerate()
            .filter(|(i, _)| only.contains(&(*i as u32)))
            .map(|(_, f)| f.length)
            .sum();
        t.t.progress_bytes = t.t.progress_bytes.min(t.t.selected_bytes);
        t.only = Some(only);
        self.emit();
        Ok(())
    }

    fn move_in_queue(&mut self, h: &str, pos: u32) -> anyhow::Result<()> {
        self.find(h)?;
        let mut q: Vec<usize> = (0..self.torrents.len())
            .filter(|&i| self.torrents[i].t.kind == Kind::Intake && !self.torrents[i].t.finished)
            .collect();
        q.sort_by_key(|&i| self.torrents[i].t.queue_pos.unwrap_or(0));
        let me = self.torrents.iter().position(|t| t.t.info_hash == h);
        q.retain(|&i| Some(i) != me);
        if let Some(me) = me {
            q.insert((pos as usize).min(q.len()), me);
        }
        for (n, i) in q.into_iter().enumerate() {
            self.torrents[i].t.queue_pos = Some(n as u32);
        }
        self.tick();
        Ok(())
    }

    fn peers(&mut self, h: &str) -> anyhow::Result<Vec<PeerDetail>> {
        let app = self.app.clone();
        let dt = self.find(h)?;
        let files: Vec<String> = dt
            .files
            .iter()
            .filter_map(|f| f.path.last().cloned())
            .collect();
        let t = &dt.t;
        let seed = u32::from_str_radix(&t.info_hash[..6], 16).unwrap_or(0);
        let mut r = Rng::new(seed);
        let clients: [Option<&str>; 7] = [
            Some("qBittorrent 5.0.3"),
            Some("Transmission 4.0.6"),
            Some("µTorrent 3.6.0"),
            Some("libtorrent 2.0.10"),
            Some("Deluge 2.1.1"),
            Some("rqbit 9.1.0"),
            None,
        ];
        let live = t.peers_connected;
        let total = live + r.below(6.0) as u32 + if live > 0 { 2 } else { 0 };
        let share = if live > 0 { 1.0 / live as f64 } else { 0.0 };
        let mut extra_rng = Rng::new(seed ^ 0x5eed);
        let mut out = Vec::with_capacity(total as usize);
        for i in 0..total {
            let state = if i < live {
                "live"
            } else {
                ["connecting", "queued", "dead", "not_needed"][r.below(4.0) as usize]
            };
            let is_live = state == "live";
            let first = [185, 94, 46, 79, 213, 2][(i % 6) as usize];
            let (b, c, d, port) = (
                r.below(255.0),
                r.below(255.0),
                r.below(254.0) + 1.0,
                10000.0 + r.below(50000.0),
            );
            let client = if is_live {
                clients[r.below(clients.len() as f64) as usize].map(str::to_owned)
            } else {
                None
            };
            let conn_kind = is_live.then(|| if r.next() < 0.75 { "tcp" } else { "utp" }.to_owned());
            let encrypted = is_live && r.next() < 0.6;
            let progress = is_live.then(|| ((r.next() * 100.0).round() / 100.0) as f32);
            let downloaded = if is_live && t.kind == Kind::Intake {
                r.below(400.0 * MB) as u64
            } else {
                0
            };
            let uploaded = if is_live {
                r.below(900.0 * MB) as u64
            } else {
                0
            };
            let down_bps = if is_live {
                (t.down_bps as f64 * share * (0.6 + r.next() * 0.8)).floor() as u64
            } else {
                0
            };
            let up_bps = if is_live {
                (t.up_bps as f64 * share * (0.6 + r.next() * 0.8)).floor() as u64
            } else {
                0
            };
            // The qBittorrent columns from a stream of their own, so the old ones stay as they
            // were.
            let extra = demo_peer_extra(
                &mut extra_rng,
                t,
                &files,
                is_live,
                conn_kind.as_deref() == Some("utp"),
                encrypted,
                progress,
                uploaded,
                &format!("{first}.{b}.{c}.{d}"),
                &app,
            );
            out.push(PeerDetail {
                addr: format!("{first}.{b}.{c}.{d}:{port}"),
                client,
                conn_kind,
                state: state.to_owned(),
                progress,
                downloaded_bytes: downloaded,
                uploaded_bytes: uploaded,
                down_bps,
                up_bps,
                encrypted,
                flags: extra.flags,
                relevance: extra.relevance,
                files: extra.files,
                contribution: extra.contribution,
                country: extra.country,
                host: extra.host,
            });
        }
        // I2P peers on running downloads (`demo/i2p.rs`).
        i2p::add_peers(
            &mut out,
            seed,
            t.kind == Kind::Intake && live > 0,
            t.total_bytes,
        );
        Ok(out)
    }

    fn session_stats(&self) -> SessionStats {
        let live: u32 = self
            .torrents
            .iter()
            .filter(|t| self.live(t.t.kind))
            .map(|t| t.t.peers_connected)
            .sum();
        let s = &self.settings;
        SessionStats {
            uptime_secs: self.now - self.started + 7700,
            downloaded_bytes: self.sess_down as u64,
            uploaded_bytes: self.sess_up as u64,
            peers_live: live,
            peers_connecting: 4,
            peers_queued: 11,
            peers_seen: live + 63,
            peers_dead: 27,
            peers_not_needed: 5,
            tcp: ConnStat {
                attempts: 412,
                successes: 158,
                errors: 211,
            },
            utp: if s.utp || s.intake_utp {
                ConnStat {
                    attempts: 96,
                    successes: 41,
                    errors: 38,
                }
            } else {
                ConnStat::default()
            },
            blocked_incoming: 0,
            blocked_outgoing: 0,
            dht: (s.dht || s.intake_dht).then(|| DhtStats {
                nodes: if s.dht { 140 } else { 0 } + if s.intake_dht { 312 } else { 0 },
                outstanding_requests: 4,
            }),
            wasted_bytes: (self.sess_down * 0.0021) as u64,
            requests_answered: 48_211,
            request_latency_ms_total: 48_211 * 184,
            io_queued_jobs: 3,
            io_queued_bytes: 3 * 16 * 1024,
            io_started_jobs: 96_402,
            io_wait_us_total: 96_402 * 310,
            announces_in_flight: 2,
            all_time_up: (self.sess_up + 1873.4 * GB) as u64,
            all_time_down: (self.sess_down + 642.9 * GB) as u64,
        }
    }

    fn set_network(&mut self, kind: Kind, net: NetworkSettings) -> anyhow::Result<()> {
        let on_off = |b: bool| if b { "on" } else { "off" };
        if kind == Kind::Air {
            if net.lsd || net.upnp {
                bail!("LSD and UPnP are not available on Air: they would bypass the adapter");
            }
            self.settings.dht = net.dht;
            self.settings.utp = net.utp;
            self.add_log(
                LogLevel::Info,
                "bolttorrent_core::engine",
                format!(
                    "Air session restarted: DHT {}, uTP {}",
                    on_off(net.dht),
                    on_off(net.utp)
                ),
            );
        } else {
            self.settings.intake_dht = net.dht;
            self.settings.intake_utp = net.utp;
            self.settings.intake_lsd = net.lsd;
            self.settings.intake_upnp = net.upnp;
            self.add_log(
                LogLevel::Info,
                "bolttorrent_core::engine",
                format!(
                    "Download session restarted: DHT {}, uTP {}, LSD {}, UPnP {}",
                    on_off(net.dht),
                    on_off(net.utp),
                    on_off(net.lsd),
                    on_off(net.upnp)
                ),
            );
        }
        self.emit();
        Ok(())
    }

    fn create_finish(&mut self, req: &CreateRequest, total: u64) -> Created {
        self.creating = None;
        let name = req
            .name
            .clone()
            .filter(|n| !n.is_empty())
            .or_else(|| {
                req.path
                    .rsplit(['\\', '/'])
                    .find(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "release".to_owned());
        let info_hash = make_hash(&mut self.r, &mut self.hash_n);
        let piece = (8.0 * MB) as u64;
        let created = Created {
            info_hash: info_hash.clone(),
            name: name.clone(),
            total_bytes: total,
            piece_length: piece,
            pieces: total.div_ceil(piece) as u32,
            file: req.output.clone(),
            seed_error: None,
            // A pure v2 torrent's own hash is its v2 hash cut to 40 digits.
            info_hash_v2: (req.format != TorrentFormat::V1).then(|| {
                let more = make_hash(&mut self.r, &mut self.hash_n);
                if req.format == TorrentFormat::V2 {
                    format!("{info_hash}{}", &more[..24])
                } else {
                    format!("{more}{}", &info_hash[..24])
                }
            }),
        };
        if let Some(kind) = req.seed {
            let leaked: &'static str = Box::leak(name.into_boxed_str());
            let seed = Seed {
                state: Some(StateName::Checking),
                private: req.private,
                folder: req.path.clone(),
                // The files are all there: Air's "amount" is what it gave away, a download's
                // what it has.
                ..Seed::new(
                    leaked,
                    kind,
                    total as f64,
                    ContentHint::Video,
                    if kind == Kind::Air { 0.0 } else { 1.0 },
                )
            };
            let mut t = make_torrent(&mut self.r, &mut self.hash_n, &seed, self.now);
            t.t.info_hash = info_hash.clone();
            t.t.check_fraction = Some(0.0);
            t.t.folder = req.path.clone();
            (t.t.uploaded_bytes, t.t.downloaded_bytes, t.t.ratio_limit) = (0, 0, None);
            self.torrents.push(t);
            self.event(EventKind::Added, "Torrent added", &info_hash);
            self.emit();
        }
        created
    }

    fn trackers(&mut self, h: &str) -> anyhow::Result<Vec<TrackerRow>> {
        let extra = self.extra_trackers.get(h).cloned().unwrap_or_default();
        let t = self.find(h)?;
        let private = t.t.trackers.iter().any(|x| x.host.ends_with("example.org"));
        let base: Vec<String> =
            t.t.trackers
                .iter()
                .map(|x| {
                    if private {
                        format!("http://{}/ann?pk=••••••••", x.host)
                    } else {
                        format!("udp://{}:1337/announce", x.host)
                    }
                })
                .collect();
        let n = base.len();
        Ok(base
            .into_iter()
            .chain(extra)
            .enumerate()
            .map(|(index, url)| TrackerRow {
                id: address_id(&url),
                url,
                tier: if index < n { 0 } else { 1 },
            })
            .collect())
    }

    fn remove_tracker(&mut self, h: &str, id: u64) -> anyhow::Result<RemovedTracker> {
        let rows = self.trackers(h)?;
        let Some(at) = rows.iter().position(|r| r.id == id) else {
            bail!("This tracker is not on the list any more");
        };
        let url = rows[at].url.clone();
        let t = self.find(h)?;
        let n = t.t.trackers.len();
        if at < n {
            if t.t.kind == Kind::Air && n == 1 {
                bail!("This is the private torrent's only tracker; it can't be removed");
            }
            let gone = t.t.trackers.remove(at);
            self.gone_trackers.insert(url.clone(), gone);
        } else if let Some(extra) = self.extra_trackers.get_mut(h) {
            extra.remove(at - n);
        }
        self.emit();
        Ok(RemovedTracker {
            entry: bolttorrent_core::TrackerEntry {
                url,
                tier: rows[at].tier,
            },
            at,
        })
    }

    fn restore_tracker(&mut self, h: &str, r: RemovedTracker) -> anyhow::Result<()> {
        let gone = self.gone_trackers.remove(&r.entry.url);
        let t = self.find(h)?;
        let n = t.t.trackers.len();
        match gone {
            Some(tracker) => t.t.trackers.insert(r.at.min(n), tracker),
            None => {
                let extra = self.extra_trackers.entry(h.to_owned()).or_default();
                extra.insert(r.at.saturating_sub(n).min(extra.len()), r.entry.url);
            }
        }
        self.emit();
        Ok(())
    }

    fn magnet_link(&mut self, h: &str) -> anyhow::Result<String> {
        let rows = self.trackers(h)?;
        let t = self.find(h)?;
        let tr: String = rows
            .iter()
            .map(|x| format!("&tr={}", encode_uri_component(&x.url)))
            .collect();
        Ok(format!(
            "magnet:?xt=urn:btih:{}&dn={}{tr}",
            t.t.info_hash,
            encode_uri_component(&t.t.original_name)
        ))
    }

    fn fill_rss(&mut self) {
        if !self.rss_list.is_empty() {
            return;
        }
        let now = self.now;
        let at = |h: u64| now - h * 3600;
        let distros = [
            ("Fedora Workstation 43 Live x86_64", 2.4, 3),
            ("Debian 12.9 DVD amd64", 3.9, 11),
            ("Linux Mint 22.1 Cinnamon", 2.9, 20),
            ("Fedora Server 43 beta", 2.1, 30),
            ("openSUSE Tumbleweed 20261205", 4.3, 40),
        ];
        let films = [
            ("Night of the Living Dead (1968)", 1.3, 5),
            ("Nosferatu (1922), restored", 0.9, 26),
            ("Big Buck Bunny 4K", 0.8, 50),
        ];
        let series = [
            ("Open Movie S01E01 1080p WEB", 1.1, 100, true),
            ("Open Movie S01E02 1080p WEB", 1.2, 76, true),
            ("Open Movie S01E02 720p WEB", 0.7, 75, false),
            ("Open Movie S01E03 1080p WEB", 1.2, 8, false),
            ("Open Movie S01E03 1080p x265", 0.6, 7, false),
            ("Open Movie S01E04 1080p WEB", 1.3, 1, false),
        ];
        let mut list = Vec::new();
        for (i, (title, size, h)) in distros.into_iter().enumerate() {
            list.push(RssItem {
                id: format!("d{i}"),
                feed_id: "f1".into(),
                title: title.into(),
                link: format!("https://distrowatch.com/torrents/{i}.torrent"),
                size: Some((size * GB) as u64),
                pub_unix: Some(at(h)),
                downloaded: i == 0,
                info_url: Some(format!(
                    "https://distrowatch.com/table.php?distribution={i}"
                )),
                content_links: Vec::new(),
                page_link: false,
                read: i == 0 || h > 25,
            });
        }
        for (i, (title, size, h)) in films.into_iter().enumerate() {
            let hash = make_hash(&mut self.r, &mut self.hash_n);
            // the first film's feed names only its page; the torrent is in the article's text
            let magnet = format!(
                "magnet:?xt=urn:btih:{hash}&dn={}",
                encode_uri_component(title)
            );
            let page = format!("https://archive.org/details/film-{i}");
            list.push(RssItem {
                id: format!("a{i}"),
                feed_id: "f2".into(),
                title: title.into(),
                link: if i == 2 { page.clone() } else { magnet.clone() },
                size: Some((size * GB) as u64),
                pub_unix: Some(at(h)),
                downloaded: false,
                info_url: Some(page),
                content_links: if i == 0 {
                    vec![
                        magnet,
                        format!("https://archive.org/download/film-{i}/film-{i}_archive.torrent"),
                    ]
                } else {
                    Vec::new()
                },
                page_link: i == 2,
                read: i == 1,
            });
        }
        for (i, (title, size, h, done)) in series.into_iter().enumerate() {
            let hash = make_hash(&mut self.r, &mut self.hash_n);
            list.push(RssItem {
                id: format!("s{i}"),
                feed_id: "f3".into(),
                title: title.into(),
                link: format!(
                    "magnet:?xt=urn:btih:{hash}&dn={}",
                    encode_uri_component(title)
                ),
                size: Some((size * GB) as u64),
                pub_unix: Some(at(h)),
                downloaded: done,
                info_url: Some(format!("https://showrss.example/episode/{i}")),
                content_links: Vec::new(),
                page_link: false,
                read: done,
            });
        }
        self.rss_list = list;
        self.count_rss();
        for feed in &mut self.feeds {
            if feed.error.is_none() {
                feed.last_unix = Some(now - 600);
            } else {
                feed.last_unix = Some(now - 1500);
            }
        }
    }

    /// Each feed's item and unread counts from the list.
    fn count_rss(&mut self) {
        for feed in &mut self.feeds {
            let mine = self.rss_list.iter().filter(|x| x.feed_id == feed.id);
            let (mut n, mut unread) = (0u32, 0u32);
            for x in mine {
                n += 1;
                unread += u32::from(!x.read);
            }
            feed.items = n;
            feed.unread = unread;
        }
    }

    fn rss_changed(&self) {
        let _ = self.tx.try_send(BackendEvent::RssChanged);
    }

    /// The services' own rule preview over the demo's items.
    fn rss_test_rule(&mut self, rule: &RssRule) -> anyhow::Result<Vec<String>> {
        self.fill_rss();
        let items: Vec<bolttorrent_services::PreviewItem> = self
            .rss_list
            .iter()
            .map(|x| bolttorrent_services::PreviewItem {
                id: &x.id,
                feed_id: &x.feed_id,
                title: &x.title,
                when: x.pub_unix.unwrap_or(self.now),
            })
            .collect();
        bolttorrent_services::rule_preview(rule, &self.rss_options, &items)
    }

    fn search(&mut self, query: &str) -> SearchResponse {
        let q: Vec<String> = query
            .to_lowercase()
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let all = [
            ("Ubuntu 24.04.1 Desktop amd64", 6.1, 1890, 41),
            ("Ubuntu 24.10 Server amd64", 2.7, 640, 12),
            ("Fedora Workstation 43 Live x86_64", 2.4, 1204, 33),
            ("Debian 12.9 netinst amd64", 0.65, 402, 5),
            ("Arch Linux 2026.12.01 x86_64", 1.3, 958, 22),
            ("Big Buck Bunny 60fps 4K", 0.87, 311, 9),
            ("Sintel 4K", 4.4, 208, 6),
            ("Blender Open Movies collection", 64.0, 57, 14),
        ];
        let mut results: Vec<SearchResult> = Vec::new();
        let matching = all
            .into_iter()
            .filter(|(t, ..)| q.iter().all(|w| t.to_lowercase().contains(w.as_str())));
        for (i, (title, size, seeders, leechers)) in matching.enumerate() {
            let hash = make_hash(&mut self.r, &mut self.hash_n);
            results.push(SearchResult {
                title: title.into(),
                size: Some((size * GB) as u64),
                seeders: Some(seeders),
                leechers: Some(leechers),
                link: format!(
                    "magnet:?xt=urn:btih:{hash}&dn={}",
                    encode_uri_component(title)
                ),
                indexer: if i % 2 == 1 {
                    "Jackett · LinuxTracker"
                } else {
                    "Jackett · Internet Archive"
                }
                .into(),
                pub_unix: Some(self.now - (i as u64 + 1) * 86400 * 7),
                info_url: None,
                plugin: None,
            });
        }
        results.sort_by_key(|r| std::cmp::Reverse(r.seeders));
        SearchResponse {
            results,
            errors: match self.idx.get(1) {
                Some(second) => vec![IndexerError {
                    indexer: second.name.clone(),
                    error: "Timed out after 15 s".into(),
                }],
                None => Vec::new(),
            },
        }
    }

    fn toggle_adapter(&mut self) {
        if self.up() {
            self.link = Link::Waiting {
                reason: NO_ADAPTER.into(),
                adapter: DEMO_ADAPTER.into(),
            };
            self.lost_since = Some(self.now);
            self.event_raw(EventKind::AdapterLost, NO_ADAPTER, None, None);
        } else {
            self.link = Link::Up {
                adapter: "TorrentVPN".into(),
                address: "10.8.0.6".into(),
                listen_port: Some(51413),
            };
            self.lost_since = None;
            self.event_raw(
                EventKind::AdapterBack,
                "Adapter available again",
                None,
                None,
            );
        }
        self.emit();
    }
}

/// `addr` without its port and brackets: "[::1]:6881" → "::1", "1.2.3.4:5" → "1.2.3.4".
fn ip_of(addr: &str) -> String {
    let s = addr.strip_prefix('[').unwrap_or(addr);
    let s = match s.rfind(':') {
        Some(i) if i + 1 < s.len() && s[i + 1..].bytes().all(|b| b.is_ascii_digit()) => {
            s[..i].strip_suffix(']').unwrap_or(&s[..i])
        }
        _ => s,
    };
    s.strip_suffix(']').unwrap_or(s).to_owned()
}

/// `/^\[?[0-9a-f.:]+\]?:\d+$/i`: an address with a port.
fn is_peer_addr(s: &str) -> bool {
    let s = s.trim();
    let Some(i) = s.rfind(':') else { return false };
    let (host, port) = (&s[..i], &s[i + 1..]);
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let host = host.strip_prefix('[').unwrap_or(host);
    let host = host.strip_suffix(']').unwrap_or(host);
    !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b'.' || b == b':')
}

/// What `TrackerRow::id` holds: the address in a number.
fn address_id(url: &str) -> u64 {
    use std::hash::{DefaultHasher, Hash as _, Hasher as _};
    let mut h = DefaultHasher::new();
    url.hash(&mut h);
    h.finish()
}

fn host_of(url: &str) -> String {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    rest.split(['/', '?', '#'])
        .next()
        .unwrap_or(rest)
        .rsplit('@')
        .next()
        .unwrap_or_default()
        .split(':')
        .next()
        .unwrap_or_default()
        .to_owned()
}

// ---- the backend ----------------------------------------------------------------------------

// ---- achievements ---------------------------------------------------------------------------------

const DAY: u64 = 24 * 60 * 60;

impl State {
    /// The achievements of the demo: its own made-up numbers measured by the real rules, so the
    /// gallery shows a believable mix. All earned «in the past» and already greeted: the demo
    /// starts without toasts (`--toast achievement` shows them).
    fn achievements(&self) -> Vec<AwardState> {
        use bolttorrent_core::DailyArchive;
        use bolttorrent_services::{Book, Facts, Metric, Observed};

        let mut book = Book::default();
        for t in &self.torrents {
            let t = &t.t;
            book.track(
                Observed {
                    hash: &t.info_hash,
                    size: if t.selected_bytes > 0 {
                        t.selected_bytes
                    } else {
                        t.total_bytes
                    },
                    up: t.uploaded_bytes,
                    added: t.added_unix,
                    downloaded: t.kind == Kind::Intake && t.finished && t.downloaded_bytes > 0,
                    seeding: t.state == StateName::Seeding,
                    seeders: t.seeders,
                },
                0,
            );
        }
        let today = chrono::Local::now().date_naive();
        if !self.opts.scenario.empty() {
            // Three nights with upload, some weeks ago (the demo's days have no hours).
            for back in [44, 43, 12] {
                book.add_night(&(today - chrono::Days::new(back)).to_string());
            }
            // Downloads finished in the past and removed since.
            for i in 0..9 {
                book.note_done(&format!("demo-done-{i:02}-000000000"));
            }
        }

        let mut f = Facts::default();
        let mut totals = DailyArchive::default();
        for d in &self.days {
            totals.add_day(&d.date, d.up, d.down);
            if let Some(peak) = d.peak {
                f.raise(Metric::PeakSpeed, peak.bytes_per_sec);
            }
            if d.date.ends_with("-01-01") && d.up > 0 {
                f.set(Metric::NewYear, 1);
            }
        }
        f.set(Metric::Uploaded, totals.up);
        f.set(Metric::Downloaded, totals.down);
        f.set(Metric::Streak, totals.longest_upload_streak.into());
        if let Some(first) = totals
            .first_day
            .as_deref()
            .and_then(crate::format::parse_ymd)
        {
            f.set(Metric::Age, (today - first).num_days().max(0) as u64);
        }
        let snap = self.snap();
        f.set(
            Metric::Peers,
            snap.torrents
                .iter()
                .map(|t| u64::from(t.peers_connected))
                .sum(),
        );
        f.set(Metric::Incoming, snap.air_reach.incoming);
        if !self.opts.scenario.empty() {
            // A session that held 31 hours before this one.
            f.set(Metric::AirUptime, 31 * 3600);
            // A few of the secrets found.
            for m in [Metric::AllDay, Metric::FullMoon, Metric::Friday13] {
                f.set(m, 1);
            }
            f.set(Metric::DayDownloads, 4);
        }
        let feeds = u64::from(!self.feeds.is_empty());
        f.set(
            Metric::Rss,
            feeds + u64::from(feeds > 0 && !self.rules.is_empty()),
        );
        f.set(Metric::Indexers, self.idx.len() as u64);
        f.set(Metric::Schedule, u64::from(self.app.schedule.enabled));
        let labelled = snap
            .torrents
            .iter()
            .any(|t| t.category.is_some() || !t.tags.is_empty());
        f.set(Metric::Labels, u64::from(labelled));
        f.set(
            Metric::SuperSeeding,
            u64::from(snap.torrents.iter().any(|t| t.super_seeding)),
        );
        f.set(
            Metric::QuietMode,
            u64::from(self.settings.speed_mode == SpeedMode::Quiet),
        );
        let back = self
            .log
            .iter()
            .filter(|e| e.kind == EventKind::AdapterBack)
            .map(|e| e.at_unix)
            .min();
        f.set(Metric::AdapterBack, u64::from(back.is_some()));

        let now = self.now;
        // When each was earned: where the made-up days cross the line, else a spread over the year.
        let crossing = |target: u64, pick: fn(&DayTotal) -> u64| {
            let mut sum = 0u64;
            self.days.iter().find_map(|d| {
                sum += pick(d);
                (sum >= target)
                    .then(|| crate::format::parse_ymd(&d.date))
                    .flatten()
            })
        };
        let streak_day = |n: u64| {
            let mut a = DailyArchive::default();
            self.days.iter().find_map(|d| {
                a.add_day(&d.date, d.up, d.down);
                (u64::from(a.longest_upload_streak) >= n)
                    .then(|| crate::format::parse_ymd(&d.date))
                    .flatten()
            })
        };
        let at_noon = |date: chrono::NaiveDate| {
            date.and_hms_opt(12, 0, 0)
                .and_then(|t| chrono::Local.from_local_datetime(&t).earliest())
                .map(|t| t.timestamp() as u64)
        };
        let date_of = |a: Award| {
            let r = a.rule();
            let day = match r.metric {
                Metric::Uploaded => crossing(r.target, |d| d.up),
                Metric::Downloaded => crossing(r.target, |d| d.down),
                Metric::Streak => streak_day(r.target),
                _ => None,
            };
            // The last such day there was.
            let last = |fits: fn(chrono::NaiveDate) -> bool| {
                (today.iter_days().rev().skip(1).take(400)).find(|d| fits(*d))
            };
            let day = day.or_else(|| match a {
                Award::NewYear => last(|d| d.ordinal() == 1),
                Award::Friday13 => last(|d| d.day() == 13 && d.weekday() == chrono::Weekday::Fri),
                _ => None,
            });
            if let Some(at) = day.and_then(at_noon) {
                return Some(at);
            }
            if a == Award::Phoenix {
                return back;
            }
            let days_ago = match a {
                Award::FirstCopy => 352,
                Award::FirstDownload => 360,
                Award::FirstIncoming => 340,
                Award::Seeker => 300,
                Award::Feeds => 270,
                Award::Ratio2 => 230,
                Award::Order => 190,
                Award::Downloads10 => 150,
                Award::Crowd25 => 120,
                Award::Copies10 => 96,
                Award::Ratio5 => 70,
                Award::Rescuer => 58,
                Award::NightShift => 44,
                Award::AirDay => 30,
                Award::AllDay => 81,
                Award::FullMoon => 25,
                _ => 5 + (a as u64 * 37) % 200,
            };
            Some(now.saturating_sub(days_ago * DAY))
        };
        book.update(&f, now, true, date_of);
        let all: Vec<Award> = Award::all().collect();
        book.mark_seen(&all);
        book.states()
    }
}

pub struct DemoBackend {
    state: Arc<Mutex<State>>,
    rx: async_channel::Receiver<BackendEvent>,
    /// Intake's network extras with a made-up NAT-PMP and embedded tracker status.
    net: Arc<Mutex<NetExtrasView>>,
    /// Search plugins, their searches and the saved search tabs.
    plugins: Arc<Mutex<search_plugins::DemoPlugins>>,
    /// How many times the peers were asked for.
    #[cfg(test)]
    pub peers_asked: std::sync::atomic::AtomicUsize,
}

/// The extras as a fresh install has them, with the router answering NAT-PMP.
/// The demo's Web UI: on, on every address, without HTTPS (so Settings shows its warning).
fn demo_webui() -> &'static std::sync::Mutex<WebUiView> {
    static WEBUI: std::sync::OnceLock<std::sync::Mutex<WebUiView>> = std::sync::OnceLock::new();
    WEBUI.get_or_init(|| {
        let settings = WebUiSettings {
            enabled: true,
            ..WebUiSettings::default()
        };
        let status = WebUiStatus {
            listening: vec![
                std::net::SocketAddr::from(([0, 0, 0, 0], 8080)),
                std::net::SocketAddr::from(([0u16; 8], 8080)),
            ],
            ..WebUiStatus::default()
        };
        let choice = |address: &str, adapter: &str, air: bool| AddressChoice {
            address: address.to_owned(),
            adapter: adapter.to_owned(),
            air,
        };
        let addresses = vec![
            choice("*", "", false),
            choice("127.0.0.1", "Loopback", false),
            choice("::1", "Loopback", false),
            choice("192.168.1.34", "Ethernet", false),
            choice("10.8.0.2", "TorrentVPN", true),
        ];
        let mut view = WebUiView::new(settings, status, addresses);
        view.has_password = true;
        std::sync::Mutex::new(view)
    })
}

fn demo_net_extras() -> NetExtrasView {
    NetExtrasView {
        settings: NetExtras {
            add_trackers_enabled: true,
            add_trackers: "udp://tracker.opentrackr.org:1337/announce\nudp://open.demonii.com:1337/announce\n\nhttps://tracker.gbitt.info:443/announce".to_owned(),
            ..Default::default()
        },
        status: NetExtrasStatus {
            natpmp_external_ip: Some("203.0.113.24".to_owned()),
            natpmp_mapped: vec!["TCP 51413 → 51413".to_owned(), "UDP 51413 → 51413".to_owned()],
            ..Default::default()
        },
    }
}

/// What the demo's embedded tracker and tracker list say after a change of the settings.
fn demo_net_status(s: &NetExtras, mut status: NetExtrasStatus) -> NetExtrasStatus {
    if s.tracker_enabled {
        status.tracker_listening = Some(s.tracker_port);
        status.tracker_torrents = 2;
        status.tracker_peers = 5;
    } else {
        status.tracker_listening = None;
        (status.tracker_torrents, status.tracker_peers) = (0, 0);
    }
    if s.add_trackers_url_enabled && !s.add_trackers_url.is_empty() {
        status.url_trackers = 42;
        status.url_fetched_unix = Some(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        );
    } else {
        status.url_trackers = 0;
        status.url_fetched_unix = None;
    }
    let mut mapped = vec![
        "TCP 51413 → 51413".to_owned(),
        "UDP 51413 → 51413".to_owned(),
    ];
    if s.tracker_enabled && s.tracker_port_forwarding {
        mapped.push(format!("TCP {0} → {0}", s.tracker_port));
    }
    status.natpmp_mapped = mapped;
    status
}

impl DemoBackend {
    /// The demo engine with its one-second clock running on a thread of its own.
    pub fn start(opts: DemoOptions) -> Arc<Self> {
        let backend = Arc::new(Self::without_clock(opts));
        let weak: Weak<Mutex<State>> = Arc::downgrade(&backend.state);
        std::thread::Builder::new()
            .name("bolttorrent-demo".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                    let Some(state) = weak.upgrade() else { break };
                    state.lock().tick();
                }
            })
            .expect("could not start the demo clock");
        backend
    }

    /// The demo engine standing still; `tick` moves it by one second (tests).
    pub fn without_clock(opts: DemoOptions) -> Self {
        let (tx, rx) = async_channel::unbounded();
        DemoBackend {
            state: Arc::new(Mutex::new(State::new(opts, tx))),
            rx,
            net: Arc::new(Mutex::new(demo_net_extras())),
            plugins: Arc::new(Mutex::new(search_plugins::DemoPlugins::new())),
            #[cfg(test)]
            peers_asked: Default::default(),
        }
    }

    /// Gives the first download `files` files in folders of a hundred, and `peers` peers.
    /// Returns its hash.
    #[cfg(test)]
    pub fn big_torrent(&self, files: usize, peers: usize) -> String {
        let mut s = self.state.lock();
        let t = s
            .torrents
            .iter_mut()
            .find(|t| t.t.kind == Kind::Intake && t.t.state == StateName::Downloading)
            .expect("the demo downloads something");
        t.files = (0..files)
            .map(|i| MockFile {
                path: vec![
                    "Archive".into(),
                    format!("Folder {:03}", i / 100),
                    format!("Chapter {i:05} of the archive.txt"),
                ],
                length: 1000 + i as u64,
            })
            .collect();
        t.only = None;
        if peers > 0 {
            t.t.peers = (0..peers)
                .map(|i| Peer {
                    progress: Some(0.5),
                    up_bps: i as u64,
                })
                .collect();
            t.t.peers_connected = peers as u32;
        }
        t.t.info_hash.clone()
    }

    /// A .torrent of `files` files, a hundred in a folder, to open in the add dialog.
    #[cfg(test)]
    pub fn big_preview(&self, files: usize) -> Source {
        let source = Source::File("C:\\big.torrent".into());
        let mut s = self.state.lock();
        s.preview(&source, None);
        s.previews.get_mut(source.key()).expect("made just now").files = (0..files)
            .map(|i| MockFile {
                path: vec![
                    "Archive".into(),
                    format!("Folder {:03}", i / 100),
                    format!("Chapter {i:05} of the archive.txt"),
                ],
                length: 1000 + i as u64,
            })
            .collect();
        source
    }

    /// Fills the first feed with `n` articles, each a minute older than the one before.
    #[cfg(test)]
    pub fn big_feed(&self, n: usize) {
        let mut s = self.state.lock();
        s.fill_rss();
        let one = s.rss_list[1].clone();
        let newest = one.pub_unix.unwrap_or(0);
        s.rss_list = (0..n)
            .map(|i| RssItem {
                id: format!("big{i}"),
                title: format!("Article {i:05} of the feed, with a name of the usual length"),
                link: format!("https://example.org/{i}.torrent"),
                pub_unix: Some(newest - i as u64 * 60),
                ..one.clone()
            })
            .collect();
        s.count_rss();
    }

    /// One second of the simulation.
    #[cfg(test)]
    pub fn tick(&self) {
        self.state.lock().tick();
    }

    fn now<T: Send + 'static>(&self, f: impl FnOnce(&mut State) -> anyhow::Result<T>) -> Call<T> {
        #[cfg(test)]
        if let Some(why) = self.state.lock().refuse.take() {
            return ready(Err(anyhow!(why)));
        }
        ready(f(&mut self.state.lock()))
    }

    /// Holds the snapshots back (`true`), or lets them go and sends one.
    #[cfg(test)]
    pub fn hold_snapshots(&self, quiet: bool) {
        let mut s = self.state.lock();
        s.quiet = quiet;
        s.emit();
    }

    /// Changes the engine's settings behind the window's back.
    #[cfg(test)]
    pub fn edit_settings(&self, edit: impl FnOnce(&mut EngineSettings)) {
        let mut s = self.state.lock();
        edit(&mut s.settings);
        s.emit();
    }

    /// The next call fails with `why`.
    #[cfg(test)]
    pub fn refuse_next(&self, why: &str) {
        self.state.lock().refuse = Some(why.to_owned());
    }

    /// Answers after `ms`, like the mock's `await sleep(ms)` before its work.
    fn later<T: Send + 'static>(
        &self,
        ms: u64,
        f: impl FnOnce(&mut State) -> anyhow::Result<T> + Send + 'static,
    ) -> Call<T> {
        let state = self.state.clone();
        Box::pin(async move {
            Delay::new(Duration::from_millis(ms)).await;
            f(&mut state.lock())
        })
    }
}

impl Backend for DemoBackend {
    fn is_demo(&self) -> bool {
        true
    }

    fn update_view(&self) -> UpdateView {
        self.demo_update_view()
    }

    fn check_update(&self) -> Call<()> {
        self.demo_check_update()
    }

    fn download_update(&self) -> Call<()> {
        self.demo_download_update()
    }

    fn cancel_update(&self) -> Call<()> {
        self.demo_cancel_update()
    }

    fn install_update(&self, _minimized: bool) -> Call<()> {
        self.demo_install_update()
    }

    fn events(&self) -> async_channel::Receiver<BackendEvent> {
        self.rx.clone()
    }

    fn snapshot(&self) -> Call<Snapshot> {
        self.now(|s| Ok(s.snap()))
    }

    fn history(&self, span: ChartSpan) -> Call<History> {
        self.now(|s| {
            Ok(match span {
                ChartSpan::HalfHour => s.history(),
                long => s.long_history(long),
            })
        })
    }

    fn window(&self, span: ChartSpan, from_unix: u64, to_unix: u64) -> Call<Vec<WindowShare>> {
        self.now(|s| {
            Ok(match span {
                ChartSpan::HalfHour => s.window(from_unix, to_unix),
                long => s.long_window(long, from_unix, to_unix),
            })
        })
    }

    fn upload_days(&self, hash: &str) -> Call<UploadDays> {
        self.now(|s| Ok(s.upload_days(hash)))
    }

    fn engine_events(&self) -> Call<Vec<EngineEvent>> {
        self.now(|s| Ok(s.log.clone()))
    }

    fn daily(&self) -> Call<DailyHistory> {
        self.now(|s| {
            Ok(DailyHistory {
                days: s.days.clone(),
                archive: Default::default(),
            })
        })
    }

    fn files(&self, hash: &str) -> Call<Vec<FileRow>> {
        self.now(|s| s.files(hash))
    }

    fn haves(&self, hash: &str) -> Call<Haves> {
        self.now(|s| s.haves(hash))
    }

    fn minutes(&self, hash: &str) -> Call<Vec<u64>> {
        self.now(|s| {
            let t = s.find(hash)?;
            // The torrent's half hour of seconds, summed by the minute.
            let up = &t.hist.up;
            let start = up.len().saturating_sub(30 * 60);
            let mut out = vec![0u64; 30];
            for (i, v) in up[start..].iter().enumerate() {
                let k = (i + 30 * 60 - (up.len() - start)) / 60;
                out[k.min(29)] += *v as u64;
            }
            Ok(out)
        })
    }

    fn preview(&self, source: Source, air_folder: Option<String>, _kind: Kind) -> Call<Preview> {
        // Links are always resolved for Intake, which lives on the regular network.
        let ms = if matches!(source, Source::File(_)) {
            250
        } else {
            1400
        };
        self.later(ms, move |s| {
            // A link nobody has the files of.
            anyhow::ensure!(
                !source.key().contains("dn=nobody"),
                "Could not fetch magnet metadata within 60 seconds"
            );
            Ok(s.preview(&source, air_folder))
        })
    }

    fn add(&self, req: AddRequest) -> Call<String> {
        self.later(200, move |s| {
            let link = req.source.key().to_owned();
            let hash = s.add(req)?;
            // As the services do: an article taken by hand is downloaded too.
            if let Some(x) = s.rss_list.iter_mut().find(|x| x.link == link) {
                (x.downloaded, x.read) = (true, true);
                s.rss_changed();
            }
            Ok(hash)
        })
    }

    fn set_paused(&self, hashes: Vec<String>, paused: bool) -> Call<Batch> {
        self.now(|s| Ok(s.set_paused_many(&hashes, paused)))
    }

    fn pause_all(&self, kind: Option<Kind>, paused: bool) -> Call<Batch> {
        self.now(|s| Ok(s.pause_all(kind, paused)))
    }

    fn recheck(&self, hash: &str) -> Call<()> {
        self.now(|s| s.recheck(hash))
    }

    fn recheck_many(&self, hashes: Vec<String>) -> Call<Batch> {
        self.now(|s| Ok(s.each(hashes, |s, h| s.recheck(h))))
    }

    fn remove_many(&self, hashes: Vec<String>, delete_files: bool) -> Call<Batch> {
        self.now(|s| Ok(s.each(hashes, |s, h| s.remove(h, delete_files))))
    }

    fn set_files(&self, hash: &str, files: Vec<u32>) -> Call<()> {
        self.now(|s| s.set_files(hash, files))
    }

    fn move_in_queue(&self, hash: &str, pos: u32) -> Call<()> {
        self.now(|s| s.move_in_queue(hash, pos))
    }

    fn set_ratio(&self, hash: &str, ratio: Option<f32>) -> Call<()> {
        self.now(|s| {
            let t = &mut s.find(hash)?.t;
            t.ratio_limit = ratio;
            t.share.ratio = limits::own_or_none(ratio);
            s.emit();
            Ok(())
        })
    }

    fn set_speed_mode(&self, mode: SpeedMode) -> Call<()> {
        self.now(|s| {
            s.settings.speed_mode = mode;
            s.emit();
            Ok(())
        })
    }

    fn set_max_active(&self, n: u32) -> Call<()> {
        self.now(|s| {
            s.settings.max_active_downloads = n.clamp(1, 10);
            s.emit();
            Ok(())
        })
    }

    fn set_default_ratio(&self, ratio: Option<f32>) -> Call<()> {
        self.now(|s| {
            s.settings.default_ratio_limit = ratio;
            s.resolve_shares();
            s.emit();
            Ok(())
        })
    }

    fn peers(&self, hash: &str) -> Call<Vec<PeerDetail>> {
        #[cfg(test)]
        self.peers_asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.now(|s| s.peers(hash))
    }

    fn session_stats(&self) -> Call<SessionStats> {
        self.now(|s| Ok(s.session_stats()))
    }

    fn set_limits(&self, upload_kib: Option<u32>, download_kib: Option<u32>) -> Call<()> {
        self.now(|s| {
            s.settings.upload_limit_kib = upload_kib;
            s.settings.download_limit_kib = download_kib;
            s.emit();
            Ok(())
        })
    }

    fn set_normal_limits(&self, upload_kib: Option<u32>, download_kib: Option<u32>) -> Call<()> {
        self.now(|s| {
            s.settings.set_normal_limits(upload_kib, download_kib);
            s.emit();
            Ok(())
        })
    }

    fn set_network(&self, kind: Kind, net: NetworkSettings) -> Call<()> {
        self.now(|s| s.set_network(kind, net))
    }

    fn add_peers(&self, _hash: &str, peers: Vec<String>) -> Call<u32> {
        ready(Ok(peers.iter().filter(|p| is_peer_addr(p)).count() as u32))
    }

    fn save_torrent(&self, _hash: &str, _to: String) -> Call<()> {
        ready(Ok(()))
    }

    fn save_cached_torrent(&self, _info_hash: &str, _to: String) -> Call<()> {
        ready(Ok(()))
    }

    fn create_torrent(&self, req: CreateRequest) -> Call<Created> {
        let state = self.state.clone();
        Box::pin(async move {
            let total = (23.4 * GB) as u64;
            state.lock().creating = Some((0, total));
            for i in 1..=25u64 {
                Delay::new(Duration::from_millis(100)).await;
                let mut s = state.lock();
                if std::mem::take(&mut s.create_cancelled) {
                    s.creating = None;
                    anyhow::bail!("Torrent creation cancelled");
                }
                s.creating = Some((total * i / 25, total));
            }
            Ok(state.lock().create_finish(&req, total))
        })
    }

    fn create_progress(&self) -> Call<Option<(u64, u64)>> {
        self.now(|s| Ok(s.creating))
    }

    fn cancel_create(&self) -> Call<()> {
        self.now(|s| {
            s.create_cancelled = s.creating.is_some();
            Ok(())
        })
    }

    fn open_in_player(&self, _hash: &str, _file_index: Option<u32>) -> Call<()> {
        ready(Ok(()))
    }

    fn logs(&self) -> Call<Vec<LogLine>> {
        self.now(|s| Ok(s.log_lines.clone()))
    }

    fn app_settings(&self) -> Call<AppSettings> {
        self.now(|s| Ok(s.app.clone()))
    }

    fn set_app_settings(&self, settings: AppSettings) -> Call<()> {
        self.now(|s| {
            s.app = AppSettings {
                disk_guard_min_gb: settings.disk_guard_min_gb.max(1),
                ..settings
            };
            Ok(())
        })
    }

    fn free_space(&self, path: &str) -> Call<Option<u64>> {
        let c = path.len() >= 2 && path[..2].eq_ignore_ascii_case("c:");
        let full = self
            .now(|s| Ok(s.opts.scenario == Scenario::Troubles))
            .now_or_never_result()
            .unwrap_or(false);
        ready(Ok(Some(if full && !c {
            (0.3 * GB) as u64
        } else if c {
            (38.0 * GB) as u64
        } else {
            (412.0 * GB) as u64
        })))
    }

    fn reveal(&self, _path: &str) -> Call<()> {
        ready(Ok(()))
    }

    fn cancel_after_done(&self) -> Call<()> {
        ready(Ok(()))
    }

    fn set_torrent_limits(
        &self,
        hash: &str,
        up_kib: Option<u32>,
        down_kib: Option<u32>,
        peer_limit: Option<u32>,
    ) -> Call<()> {
        self.now(|s| {
            let t = s.find(hash)?;
            t.t.up_limit_kib = up_kib;
            t.t.down_limit_kib = down_kib;
            t.t.peer_limit = peer_limit;
            s.emit();
            Ok(())
        })
    }

    fn set_file_priority(&self, hash: &str, indices: Vec<u32>, priority: Priority) -> Call<()> {
        self.now(|s| {
            let n = s.find(hash)?.files.len() as u32;
            let m = s.prio.entry(hash.to_owned()).or_default();
            for i in indices {
                m.insert(i, priority);
            }
            let keep: Vec<u32> = (0..n)
                .filter(|i| m.get(i).copied().unwrap_or(Priority::Normal) != Priority::Skip)
                .collect();
            s.set_files(hash, keep)
        })
    }

    fn trackers(&self, hash: &str) -> Call<Vec<TrackerRow>> {
        self.now(|s| s.trackers(hash))
    }

    fn add_trackers(&self, hash: &str, urls: Vec<String>) -> Call<()> {
        self.now(|s| {
            let name = s.find(hash)?.t.name.clone();
            let scheme_ok = |u: &str| {
                let l = u.to_lowercase();
                ["http://", "https://", "udp://"]
                    .iter()
                    .any(|p| l.starts_with(p))
            };
            if let Some(bad) = urls.iter().find(|u| !scheme_ok(u)) {
                bail!("Not a tracker address: {bad}. Use http://, https:// or udp://");
            }
            let n = urls.len();
            s.extra_trackers
                .entry(hash.to_owned())
                .or_default()
                .extend(urls);
            s.add_log(
                LogLevel::Info,
                "bolttorrent_core::engine",
                format!("{name}: {n} tracker(s) added"),
            );
            Ok(())
        })
    }

    fn remove_tracker(&self, hash: &str, id: u64) -> Call<RemovedTracker> {
        self.now(|s| s.remove_tracker(hash, id))
    }

    fn restore_tracker(&self, hash: &str, tracker: RemovedTracker) -> Call<()> {
        self.now(|s| s.restore_tracker(hash, tracker))
    }

    fn reannounce(&self, hash: &str) -> Call<()> {
        self.now(|s| {
            let t = s.find(hash)?;
            for tr in &mut t.t.trackers {
                tr.next_announce_secs = Some(1);
            }
            let name = t.t.name.clone();
            s.add_log(
                LogLevel::Info,
                "tracker_comms",
                format!("{name}: announcing now"),
            );
            s.emit();
            Ok(())
        })
    }

    fn move_storage(&self, hash: &str, folder: String) -> Call<()> {
        let before = match self
            .now(|s| {
                let t = &mut s.find(hash)?.t;
                if t.kind == Kind::Air {
                    bail!("Air's files are never moved: they are seeded where they are");
                }
                let before = t.state;
                t.state = StateName::Moving;
                t.check_fraction = Some(0.43);
                s.emit();
                Ok(before)
            })
            .now_or_never_result()
        {
            Ok(before) => before,
            Err(e) => return ready(Err(e)),
        };
        let hash = hash.to_owned();
        self.later(900, move |s| {
            let t = s.find(&hash)?;
            t.t.folder = format!("{folder}\\{}", t.t.original_name);
            (t.t.state, t.t.check_fraction) = (before, None);
            // It stood on a full disk: from the new place it goes on.
            if t.t.state == StateName::Error {
                t.t.state = StateName::Downloading;
                t.t.error = None;
            }
            let name = t.t.name.clone();
            s.add_log(
                LogLevel::Info,
                "bolttorrent_core::engine",
                format!("{name}: moved to {folder}"),
            );
            s.emit();
            Ok(())
        })
    }

    fn relocate(&self, hash: &str, folder: String) -> Call<()> {
        self.now(|s| {
            let t = s.find(hash)?;
            if t.t.kind != Kind::Air {
                bail!("A download's files are moved with \"Move files\", which carries them over");
            }
            let folder = folder.trim_end_matches(['\\', '/']).to_owned();
            if folder.is_empty() {
                bail!("Choose the folder that holds the files");
            }
            if folder.eq_ignore_ascii_case(t.t.folder.trim_end_matches(['\\', '/'])) {
                bail!("Air already seeds it from {folder}");
            }
            // As after an add: the pieces are verified again from the new place.
            t.t.folder = folder.clone();
            t.t.state = StateName::Checking;
            t.t.check_fraction = Some(0.0);
            t.t.progress_bytes = 0;
            let name = t.t.name.clone();
            s.add_log(
                LogLevel::Info,
                "bolttorrent_core::engine",
                format!("{name}: seeding from {folder}"),
            );
            s.emit();
            Ok(())
        })
    }

    fn set_forced(&self, hash: &str, forced: bool) -> Call<()> {
        self.now(|s| {
            let t = s.find(hash)?;
            t.t.forced = forced;
            if forced && matches!(t.t.state, StateName::Queued | StateName::Paused) {
                t.t.state = if t.t.finished {
                    StateName::Seeding
                } else {
                    StateName::Downloading
                };
                t.t.pause_reason = None;
            }
            s.emit();
            Ok(())
        })
    }

    fn set_torrent_meta(
        &self,
        hash: &str,
        name: Option<String>,
        category: Option<String>,
        tags: Vec<String>,
    ) -> Call<()> {
        let edit = TorrentMeta {
            hash: hash.to_owned(),
            name,
            category,
            tags,
        };
        self.now(|s| s.set_torrent_meta(edit))
    }

    fn set_torrents_meta(&self, edits: Vec<TorrentMeta>) -> Call<Batch> {
        self.now(|s| {
            let mut batch = Batch::default();
            for edit in edits {
                let hash = edit.hash.clone();
                match s.set_torrent_meta(edit) {
                    Ok(()) => batch.done.push(hash),
                    Err(e) => batch.failed.push((hash, format!("{e:#}"))),
                }
            }
            Ok(batch)
        })
    }

    fn torrent_info(&self, hash: &str) -> Call<TorrentInfo> {
        self.now(|s| {
            let t = s.find(hash)?;
            let private = t.t.trackers.iter().any(|x| x.host.ends_with("example.org"));
            Ok(TorrentInfo {
                comment: private
                    .then(|| "https://bt.example.org/forum/viewtopic.php?t=6512340".to_owned()),
                created_by: Some(
                    if private {
                        "uTorrent/3.6"
                    } else {
                        "mktorrent 1.1"
                    }
                    .into(),
                ),
                info_hash_v2: t.t.info_hash_v2.clone(),
                creation_unix: Some(t.t.added_unix.saturating_sub(86400 * 3)),
                piece_length: if t.t.total_bytes as f64 > 8.0 * GB {
                    (16.0 * MB) as u64
                } else {
                    (4.0 * MB) as u64
                },
                pieces: t.pieces,
                private,
            })
        })
    }

    fn magnet_link(&self, hash: &str) -> Call<String> {
        self.now(|s| s.magnet_link(hash))
    }

    fn set_engine_options(&self, o: EngineOptions) -> Call<()> {
        self.now(|s| {
            let x = &mut s.settings;
            x.peer_limit_global = o.peer_limit_global;
            x.peer_limit_default = o.peer_limit_default;
            x.max_active_seeds = o.max_active_seeds;
            x.default_seed_time_mins = o.default_seed_time_mins;
            x.move_completed_to = o.move_completed_to;
            x.blocklist_count = if o.blocklist.is_some() { 312_406 } else { 0 };
            x.blocklist = o.blocklist;
            x.intake_proxy = o.intake_proxy;
            s.resolve_shares();
            s.emit();
            Ok(())
        })
    }

    fn set_categories(&self, categories: Vec<Category>) -> Call<()> {
        self.restore_categories(categories, Vec::new())
    }

    fn rename_category(&self, from: &str, to: &str) -> Call<()> {
        use bolttorrent_core::adding::rename_in;
        self.now(|s| {
            for c in &mut s.settings.categories {
                rename_in(&mut c.name, from, to);
            }
            for w in &mut s.settings.adding.watch {
                if let Some(c) = &mut w.category {
                    rename_in(c, from, to);
                }
            }
            for t in &mut s.torrents {
                if let Some(c) = &mut t.t.category {
                    rename_in(c, from, to);
                }
            }
            s.emit();
            Ok(())
        })
    }

    fn restore_categories(&self, categories: Vec<Category>, filed: Vec<Filed>) -> Call<()> {
        self.now(|s| {
            for t in &mut s.torrents {
                if let Some(f) = filed.iter().find(|f| f.info_hash == t.t.info_hash)
                    && t.t.category.as_ref().is_none_or(|c| *c == f.category)
                {
                    t.t.category = Some(f.category.clone());
                    t.t.auto_tmm |= f.auto_tmm;
                }
                if t.t.category.as_ref().is_some_and(|c| !categories.iter().any(|x| x.name == *c)) {
                    t.t.category = None;
                }
            }
            s.settings.categories = categories;
            s.emit();
            Ok(())
        })
    }

    fn ban_peer(&self, addr: &str) -> Call<()> {
        self.now(|s| {
            // A range or CIDR as the engine keeps it; a peer's address as before.
            let ip = match BanRule::parse(addr) {
                Ok(rule @ BanRule::Range(..)) => rule.to_text(),
                _ => ip_of(addr),
            };
            if !s.settings.banned.contains(&ip) {
                s.settings.banned.push(ip);
            }
            s.emit();
            Ok(())
        })
    }

    fn set_encryption(&self, kind: Kind, mode: Encryption) -> Call<()> {
        self.now(|s| {
            match kind {
                Kind::Air => s.settings.air_encryption = mode,
                Kind::Intake => s.settings.intake_encryption = mode,
            }
            let word = match mode {
                Encryption::Prefer => "prefer",
                Encryption::Require => "require",
                Encryption::Allow => "allow",
                Encryption::Off => "off",
            };
            let tab = if kind == Kind::Air { "Air" } else { "Download" };
            s.add_log(
                LogLevel::Info,
                "bolttorrent_core::engine",
                format!("{tab} session restarted: encryption {word}"),
            );
            s.emit();
            Ok(())
        })
    }

    fn set_super_seeding(&self, hash: &str, on: bool) -> Call<()> {
        self.now(|s| {
            let t = s.find(hash)?;
            if !(t.t.kind == Kind::Air || t.t.finished) {
                bail!("Super seeding is for torrents you have complete");
            }
            t.t.super_seeding = on;
            s.emit();
            Ok(())
        })
    }

    fn set_ports(&self, air: Option<u16>, intake: Option<u16>) -> Call<()> {
        self.now(|s| {
            if [air, intake].into_iter().flatten().any(|p| p < 1024) {
                bail!("A port is a number from 1024 to 65535");
            }
            let mut pick = || 49152 + s.r.below(16000.0) as u16;
            let air = air.unwrap_or_else(&mut pick);
            let intake = intake.unwrap_or_else(&mut pick);
            if s.settings.air_port != Some(air) {
                s.settings.air_port_lost = None;
            }
            if s.settings.intake_port != Some(intake) {
                s.settings.intake_port_lost = None;
            }
            s.settings.air_port = Some(air);
            s.settings.intake_port = Some(intake);
            if let Link::Up { listen_port, .. } = &mut s.link {
                *listen_port = Some(air);
            }
            s.intake_link = IntakeLink::Up {
                listen_port: Some(intake),
            };
            s.emit();
            Ok(())
        })
    }

    fn adapters(&self) -> Call<Vec<AdapterInfo>> {
        self.now(|s| {
            let air = s.link.adapter().to_owned();
            // While Air waits for it, the computer has no such adapter.
            let there = s.link.is_up() || air != DEMO_ADAPTER;
            Ok(demo_adapters()
                .into_iter()
                .filter(|a| there || a.name != DEMO_ADAPTER)
                .map(|a| AdapterInfo {
                    air: a.name == air,
                    ..a
                })
                .collect())
        })
    }

    fn set_air_adapter(&self, name: Option<String>) -> Call<()> {
        self.now(|s| {
            let wanted = name.clone().unwrap_or_else(|| DEMO_ADAPTER.into());
            if s.settings.intake_adapter.as_ref() == Some(&wanted) {
                bail!("Downloads use this adapter: choose another one for them first");
            }
            s.settings.air_adapter = name;
            let found = demo_adapters().into_iter().find(|a| a.name == wanted);
            s.link = match found.and_then(|a| a.ipv4) {
                Some(address) => Link::Up {
                    adapter: wanted,
                    address,
                    listen_port: s.settings.air_port,
                },
                None => Link::Waiting {
                    reason: format!("Adapter \"{wanted}\" is down"),
                    adapter: wanted,
                },
            };
            s.emit();
            Ok(())
        })
    }

    fn qb_look(&self) -> Call<QbLook> {
        self.now(|s| {
            Ok(QbLook {
                total: DEMO_QB,
                fresh: if s.qb_imported { 0 } else { DEMO_QB },
                ..QbLook::default()
            })
        })
    }

    fn qb_progress(&self) -> Option<(usize, usize)> {
        self.state.lock().qb_at.map(|i| (i, DEMO_QB))
    }

    fn qb_import(&self, _stopped: bool) -> Call<QbImported> {
        self.state.lock().qb_at = Some(DEMO_QB / 3);
        self.later(900, |s| {
            s.qb_at = None;
            s.qb_imported = true;
            Ok(QbImported {
                added: DEMO_QB - 1,
                without_files: 2,
                already: 0,
                failed: vec![("Old show".into(), "No file of it is chosen in qBittorrent".into())],
            })
        })
    }

    fn set_intake_adapter(&self, name: Option<String>) -> Call<()> {
        self.now(|s| {
            if name.as_deref() == Some("TorrentVPN") {
                bail!("Downloads cannot use Air's adapter");
            }
            let on = name.clone().unwrap_or_else(|| "Windows routing".into());
            s.settings.intake_adapter = name;
            s.add_log(
                LogLevel::Info,
                "bolttorrent_core::engine",
                format!("Download session restarted on {on}"),
            );
            s.emit();
            Ok(())
        })
    }

    fn unban_peer(&self, ip: &str) -> Call<()> {
        self.now(|s| {
            s.settings.banned.retain(|x| x != ip);
            s.emit();
            Ok(())
        })
    }

    fn rss_feeds(&self) -> Call<Vec<RssFeed>> {
        self.now(|s| {
            s.fill_rss();
            Ok(s.feeds.clone())
        })
    }

    fn rss_add_feed(&self, url: String, name: Option<String>) -> Call<String> {
        self.now(|s| {
            let l = url.to_lowercase();
            if !(l.starts_with("http://") || l.starts_with("https://")) {
                bail!("A feed address starts with http:// or https://");
            }
            let id = (1u64..)
                .map(|n| format!("f{n}"))
                .find(|id| !s.feeds.iter().any(|f| f.id == *id))
                .unwrap();
            for f in s.rules.iter_mut().flat_map(|r| &mut r.feeds) {
                if *f == url {
                    f.clone_from(&id);
                }
            }
            let name = name
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| host_of(&url));
            s.feeds.push(RssFeed {
                id: id.clone(),
                url,
                name,
                enabled: true,
                last_unix: Some(s.now),
                error: None,
                items: 0,
                folder: String::new(),
                unread: 0,
                fails: 0,
            });
            s.rss_changed();
            Ok(id)
        })
    }

    fn rss_remove_feed(&self, id: &str) -> Call<()> {
        self.now(|s| {
            if let Some(removed) = s.feeds.iter().find(|f| f.id == id) {
                for f in s.rules.iter_mut().flat_map(|r| &mut r.feeds) {
                    if *f == id {
                        f.clone_from(&removed.url);
                    }
                }
            }
            s.feeds.retain(|x| x.id != id);
            s.rss_list.retain(|x| x.feed_id != id);
            s.rss_changed();
            Ok(())
        })
    }

    fn rss_set_feed(&self, id: &str, name: String, enabled: bool) -> Call<()> {
        self.now(|s| {
            if let Some(f) = s.feeds.iter_mut().find(|x| x.id == id) {
                f.name = name;
                f.enabled = enabled;
            }
            s.rss_changed();
            Ok(())
        })
    }

    fn rss_refresh(&self, _id: Option<String>) -> Call<()> {
        self.later(700, |s| {
            let now = s.now;
            for f in &mut s.feeds {
                f.last_unix = Some(now);
            }
            s.rss_changed();
            Ok(())
        })
    }

    fn rss_items(&self, feed_id: Option<String>) -> Call<Vec<RssItem>> {
        self.now(|s| {
            s.fill_rss();
            let mut items: Vec<RssItem> = s
                .rss_list
                .iter()
                .filter(|x| feed_id.as_ref().is_none_or(|f| &x.feed_id == f))
                .cloned()
                .collect();
            items.sort_by_key(|x| std::cmp::Reverse(x.pub_unix.unwrap_or(0)));
            Ok(items)
        })
    }

    fn rss_rules(&self) -> Call<Vec<RssRule>> {
        self.now(|s| Ok(s.rules.clone()))
    }

    fn rss_set_rules(&self, rules: Vec<RssRule>) -> Call<()> {
        self.now(|s| {
            s.rules = rules;
            Ok(())
        })
    }

    fn rss_test_rule(&self, rule: RssRule) -> Call<Vec<String>> {
        self.now(|s| s.rss_test_rule(&rule))
    }

    fn indexers(&self) -> Call<Vec<Indexer>> {
        self.now(|s| Ok(s.idx.clone()))
    }

    fn set_indexers(&self, indexers: Vec<Indexer>) -> Call<()> {
        self.now(|s| {
            s.idx = indexers;
            Ok(())
        })
    }

    fn search(&self, query: String, _category: Option<String>) -> Call<SearchResponse> {
        self.later(900, move |s| Ok(s.search(&query)))
    }

    fn associations(&self) -> Call<Associations> {
        self.now(|s| Ok(s.assoc))
    }

    fn set_associations(&self, a: Associations) -> Call<()> {
        self.now(|s| {
            s.assoc = a;
            Ok(())
        })
    }

    fn achievements(&self) -> Call<Vec<AwardState>> {
        self.now(|s| Ok(s.achievements()))
    }

    fn achievements_seen(&self, _awards: Vec<Award>) -> Call<()> {
        ready(Ok(()))
    }

    fn achievements_opened(&self) -> Call<()> {
        ready(Ok(()))
    }

    fn toggle_adapter(&self) {
        self.state.lock().toggle_adapter();
    }

    fn piece_availability(&self, hash: &str) -> Call<Vec<u32>> {
        self.now(|s| {
            let t = s.find(hash)?;
            Ok(demo_piece_availability(&t.t, t.pieces))
        })
    }

    fn web_seeds(&self, hash: &str) -> Call<Vec<HttpSource>> {
        self.now(|s| Ok(qb::demo_web_seeds(&s.find(hash)?.t)))
    }

    fn set_web_seeds(&self, hash: &str, urls: Vec<HttpSource>) -> Call<()> {
        self.now(|s| {
            anyhow::ensure!(
                s.find(hash)?.t.kind == Kind::Intake,
                "Air does not use web seeds: they would go around the adapter"
            );
            let (web, http) = bolttorrent_core::web_seeds::clean_sources(urls)?;
            let n = (web.len() + http.len()) as u32;
            qb::demo_set_web_seeds(hash, bolttorrent_core::web_seeds::join(&web, &http));
            if let Ok(t) = s.find(hash) {
                t.t.web_seeds = n;
            }
            Ok(())
        })
    }

    fn net_extras(&self) -> Call<NetExtrasView> {
        ready(Ok(self.net.lock().clone()))
    }

    fn set_net_extras(&self, settings: NetExtras) -> Call<()> {
        let net = self.net.clone();
        let mut settings = settings;
        settings.add_trackers_url = settings.add_trackers_url.trim().to_owned();
        settings.announce_ip = settings.announce_ip.trim().to_owned();
        let checked = settings.validate();
        ready(checked.map(|()| {
            let mut view = net.lock();
            view.status = demo_net_status(&settings, view.status.clone());
            view.settings = settings;
        }))
    }

    fn i2p(&self) -> Call<I2pView> {
        ready(Ok(i2p::view()))
    }

    fn set_i2p(&self, settings: I2pSettings) -> Call<()> {
        ready(i2p::set(settings))
    }

    fn set_sequential(&self, hash: &str, on: bool) -> Call<()> {
        self.now(|s| {
            let t = s.find(hash)?;
            if t.t.kind == Kind::Air {
                bail!("Air only seeds, it has no pieces to download");
            }
            t.t.sequential = on;
            s.emit();
            Ok(())
        })
    }

    fn set_first_last_pieces(&self, hash: &str, on: bool) -> Call<()> {
        self.now(|s| {
            let t = s.find(hash)?;
            if t.t.kind == Kind::Air {
                bail!("Air only seeds, it has no pieces to download");
            }
            t.t.first_last_pieces = on;
            s.emit();
            Ok(())
        })
    }

    fn set_adding(&self, adding: AddingSettings) -> Call<()> {
        self.now(|s| {
            let save_path = s.settings.adding.save_path.clone();
            s.settings.adding = AddingSettings {
                save_path,
                ..adding
            };
            s.emit();
            Ok(())
        })
    }

    fn set_auto_tmm(&self, hash: &str, on: bool) -> Call<()> {
        self.now(|s| {
            let cats = s.settings.categories.clone();
            let t = s.find(hash)?;
            if t.t.kind == Kind::Air {
                bail!("Automatic management is for downloads. Air seeds your files where they are");
            }
            t.t.auto_tmm = on;
            if on
                && let Some(folder) =
                    t.t.category
                        .as_ref()
                        .and_then(|c| cats.iter().find(|x| &x.name == c))
                        .and_then(|c| c.folder.clone())
            {
                t.t.folder = format!("{folder}\\{}", t.t.original_name);
            }
            s.emit();
            Ok(())
        })
    }

    fn webui(&self) -> Call<WebUiView> {
        ready(Ok(demo_webui().lock().map_or_else(|e| e.into_inner().clone(), |v| v.clone())))
    }

    fn set_webui(&self, settings: WebUiSettings, password: Option<String>) -> Call<()> {
        let settings = settings.normalized();
        let checked = settings.validate().and_then(|()| match &password {
            Some(p) if p.chars().count() < 6 => {
                bail!("The password must be at least 6 characters long")
            }
            _ => Ok(()),
        });
        ready(checked.map(|()| {
            let mut v = demo_webui().lock().unwrap_or_else(|e| e.into_inner());
            let has_password = v.has_password || password.is_some();
            let has_dyndns_password = v.has_dyndns_password || !settings.dyndns_password.is_empty();
            let mut status = v.status.clone();
            status.listening = if settings.enabled {
                vec![std::net::SocketAddr::from(([0, 0, 0, 0], settings.port))]
            } else {
                Vec::new()
            };
            *v = WebUiView::new(settings, status, v.addresses.clone());
            v.has_password = has_password;
            v.has_dyndns_password = has_dyndns_password;
        }))
    }

    fn alerts(&self) -> Call<Alerts> {
        self.now(|s| Ok(s.alerts.clone()))
    }

    fn set_alerts(&self, alerts: Alerts, password: Option<String>) -> Call<()> {
        self.now(move |s| {
            let keep = s.alerts.mail.password.clone();
            s.alerts = alerts;
            s.alerts.mail.password = match password {
                Some(p) if p.is_empty() => None,
                Some(_) => Some(String::new()),
                None => keep,
            };
            Ok(())
        })
    }

    fn send_test_mail(&self, mail: Mail, _password: Option<String>) -> Call<String> {
        self.later(900, move |_| {
            if mail.server.trim().is_empty() {
                bail!("Write the SMTP server, for example smtp.gmail.com");
            }
            Ok(mail
                .to
                .split([',', ';'])
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .collect::<Vec<_>>()
                .join(", "))
        })
    }

    fn rss_options(&self) -> Call<RssOptions> {
        self.now(|s| Ok(s.rss_options.clone()))
    }

    fn set_rss_options(&self, options: RssOptions) -> Call<()> {
        self.now(move |s| {
            bolttorrent_services::validate_smart_filters(&options.smart_filters)?;
            s.rss_options = options;
            Ok(())
        })
    }

    fn rss_folders(&self) -> Call<Vec<String>> {
        self.now(|s| Ok(s.rss_folders.clone()))
    }

    fn rss_feed_op(&self, op: FeedOp) -> Call<()> {
        self.now(move |s| {
            s.fill_rss();
            demo_feed_op(s, op)?;
            s.count_rss();
            s.rss_changed();
            Ok(())
        })
    }

    fn rss_rules_to_qb(&self, rules: Vec<RssRule>) -> Call<String> {
        self.now(move |s| {
            let feeds: Vec<(String, String)> = s
                .feeds
                .iter()
                .map(|f| (f.id.clone(), f.url.clone()))
                .collect();
            bolttorrent_services::rules_to_qb(&rules, &feeds)
        })
    }

    fn rss_rules_from_qb(&self, json: String) -> Call<Vec<RssRule>> {
        self.now(move |s| {
            let feeds: Vec<(String, String)> = s
                .feeds
                .iter()
                .map(|f| (f.id.clone(), f.url.clone()))
                .collect();
            bolttorrent_services::rules_from_qb(&json, &feeds)
        })
    }

    fn search_plugins(&self, _fresh_python: bool) -> Call<PluginsView> {
        ready(Ok(self.plugins.lock().view()))
    }

    fn set_plugin_settings(&self, s: PluginSettings) -> Call<()> {
        self.plugins.lock().settings = s;
        ready(Ok(()))
    }

    fn set_plugin_enabled(&self, id: &str, on: bool) -> Call<()> {
        ready(self.plugins.lock().set_enabled(id, on))
    }

    fn install_plugin(&self, source: String) -> Call<SearchPlugin> {
        let plugins = self.plugins.clone();
        Box::pin(async move {
            Delay::new(Duration::from_millis(600)).await;
            plugins.lock().install(&source)
        })
    }

    fn uninstall_plugin(&self, id: &str) -> Call<()> {
        ready(self.plugins.lock().uninstall(id))
    }

    fn update_plugins(&self) -> Call<Vec<PluginUpdated>> {
        let plugins = self.plugins.clone();
        Box::pin(async move {
            Delay::new(Duration::from_millis(900)).await;
            Ok(plugins.lock().update())
        })
    }

    fn plugin_search_start(&self, query: String, category: String) -> Call<u64> {
        ready(Ok(self.plugins.lock().start(&query, &category)))
    }

    fn plugin_search_poll(&self, job: u64, from: usize) -> Call<PluginSearchPage> {
        ready(self.plugins.lock().poll(job, from))
    }

    fn plugin_search_stop(&self, job: u64) -> Call<()> {
        self.plugins.lock().stop(job);
        ready(Ok(()))
    }

    fn plugin_download(&self, plugin: &str, url: &str) -> Call<String> {
        let r = self.plugins.lock().download(plugin, url);
        Box::pin(async move {
            Delay::new(Duration::from_millis(500)).await;
            r
        })
    }

    fn search_session(&self) -> Call<SearchSession> {
        ready(Ok(self.plugins.lock().session.clone()))
    }

    fn set_search_session(&self, s: SearchSession) -> Call<()> {
        self.plugins.lock().session = s;
        ready(Ok(()))
    }

    fn rename_path(&self, hash: &str, from: Vec<String>, new_name: String) -> Call<()> {
        self.now(|s| {
            bolttorrent_core::disk::validate_file_name(&new_name)?;
            let t = s.find(hash)?;
            if t.t.kind == Kind::Air {
                bail!(
                    "Files seeded in Air are never renamed. Air seeds your originals as they are"
                );
            }
            let depth = from.len();
            if depth == 0 {
                bail!("Choose a file or a folder to rename");
            }
            let is_file = t.files.iter().any(|f| f.path == from);
            let mut paths: Vec<Vec<String>> = t.files.iter().map(|f| f.path.clone()).collect();
            let mut moved = 0;
            for p in &mut paths {
                let hit = if is_file {
                    *p == from
                } else {
                    p.len() > depth && p[..depth] == from[..]
                };
                if hit {
                    p[depth - 1] = new_name.clone();
                    moved += 1;
                }
            }
            if moved == 0 {
                bail!("No such file or folder in the torrent");
            }
            let mut seen = HashSet::new();
            for p in &paths {
                if !seen.insert(p.join("\\").to_lowercase()) {
                    bail!("The torrent already has a file named \"{}\"", p.join("\\"));
                }
            }
            for (f, p) in t.files.iter_mut().zip(paths) {
                f.path = p;
            }
            s.emit();
            Ok(())
        })
    }

    fn set_disk_options(
        &self,
        preallocate: bool,
        incomplete_folder: Option<String>,
        incomplete_ext: bool,
    ) -> Call<()> {
        self.now(|s| {
            s.settings.preallocate = preallocate;
            s.settings.incomplete_folder = incomplete_folder
                .map(|f| f.trim().to_owned())
                .filter(|f| !f.is_empty());
            s.settings.incomplete_ext = incomplete_ext;
            s.emit();
            Ok(())
        })
    }

    fn would_remove(&self, limits: ShareTry) -> Call<Vec<(String, bool)>> {
        self.demo_would_remove(limits)
    }

    fn keep_at_limit(&self, hashes: Vec<String>) -> Call<()> {
        self.now(|s| {
            for t in s.torrents.iter_mut().filter(|t| hashes.contains(&t.t.info_hash)) {
                t.t.share.action = Some(ShareAction::Stop);
            }
            s.resolve_shares();
            s.emit();
            Ok(())
        })
    }

    fn set_share_settings(&self, share: ShareSettings) -> Call<()> {
        self.demo_share_settings(share)
    }

    fn set_peer_rules(&self, rules: PeerRules) -> Call<()> {
        self.demo_peer_rules(rules)
    }

    fn set_alt_limits(&self, up_kib: Option<u32>, down_kib: Option<u32>) -> Call<()> {
        self.demo_alt_limits(up_kib, down_kib)
    }

    fn set_share_limits(&self, hash: &str, limits: SeedLimits) -> Call<()> {
        self.demo_share_limits(hash, limits)
    }

    fn pause_session(&self, kind: Option<Kind>, paused: bool) -> Call<usize> {
        self.demo_pause_session(kind, paused)
    }

    fn session_paused(&self, kind: Option<Kind>) -> bool {
        self.demo_session_paused(kind)
    }

    #[cfg(test)]
    fn moves_running(&self) -> bool {
        MOVES_RUNNING.get()
    }

    fn set_engine_behaviour(&self, behaviour: EngineBehaviour) -> Call<()> {
        self.demo_engine_behaviour(behaviour)
    }
}

/// The result of a `Call` that is already decided (`ready`), without an executor.
trait NowOrNever<T> {
    fn now_or_never_result(self) -> anyhow::Result<T>;
}

impl<T> NowOrNever<T> for Call<T> {
    fn now_or_never_result(self) -> anyhow::Result<T> {
        futures::FutureExt::now_or_never(self).unwrap_or_else(|| Err(anyhow!("not ready")))
    }
}

/// The feed list's folders, order and read marks, as the services keep them.
fn demo_feed_op(s: &mut State, op: FeedOp) -> anyhow::Result<()> {
    const SEP: char = bolttorrent_services::FOLDER_SEP;
    let within = |p: &str, f: &str| p == f || p.strip_prefix(f).is_some_and(|r| r.starts_with(SEP));
    let parent = |p: &str| {
        p.rsplit_once(SEP)
            .map_or(String::new(), |(a, _)| a.to_owned())
    };
    match op {
        FeedOp::AddFolder(path) => {
            let path = bolttorrent_services::clean_folder(&path);
            if path.is_empty() || s.rss_folders.contains(&path) {
                bail!("There is a folder of this name already");
            }
            let mut at = String::new();
            for part in path.split(SEP) {
                if !at.is_empty() {
                    at.push(SEP);
                }
                at.push_str(part);
                if !s.rss_folders.contains(&at) {
                    s.rss_folders.push(at.clone());
                }
            }
        }
        FeedOp::RenameFolder { path, name } => {
            let up = parent(&path);
            let new = if up.is_empty() {
                name.trim().to_owned()
            } else {
                format!("{up}{SEP}{}", name.trim())
            };
            let swap = |p: &str| {
                if within(p, &path) {
                    format!("{new}{}", &p[path.len()..])
                } else {
                    p.to_owned()
                }
            };
            s.rss_folders = s.rss_folders.iter().map(|p| swap(p)).collect();
            for f in &mut s.feeds {
                f.folder = swap(&f.folder);
            }
        }
        FeedOp::RemoveFolder(path) => {
            let up = parent(&path);
            let lift = |p: &str| {
                let rest = p[path.len()..].trim_start_matches(SEP);
                [up.as_str(), rest]
                    .into_iter()
                    .filter(|x| !x.is_empty())
                    .collect::<Vec<_>>()
                    .join(&SEP.to_string())
            };
            let mut folders = Vec::new();
            for p in &s.rss_folders {
                if *p != path {
                    let n = if within(p, &path) { lift(p) } else { p.clone() };
                    if !n.is_empty() && !folders.contains(&n) {
                        folders.push(n);
                    }
                }
            }
            s.rss_folders = folders;
            for f in &mut s.feeds {
                if within(&f.folder, &path) {
                    f.folder = lift(&f.folder);
                }
            }
        }
        FeedOp::MoveFeed { id, folder, before } => {
            let at = s
                .feeds
                .iter()
                .position(|f| f.id == id)
                .ok_or_else(|| anyhow!("No such feed"))?;
            let mut f = s.feeds.remove(at);
            f.folder = bolttorrent_services::clean_folder(&folder);
            let to = before
                .and_then(|b| s.feeds.iter().position(|x| x.id == b))
                .unwrap_or(s.feeds.len());
            s.feeds.insert(to, f);
        }
        FeedOp::MoveFolder { path, before } => {
            if let Some(at) = s.rss_folders.iter().position(|p| *p == path) {
                let p = s.rss_folders.remove(at);
                let to = before
                    .and_then(|b| s.rss_folders.iter().position(|x| *x == b))
                    .unwrap_or(s.rss_folders.len());
                s.rss_folders.insert(to, p);
            }
        }
        FeedOp::MarkRead { item, feed, folder } => {
            let in_folder: Option<Vec<String>> = folder.map(|folder| {
                s.feeds
                    .iter()
                    .filter(|f| within(&f.folder, &folder))
                    .map(|f| f.id.clone())
                    .collect()
            });
            for i in &mut s.rss_list {
                let hit = match (&item, &feed, &in_folder) {
                    (Some(id), _, _) => i.id == *id,
                    (None, Some(f), _) => i.feed_id == *f,
                    (None, None, Some(set)) => set.contains(&i.feed_id),
                    (None, None, None) => true,
                };
                if hit {
                    i.read = true;
                }
            }
        }
    }
    Ok(())
}

/// The network adapters of the demo's computer.
fn demo_adapters() -> Vec<AdapterInfo> {
    let a = |name: &str, description: &str, ipv4: Option<&str>, default_route, vpn| AdapterInfo {
        name: name.into(),
        description: description.into(),
        ipv4: ipv4.map(str::to_owned),
        up: ipv4.is_some(),
        default_route,
        vpn,
        air: false,
    };
    vec![
        a(DEMO_ADAPTER, "sing-tun Tunnel", Some("172.31.254.1"), true, true),
        a("Wi-Fi", "Intel(R) Wi-Fi 6E AX210 160MHz", Some("192.168.1.168"), false, false),
        a("Ethernet", "Realtek PCIe 2.5GbE", None, false, false),
        a("Tailscale", "Tailscale Tunnel", Some("100.101.102.103"), false, true),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn demo(scenario: Scenario) -> DemoBackend {
        DemoBackend::without_clock(DemoOptions {
            scenario,
            ..Default::default()
        })
    }

    fn snap(d: &DemoBackend) -> Snapshot {
        d.state.lock().snap()
    }

    #[test]
    fn the_generator_is_mock_ts_mulberry32() {
        // The first numbers of mulberry32(20261207), as mock.ts draws them.
        let mut r = Rng::new(20261207);
        let a = r.next();
        let b = r.next();
        assert!((0.0..1.0).contains(&a) && (0.0..1.0).contains(&b));
        assert_ne!(a, b);
        // Same seed, same sequence.
        let mut r2 = Rng::new(20261207);
        assert_eq!(r2.next(), a);
        assert_eq!(r2.next(), b);
    }

    #[test]
    fn the_made_up_data_is_the_same_every_run() {
        let (a, b) = (snap(&demo(Scenario::Normal)), snap(&demo(Scenario::Normal)));
        assert_eq!(a.torrents.len(), 16);
        let ids = |s: &Snapshot| -> Vec<String> {
            s.torrents.iter().map(|t| t.info_hash.clone()).collect()
        };
        assert_eq!(ids(&a), ids(&b));
        assert!(a.torrents.iter().all(|t| t.info_hash.len() == 40));
        assert_eq!(a.torrents[0].name, "Blender Open Movies 4K");
        assert_eq!(a.torrents.iter().filter(|t| t.kind == Kind::Air).count(), 8);
        assert!(snap(&demo(Scenario::Empty)).torrents.is_empty());
    }

    #[test]
    fn a_tick_moves_the_engine_by_one_second() {
        let d = demo(Scenario::Normal);
        let rx = d.events();
        let before = snap(&d);
        let blender = |s: &Snapshot| s.torrents[0].clone();
        let checking = |s: &Snapshot| {
            s.torrents
                .iter()
                .find(|t| t.state == StateName::Checking)
                .cloned()
                .expect("a torrent is being checked")
        };
        d.tick();
        let after = snap(&d);
        assert_eq!(
            after.sample.unwrap().at_unix,
            before.sample.unwrap().at_unix + 1
        );
        assert!(blender(&after).up_bps > 0);
        assert_eq!(
            blender(&after).uploaded_bytes,
            blender(&before).uploaded_bytes + blender(&after).up_bps
        );
        let (f0, f1) = (
            checking(&before).check_fraction.unwrap(),
            checking(&after).check_fraction.unwrap(),
        );
        assert!((f1 - f0 - 0.004).abs() < 1e-4);
        // The window hears about it.
        let mut got_snapshot = false;
        while let Ok(ev) = rx.try_recv() {
            got_snapshot |= matches!(ev, BackendEvent::Snapshot(_));
        }
        assert!(got_snapshot);
        // The history grows at its end and keeps half an hour.
        let h = d.state.lock().history();
        assert_eq!(h.up.len(), SPAN);
        assert_eq!(h.end_unix, after.sample.unwrap().at_unix);
    }

    #[test]
    fn lost_adapter_stops_air_but_not_intake() {
        let d = demo(Scenario::Lost);
        d.tick();
        let s = snap(&d);
        assert!(!s.link.is_up());
        let air_running = s
            .torrents
            .iter()
            .filter(|t| t.kind == Kind::Air)
            .any(|t| t.up_bps > 0);
        assert!(!air_running);
        // Air's own figure and graph say so too, whatever Intake gives away.
        assert_eq!(s.sample.unwrap().air_up, 0);
        assert!(s.sample.unwrap().up > 0);
        assert!(
            s.torrents
                .iter()
                .any(|t| t.kind == Kind::Air && t.state == StateName::WaitingAdapter)
        );
        assert!(
            s.torrents
                .iter()
                .any(|t| t.kind == Kind::Intake && t.state == StateName::Downloading)
        );
    }

    /// The values mock.ts makes up (read with node from ui/src/app/api/mock.ts): the port draws
    /// the same numbers in the same order, so both windows show the same demo.
    #[test]
    fn the_demo_matches_mock_ts() {
        let d = demo(Scenario::Normal);
        let s = snap(&d);
        let t = &s.torrents[0];
        assert_eq!(t.info_hash, "4d21151c7b566844342445bd7d1334682e7d7201");
        assert_eq!((t.seeders, t.leechers), (Some(389), Some(26)));
        let peers: Vec<u64> = t.peers.iter().map(|p| p.up_bps).collect();
        assert_eq!(peers, [1326206, 437699, 91423, 69781, 67185]);
        let next: Vec<Option<u64>> = t.trackers.iter().map(|x| x.next_announce_secs).collect();
        assert_eq!(next, [Some(919), Some(158), Some(559)]);
        let godot = &s.torrents[15];
        assert_eq!(godot.name, "Godot 4.5 — demo projects");
        assert_eq!(godot.info_hash, "aeb153b1e71666c1046f728b5e7444ce294f3e16");
        let h = d.state.lock().history();
        assert_eq!(h.up[..3], [11438145, 10730535, 12123153]);
        assert_eq!(h.up.last(), Some(&5011115));
        assert_eq!(h.disk[3..6], [1438548, 1371400, 1185829]);
    }

    #[test]
    fn statistics_demo_has_a_year_of_traffic_and_a_23_day_streak() {
        let d = demo(Scenario::Normal);
        let state = d.state.lock();
        let days = &state.days;
        assert_eq!(days.len(), 365);
        let parse = |day: &DayTotal| crate::format::parse_ymd(&day.date).unwrap();
        assert_eq!((parse(&days[364]) - parse(&days[0])).num_days(), 364);
        assert_eq!(days.iter().rev().take_while(|day| day.up > 0).count(), 23);
        let peak = days
            .iter()
            .filter_map(|day| day.peak)
            .max_by_key(|peak| peak.bytes_per_sec)
            .unwrap();
        assert_eq!(
            (peak.kind, peak.bytes_per_sec),
            (Kind::Air, (18.3 * MB) as u64)
        );
        // Every day that moved has Air's part, its hours adding up and its peers.
        for day in days.iter().filter(|day| day.up + day.down > 0) {
            let air = day.air.unwrap();
            assert!(air.up > day.up / 2 && air.up < day.up, "{day:?}");
            let hours = day.hours.unwrap();
            assert_eq!(hours.up.iter().sum::<u64>(), day.up);
            assert_eq!(hours.down.iter().sum::<u64>(), day.down);
            assert!(day.peers_max > 0);
        }
        assert_eq!(days.iter().map(|day| day.peers_max).max(), Some(187));
    }

    #[test]
    fn the_first_day_and_the_empty_demo_have_only_today() {
        for (scenario, moved) in [(Scenario::FirstDay, true), (Scenario::Empty, false)] {
            let d = demo(scenario);
            let state = d.state.lock();
            assert_eq!(state.days.len(), 1);
            assert_eq!(state.days[0].up > 0, moved);
        }
    }

    #[test]
    fn the_demo_has_earned_some_awards_and_not_others() {
        let d = demo(Scenario::Normal);
        let list = d.achievements().now_or_never_result().unwrap();
        assert_eq!(list.len(), bolttorrent_services::RULES.len());
        let earned = list.iter().filter(|s| s.earned()).count();
        assert!((10..30).contains(&earned), "{earned} earned");
        // Greeted already: the demo starts without toasts.
        assert!(list.iter().all(|s| !s.earned() || s.seen));
        assert!(list.iter().any(|s| s.secret() && s.earned()));
        assert!(list.iter().any(|s| s.secret() && !s.earned()));
        assert!(list.iter().any(|s| !s.earned() && s.fraction() > 0.5));
    }

    #[test]
    fn helpers_read_addresses_like_the_mock() {
        assert_eq!(ip_of("[::1]:6881"), "::1");
        assert_eq!(ip_of("1.2.3.4:51413"), "1.2.3.4");
        assert!(is_peer_addr("203.0.113.7:51413"));
        assert!(is_peer_addr("[2001:db8::1]:6881"));
        assert!(!is_peer_addr("example.com:80"));
        assert_eq!(
            host_of("https://distrowatch.com/news/torrents.xml"),
            "distrowatch.com"
        );
        assert_eq!(encode_uri_component("a b/c"), "a%20b%2Fc");
    }

    #[test]
    fn the_session_pause_is_the_engines_state_not_the_torrents() {
        let d = demo(Scenario::Normal);
        assert!(!d.session_paused(None));
        d.pause_session(Some(Kind::Intake), true)
            .now_or_never_result()
            .unwrap();
        assert!(d.session_paused(Some(Kind::Intake)) && d.session_paused(None));
        assert!(!d.session_paused(Some(Kind::Air)));
        // nothing waits for the pause any more (every torrent of the tab removed or paused by
        // hand): the session is still paused, as in the engine
        for x in d.state.lock().torrents.iter_mut() {
            x.t.pause_reason = Some(PauseReason::Manual);
        }
        assert!(d.session_paused(Some(Kind::Intake)));
        d.pause_session(None, false).now_or_never_result().unwrap();
        assert!(!d.session_paused(None));
        // pausing with nothing running still pauses it
        let empty = demo(Scenario::Empty);
        empty
            .pause_session(Some(Kind::Air), true)
            .now_or_never_result()
            .unwrap();
        assert!(empty.session_paused(Some(Kind::Air)));
        assert!(!empty.session_paused(Some(Kind::Intake)));
    }
}
