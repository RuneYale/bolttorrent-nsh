//! Everything the window asks of the engine: ui/src/app/api/api.ts as a trait. Two
//! implementations: `DemoBackend` (made-up data, `--demo`) and, in phase 3, `LiveBackend` over
//! bolttorrent_services.
//!
//! Every engine call returns a `'static` future: the live backend runs it on its tokio runtime,
//! the window awaits it from a GPUI task (`AppModel::act`). Window controls and file pickers are
//! not here: the window uses GPUI for those (`cx.prompt_for_paths`, `cx.prompt_for_new_path`), and
//! the calls that needed a picker in api.ts (`saveTorrent`, `saveCachedTorrent`) take the chosen
//! path instead.

pub mod demo;
pub mod live;
pub mod types;

use std::sync::Arc;

use futures::future::BoxFuture;

pub use bolttorrent_core::{Batch, TorrentMeta};
pub use types::*;

/// Window-level commands relayed from `bolttorrent_services::ServiceEvent`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowAction {
    Show,
    SettingsChanged,
    Exit,
}

/// What every engine call returns.
pub type Call<T> = BoxFuture<'static, anyhow::Result<T>>;

/// Everything the engine tells the window without being asked, in one stream
/// (`Backend::events`). api.ts had a callback per kind of news.
#[derive(Clone, Debug)]
pub enum BackendEvent {
    /// About once a second: a fresh snapshot (`onSnapshot`).
    Snapshot(Arc<Snapshot>),
    /// New log lines (`onLog`).
    Log(Vec<LogLine>),
    /// Feeds or their items changed (`onRssChanged`).
    RssChanged,
    /// Paths and magnet links passed on the command line of a second launch (`onOpen`).
    Opened(Vec<String>),
    DiskGuardPaused(String),
    /// All downloads are done and the computer will sleep or shut down in `seconds`
    /// (`onAfterDone`).
    AfterDone {
        action: AfterDone,
        seconds: u64,
    },
    /// Downloads, network status or the selected power action changed during the countdown.
    AfterDoneCancelled,
    /// The power action was used, or its countdown was cancelled by hand: the choice is
    /// "nothing" again.
    AfterDoneOver,
    /// Every achievement, after an unlock or a change of progress.
    Achievements(Vec<AwardState>),
    /// What is known of a new version of BoltTorrent changed.
    Update(Box<UpdateView>),
}

