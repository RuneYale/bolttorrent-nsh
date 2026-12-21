//! JSON shared by the loopback HTTP API and the Tauri adapter.

use bolttorrent_core::{
    AirReach, Category, IntakeLink, Kind, Link, PauseReason, SeedState, SessionStats, Snapshot,
    SpeedMode, TorrentRow,
};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum KindDto {
    Air,
    Intake,
}

impl From<Kind> for KindDto {
    fn from(k: Kind) -> Self {
        match k {
            Kind::Air => KindDto::Air,
            Kind::Intake => KindDto::Intake,
        }
    }
}

impl From<KindDto> for Kind {
    fn from(k: KindDto) -> Self {
        match k {
            KindDto::Air => Kind::Air,
            KindDto::Intake => Kind::Intake,
        }
    }
}

#[derive(Serialize, Clone)]
pub struct TrackerDto {
    host: String,
    seeders: Option<u32>,
    leechers: Option<u32>,
    last_ok_secs: Option<u64>,
    next_announce_secs: Option<u64>,
    error: Option<String>,
    contacted: bool,
}

#[derive(Serialize, Clone)]
pub struct PeerDto {
    progress: Option<f32>,
    up_bps: u64,
}

#[derive(Serialize, Clone)]
pub struct TorrentDto {
    info_hash: String,
    /// `display_name` if set, else `original_name`.
    name: String,
    original_name: String,
    display_name: Option<String>,
    up_limit_kib: Option<u32>,
    down_limit_kib: Option<u32>,
    peer_limit: Option<u32>,
    seed_time_limit_mins: Option<u32>,
    seeding_secs: u64,
    forced: bool,
    category: Option<String>,
    tags: Vec<String>,
    kind: KindDto,
    state: &'static str,
    check_fraction: Option<f32>,
    total_bytes: u64,
    selected_bytes: u64,
    progress_bytes: u64,
    uploaded_bytes: u64,
    downloaded_bytes: u64,
    up_bps: u64,
    down_bps: u64,
    eta_secs: Option<u64>,
    seeders: Option<u32>,
    leechers: Option<u32>,
    peers_connected: u32,
    peers: Vec<PeerDto>,
    folder: String,
    error: Option<String>,
    trackers: Vec<TrackerDto>,
    added_unix: u64,
    finished: bool,
    finished_unix: Option<u64>,
    queue_pos: Option<u32>,
    ratio_limit: Option<f32>,
    pause_reason: Option<&'static str>,
    first_copy_unix: Option<u64>,
    content: &'static str,
    super_seeding: bool,
    /// How many web seeds the .torrent file lists.
    web_seeds: u32,
}

#[derive(Serialize, Clone)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum LinkDto {
    Starting {
        reason: String,
    },
    Waiting {
        reason: String,
    },
    Up {
        adapter: String,
        address: String,
        listen_port: Option<u16>,
    },
}

#[derive(Serialize, Clone)]
pub struct SettingsDto {
    max_active_downloads: u32,
    default_ratio_limit: Option<f32>,
    speed_mode: &'static str,
    quiet_upload_bps: u64,
    upload_limit_kib: Option<u32>,
    download_limit_kib: Option<u32>,
    dht: bool,
    utp: bool,
    air_port: Option<u16>,
    intake_port: Option<u16>,
    intake_adapter: Option<String>,
    intake_dht: bool,
    intake_utp: bool,
    intake_lsd: bool,
    intake_upnp: bool,
    peer_limit_global: Option<u32>,
    peer_limit_default: Option<u32>,
    max_active_seeds: Option<u32>,
    default_seed_time_mins: Option<u32>,
    move_completed_to: Option<String>,
    categories: Vec<CategoryDto>,
    blocklist: Option<String>,
    /// IP ranges of the loaded blocklist.
    blocklist_count: usize,
    banned: Vec<String>,
    intake_proxy: Option<String>,
    /// "prefer", "require", "allow" or "off".
    air_encryption: &'static str,
    intake_encryption: &'static str,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CategoryDto {
    pub name: String,
    pub folder: Option<String>,
}

impl From<&Category> for CategoryDto {
    fn from(c: &Category) -> Self {
        Self {
            name: c.name.clone(),
            folder: c.folder.as_ref().map(|f| f.display().to_string()),
        }
    }
}

