//! The data the window gets from the engine: ui/src/app/api/types.ts in Rust. Field names are the
//! TS ones (which follow the engine's serde names); numbers take the engine's own types (bytes,
//! speeds and unix times u64, counts u32, ports u16, fractions and ratios f32).

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum Kind {
    #[default]
    Air,
    Intake,
}

impl Kind {
    pub fn other(self) -> Kind {
        match self {
            Kind::Air => Kind::Intake,
            Kind::Intake => Kind::Air,
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        match s {
            "air" => Some(Kind::Air),
            "intake" => Some(Kind::Intake),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PauseReason {
    Manual,
    Queue,
    Ratio,
    DiskGuard,
    /// Stopped by the pause of the whole session; resuming the session starts it again.
    Session,
}

/// `StateName` of types.ts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StateName {
    WaitingAdapter,
    /// Intake only: its session on the regular network is not running yet.
    WaitingNetwork,
    Checking,
    /// Its files are on their way to another folder, or wait for their turn.
    Moving,
    Seeding,
    Downloading,
    Queued,
    Paused,
    Done,
    Error,
}

impl StateName {
    /// Its files are checked or moved: its bar and its percent are of that (`check_fraction`).
    pub fn on_files(self) -> bool {
        matches!(self, StateName::Checking | StateName::Moving)
    }
}

/// What the biggest file of a torrent is, for the library tiles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContentHint {
    Video,
    Audio,
    Image,
    Archive,
    Disk,
    Book,
    App,
    Other,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Tracker {
    /// Host only: the full URL carries a personal key.
    pub host: String,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
    pub last_ok_secs: Option<u64>,
    pub next_announce_secs: Option<u64>,
    pub error: Option<String>,
    pub contacted: bool,
    /// The tracker's warning message on its last successful answer.
    pub warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Peer {
    /// Share of the pieces the peer has, 0..1.
    pub progress: Option<f32>,
    pub up_bps: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Torrent {
    pub info_hash: String,
    pub name: String,
    pub kind: Kind,
    pub state: StateName,
    /// 0..1 while state is `Checking` or `Moving`: how far the check or the move is.
    pub check_fraction: Option<f32>,
    pub total_bytes: u64,
    /// Bytes of the chosen files (all of them for air).
    pub selected_bytes: u64,
    pub progress_bytes: u64,
    pub uploaded_bytes: u64,
    pub downloaded_bytes: u64,
    pub up_bps: u64,
    pub down_bps: u64,
    pub eta_secs: Option<u64>,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
    pub peers_connected: u32,
    pub peers: Vec<Peer>,
    pub folder: String,
    pub error: Option<String>,
    pub trackers: Vec<Tracker>,
    pub added_unix: u64,
    pub finished: bool,
    pub finished_unix: Option<u64>,
    /// Place in the download queue, for unfinished intake torrents.
    pub queue_pos: Option<u32>,
    pub ratio_limit: Option<f32>,
    pub pause_reason: Option<PauseReason>,
    pub first_copy_unix: Option<u64>,
    pub content: ContentHint,
    /// Per-torrent caps, KiB/s and peers; None = only the global ones.
    pub up_limit_kib: Option<u32>,
    pub down_limit_kib: Option<u32>,
    pub peer_limit: Option<u32>,
    /// Stop seeding after this many minutes (Intake), whichever comes first with the ratio limit.
    pub seed_time_limit_mins: Option<u32>,
    pub seeding_secs: u64,
    /// Ignores the download and seed queues until paused.
    pub forced: bool,
    pub category: Option<String>,
    pub tags: Vec<String>,
    /// The name the owner gave it in the list; `name` already shows it.
    pub display_name: Option<String>,
    pub original_name: String,
    /// BEP 16: hand out one rare piece at a time while seeding.
    pub super_seeding: bool,
    /// HTTP web seeds (url-list) in the .torrent.
    pub web_seeds: u32,
    /// The copy milestones reached (1, 2, 5, 10, 20, 50, 100, …×), oldest first.
    pub copy_marks: Vec<CopyMark>,
    /// Bytes this torrent uploaded in each of the last 24 clock hours, oldest first; the last is
    /// the current hour so far. Empty when the engine has none.
    pub up_hours: Vec<u64>,
    /// Distributed copies among the connected peers (qBittorrent's Availability); None while
    /// the torrent is not running.
    pub availability: Option<f32>,
    /// Intake: pieces in the torrent's order (qBittorrent's "Download in sequential order").
    pub sequential: bool,
    /// Intake: the first and last pieces of each file before the others.
    pub first_last_pieces: bool,
    /// Intake: downloading in the folder for incomplete downloads; moves here when finished.
    pub final_folder: Option<String>,
    /// Its own choice for each share limit (global, none, own); `ratio_limit` and
    /// `seed_time_limit_mins` are the limits in effect.
    pub share: SeedLimits,
    /// The inactive seeding time limit in effect, minutes.
    pub inactive_limit_mins: Option<u32>,
    /// Seconds seeding without uploading.
    pub idle_secs: u64,
    /// Seconds an unfinished, running download has received nothing; kept across restarts.
    pub stalled_secs: u64,
    /// Seconds since it last started running in this session; 0 while it does not.
    pub running_secs: u64,
    /// Chosen pieces that neither we nor any connected peer have; None while not running.
    pub lone_pieces: Option<u32>,
    /// What happens at the limits (in effect).
    pub share_action: ShareAction,
    /// Automatic torrent management (Intake): the folder follows the category.
    pub auto_tmm: bool,
    /// BEP 52: the v2 info hash (64 hex digits) of a v2 or hybrid torrent.
    pub info_hash_v2: Option<String>,
}

/// Share limits, queue extras and rate-limit rules: the engine's own types.
pub use bolttorrent_core::{
    AltSpeed, LimitChoice, PeerRules, SeedLimits, ShareAction, ShareSettings, ShareTry,
};

/// The copy milestones the engine marks: 1, 2, 5, 10, 20, 50, … × without an end.
pub use bolttorrent_core::copy_milestones;

/// A copy milestone a torrent reached: `copies` full copies given away.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CopyMark {
    pub copies: u32,
    /// When; None: reached before BoltTorrent kept the dates (only "earlier" is known).
    pub at_unix: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Priority {
    Skip,
    Normal,
    High,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TorrentInfo {
    pub comment: Option<String>,
    pub created_by: Option<String>,
    pub creation_unix: Option<u64>,
    pub piece_length: u64,
    pub pieces: u32,
    pub private: bool,
    /// BEP 52: the v2 info hash (64 hex digits) of a v2 or hybrid torrent.
    pub info_hash_v2: Option<String>,
}

/// A tracker of a torrent; a personal key in the URL is masked.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackerRow {
    /// The address itself in a number: what removing it goes by.
    pub id: u64,
    pub url: String,
    pub tier: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Category {
    pub name: String,
    pub folder: Option<String>,
}

/// Air's adapter. `adapter` is its name: the one config.toml names while it is looked for or
/// gone, the one found once it is up.
#[derive(Clone, Debug, PartialEq)]
pub enum Link {
    Starting {
        reason: String,
        adapter: String,
    },
    Waiting {
        reason: String,
        adapter: String,
    },
    Up {
        adapter: String,
        address: String,
        listen_port: Option<u16>,
    },
}

impl Link {
    pub fn is_up(&self) -> bool {
        matches!(self, Link::Up { .. })
    }

    /// The adapter's name, as config.toml or Windows has it ("TorrentVPN", "WireGuard"…).
    pub fn adapter(&self) -> &str {
        match self {
            Link::Starting { adapter, .. }
            | Link::Waiting { adapter, .. }
            | Link::Up { adapter, .. } => adapter,
        }
    }
}

/// Intake's session runs on the regular network, apart from the adapter.
#[derive(Clone, Debug, PartialEq)]
pub enum IntakeLink {
    Starting { reason: String },
    Error { reason: String },
    Up { listen_port: Option<u16> },
}

impl IntakeLink {
    pub fn is_up(&self) -> bool {
        matches!(self, IntakeLink::Up { .. })
    }
}

/// What set_network takes; Air accepts only dht and utp.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetworkSettings {
    pub dht: bool,
    pub utp: bool,
    pub lsd: bool,
    pub upnp: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpeedMode {
    Full,
    Quiet,
}

/// prefer: encrypted first, plain if refused; require: encrypted only; allow: plain first; off: never.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encryption {
    Prefer,
    Require,
    Allow,
    Off,
}

pub use bolttorrent_services::ScheduleNow;

impl EngineSettings {
    /// The quiet mode's upload cap, KiB/s (as the engine's `speed_rules` has it).
    pub fn quiet_up_kib(&self) -> u32 {
        let file = (self.quiet_upload_bps / 1024) as u32;
        self.alt.up_kib.unwrap_or_else(|| {
            let full = self.upload_limit_kib.filter(|&k| k > 0);
            full.map_or(file, |full| full.min(file))
        })
    }

    /// The caps in effect now, upload and download, KiB/s.
    pub fn limits_now(&self) -> (Option<u32>, Option<u32>) {
        if self.speed_mode == SpeedMode::Quiet {
            (Some(self.quiet_up_kib()), self.alt.down_kib.or(self.download_limit_kib))
        } else {
            (self.upload_limit_kib, self.download_limit_kib)
        }
    }

    /// The full mode's caps outside the schedule's hours, upload and download.
    pub fn normal_limits(&self) -> (Option<u32>, Option<u32>) {
        let now = (self.upload_limit_kib, self.download_limit_kib);
        self.schedule_now.as_ref().map_or(now, |s| s.normal)
    }

    pub fn set_normal_limits(&mut self, up: Option<u32>, down: Option<u32>) {
        if let Some(s) = &mut self.schedule_now {
            s.normal = (up, down);
        } else {
            (self.upload_limit_kib, self.download_limit_kib) = (up, down);
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct EngineSettings {
    pub max_active_downloads: u32,
    pub default_ratio_limit: Option<f32>,
    pub speed_mode: SpeedMode,
    /// The quiet mode's upload cap in config.toml, bytes per second: the cap while `alt` has
    /// none (`quiet_up_kib` is the one in effect).
    pub quiet_upload_bps: u64,
    /// Caps of the full mode, KiB/s; None = no cap. In the schedule's hours, the schedule's.
    pub upload_limit_kib: Option<u32>,
    pub download_limit_kib: Option<u32>,
    /// The schedule's hours are on: the caps that come back after them, and when.
    pub schedule_now: Option<ScheduleNow>,
    /// Air's DHT and uTP, both through the adapter.
    pub dht: bool,
    pub utp: bool,
    /// Intake's network features, on the regular network.
    pub intake_dht: bool,
    pub intake_utp: bool,
    pub intake_lsd: bool,
    pub intake_upnp: bool,
    pub peer_limit_global: Option<u32>,
    pub peer_limit_default: Option<u32>,
    pub max_active_seeds: Option<u32>,
    pub default_seed_time_mins: Option<u32>,
    /// Finished Intake downloads move here.
    pub move_completed_to: Option<String>,
    pub categories: Vec<Category>,
    /// An http(s) URL or a file of IP ranges; None = none.
    pub blocklist: Option<String>,
    pub blocklist_count: u64,
    pub banned: Vec<String>,
    /// socks5:// or socks5h:// for Intake only.
    pub intake_proxy: Option<String>,
    /// Peer protocol encryption (MSE/PE) per tab.
    pub air_encryption: Encryption,
    pub intake_encryption: Encryption,
    /// Ports kept across restarts (config.toml can fix them instead).
    pub air_port: Option<u16>,
    pub intake_port: Option<u16>,
    /// The port that was busy when the session started: it listens on `air_port` since.
    pub air_port_lost: Option<u16>,
    pub intake_port_lost: Option<u16>,
    /// The port config.toml sets; the window cannot change it.
    pub air_port_fixed: Option<u16>,
    pub intake_port_fixed: Option<u16>,
    /// Air's adapter chosen in the window. None = `AppSettings::interface`, config.toml's.
    pub air_adapter: Option<String>,
    /// None = follow Windows routing.
    pub intake_adapter: Option<String>,
    /// Intake's disk options (qBittorrent: Options → Downloads): reserve wanted files' full size,
    /// keep new downloads in a folder of their own until finished, `.!qB` on unfinished files.
    pub preallocate: bool,
    pub incomplete_folder: Option<String>,
    pub incomplete_ext: bool,
    /// Share limit action, inactive seeding time, match all, overall queue cap, slow torrents.
    pub share: ShareSettings,
    /// Rate-limit rules, upload slots, outgoing connections of seeds, requests per peer.
    pub rules: PeerRules,
    /// The Quiet mode's own limits; None = as before (see `quiet_upload_bps`).
    pub alt: AltSpeed,
    /// qBittorrent's options for adding torrents and placing their files (Settings →
    /// Downloads), as the engine keeps them.
    pub adding: AddingSettings,
    /// Start paused, Mark-of-the-Web, peer timeouts, DHT entry points.
    pub behaviour: EngineBehaviour,
}

pub use bolttorrent_core::{
    AddOptions, AddingSettings, ContentLayout, RemoveMode, StopCondition, TmmChange,
    TorrentFileAfter, WatchFolder,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AirReach {
    pub incoming: u64,
    /// The adapter's IPv4 is a private one (10/8, 172.16/12, 192.168/16, 100.64/10, 169.254/16).
    pub private_address: bool,
    pub up_since_unix: Option<u64>,
    /// The last 24 clock hours, oldest first; the last is the current one so far. None: before
    /// BoltTorrent counted them.
    pub hours: [Option<AirHour>; 24],
}

/// Who connected in during a clock hour, and how long Air's session ran in it.
pub use bolttorrent_core::AirHour;

/// A network adapter Air or Intake can be bound to.
#[derive(Clone, Debug, PartialEq)]
pub struct AdapterInfo {
    pub name: String,
    pub description: String,
    pub ipv4: Option<String>,
    pub up: bool,
    /// Windows sends 0.0.0.0/0 through it.
    pub default_route: bool,
    /// It looks like a VPN or a tunnel (TUN, WireGuard, Tailscale…).
    pub vpn: bool,
    /// The one Air is bound to.
    pub air: bool,
}

/// Everything set_engine_options takes; all fields are sent every time.
#[derive(Clone, Debug, PartialEq)]
pub struct EngineOptions {
    pub peer_limit_global: Option<u32>,
    pub peer_limit_default: Option<u32>,
    pub max_active_seeds: Option<u32>,
    pub default_seed_time_mins: Option<u32>,
    pub move_completed_to: Option<String>,
    pub blocklist: Option<String>,
    pub intake_proxy: Option<String>,
}

/// Bytes moved during one second.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub at_unix: u64,
    /// Both networks together.
    pub up: u64,
    /// Air's part of `up`.
    pub air_up: u64,
    pub down: u64,
    pub disk: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    /// Air's adapter.
    pub link: Link,
    pub intake_link: IntakeLink,
    /// Whether peers can reach Air: incoming connections since its session came up.
    pub air_reach: AirReach,
    pub torrents: Vec<Torrent>,
    pub up_bps: u64,
    pub down_bps: u64,
    pub notice: Option<String>,
    pub settings: EngineSettings,
    pub sample: Option<Sample>,
    pub events_rev: u64,
}

/// What the speed charts show, as the engine keeps it.
pub use bolttorrent_core::{ChartSpan, History, UploadDays, WindowShare};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventKind {
    AdapterLost,
    AdapterBack,
    PortFallback,
    TrackerError,
    CheckDone,
    DownloadDone,
    FirstCopy,
    RatioReached,
    Added,
    Removed,
    TorrentError,
    /// A tab's session could not start; it retries by itself.
    SessionError,
    /// A torrent reached a copy milestone past the first; `text` is the number ("5").
    Copies,
    /// A spell of uploading ended (quiet for ten minutes, or the day changed);
    /// `text` is "bytes=<n>;secs=<n>;peers=<n>" (see [`UploadSpell::parse`]).
    Upload,
}

/// What an [`EventKind::Upload`] event says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadSpell {
    pub bytes: u64,
    pub secs: u64,
    pub peers: u32,
}

impl UploadSpell {
    pub fn parse(text: &str) -> Option<Self> {
        let mut s = UploadSpell {
            bytes: 0,
            secs: 0,
            peers: 0,
        };
        let mut seen = false;
        for part in text.split(';') {
            let (k, v) = part.split_once('=')?;
            match k.trim() {
                "bytes" => s.bytes = v.trim().parse().ok()?,
                "secs" => s.secs = v.trim().parse().ok()?,
                "peers" => s.peers = v.trim().parse().ok()?,
                _ => continue,
            }
            seen = true;
        }
        seen.then_some(s)
    }

    pub fn text(&self) -> String {
        format!(
            "bytes={};secs={};peers={}",
            self.bytes, self.secs, self.peers
        )
    }
}

impl EventKind {
    pub fn is_adapter(self) -> bool {
        matches!(self, EventKind::AdapterLost | EventKind::AdapterBack)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct EngineEvent {
    pub at_unix: u64,
    pub kind: EventKind,
    pub info_hash: Option<String>,
    pub name: Option<String>,
    pub text: String,
    /// The tab an event belongs to; None for old entries and for events about the whole app.
    pub scope: Option<Kind>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DayTotal {
    /// YYYY-MM-DD, local date.
    pub date: String,
    pub up: u64,
    pub down: u64,
    pub peak: Option<DayPeak>,
    /// Air's part of `up` and `down`; Intake has the rest. None on days whose traffic came
    /// before the split was kept, and on days without traffic.
    pub air: Option<bolttorrent_core::UpDown>,
    /// `up` and `down` by local hour; None like `air`.
    pub hours: Option<bolttorrent_core::DayHours>,
    /// The most peers exchanging data at once; 0 when unknown.
    pub peers_max: u32,
}

impl DayTotal {
    /// What Air gave away that day; the whole upload on days before the split was kept.
    pub fn air_up(&self) -> u64 {
        self.air.map_or(self.up, |a| a.up)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DayPeak {
    pub bytes_per_sec: u64,
    pub at_unix: u64,
    pub kind: Kind,
}

#[derive(Debug, Default)]
pub struct DailyHistory {
    pub days: Vec<DayTotal>,
    pub archive: bolttorrent_core::DailyArchive,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FileRow {
    pub index: u32,
    pub path: Vec<String>,
    pub length: u64,
    pub have_bytes: u64,
    pub included: bool,
    pub priority: Priority,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Haves {
    /// One bit per piece, most significant bit first.
    pub bits: Vec<u8>,
    pub pieces: u32,
}

impl Haves {
    pub fn has(&self, piece: u32) -> bool {
        self.bits
            .get(piece as usize / 8)
            .is_some_and(|b| b & (0x80 >> (piece % 8)) != 0)
    }
}

/// A .torrent on disk, a magnet link or an http(s) link to a .torrent (fetched through the adapter).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Source {
    File(String),
    Magnet(String),
    Url(String),
}

impl Source {
    /// The path or link itself.
    pub fn key(&self) -> &str {
        match self {
            Source::File(s) | Source::Magnet(s) | Source::Url(s) => s,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PreviewFile {
    pub index: u32,
    pub path: Vec<String>,
    pub length: u64,
}

/// The result of checking a folder against a torrent before seeding it.
#[derive(Clone, Debug, PartialEq)]
pub struct AirCheck {
    pub folder: String,
    pub files_total: u32,
    pub files_found: u32,
    pub missing: Vec<String>,
    pub wrong_size: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Preview {
    pub info_hash: String,
    pub name: String,
    pub total_bytes: u64,
    pub private: bool,
    pub tracker_hosts: Vec<String>,
    pub files: Vec<PreviewFile>,
    /// Set when this torrent is already in one of the lists.
    pub already: Option<Kind>,
    pub air: Option<AirCheck>,
    /// The files a magnet link's `so=` chooses; None: all of them.
    pub select_only: Option<Vec<u32>>,
    /// BEP 52: the v2 info hash of a v2 or hybrid torrent.
    pub info_hash_v2: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AddRequest {
    pub source: Source,
    pub kind: Kind,
    pub folder: String,
    pub only_files: Option<Vec<u32>>,
    pub start_paused: bool,
    pub ratio_limit: Option<f32>,
    /// Layout, category, automatic mode, stop condition, queue place, skipping the check.
    pub opts: AddOptions,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterDone {
    Nothing,
    Sleep,
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ThemePref {
    #[default]
    System,
    Dark,
    Light,
}

impl ThemePref {
    pub fn parse(s: &str) -> Option<ThemePref> {
        match s {
            "system" | "auto" => Some(ThemePref::System),
            "dark" => Some(ThemePref::Dark),
            "light" => Some(ThemePref::Light),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ThemePref::System => "system",
            ThemePref::Dark => "dark",
            ThemePref::Light => "light",
        }
    }
}

/// Settings of the window itself, kept by the app next to the engine's data.
#[derive(Clone, Debug, PartialEq)]
pub struct AppSettings {
    pub theme: ThemePref,
    pub after_done: AfterDone,
    pub download_dir: String,
    /// Air's adapter as config.toml names it; the window's own choice is
    /// `EngineSettings::air_adapter`.
    pub interface: String,
    pub config_path: String,
    pub data_dir: String,
    /// Add every .torrent that appears in this folder to Intake.
    pub watch_enabled: bool,
    pub watch_dir: String,
    /// The local HTTP API on 127.0.0.1, like rqbit's.
    pub api_enabled: bool,
    pub api_port: u16,
    /// error | warn | info | debug | trace
    pub log_level: String,
    /// The close button hides the window to the tray.
    pub tray: bool,
    pub start_minimized: bool,
    pub start_with_windows: bool,
    pub notify_done: bool,
    pub keep_awake: bool,
    pub disk_guard: bool,
    pub disk_guard_min_gb: u32,
    /// Runs when a download finishes: %N name, %F folder, %H info hash.
    pub run_on_done: Option<String>,
    pub watch_dirs: Vec<String>,
    pub schedule: Schedule,
    pub rss_refresh_mins: u32,
    /// A notification when Air stops because its adapter is gone.
    pub notify_adapter: bool,
    /// Show the peers' countries (DB-IP's database, fetched monthly).
    pub resolve_peer_countries: bool,
    /// Show the host names of Intake's peers.
    pub resolve_peer_hosts: bool,
    /// Times left with seconds.
    pub eta_seconds: bool,
    /// Confirmations, the lock, the title's speeds, the log file and the rest of the
    /// Behaviour and Advanced options the window keeps.
    pub behaviour: WindowBehaviour,
}

pub use bolttorrent_core::behaviour::Behaviour as EngineBehaviour;
pub use bolttorrent_services::behaviour::WindowBehaviour;
pub use bolttorrent_services::update::{
    FoundUpdate, UpdateFault, UpdateMode, UpdatePhase, UpdateView,
};

/// Alternative speed limits inside a time window.
#[derive(Clone, Debug, PartialEq)]
pub struct Schedule {
    pub enabled: bool,
    /// "HH:MM"
    pub from: String,
    pub to: String,
    /// 0 = Sunday
    pub days: Vec<u8>,
    pub up_kib: Option<u32>,
    pub down_kib: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RssFeed {
    pub id: String,
    pub url: String,
    pub name: String,
    pub enabled: bool,
    pub last_unix: Option<u64>,
    pub error: Option<String>,
    pub items: u32,
    /// The folder it is in ("" = the top; levels joined by `\`).
    pub folder: String,
    pub unread: u32,
    /// Fetches that failed in a row (each waits longer).
    pub fails: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RssItem {
    pub id: String,
    pub feed_id: String,
    pub title: String,
    pub link: String,
    pub size: Option<u64>,
    pub pub_unix: Option<u64>,
    pub downloaded: bool,
    /// The article's own page.
    pub info_url: Option<String>,
    /// Magnet and .torrent links in the article's text.
    pub content_links: Vec<String>,
    /// `link` is only a web page, not a torrent.
    pub page_link: bool,
    pub read: bool,
}

/// RSS settings besides the interval, feed list changes, and the notification and e-mail
/// settings, as the services keep them.
pub use bolttorrent_services::{QbImported, QbLook};
pub use bolttorrent_services::{Alerts, FeedOp, Mail, MailSecurity, RssOptions};

pub use bolttorrent_services::{
    Found as SearchResponse, Hit as SearchResult, Indexer, IndexerError, Rule as RssRule,
};
/// Search plugins in qBittorrent's format (bolttorrent_services::plugins).
pub use bolttorrent_services::{
    PluginSearchPage, PluginSettings, PluginUpdated, PluginsView, PythonState, PythonStatus,
    SavedFilter, SavedTab, SearchPlugin, SearchSession,
};

/// The achievements («Награды»): their catalogue and rules live in bolttorrent_services.
pub use bolttorrent_services::{Award, AwardGroup, AwardState, Tier, Unit};

/// Intake's network extras (qBittorrent 5.3), as the engine keeps them.
pub use bolttorrent_core::{BanRule, NetExtras, NetExtrasStatus, NetExtrasView};
pub use bolttorrent_services::{AddressChoice, DynDnsService, WebUiSettings, WebUiStatus, WebUiView};

/// Intake's I2P settings and the SAM session's state.
pub use bolttorrent_core::{I2pSettings, I2pState, I2pView};

/// One HTTP source of a torrent: a BEP 19 web seed or a BEP 17 HTTP seed.
pub use bolttorrent_core::adding::Filed;
pub use bolttorrent_core::{RemovedTracker, web_seeds::HttpSource};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Associations {
    pub torrent: bool,
    pub magnet: bool,
}

/// One connected (or known) peer of a torrent, as rqbit counts it.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct PeerDetail {
    pub addr: String,
    pub client: Option<String>,
    pub conn_kind: Option<String>,
    /// live | connecting | queued | dead | not_needed
    pub state: String,
    pub progress: Option<f32>,
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
    pub down_bps: u64,
    pub up_bps: u64,
    /// The connection is RC4-encrypted (MSE).
    pub encrypted: bool,
    /// qBittorrent's flags ("D U I E H P"); empty while not connected.
    pub flags: String,
    /// Of the pieces we lack, the share this peer has.
    pub relevance: Option<f32>,
    /// The files moving with this peer now.
    pub files: Vec<String>,
    /// How much of what the peer holds came from us.
    pub contribution: f32,
    /// Two letters of the peer's country, when countries are resolved.
    pub country: Option<String>,
    /// The peer's host name, when host names are resolved (Intake only).
    pub host: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct ConnStat {
    pub attempts: u64,
    pub successes: u64,
    pub errors: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DhtStats {
    pub nodes: u32,
    pub outstanding_requests: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SessionStats {
    pub uptime_secs: u64,
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
    pub peers_live: u32,
    pub peers_connecting: u32,
    pub peers_queued: u32,
    pub peers_seen: u32,
    pub peers_dead: u32,
    pub peers_not_needed: u32,
    pub tcp: ConnStat,
    pub utp: ConnStat,
    pub blocked_incoming: u64,
    pub blocked_outgoing: u64,
    pub dht: Option<DhtStats>,
    /// See `bolttorrent_core::SessionStats`: the Statistics dialog's numbers.
    pub wasted_bytes: u64,
    pub requests_answered: u64,
    pub request_latency_ms_total: u64,
    pub io_queued_jobs: u64,
    pub io_queued_bytes: u64,
    pub io_started_jobs: u64,
    pub io_wait_us_total: u64,
    pub announces_in_flight: u32,
    pub all_time_up: u64,
    pub all_time_down: u64,
}

/// BEP 52: the format of a torrent being created.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TorrentFormat {
    #[default]
    V1,
    V2,
    Hybrid,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct CreateRequest {
    pub path: String,
    pub name: Option<String>,
    pub trackers: Vec<String>,
    pub private: bool,
    pub piece_length: Option<u64>,
    pub comment: Option<String>,
    pub output: String,
    /// Seed it right away from where the files are, on this network.
    pub seed: Option<Kind>,
    /// v1, v2 or hybrid.
    pub format: TorrentFormat,
    /// The tier of each tracker in `trackers` (an empty line in the box starts a new tier).
    pub tracker_tiers: Vec<u32>,
    /// HTTP web seeds (BEP 19).
    pub web_seeds: Vec<String>,
    /// `source` in the info dict.
    pub source: Option<String>,
    /// Leave out files and folders whose names start with a dot.
    pub ignore_dotfiles: bool,
    /// v1: put files of at least this many bytes at piece boundaries (pad files).
    pub align_files_from: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Created {
    pub info_hash: String,
    pub name: String,
    pub total_bytes: u64,
    pub piece_length: u64,
    pub pieces: u32,
    pub file: String,
    /// BEP 52: the v2 info hash of a v2 or hybrid torrent.
    pub info_hash_v2: Option<String>,
    /// The file was made, but the list did not take it: why, in the engine's words.
    pub seed_error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            LogLevel::Error => "ERROR",
            LogLevel::Warn => "WARN",
            LogLevel::Info => "INFO",
            LogLevel::Debug => "DEBUG",
            LogLevel::Trace => "TRACE",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct LogLine {
    pub at_ms: u64,
    pub level: LogLevel,
    pub target: String,
    pub text: String,
}

impl Torrent {
    /// Match an already validated prefix of the v1 or v2 info hash (BEP 52).
    #[allow(dead_code)]
    pub(crate) fn hash_prefix(&self, q: &str) -> bool {
        let prefix = |h: &str| h.get(..q.len()).is_some_and(|p| p.eq_ignore_ascii_case(q));
        prefix(&self.info_hash) || self.info_hash_v2.as_deref().is_some_and(prefix)
    }
}