/// api.ts method by method, in its order. Names are snake_case; two differ: `events()` of api.ts
/// (the event journal) is `engine_events()` here, because `events()` is the news stream.
pub trait Backend: Send + Sync + 'static {
    /// `demo` of api.ts: the window runs on made-up data.
    fn is_demo(&self) -> bool;

    /// The news stream. There is one subscriber, the `AppModel`: receivers of one channel share
    /// its messages rather than each getting a copy.
    fn events(&self) -> async_channel::Receiver<BackendEvent>;

    fn snapshot(&self) -> Call<Snapshot>;
    fn history(&self, span: ChartSpan) -> Call<History>;
    /// What each torrent moved between two moments of the history of `span` (the hero's brush).
    fn window(&self, span: ChartSpan, from_unix: u64, to_unix: u64) -> Call<Vec<WindowShare>>;
    /// `events()` of api.ts: the journal of engine events, newest first.
    fn engine_events(&self) -> Call<Vec<EngineEvent>>;
    fn daily(&self) -> Call<DailyHistory>;
    fn files(&self, hash: &str) -> Call<Vec<FileRow>>;
    fn haves(&self, hash: &str) -> Call<Haves>;
    /// Bytes the torrent uploaded in each of the last 30 minutes, oldest first (30 values; the
    /// last is the current minute so far).
    fn minutes(&self, hash: &str) -> Call<Vec<u64>>;
    /// The torrent's upload by the quarter of a day, a month back.
    fn upload_days(&self, hash: &str) -> Call<UploadDays>;

    /// A link for Air is resolved through the adapter, one for Intake on the regular network.
    fn preview(&self, source: Source, air_folder: Option<String>, kind: Kind) -> Call<Preview>;
    /// Returns the info hash of the added torrent.
    fn add(&self, req: AddRequest) -> Call<String>;
    /// Pauses or resumes one torrent, or several at once (`Engine::set_paused_many`: several
    /// leave the finished ones at their limits alone when a paused one is among them).
    fn set_paused(&self, hashes: Vec<String>, paused: bool) -> Call<Batch>;
    /// "Pause all" and "Resume all" of one network, or of both.
    fn pause_all(&self, kind: Option<Kind>, paused: bool) -> Call<Batch>;
    fn recheck(&self, hash: &str) -> Call<()>;
    fn recheck_many(&self, hashes: Vec<String>) -> Call<Batch>;
    fn remove_many(&self, hashes: Vec<String>, delete_files: bool) -> Call<Batch>;
    fn set_files(&self, hash: &str, files: Vec<u32>) -> Call<()>;
    fn move_in_queue(&self, hash: &str, pos: u32) -> Call<()>;
    fn set_ratio(&self, hash: &str, ratio: Option<f32>) -> Call<()>;
    fn set_speed_mode(&self, mode: SpeedMode) -> Call<()>;
    fn set_max_active(&self, n: u32) -> Call<()>;
    fn set_default_ratio(&self, ratio: Option<f32>) -> Call<()>;

    /// Full peer list of a torrent: address, client, TCP/uTP, state, traffic.
    fn peers(&self, hash: &str) -> Call<Vec<PeerDetail>>;
    fn session_stats(&self) -> Call<SessionStats>;
    /// KiB/s; None = no cap.
    fn set_limits(&self, upload_kib: Option<u32>, download_kib: Option<u32>) -> Call<()>;
    /// The caps outside the schedule's hours; while those are on, they wait for their end.
    fn set_normal_limits(&self, upload_kib: Option<u32>, download_kib: Option<u32>) -> Call<()>;
    /// LSD and UPnP exist only for Intake; Air refuses them.
    fn set_network(&self, kind: Kind, net: NetworkSettings) -> Call<()>;
    /// "ip:port" per line; returns how many were accepted.
    fn add_peers(&self, hash: &str, peers: Vec<String>) -> Call<u32>;
    /// Copies the torrent's .torrent file to `to` (the window asked where with
    /// `cx.prompt_for_new_path`).
    fn save_torrent(&self, hash: &str, to: String) -> Call<()>;
    /// The same for a torrent seen only in a preview (magnet or link).
    fn save_cached_torrent(&self, info_hash: &str, to: String) -> Call<()>;
    fn create_torrent(&self, req: CreateRequest) -> Call<Created>;
    /// (done, total) bytes while a .torrent is being created.
    fn create_progress(&self) -> Call<Option<(u64, u64)>>;
    /// Stops the torrent being created (it then fails with "cancelled").
    fn cancel_create(&self) -> Call<()>;
    /// Opens the file (or, without an index, a playlist of the torrent) in the default player.
    fn open_in_player(&self, hash: &str, file_index: Option<u32>) -> Call<()>;
    fn logs(&self) -> Call<Vec<LogLine>>;

    fn app_settings(&self) -> Call<AppSettings>;
    /// Some saved settings could not be read at this start: the copy of the file as it was.
    fn damaged_settings(&self) -> Option<String> {
        None
    }
    fn set_app_settings(&self, s: AppSettings) -> Call<()>;
    /// Saves only what differs between `base` (the settings as the window last read them) and
    /// `next`, over the settings as they are now.
    fn edit_app_settings(&self, _base: AppSettings, next: AppSettings) -> Call<()> {
        self.set_app_settings(next)
    }
    fn free_space(&self, path: &str) -> Call<Option<u64>>;
    /// Opens the folder (or selects the file) in Explorer.
    fn reveal(&self, path: &str) -> Call<()>;
    fn cancel_after_done(&self) -> Call<()>;

    // ---- per torrent -------------------------------------------------------------------------
    /// KiB/s and peers; None = no cap of its own.
    fn set_torrent_limits(
        &self,
        hash: &str,
        up_kib: Option<u32>,
        down_kib: Option<u32>,
        peer_limit: Option<u32>,
    ) -> Call<()>;
    fn set_file_priority(&self, hash: &str, indices: Vec<u32>, priority: Priority) -> Call<()>;
    fn trackers(&self, hash: &str) -> Call<Vec<TrackerRow>>;
    fn add_trackers(&self, hash: &str, urls: Vec<String>) -> Call<()>;
    /// By its address (`TrackerRow::id`); gives back what `restore_tracker` puts in its place.
    fn remove_tracker(&self, hash: &str, id: u64) -> Call<RemovedTracker>;
    fn restore_tracker(&self, hash: &str, tracker: RemovedTracker) -> Call<()>;
    fn reannounce(&self, hash: &str) -> Call<()>;
    /// Intake only: moves the files and carries on from the new folder.
    fn move_storage(&self, hash: &str, folder: String) -> Call<()>;
    /// Air only: seeds from a folder the owner has already put the files in (nothing is moved;
    /// the files are checked, then verified again).
    fn relocate(&self, hash: &str, folder: String) -> Call<()>;
    fn set_forced(&self, hash: &str, forced: bool) -> Call<()>;
    fn set_torrent_meta(
        &self,
        hash: &str,
        name: Option<String>,
        category: Option<String>,
        tags: Vec<String>,
    ) -> Call<()>;
    fn set_torrents_meta(&self, edits: Vec<TorrentMeta>) -> Call<Batch>;
    fn torrent_info(&self, hash: &str) -> Call<TorrentInfo>;
    fn magnet_link(&self, hash: &str) -> Call<String>;
    fn set_engine_options(&self, o: EngineOptions) -> Call<()>;
    fn set_categories(&self, categories: Vec<Category>) -> Call<()>;
    /// Renames a category for its torrents, the watched folders and the RSS rules.
    fn rename_category(&self, from: &str, to: &str) -> Call<()>;
    /// `set_categories`, and the torrents of `filed` go back where they were filed.
    fn restore_categories(&self, categories: Vec<Category>, filed: Vec<Filed>) -> Call<()>;
    fn ban_peer(&self, addr: &str) -> Call<()>;
    /// Restarts that tab's session.
    fn set_encryption(&self, kind: Kind, mode: Encryption) -> Call<()>;
    fn set_super_seeding(&self, hash: &str, on: bool) -> Call<()>;
    /// A number fixes the port; None picks a new free one and keeps it.
    fn set_ports(&self, air: Option<u16>, intake: Option<u16>) -> Call<()>;
    fn adapters(&self) -> Call<Vec<AdapterInfo>>;
    /// None = follow Windows routing.
    /// Binds Air to this adapter (None: the one config.toml names); Air restarts on it.
    fn set_air_adapter(&self, name: Option<String>) -> Call<()>;
    fn set_intake_adapter(&self, name: Option<String>) -> Call<()>;
    fn unban_peer(&self, ip: &str) -> Call<()>;
    /// What a qBittorrent on this computer has that is not here yet.
    fn qb_look(&self) -> Call<QbLook>;
    /// Torrents done and all of them, while `qb_import` runs.
    fn qb_progress(&self) -> Option<(usize, usize)>;
    /// Adds qBittorrent's torrents to Intake where their files are; `stopped`: all stopped.
    fn qb_import(&self, stopped: bool) -> Call<QbImported>;

    // ---- automation --------------------------------------------------------------------------
    fn rss_feeds(&self) -> Call<Vec<RssFeed>>;
    /// Returns the new feed's id.
    fn rss_add_feed(&self, url: String, name: Option<String>) -> Call<String>;
    fn rss_remove_feed(&self, id: &str) -> Call<()>;
    fn rss_set_feed(&self, id: &str, name: String, enabled: bool) -> Call<()>;
    fn rss_refresh(&self, id: Option<String>) -> Call<()>;
    fn rss_items(&self, feed_id: Option<String>) -> Call<Vec<RssItem>>;
    fn rss_rules(&self) -> Call<Vec<RssRule>>;
    fn rss_set_rules(&self, rules: Vec<RssRule>) -> Call<()>;
    /// Item ids the rule would take right now.
    fn rss_test_rule(&self, rule: RssRule) -> Call<Vec<String>>;
    fn indexers(&self) -> Call<Vec<Indexer>>;
    fn set_indexers(&self, indexers: Vec<Indexer>) -> Call<()>;
    fn search(&self, query: String, category: Option<String>) -> Call<SearchResponse>;
    fn associations(&self) -> Call<Associations>;
    fn set_associations(&self, a: Associations) -> Call<()>;

    // ---- achievements ------------------------------------------------------------------------
    /// Every achievement with its progress and unlock date, in the catalogue's order.
    fn achievements(&self) -> Call<Vec<AwardState>>;
    /// The window has shown the toasts of these unlocks.
    fn achievements_seen(&self, awards: Vec<Award>) -> Call<()>;
    /// The gallery was opened (one of the secrets waits for that on a certain day).
    fn achievements_opened(&self) -> Call<()>;

    /// Demo only: drop or bring back the adapter (Ctrl+Shift+L). The live engine ignores it.
    fn toggle_adapter(&self) {}

    // ---- peers, sources, availability (qBittorrent parity) -----------------------------------
    /// How many connected peers have each piece; empty while the torrent is not running.
    fn piece_availability(&self, hash: &str) -> Call<Vec<u32>>;
    /// The torrent's HTTP sources: BEP 19 web seeds and BEP 17 HTTP seeds in one list.
    fn web_seeds(&self, hash: &str) -> Call<Vec<HttpSource>>;
    /// Replaces them (Intake only); each keeps its kind.
    fn set_web_seeds(&self, hash: &str, urls: Vec<HttpSource>) -> Call<()>;
    // ---- Intake's network extras (qBittorrent 5.3) ---------------------------------------------
    /// Trackers added to new downloads, anonymous mode, the embedded tracker, tracker
    /// behaviour, and what NAT-PMP and the embedded tracker are doing.
    fn net_extras(&self) -> Call<NetExtrasView>;
    fn set_net_extras(&self, settings: NetExtras) -> Call<()>;
    // ---- how a download fetches and stores its data (Intake) -------------------------------
    /// Pieces in the torrent's order (qBittorrent's "Download in sequential order").
    fn set_sequential(&self, hash: &str, on: bool) -> Call<()>;
    /// The first and last pieces of each file before the others.
    fn set_first_last_pieces(&self, hash: &str, on: bool) -> Call<()>;
    /// Renames a file, or a folder (every file under it): `from` is its path as `files` gives it.
    fn rename_path(&self, hash: &str, from: Vec<String>, new_name: String) -> Call<()>;
    /// Preallocation, the folder for incomplete downloads (None = off) and the `.!qB` ending.
    fn set_disk_options(
        &self,
        preallocate: bool,
        incomplete_folder: Option<String>,
        incomplete_ext: bool,
    ) -> Call<()>;
    // ---- share limits, queue extras, rate-limit rules ----------------------------------------
    /// The share limit action, inactive seeding time, match all, the overall queue cap and the
    /// slow-torrent exemption.
    fn set_share_settings(&self, share: ShareSettings) -> Call<()>;
    /// The downloads these global limits would remove at once, though nothing removes them now
    /// (true: with their files).
    fn would_remove(&self, limits: ShareTry) -> Call<Vec<(String, bool)>>;
    /// Keeps these downloads whatever the global action becomes.
    fn keep_at_limit(&self, hashes: Vec<String>) -> Call<()>;
    /// Rate-limit rules, upload slots, outgoing connections of seeds and requests per peer.
    fn set_peer_rules(&self, rules: PeerRules) -> Call<()>;
    /// The Quiet mode's upload and download limits, KiB/s; None = as before.
    fn set_alt_limits(&self, up_kib: Option<u32>, down_kib: Option<u32>) -> Call<()>;
    /// A torrent's share limits: each global, none or its own, and its action (None = global).
    fn set_share_limits(&self, hash: &str, limits: SeedLimits) -> Call<()>;
    // ---- adding and placing (qBittorrent's Options → Downloads) ------------------------------
    /// Replaces the adding options; the engine keeps the download folder of automatic mode.
    fn set_adding(&self, adding: AddingSettings) -> Call<()>;
    /// Automatic torrent management of one download (Intake).
    fn set_auto_tmm(&self, hash: &str, on: bool) -> Call<()>;
    // ---- the qBittorrent-compatible Web UI ---------------------------------------------------
    /// Its settings (never the password), what it is doing and the addresses it can use.
    fn webui(&self) -> Call<WebUiView>;
    /// Saves its settings; `password`: a new one (kept only as a hash), None keeps the old.
    fn set_webui(&self, settings: WebUiSettings, password: Option<String>) -> Call<()>;
    // ---- the session and Behaviour (qBittorrent 5.3) ----------------------------------------
    /// Pauses or resumes the session of `kind` (None: both): resuming starts exactly the
    /// torrents the pause stopped. Returns how many changed.
    fn pause_session(&self, kind: Option<Kind>, paused: bool) -> Call<usize>;
    /// Start paused, Mark-of-the-Web, peer timeouts and DHT entry points.
    fn set_engine_behaviour(&self, behaviour: EngineBehaviour) -> Call<()>;
    // ---- notifications, e-mail, external programs and RSS (qBittorrent 5.3 / 5.4) -----------
    /// The password of the e-mail settings only says whether one is saved (`Some("")`).
    fn alerts(&self) -> Call<Alerts>;
    /// `password`: Some(new) replaces the saved SMTP password (empty removes it), None keeps it.
    fn set_alerts(&self, alerts: Alerts, password: Option<String>) -> Call<()>;
    /// Sends a test e-mail with these settings (`password` as in `set_alerts`); returns to whom.
    fn send_test_mail(&self, mail: Mail, password: Option<String>) -> Call<String>;
    fn rss_options(&self) -> Call<RssOptions>;
    fn set_rss_options(&self, options: RssOptions) -> Call<()>;
    /// Every folder of the feed list in the user's order, the empty ones too.
    fn rss_folders(&self) -> Call<Vec<String>>;
    /// Folders, moving feeds and folders, read marks.
    fn rss_feed_op(&self, op: FeedOp) -> Call<()>;
    /// The rules as qBittorrent's `download_rules.json`.
    fn rss_rules_to_qb(&self, rules: Vec<RssRule>) -> Call<String>;
    /// Rules read from qBittorrent's JSON (not saved until the rules are).
    fn rss_rules_from_qb(&self, json: String) -> Call<Vec<RssRule>>;
    // ---- search plugins (qBittorrent's search engine) ----------------------------------------
    /// Python, the installed plugins and the search settings (`fresh_python` looks for Python
    /// again).
    fn search_plugins(&self, fresh_python: bool) -> Call<PluginsView>;
    fn set_plugin_settings(&self, s: PluginSettings) -> Call<()>;
    fn set_plugin_enabled(&self, id: &str, on: bool) -> Call<()>;
    /// A .py file's path or an http(s) link to one.
    fn install_plugin(&self, source: String) -> Call<SearchPlugin>;
    fn uninstall_plugin(&self, id: &str) -> Call<()>;
    /// Installs newer versions from the official index; returns what was updated.
    fn update_plugins(&self) -> Call<Vec<PluginUpdated>>;
    /// Starts every enabled plugin that knows `category`; returns the search to poll.
    fn plugin_search_start(&self, query: String, category: String) -> Call<u64>;
    fn plugin_search_poll(&self, job: u64, from: usize) -> Call<PluginSearchPage>;
    fn plugin_search_stop(&self, job: u64) -> Call<()>;
    /// The plugin downloads its result itself; returns the saved .torrent's path.
    fn plugin_download(&self, plugin: &str, url: &str) -> Call<String>;
    /// The search tabs and query history kept between restarts.
    fn search_session(&self) -> Call<SearchSession>;
    fn set_search_session(&self, s: SearchSession) -> Call<()>;
    // ---- I2P (Intake, qBittorrent 5.3) ---------------------------------------------------------
    /// I2P settings and what the SAM session is doing.
    fn i2p(&self) -> Call<I2pView>;
    /// Saves them; Intake's session restarts with them.
    fn set_i2p(&self, settings: I2pSettings) -> Call<()>;
    // ---- the session's pause, as the engine keeps it ------------------------------------------
    /// Whether the session of `kind` (None: either) is paused: the engine's own state, which
    /// holds also when no torrent waits for the pause.
    fn session_paused(&self, kind: Option<Kind>) -> bool;
    /// Whether files are being moved or deleted now: quitting waits for that.
    fn moves_running(&self) -> bool {
        false
    }
    /// Quitting: no finished download starts its move any more.
    fn hold_new_moves(&self) {}
    // ---- updates of BoltTorrent itself (`bolttorrent_services::update`) ------------------------------
    fn update_view(&self) -> UpdateView;
    /// These three answer at once; how it goes comes as `BackendEvent::Update`.
    fn check_update(&self) -> Call<()>;
    fn download_update(&self) -> Call<()>;
    fn cancel_update(&self) -> Call<()>;
    /// Starts the installer of the downloaded version; the window then quits. `minimized`: where
    /// BoltTorrent comes back.
    fn install_update(&self, minimized: bool) -> Call<()>;
    /// A restart would cut something off: a file sent to a player, a move of files.
    fn busy(&self) -> bool {
        false
    }
}

/// A ready answer, for implementations that know it at once.
pub fn ready<T: Send + 'static>(v: anyhow::Result<T>) -> Call<T> {
    Box::pin(futures::future::ready(v))
}