impl From<CategoryDto> for Category {
    fn from(c: CategoryDto) -> Self {
        Self {
            name: c.name,
            folder: c
                .folder
                .filter(|f| !f.trim().is_empty())
                .map(std::path::PathBuf::from),
        }
    }
}

#[derive(Serialize, Clone, Copy)]
pub struct SampleDto {
    at_unix: u64,
    up: u64,
    down: u64,
    disk: u64,
}

#[derive(Serialize, Clone)]
pub struct SnapshotDto {
    link: LinkDto,
    intake_link: IntakeLink,
    air_reach: AirReach,
    torrents: Vec<TorrentDto>,
    up_bps: u64,
    down_bps: u64,
    notice: Option<String>,
    settings: SettingsDto,
    sample: Option<SampleDto>,
    events_rev: u64,
}

fn state_name(s: &SeedState) -> (&'static str, Option<f32>) {
    match s {
        SeedState::WaitingAdapter => ("waiting_adapter", None),
        SeedState::WaitingNetwork => ("waiting_network", None),
        SeedState::Checking { fraction } => ("checking", Some(*fraction)),
        SeedState::Moving { fraction } => ("moving", Some(*fraction)),
        SeedState::Seeding => ("seeding", None),
        SeedState::Downloading => ("downloading", None),
        SeedState::Queued => ("queued", None),
        SeedState::Paused => ("paused", None),
        SeedState::Done => ("done", None),
        SeedState::Error => ("error", None),
    }
}

fn pause_name(p: PauseReason) -> &'static str {
    match p {
        PauseReason::Manual => "manual",
        PauseReason::Queue => "queue",
        PauseReason::Ratio => "ratio",
        PauseReason::DiskGuard => "disk_guard",
        PauseReason::Session => "session",
    }
}

pub fn torrent(t: &TorrentRow, content: &'static str) -> TorrentDto {
    let (state, check_fraction) = state_name(&t.state);
    TorrentDto {
        info_hash: t.info_hash.clone(),
        name: t.name.clone(),
        original_name: t.original_name.clone(),
        display_name: t.display_name.clone(),
        up_limit_kib: t.up_limit_kib,
        down_limit_kib: t.down_limit_kib,
        peer_limit: t.peer_limit,
        seed_time_limit_mins: t.seed_time_limit_mins,
        seeding_secs: t.seeding_secs,
        forced: t.forced,
        category: t.category.clone(),
        tags: t.tags.clone(),
        kind: t.kind.into(),
        state,
        check_fraction,
        total_bytes: t.total_bytes,
        selected_bytes: t.selected_bytes,
        progress_bytes: t.progress_bytes,
        uploaded_bytes: t.uploaded_bytes,
        downloaded_bytes: t.downloaded_bytes,
        up_bps: t.up_speed_bps,
        down_bps: t.down_speed_bps,
        eta_secs: t.eta_secs,
        seeders: t.seeders,
        leechers: t.leechers,
        peers_connected: t.peers_connected,
        peers: t
            .peers
            .iter()
            .map(|p| PeerDto {
                progress: p.progress,
                up_bps: p.up_bps,
            })
            .collect(),
        folder: t.folder.display().to_string(),
        error: t.error.clone(),
        trackers: t
            .trackers
            .iter()
            .map(|x| TrackerDto {
                host: x.host.clone(),
                seeders: x.seeders,
                leechers: x.leechers,
                last_ok_secs: x.last_ok_secs,
                next_announce_secs: x.next_announce_secs,
                error: x.error.clone(),
                contacted: x.contacted,
            })
            .collect(),
        added_unix: t.added_unix,
        finished: t.finished,
        finished_unix: t.finished_unix,
        queue_pos: t.queue_pos,
        ratio_limit: t.ratio_limit,
        pause_reason: t.pause_reason.map(pause_name),
        first_copy_unix: t.first_copy_unix,
        content,
        super_seeding: t.super_seeding,
        web_seeds: t.web_seeds,
    }
}

pub fn snapshot(
    s: &Snapshot,
    quiet_upload_bps: u64,
    network: (bool, bool),
    content: impl Fn(&TorrentRow) -> &'static str,
) -> SnapshotDto {
    let link = match &s.link {
        Link::Starting { reason } => LinkDto::Starting {
            reason: reason.clone(),
        },
        Link::Waiting { reason } => LinkDto::Waiting {
            reason: reason.clone(),
        },
        Link::Up { adapter, listen } => LinkDto::Up {
            adapter: adapter.name.clone(),
            address: adapter.addresses(),
            listen_port: listen.map(|a| a.port()),
        },
    };
    SnapshotDto {
        link,
        intake_link: s.intake_link.clone(),
        air_reach: s.air_reach,
        torrents: s.torrents.iter().map(|t| torrent(t, content(t))).collect(),
        up_bps: s.total_up_speed_bps,
        down_bps: s.total_down_speed_bps,
        notice: s.notice.clone(),
        settings: SettingsDto {
            max_active_downloads: s.settings.max_active_downloads,
            default_ratio_limit: s.settings.default_ratio_limit,
            speed_mode: match s.settings.speed_mode {
                SpeedMode::Full => "full",
                SpeedMode::Quiet => "quiet",
            },
            quiet_upload_bps,
            upload_limit_kib: s.settings.upload_limit_kib,
            download_limit_kib: s.settings.download_limit_kib,
            dht: network.0,
            utp: network.1,
            air_port: s.settings.air_port,
            intake_port: s.settings.intake_port,
            intake_adapter: s.settings.intake_adapter.clone(),
            intake_dht: s.settings.intake_dht,
            intake_utp: s.settings.intake_utp,
            intake_lsd: s.settings.intake_lsd,
            intake_upnp: s.settings.intake_upnp,
            peer_limit_global: s.settings.peer_limit_global,
            peer_limit_default: s.settings.peer_limit_default,
            max_active_seeds: s.settings.max_active_seeds,
            default_seed_time_mins: s.settings.default_seed_time_mins,
            move_completed_to: s
                .settings
                .move_completed_to
                .as_ref()
                .map(|p| p.display().to_string()),
            categories: s.settings.categories.iter().map(Into::into).collect(),
            blocklist: s.settings.blocklist.clone(),
            blocklist_count: s.blocklist_count,
            banned: s.settings.banned.clone(),
            intake_proxy: s.settings.intake_proxy.as_deref().map(without_login),
            air_encryption: s.settings.air_encryption.as_str(),
            intake_encryption: s.settings.intake_encryption.as_str(),
        },
        sample: s.sample.as_ref().map(|x| SampleDto {
            at_unix: x.at_unix,
            up: x.up,
            down: x.down,
            disk: x.disk,
        }),
        events_rev: s.events_rev,
    }
}

/// A proxy's address without its user name and password: the local API has no token, every
/// program on this computer may ask it.
fn without_login(proxy: &str) -> String {
    let Ok(mut url) = url::Url::parse(proxy) else {
        return String::new();
    };
    if url.set_username("").is_err() || url.set_password(None).is_err() {
        return String::new();
    }
    url.to_string()
}

#[derive(Serialize)]
pub struct ConnStatDto {
    attempts: u64,
    successes: u64,
    errors: u64,
}

#[derive(Serialize)]
pub struct DhtDto {
    nodes: u32,
    outstanding_requests: u32,
    port: u16,
}

#[derive(Serialize)]
pub struct SessionStatsDto {
    uptime_secs: u64,
    downloaded_bytes: u64,
    uploaded_bytes: u64,
    peers_live: u32,
    peers_connecting: u32,
    peers_queued: u32,
    peers_seen: u32,
    peers_dead: u32,
    peers_not_needed: u32,
    tcp: ConnStatDto,
    utp: ConnStatDto,
    blocked_incoming: u64,
    blocked_outgoing: u64,
    dht: Option<DhtDto>,
}

pub fn stats(s: &SessionStats) -> SessionStatsDto {
    let conn = |c: &bolttorrent_core::ConnStat| ConnStatDto {
        attempts: c.attempts,
        successes: c.successes,
        errors: c.errors,
    };
    SessionStatsDto {
        uptime_secs: s.uptime_secs,
        downloaded_bytes: s.downloaded_bytes,
        uploaded_bytes: s.uploaded_bytes,
        peers_live: s.peers_live,
        peers_connecting: s.peers_connecting,
        peers_queued: s.peers_queued,
        peers_seen: s.peers_seen,
        peers_dead: s.peers_dead,
        peers_not_needed: s.peers_not_needed,
        tcp: conn(&s.tcp),
        utp: conn(&s.utp),
        blocked_incoming: s.blocked_incoming,
        blocked_outgoing: s.blocked_outgoing,
        dht: s.dht.as_ref().map(|d| DhtDto {
            nodes: d.nodes,
            outstanding_requests: d.outstanding_requests,
            port: d.port,
        }),
    }
}
