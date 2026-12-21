//! Air uses the configured adapter. Intake can use its own adapter or system routing.
//!
//! The kill switch has two layers:
//!
//! 1. every socket of the Air session is bound to the adapter (its address, plus the Windows
//!    `IP_UNICAST_IF` option), so packets cannot take another route even for an instant;
//! 2. the supervisor checks the adapter every `check_interval_ms` and, as soon as it is gone or
//!    its address changed, stops the Air session. When the adapter is back, a new session is
//!    started and the torrents are restored from `seeds.json` (resume data makes this fast).

use std::{
    collections::{HashMap, HashSet, VecDeque},
    future::Future,
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    num::NonZeroU32,
    path::{Component, MAIN_SEPARATOR, Path, PathBuf},
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, anyhow, bail, ensure};
use bytes::Bytes;
pub use librqbit::FileStream;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ConnectionKind, ConnectionOptions,
    CreateTorrentOptions, CreateTorrentProgress, DhtSessionConfig, Id20, IpRanges, ListenerMode,
    ListenerOptions, Magnet, ManagedTorrent, PeerConnectionOptions, PeerStatsFilter,
    PeerStatsFilterState, Session, SessionOptions, SessionPersistenceConfig, TorrentStatsState,
    TrackerStatus,
    api::TorrentIdOrHash,
    create_torrent,
    dht::DhtPersistenceConfig,
    dualstack::socket::probe_listen_port,
    limits::{Limits, LimitsConfig},
    spawn_utils::BlockingSpawner,
    storage::{
        StorageFactoryExt, readonly::ReadOnlyStorageFactory,
    },
};
use parking_lot::Mutex;
use tokio::{sync::watch, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use crate::{
    adding::Filed,
    adapter::{self, AdapterInfo, AdapterProbe, AdapterRow, IntakeBinding},
    config::{Config, EXAMPLE_DIR},
    preflight::{Analysis, Metainfo, analyze_metainfo, validate_component},
    status::{
        AirReach, DhtStats, Event, EventKind, FileRow, History, IntakeLink, Link, PeerDetail,
        PeerRow, RemovedTracker, SeedState, SessionStats, Snapshot, TorrentInfo, TorrentRow,
        TrackerListRow, TrackerRow, WindowShare, host_of, sanitize,
    },
    store::{
        Category, DailyArchive, DayPeak, DayTotals, EncryptionMode, EngineSettings, FilePriority,
        Kind, PauseReason, Seed, SpeedMode, Store, TrackerEntry,
    },
    telemetry::{Fetching, Observation, Telemetry, unix_now},
    trend::{ChartSpan, UploadDays},
};

mod batch;
pub use batch::{Batch, TorrentMeta};
mod blocklist;
mod extras;
mod i2p_api;
mod qb_disk;
mod paths;
mod moves;
use paths::{check_output_paths, normalize_path_case, path_key};
use qb_disk::piece_order;
/// Content layout, excluded names, stop conditions, automatic management and the rest of
/// qBittorrent's adding options, as the engine applies them.
mod placing;
/// qBittorrent's content and root paths and current tracker, for external programs.
mod program_values;
pub use program_values::ProgramValues;

/// The engine-wide options the window sets in one go (`Engine::set_engine_options`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EngineOptions {
    /// Most peers connected at once per session. None = no cap. Restarts the sessions.
    pub peer_limit_global: Option<u32>,
    /// Peer limit given to new torrents.
    pub peer_limit_default: Option<u32>,
    /// Finished downloads seeding at once.
    pub max_active_seeds: Option<u32>,
    /// Seeding time limit given to new downloads, minutes.
    pub default_seed_time_mins: Option<u32>,
    /// Where finished downloads are moved.
    pub move_completed_to: Option<PathBuf>,
    /// http(s) URL or local file of IP ranges to refuse.
    pub blocklist: Option<String>,
    /// socks5:// or socks5h:// proxy for Intake. Restarts Intake.
    pub intake_proxy: Option<String>,
}

#[derive(Debug, Clone)]
pub enum Source {
    File(PathBuf),
    Magnet(String),
    /// An http(s) link to a .torrent file.
    Url(String),
}

/// Largest .torrent file downloaded from a link.
const MAX_TORRENT_DOWNLOAD: usize = 10 * 1024 * 1024;
/// Redirects followed when downloading a .torrent file.
const MAX_TORRENT_REDIRECTS: usize = 5;
/// DHT entry points, resolved through the adapter's DNS client only.
const DHT_BOOTSTRAP: [&str; 4] = [
    "router.bittorrent.com:6881",
    "dht.transmissionbt.com:6881",
    "dht.libtorrent.org:25401",
    "router.utorrent.com:6881",
];

/// What `Engine::create_torrent` makes.
#[derive(Debug, Clone, Default)]
pub struct CreateRequest {
    /// A file or a folder.
    pub path: PathBuf,
    /// The torrent's name. Default: the name of the file or folder.
    pub name: Option<String>,
    /// Announce URLs (http, https, udp), in order; each one is a tier of its own.
    pub trackers: Vec<String>,
    /// Sets `private=1`: no DHT, PEX or LSD for this torrent in any client.
    pub private: bool,
    /// A power of two from 16 KiB to 64 MiB. None = about 1500 pieces.
    pub piece_length: Option<u32>,
    pub comment: Option<String>,
    /// Where to write the .torrent file.
    pub output: PathBuf,
    /// Seed it right away from `path`, on this network.
    pub seed: Option<Kind>,
    /// v1 (default), v2 or hybrid (BEP 52).
    pub format: librqbit::TorrentFormat,
    /// The tier of each tracker in `trackers`. Empty: each tracker its own tier.
    pub tracker_tiers: Vec<u32>,
    /// BEP 19 web seeds (http, https).
    pub web_seeds: Vec<String>,
    /// `source` in the info dict (private trackers).
    pub source: Option<String>,
    /// Leave out files and folders whose names start with a dot.
    pub ignore_dotfiles: bool,
    /// v1 only: pad files put files of at least this many bytes at piece boundaries.
    pub align_files_from: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct Created {
    pub info_hash: String,
    pub name: String,
    pub total_bytes: u64,
    pub piece_length: u32,
    pub pieces: u32,
    /// The .torrent file written.
    pub file: PathBuf,
    /// BEP 52: the v2 info hash (64 hex digits) of a v2 or hybrid torrent.
    pub info_hash_v2: Option<String>,
    /// The file was made, but the list did not take it: why.
    pub seed_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PreviewFile {
    pub index: usize,
    pub path: Vec<String>,
    pub length: u64,
}

#[derive(Debug, Clone)]
pub struct Preview {
    pub info_hash: String,
    pub name: String,
    pub total_bytes: u64,
    pub private: bool,
    pub tracker_hosts: Vec<String>,
    pub files: Vec<PreviewFile>,
    pub already: Option<Kind>,
    pub air: Option<Analysis>,
    /// The files a magnet link's `so=` chooses; None: all.
    pub select_only: Option<Vec<usize>>,
    /// BEP 52: the v2 info hash of a v2 or hybrid torrent.
    pub info_hash_v2: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AddRequest {
    pub source: Source,
    pub kind: Kind,
    pub folder: PathBuf,
    pub only_files: Option<Vec<usize>>,
    pub start_paused: bool,
    /// Use the engine's default_ratio_limit for the default offered to users.
    /// None explicitly means unlimited seeding.
    pub ratio_limit: Option<f32>,
    /// Layout, category, automatic mode, stop condition, queue place, skipping the check.
    pub opts: crate::adding::AddOptions,
}

#[derive(Clone)]
struct ResolvedMagnet {
    bytes: Bytes,
    peers: Vec<SocketAddr>,
}

#[derive(Clone)]
pub struct Engine {
    shared: Arc<Shared>,
    handle: tokio::runtime::Handle,
}

struct View {
    link: Link,
    intake_link: IntakeLink,
    air_up_since_unix: Option<u64>,
    intake_binding: Option<IntakeBinding>,
    sessions: Sessions,
}

#[derive(Clone, Default)]
struct Sessions {
    air: Option<Arc<Session>>,
    intake: Option<Arc<Session>>,
}

impl Sessions {
    fn get(&self, kind: Kind) -> Option<&Arc<Session>> {
        match kind {
            Kind::Air => self.air.as_ref(),
            Kind::Intake => self.intake.as_ref(),
        }
    }
}

#[derive(Clone, Copy)]
struct PeerUploadSample {
    uploaded_bytes: u64,
    at: Instant,
}

type PeerUploadSamples = HashMap<(Id20, String), PeerUploadSample>;

#[derive(Clone, Copy)]
struct PeerTrafficSample {
    downloaded_bytes: u64,
    uploaded_bytes: u64,
    at: Instant,
}

/// Clears the "torrent being created" slot when the creation ends, however it ends.
struct CreatingSlot<'a>(&'a Mutex<Option<Arc<CreateTorrentProgress>>>);

impl Drop for CreatingSlot<'_> {
    fn drop(&mut self) {
        *self.0.lock() = None;
    }
}

/// Lowers the "a worker runs the pending moves" flag when the worker ends, however it ends.
struct WorkerFlag<'a>(&'a AtomicBool);

impl Drop for WorkerFlag<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// A finished download waiting to be moved to `move_completed_to`.
struct PendingMove {
    hash: String,
    /// A later manual move takes priority over this queued completion.
    from: PathBuf,
    finished_unix: u64,
    /// Its "Download complete" event waits for the move, so the program run on completion
    /// gets the folder the files are in.
    done_event: bool,
}

/// How long a finished download waits before its failed move to its own folder is tried
/// again: 5 minutes after the first failure, twice as long after each next one, at most 6
/// hours. A restart or a move by hand tries at once.
fn move_retry_delay(failures: u32) -> Duration {
    let minutes = 5u64.saturating_mul(1 << failures.saturating_sub(1).min(16));
    Duration::from_secs(minutes.min(6 * 60) * 60)
}

/// A move refused only because another move is putting files where this one would: tried
/// again once that move is over.
#[derive(Debug)]
struct MoveBusy(String);

impl std::fmt::Display for MoveBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MoveBusy {}

/// A .torrent file downloaded for a preview.
struct FetchedUrl {
    kind: Kind,
    url: String,
    hash: Id20,
    bytes: Bytes,
    at: Instant,
}

/// A release is often updated under the same address: after this long the address is asked again.
const FETCHED_URL_LIFE: Duration = Duration::from_secs(10 * 60);

/// How many magnet links look for their metadata at the same time in one session.
const MAGNET_LOOKUPS: usize = 8;

type MagnetLock = Arc<tokio::sync::Mutex<()>>;

/// Where several of these locks are held at once, they are taken in this order, or two threads
/// wait for each other for good: `options_lock`, `moves_in_flight`, `op_lock`,
/// `peer_upload_samples`, `view`, `store`, `share_watch`, `metadata`, `seed_errors`,
/// `telemetry`, `peer_detail_samples`, then `notice` and `blocklist`, or the queues of finished
/// downloads (`placing`, `motw`, `move_failures`, `pending_moves`, `moving_soon`, `moving`,
/// `move_shares`). `magnets` goes before `urls`; the others are held alone.
struct Shared {
    cfg: Config,
    data_dir: PathBuf,
    probe: Arc<dyn AdapterProbe>,
    store: Mutex<Store>,
    view: Mutex<View>,
    /// Serialises session lifecycle, queue decisions, and commands.
    op_lock: tokio::sync::Mutex<()>,
    snap_tx: watch::Sender<Arc<Snapshot>>,
    shutdown: CancellationToken,
    notice: Mutex<Option<String>>,
    metadata: Mutex<HashMap<String, Arc<Metainfo>>>,
    /// One lookup per magnet link: whoever else asks for the same one waits and takes its answer.
    magnet_locks: Mutex<HashMap<(Kind, Id20), MagnetLock>>,
    air_magnet_slots: tokio::sync::Semaphore,
    intake_magnet_slots: tokio::sync::Semaphore,
    magnets: Mutex<VecDeque<(Kind, Id20, ResolvedMagnet)>>,
    /// Full metainfo downloaded from each URL, including its tracker fields: from a preview to
    /// its add, so a one-time link is asked once.
    urls: Mutex<VecDeque<FetchedUrl>>,
    telemetry: Mutex<Telemetry>,
    /// Held while the chart's history is written: the last copy taken is the last one written.
    trend_file: Mutex<()>,
    adapter_was_down: Mutex<bool>,
    peer_upload_samples: Mutex<PeerUploadSamples>,
    peer_detail_samples: Mutex<HashMap<(Id20, String), PeerTrafficSample>>,
    creating: Mutex<Option<Arc<CreateTorrentProgress>>>,
    seed_errors: Mutex<HashMap<String, String>>,
    next_air_start_after: Mutex<Option<Instant>>,
    next_intake_start_after: Mutex<Option<Instant>>,
    upload_limiter: Arc<Limits>,
    supervisor: Mutex<Option<JoinHandle<()>>>,
    /// Downloads whose files are being moved, with their new folder. They stay out of the
    /// session until the move ends, and their new paths count as taken.
    moving: Mutex<HashMap<String, PathBuf>>,
    /// Downloads whose interrupted move could not be recovered, with the reason. They are in
    /// `moving` too, and wait for the user (`moves.rs`).
    held_moves: Mutex<HashMap<String, String>>,
    /// Air's files while a session restores its downloads (`remember_air_files`).
    air_files: Mutex<Option<Arc<paths::Owned>>>,
    /// Removed downloads whose files are being deleted, with their folder: their names stay
    /// taken until that is over (`placing.rs`).
    deleting: Mutex<HashMap<String, (PathBuf, Arc<Metainfo>)>>,
    /// Interrupted moves with files to copy back, started by the next tick.
    recoveries: Mutex<Vec<moves::journal::Unfinished>>,
    /// How far each of them is, and the just finished ones waiting for their turn to move.
    move_shares: Mutex<HashMap<String, Arc<moves::MoveShare>>>,
    /// Moves release op_lock for slow copies. Shutdown still needs their commit or rollback.
    moves_in_flight: tokio::sync::RwLock<()>,
    /// Finished downloads waiting to be moved to `move_completed_to`, oldest first. One worker
    /// moves them one after another.
    pending_moves: Mutex<VecDeque<PendingMove>>,
    move_worker: AtomicBool,
    /// `Engine::hold_new_moves`.
    moves_held: AtomicBool,
    /// The downloads the worker took from `pending_moves` and has not finished with.
    moving_soon: Mutex<HashSet<String>>,
    /// The loaded blocklist and where it came from.
    blocklist: Mutex<Option<(String, Arc<IpRanges>)>>,
    /// Told when saved options name another list, or none (`blocklist.rs`).
    blocklist_changed: tokio::sync::Notify,
    /// One change of the engine options at a time, the blocklist download included; kept apart
    /// from `op_lock` so a slow blocklist never holds up the kill switch.
    options_lock: tokio::sync::Mutex<()>,
    /// Downloads already told that their udp:// trackers are skipped behind Intake's proxy.
    udp_skipped: Mutex<HashSet<String>>,
    retracker_skipped: Mutex<HashSet<String>>,
    /// Intake's network extras (`extras.rs`).
    extras: extras::Extras,
    /// Where the files of each download open in the Intake session are (`disk`).
    layouts: Mutex<HashMap<String, Arc<crate::disk::DiskLayout>>>,
    /// Slow torrents and share-limit removals between ticks (`share`).
    share_watch: Mutex<crate::share::Watch>,
    /// Work on completed downloads left for the next tick (`placing.rs`).
    placing: placing::Pending,
    /// Finished downloads whose move to their folder failed: (when it is tried again,
    /// failures so far). Kept for this run only.
    move_failures: Mutex<HashMap<String, (Instant, u32)>>,
    /// Finished downloads whose files get their Mark-of-the-Web (`session_ctl.rs`).
    motw: Mutex<Vec<String>>,
}

mod limits_api;
/// The session's pause, starting paused, Mark-of-the-Web and the Advanced options.
mod session_ctl;


impl Engine {
    /// Starts Intake on `handle` and starts Air when the adapter is up.
    pub fn start(
        cfg: Config,
        probe: Arc<dyn AdapterProbe>,
        handle: tokio::runtime::Handle,
    ) -> anyhow::Result<Self> {
        Self::start_inner(cfg, probe, handle, true)
    }

    /// Builds the engine state without starting networking, for the classic window's demo.
    pub fn start_offline(
        cfg: Config,
        probe: Arc<dyn AdapterProbe>,
        handle: tokio::runtime::Handle,
    ) -> anyhow::Result<Self> {
        Self::start_inner(cfg, probe, handle, false)
    }

    fn start_inner(
        cfg: Config,
        probe: Arc<dyn AdapterProbe>,
        handle: tokio::runtime::Handle,
        start_network: bool,
    ) -> anyhow::Result<Self> {
        cfg.validate()?;
        let data_dir = cfg.data_dir();
        std::fs::create_dir_all(data_dir.join("torrents"))
            .with_context(|| format!("cannot create {}", data_dir.display()))?;
        let mut store = Store::load(data_dir.join("seeds.json"))?;
        store.start_writer()?;
        // The adapter chosen in the window wins over config.toml's, which the probe looks at.
        if let Some(name) = &store.settings.air_adapter {
            probe.look_at(name);
        }
        if store.upload_limit_unset {
            // The Full-mode limit used to live in config.toml only.
            store.settings.upload_limit_kib = cfg.upload_limit_kib;
        }
        // "Start paused": what would run waits for the session to be resumed.
        let settings = store.settings.clone();
        Shared::start_paused(&mut store.seeds, &settings);
        if settings.behaviour.start_paused {
            session_ctl::set_paused_sessions(&mut store.paused_sessions, None, true);
        } else {
            // Older versions could leave an individual torrent running in a paused
            // session. Restore the hold before the first snapshot or network activity.
            for &kind in &store.paused_sessions {
                session_ctl::mark_session(&mut store.seeds, Some(kind), true);
            }
        }
        let metadata: HashMap<_, _> = store
            .seeds
            .iter()
            .filter_map(|seed| {
                let (_, meta) = read_seed_metainfo(seed).ok()?;
                Some((seed.info_hash.clone(), Arc::new(meta)))
            })
            .collect();
        let mut telemetry = Telemetry::load(&data_dir)?;
        let at_unix = unix_now();
        for seed in &mut store.seeds {
            let selected_bytes = selected_seed_bytes(seed, &metadata);
            if seed.copy_marks_since.is_none() {
                telemetry.update_copy_marks(seed, selected_bytes, at_unix);
            } else {
                crate::miles::mark_long_passed(seed, selected_bytes);
            }
        }
        telemetry.settle(&store.daily, &store.seeds, at_unix);
        let link = Link::Starting {
            reason: "Starting…".to_owned(),
        };
        let (snap_tx, _rx) = watch::channel(Arc::new(Snapshot {
            link: link.clone(),
            ..Snapshot::empty("")
        }));
        let upload_limiter = Arc::new(Limits::new(LimitsConfig {
            upload_bps: upload_limit(&cfg, &store.settings),
            download_bps: None,
        }));
        let shared = Arc::new(Shared {
            cfg,
            data_dir,
            probe,
            store: Mutex::new(store),
            view: Mutex::new(View {
                link,
                intake_link: IntakeLink::Starting {
                    reason: "Starting the download session".to_owned(),
                },
                air_up_since_unix: None,
                intake_binding: None,
                sessions: Sessions::default(),
            }),
            op_lock: tokio::sync::Mutex::new(()),
            snap_tx,
            shutdown: CancellationToken::new(),
            notice: Mutex::new(None),
            metadata: Mutex::new(metadata),
            magnet_locks: Mutex::new(HashMap::new()),
            air_magnet_slots: tokio::sync::Semaphore::new(MAGNET_LOOKUPS),
            intake_magnet_slots: tokio::sync::Semaphore::new(MAGNET_LOOKUPS),
            magnets: Mutex::new(VecDeque::new()),
            urls: Mutex::new(VecDeque::new()),
            telemetry: Mutex::new(telemetry),
            trend_file: Mutex::new(()),
            adapter_was_down: Mutex::new(false),
            peer_upload_samples: Mutex::new(HashMap::new()),
            peer_detail_samples: Mutex::new(HashMap::new()),
            creating: Mutex::new(None),
            seed_errors: Mutex::new(HashMap::new()),
            next_air_start_after: Mutex::new(None),
            next_intake_start_after: Mutex::new(None),
            upload_limiter,
            supervisor: Mutex::new(None),
            moving: Mutex::new(HashMap::new()),
            held_moves: Mutex::new(HashMap::new()),
            air_files: Mutex::new(None),
            deleting: Mutex::new(HashMap::new()),
            recoveries: Mutex::new(Vec::new()),
            move_shares: Mutex::new(HashMap::new()),
            moves_in_flight: tokio::sync::RwLock::new(()),
            pending_moves: Mutex::new(VecDeque::new()),
            move_worker: AtomicBool::new(false),
            moves_held: AtomicBool::new(false),
            moving_soon: Mutex::new(HashSet::new()),
            blocklist: Mutex::new(None),
            blocklist_changed: tokio::sync::Notify::new(),
            options_lock: tokio::sync::Mutex::new(()),
            udp_skipped: Mutex::new(HashSet::new()),
            retracker_skipped: Mutex::new(HashSet::new()),
            extras: Default::default(),
            layouts: Mutex::new(HashMap::new()),
            share_watch: Mutex::new(Default::default()),
            placing: Default::default(),
            move_failures: Mutex::new(HashMap::new()),
            motw: Mutex::new(Vec::new()),
        });
        for recovery in moves::journal::recover_all(&shared) {
            if start_network {
                shared.recoveries.lock().push(recovery);
                continue;
            }
            let hash = recovery.hash().to_owned();
            match recovery.finish() {
                Ok(()) => drop(shared.moving.lock().remove(&hash)),
                Err(e) => shared.hold_move(&hash, e),
            }
        }
        // The list is known right away, so the window never flashes an empty list at startup.
        shared.publish();
        if start_network {
            let task = handle.spawn(supervise(shared.clone()));
            *shared.supervisor.lock() = Some(task);
            Self::start_extras(&shared, &handle);
        }
        Ok(Self { shared, handle })
    }

    pub fn config(&self) -> &Config {
        &self.shared.cfg
    }

    pub fn data_dir(&self) -> &Path {
        &self.shared.data_dir
    }

    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.shared.snap_tx.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<Arc<Snapshot>> {
        self.shared.snap_tx.subscribe()
    }

    fn on_rt<T, F>(
        &self,
        fut: F,
    ) -> impl Future<Output = anyhow::Result<T>> + Send + 'static + use<T, F>
    where
        T: Send + 'static,
        F: Future<Output = anyhow::Result<T>> + Send + 'static,
    {
        let join = self.handle.spawn(fut);
        async move { join.await.map_err(|e| anyhow!("Internal error: {e}"))? }
    }

    pub async fn preview(
        &self,
        source: Source,
        air_folder: Option<PathBuf>,
    ) -> anyhow::Result<Preview> {
        let kind = if air_folder.is_some() {
            Kind::Air
        } else {
            Kind::Intake
        };
        self.preview_for(kind, source, air_folder).await
    }

    pub async fn preview_for(
        &self,
        kind: Kind,
        source: Source,
        air_folder: Option<PathBuf>,
    ) -> anyhow::Result<Preview> {
        let sh = self.shared.clone();
        self.on_rt(async move { sh.preview(kind, source, air_folder).await })
            .await
    }

    pub fn add_request(
        &self,
        req: AddRequest,
    ) -> impl Future<Output = anyhow::Result<String>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        self.on_rt(async move { Ok(sh.add_request(req).await?.0) })
    }

    /// Adds an Air torrent. The files must already be complete in the chosen folder.
    pub fn add<P: AsRef<Path>, Q: AsRef<Path>>(
        &self,
        torrent_file: P,
        folder: Q,
    ) -> impl Future<Output = anyhow::Result<Analysis>> + Send + 'static + use<P, Q> {
        let req = AddRequest {
            source: Source::File(torrent_file.as_ref().to_owned()),
            kind: Kind::Air,
            folder: folder.as_ref().to_owned(),
            only_files: None,
            start_paused: false,
            ratio_limit: None,
            opts: Default::default(),
        };
        let sh = self.shared.clone();
        self.on_rt(async move { sh.add_request(req).await?.1.context("missing Air analysis") })
    }

    pub fn remove(
        &self,
        hash: &str,
        delete_files: bool,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        self.on_rt(async move { sh.remove(&hash, delete_files, true).await })
    }

    /// `remove` from a browser or a phone: nobody may be at this computer to answer a question
    /// of Windows, so a file the Recycle Bin cannot take stays, and the error tells which.
    pub fn remove_unattended(
        &self,
        hash: &str,
        delete_files: bool,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        self.on_rt(async move { sh.remove(&hash, delete_files, false).await })
    }

    pub fn set_paused(
        &self,
        hash: &str,
        paused: bool,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let done = self.pause_one(hash, paused);
        async move { done.await.map(drop) }
    }

    /// Applies a disk guard decision only while the torrent still matches the checked folder
    /// and pause ownership. The operation lock serializes it against user actions.
    pub fn set_disk_guard_paused(
        &self,
        hash: &str,
        folder: &Path,
        paused: bool,
    ) -> impl Future<Output = anyhow::Result<bool>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        let folder = folder.to_owned();
        self.on_rt(async move { sh.set_disk_guard_paused(&hash, &folder, paused).await })
    }

    pub fn recheck(
        &self,
        hash: &str,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        self.on_rt(async move { sh.recheck(&hash).await })
    }

    pub fn set_only_files(
        &self,
        hash: &str,
        files: Vec<usize>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        self.on_rt(async move { sh.set_only_files(&hash, files).await })
    }

    pub fn move_in_queue(
        &self,
        hash: &str,
        new_pos: usize,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        self.on_rt(async move { sh.move_in_queue(&hash, new_pos).await })
    }

    pub fn set_ratio_limit(
        &self,
        hash: &str,
        limit: Option<f32>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        self.on_rt(async move { sh.set_ratio_limit(&hash, limit).await })
    }

    pub fn set_speed_mode(
        &self,
        mode: SpeedMode,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        self.update_settings(move |settings| {
            settings.speed_mode = mode;
            Ok(())
        })
    }

    pub fn set_max_active(
        &self,
        n: u32,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        self.update_settings(move |settings| {
            settings.max_active_downloads = n;
            Ok(())
        })
    }

    pub fn set_default_ratio(
        &self,
        limit: Option<f32>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        self.update_settings(move |settings| {
            validate_ratio(limit)?;
            settings.default_ratio_limit = limit;
            Ok(())
        })
    }

    fn update_settings<F>(
        &self,
        update: F,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<F>
    where
        F: FnOnce(&mut EngineSettings) -> anyhow::Result<()> + Send + 'static,
    {
        let sh = self.shared.clone();
        self.on_rt(async move {
            let _guard = sh.op_lock.lock().await;
            let (before, after) = {
                let mut store = sh.store.lock();
                let before = store.settings.clone();
                update(&mut store.settings)?;
                if let Err(e) = store.save() {
                    store.settings = before;
                    return Err(e);
                }
                (before, store.settings.clone())
            };
            let up = upload_limit(&sh.cfg, &after);
            if upload_limit(&sh.cfg, &before) != up {
                sh.upload_limiter.set_upload_bps(up);
            }
            let session = sh.session(Kind::Intake);
            if let Some(s) = &session {
                let down = kib_to_bps(crate::speed_rules::download_kib(&after));
                if kib_to_bps(crate::speed_rules::download_kib(&before)) != down {
                    s.ratelimits.set_download_bps(down);
                }
            }
            if before.rules != after.rules {
                sh.apply_peer_rules(&after);
            }
            sh.finish_action(Kind::Intake, session.as_ref()).await
        })
    }

    /// Upload limit of the Full mode and download limit, KiB/s; None (or 0) = unlimited.
    /// Values below 16 KiB/s count as 16 (one block of a piece). The Quiet mode keeps
    /// `config.quiet_upload_kib` for uploads.
    pub fn set_limits(
        &self,
        up_kib: Option<u32>,
        down_kib: Option<u32>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        self.update_settings(move |settings| {
            settings.upload_limit_kib = up_kib.filter(|&k| k > 0);
            settings.download_limit_kib = down_kib.filter(|&k| k > 0);
            Ok(())
        })
    }

    /// Saves the networking settings and restarts the affected session when they change.
    pub fn set_network(
        &self,
        kind: Kind,
        dht: bool,
        utp: bool,
        lsd: bool,
        upnp: bool,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        self.on_rt(async move { sh.set_network(kind, dht, utp, lsd, upnp).await })
    }

    pub fn set_ports(
        &self,
        air: Option<i64>,
        intake: Option<i64>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        self.on_rt(async move { sh.set_ports(air, intake).await })
    }

    /// Changes Intake's port alone (`set_ports` picks a new one for a port left out). Air keeps
    /// its port and its session.
    pub fn set_intake_port(
        &self,
        port: i64,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        self.on_rt(async move { sh.set_intake_port(port).await })
    }

    /// The ports of Air and Intake that config.toml sets: `set_ports` cannot change those.
    pub fn fixed_ports(&self) -> (Option<u16>, Option<u16>) {
        let cfg = &self.shared.cfg;
        let set = |p: u16| (p != 0).then_some(p);
        (set(cfg.listen_port), set(cfg.intake_listen_port))
    }

    pub fn adapters(&self) -> anyhow::Result<Vec<AdapterRow>> {
        adapter::adapters(&self.shared.air_adapter())
    }

    /// The name of Air's adapter: the one chosen in the window, else `interface` of config.toml.
    pub fn air_adapter(&self) -> String {
        self.shared.air_adapter()
    }

    /// Binds Air to the adapter called `name` (None: `interface` of config.toml). Saved. A
    /// running Air stops first and starts again on the new adapter; one that is not there yet
    /// is waited for, like any other.
    pub fn set_air_adapter(
        &self,
        name: Option<String>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        self.on_rt(async move { sh.set_air_adapter(name).await })
    }

    pub fn set_intake_adapter(
        &self,
        name: Option<String>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        self.on_rt(async move { sh.set_intake_adapter(name).await })
    }

    /// Protocol encryption of a session's peer connections ("prefer", "require", "allow"
    /// or "off"). Saved, and that session restarts when it changes.
    pub fn set_encryption(
        &self,
        kind: Kind,
        mode: EncryptionMode,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        self.on_rt(async move { sh.set_encryption(kind, mode).await })
    }

    /// Switches super seeding (BEP 16) of a torrent on or off, at once and for later
    /// sessions. It acts while the torrent has every piece (Air always; Intake once
    /// finished): peers that connect get one rare piece at a time instead of the full list.
    pub fn set_super_seeding(
        &self,
        hash: &str,
        on: bool,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        self.on_rt(async move { sh.set_super_seeding(&hash, on).await })
    }

    /// (DHT, uTP) as they are in effect: the window's choice, else config.toml.
    pub fn network(&self) -> (bool, bool) {
        self.shared.network()
    }

    /// Every peer the torrent knows in this session, connected or not.
    pub fn peers(&self, hash: &str) -> anyhow::Result<Vec<PeerDetail>> {
        let kind = self.shared.seed(hash)?.kind;
        let live = torrent_handle(self.shared.session(kind).as_ref(), hash).and_then(|h| h.live());
        let Some(live) = live else {
            return Ok(Vec::new());
        };
        let meta = self.shared.metainfo(hash).ok();
        Ok(self.shared.peer_details(&live, meta.as_deref()))
    }

    /// How many connected peers have each piece of a running torrent; empty while it is not
    /// running.
    pub fn piece_availability(&self, hash: &str) -> anyhow::Result<Vec<u32>> {
        let kind = self.shared.seed(hash)?.kind;
        Ok(torrent_handle(self.shared.session(kind).as_ref(), hash)
            .and_then(|h| h.live())
            .map(|live| live.piece_availability())
            .unwrap_or_default())
    }

    /// The torrent's HTTP sources, BEP 19 web seeds and BEP 17 HTTP seeds in one list: the
    /// ones set from the window, else the .torrent's (a magnet's `ws=` are kept in it).
    pub fn web_seeds(&self, hash: &str) -> anyhow::Result<Vec<crate::web_seeds::HttpSource>> {
        let seed = self.shared.seed(hash)?;
        // In a session the torrent's own lists are the ones it uses (a magnet's ws= too, before
        // its metadata is known).
        if let Some(h) = torrent_handle(self.shared.session(seed.kind).as_ref(), hash) {
            let text = |l: Vec<url::Url>| l.into_iter().map(String::from).collect::<Vec<_>>();
            return Ok(crate::web_seeds::join(
                &text(h.web_seeds()),
                &text(h.http_seeds()),
            ));
        }
        let meta = if seed.web_seeds.is_none() || seed.http_seeds.is_none() {
            self.shared.metainfo(hash).ok()
        } else {
            None
        };
        let web = match (&seed.web_seeds, &meta) {
            (Some(list), _) => list.clone(),
            (None, Some(m)) => m.web_seed_urls.clone(),
            (None, None) => Vec::new(),
        };
        let http = match (&seed.http_seeds, &meta) {
            (Some(list), _) => list.clone(),
            (None, Some(m)) => m.http_seed_urls.clone(),
            (None, None) => Vec::new(),
        };
        Ok(crate::web_seeds::join(&web, &http))
    }

    /// Replaces the web seeds of an Intake torrent (Air never uses web seeds: they are HTTP
    /// outside the adapter). A running torrent restarts to take them.
    pub fn set_web_seeds(
        &self,
        hash: &str,
        urls: Vec<crate::web_seeds::HttpSource>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        self.on_rt(async move { sh.set_web_seeds(&hash, urls).await })
    }

    pub fn session_stats(&self) -> SessionStats {
        let sessions = self.shared.view.lock().sessions.clone();
        let mut totals = SessionStats::default();
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        for session in [sessions.intake, sessions.air].into_iter().flatten() {
            let snap = session.stats_snapshot();
            let c = &snap.connections;
            totals.uptime_secs = totals.uptime_secs.max(snap.uptime_seconds);
            totals.downloaded_bytes += snap.counters.fetched_bytes;
            totals.uploaded_bytes += snap.counters.uploaded_bytes;
            totals.peers_live += snap.peers.live;
            totals.peers_connecting += snap.peers.connecting;
            totals.peers_queued += snap.peers.queued;
            totals.peers_seen += snap.peers.seen;
            totals.peers_dead += snap.peers.dead;
            totals.peers_not_needed += snap.peers.not_needed;
            totals.tcp.attempts += c.tcp.v4.attempts + c.tcp.v6.attempts;
            totals.tcp.successes += c.tcp.v4.successes + c.tcp.v6.successes;
            totals.tcp.errors += c.tcp.v4.errors + c.tcp.v6.errors;
            totals.utp.attempts += c.utp.v4.attempts + c.utp.v6.attempts;
            totals.utp.successes += c.utp.v4.successes + c.utp.v6.successes;
            totals.utp.errors += c.utp.v4.errors + c.utp.v6.errors;
            totals.incoming += snap.counters.incoming;
            totals.blocked_incoming += snap.counters.blocked_incoming;
            totals.blocked_outgoing += snap.counters.blocked_outgoing;
            totals.wasted_bytes += snap.counters.wasted_bytes;
            totals.requests_answered += snap.counters.requests_answered;
            totals.request_latency_ms_total += snap.counters.request_latency_ms;
            let io = session.io_stats();
            totals.io_queued_jobs += io.queued_jobs;
            totals.io_queued_bytes += io.queued_bytes;
            totals.io_started_jobs += io.started_jobs;
            totals.io_wait_us_total += io.wait_us_total;
            if let Some(dht) = session.get_dht() {
                let s = dht.stats();
                let total_dht = totals.dht.get_or_insert_with(|| DhtStats {
                    port: dht.listen_addr().port(),
                    ..Default::default()
                });
                total_dht.nodes = total_dht
                    .nodes
                    .saturating_add(count(s.routing_table_size + s.routing_table_size_v6));
                total_dht.outstanding_requests = total_dht
                    .outstanding_requests
                    .saturating_add(count(s.outstanding_requests));
            }
        }
        totals.announces_in_flight = librqbit::announces_in_flight();
        {
            let store = self.shared.store.lock();
            let (up, down) = crate::peer_facts::all_time(&store.daily, &store.daily_archive);
            totals.all_time_up = up;
            totals.all_time_down = down;
        }
        totals
    }

    /// Connects the torrent to these peers using its session.
    /// Returns how many were new to it.
    pub fn add_peers(
        &self,
        hash: &str,
        peers: Vec<SocketAddr>,
    ) -> impl Future<Output = anyhow::Result<usize>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        self.on_rt(async move {
            let kind = sh.seed(&hash)?.kind;
            let session = sh.require_session(kind)?;
            let live = torrent_handle(Some(&session), &hash)
                .context("Torrent is not open in the session")?
                .live()
                .context("Torrent is not running")?;
            let mut added = 0;
            for addr in peers {
                if addr.port() == 0 || addr.ip().is_unspecified() {
                    continue;
                }
                if live
                    .add_peer_if_not_seen(addr)
                    .map_err(|e| anyhow!("Torrent is not running: {e}"))?
                {
                    added += 1;
                }
            }
            Ok(added)
        })
    }

    /// Our copy of the torrent's .torrent file.
    pub fn torrent_file(&self, hash: &str) -> anyhow::Result<PathBuf> {
        let seed = self.shared.seed(hash)?;
        ensure!(
            seed.torrent_file.is_file(),
            "File not found: {}",
            seed.torrent_file.display()
        );
        Ok(seed.torrent_file)
    }

    /// The .torrent bytes from preview, if the hash identifies a single cached version.
    pub fn cached_torrent(&self, info_hash: &str) -> Option<Vec<u8>> {
        let id = Id20::from_str(info_hash.trim()).ok()?;
        let magnets = self.shared.magnets.lock();
        let urls = self.shared.urls.lock();
        let mut versions = magnets
            .iter()
            .filter(|(_, hash, _)| *hash == id)
            .map(|(_, _, cached)| &cached.bytes)
            .chain(
                urls.iter()
                    .filter(|fetched| fetched.hash == id)
                    .map(|fetched| &fetched.bytes),
            );
        let first = versions.next()?;
        versions.all(|bytes| bytes == first).then(|| first.to_vec())
    }

    /// Makes a .torrent file from a file or a folder (one at a time) and, with `seed`, adds it
    /// to Air.
    pub async fn create_torrent(&self, req: CreateRequest) -> anyhow::Result<Created> {
        let sh = self.shared.clone();
        self.on_rt(async move { sh.create_torrent(req).await })
            .await
    }

    /// (bytes hashed, bytes in total) while a torrent is being created.
    pub fn create_progress(&self) -> Option<(u64, u64)> {
        self.shared.creating.lock().as_ref().map(|p| p.get())
    }

    /// Stops the torrent being created; create_torrent then fails with "Torrent creation
    /// cancelled" and writes nothing.
    pub fn cancel_create(&self) {
        if let Some(p) = self.shared.creating.lock().as_ref() {
            p.cancel();
        }
    }

    /// Reads a file of the torrent while it is open in the session (Air or Intake). For a
    /// download the pieces under the read position are fetched first; a read waits for a piece
    /// that is not there yet (forever while the download is paused or its session is stopped).
    /// Returns the stream and the file's length.
    pub fn stream(&self, hash: &str, file_index: usize) -> anyhow::Result<(FileStream, u64)> {
        let seed = self.shared.seed(hash)?;
        let meta = self.shared.metainfo(hash)?;
        let file = meta
            .files
            .iter()
            .find(|f| f.index == file_index)
            .context("File not found in torrent")?;
        let session = self.shared.require_session(seed.kind)?;
        let handle =
            torrent_handle(Some(&session), hash).context("Torrent is not open in the session")?;
        let stats = handle.stats();
        match stats.state {
            TorrentStatsState::Initializing { .. } => bail!("Torrent is still being checked"),
            TorrentStatsState::Error => bail!("Torrent is in an error state"),
            TorrentStatsState::Live | TorrentStatsState::Paused => {}
        }
        if seed.kind == Kind::Intake
            && seed
                .only_files
                .as_ref()
                .is_some_and(|files| !files.contains(&file_index))
        {
            // A file left out of the download is never fetched: reading it would wait forever.
            ensure!(
                stats.file_progress.get(file_index) == Some(&file.length),
                "File is not selected for download"
            );
        }
        let stream = handle
            .stream_now(file_index)
            .map_err(|e| anyhow!("Could not open file: {e:#}"))?;
        Ok((stream, file.length))
    }

    pub fn history(&self, span: ChartSpan) -> History {
        self.shared.telemetry.lock().history(span)
    }

    pub fn minutes(&self, hash: &str) -> Vec<u64> {
        self.shared.telemetry.lock().minutes(hash)
    }

    /// What the torrent uploaded by the quarter of a day, a month back.
    pub fn upload_days(&self, hash: &str) -> UploadDays {
        self.shared.telemetry.lock().upload_days(hash)
    }

    /// Who moved the most between two moments of the history of `span`.
    pub fn window(&self, span: ChartSpan, from_unix: u64, to_unix: u64) -> Vec<WindowShare> {
        self.shared.telemetry.lock().window(span, from_unix, to_unix)
    }

    pub fn events(&self) -> Vec<Event> {
        self.shared.telemetry.lock().events()
    }

    /// Writes a problem the app had with a torrent (a program it did not start) into the
    /// journal as a torrent error, so the window shows it.
    pub fn note_torrent_problem(&self, hash: &str, text: &str) {
        let seed = self.shared.seed(hash).ok();
        self.shared.event(EventKind::TorrentError, seed.as_ref(), text);
    }

    /// Events newer than the caller's last revision, newest first.
    pub fn events_since(&self, revision: u64) -> (u64, Vec<Event>) {
        self.shared.telemetry.lock().events_since(revision)
    }

    pub fn daily(&self) -> (Vec<(String, DayTotals)>, DailyArchive) {
        let store = self.shared.store.lock();
        let days = store
            .daily
            .iter()
            .map(|(date, totals)| (date.clone(), *totals))
            .collect();
        (days, store.daily_archive.clone())
    }

    pub fn files(&self, hash: &str) -> anyhow::Result<Vec<FileRow>> {
        let seed = self.shared.seed(hash)?;
        let metadata = self.shared.metainfo(hash)?;
        let progress = torrent_handle(self.shared.session(seed.kind).as_ref(), hash)
            .map(|handle| handle.stats().file_progress)
            .unwrap_or_default();
        let set = |files: &[usize]| files.iter().copied().collect::<HashSet<usize>>();
        let (only, high) = (seed.only_files.as_deref().map(set), set(&seed.high_files));
        Ok(metadata
            .files
            .iter()
            .map(|file| {
                let included = only.as_ref().is_none_or(|files| files.contains(&file.index));
                let have_bytes = progress.get(file.index).copied().unwrap_or_else(|| {
                    if included && seed.finished_unix.is_some() {
                        file.length
                    } else {
                        0
                    }
                });
                FileRow {
                    index: file.index,
                    path: file.path.clone(),
                    length: file.length,
                    have_bytes,
                    included,
                    priority: if !included {
                        FilePriority::Skip
                    } else if high.contains(&file.index) {
                        FilePriority::High
                    } else {
                        FilePriority::Normal
                    },
                }
            })
            .collect())
    }

    pub fn haves(&self, hash: &str) -> anyhow::Result<(Vec<u8>, u32)> {
        let session = self.shared.require_session(self.shared.seed(hash)?.kind)?;
        torrent_handle(Some(&session), hash)
            .context("Torrent is not open in the session")?
            .have_pieces()
    }

    /// This torrent's own upload and download limits in KiB/s (None or 0 = none; the global
    /// limits still apply on top) and its peer limit (None = the default). Applied at once.
    pub fn set_torrent_limits(
        &self,
        hash: &str,
        up_kib: Option<u32>,
        down_kib: Option<u32>,
        peer_limit: Option<u32>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        self.on_rt(async move {
            sh.set_torrent_limits(&hash, up_kib, down_kib, peer_limit)
                .await
        })
    }

    /// Sets how files of a download are fetched: `Skip` leaves them out, `High` fetches
    /// their pieces before the `Normal` ones.
    pub fn set_file_priority(
        &self,
        hash: &str,
        indices: Vec<usize>,
        priority: FilePriority,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        self.on_rt(async move { sh.set_file_priority(&hash, indices, priority).await })
    }

    /// The torrent's trackers, personal keys masked.
    pub fn trackers(&self, hash: &str) -> anyhow::Result<Vec<TrackerListRow>> {
        let seed = self.shared.seed(hash)?;
        let meta = self.shared.metainfo(hash)?;
        Ok(effective_trackers(&seed, &meta)
            .into_iter()
            .enumerate()
            .map(|(index, t)| TrackerListRow {
                index,
                id: tracker_id(&t.url),
                url: sanitize(&t.url),
                tier: t.tier,
            })
            .collect())
    }

    /// Adds announce URLs (http, https, udp) to the torrent, each in a tier of its own.
    pub fn add_trackers(
        &self,
        hash: &str,
        urls: Vec<String>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        self.on_rt(async move { sh.add_trackers(&hash, urls).await })
    }

    /// Removes the tracker with this address (`TrackerListRow::id`), wherever it stands in the
    /// list by now. What it gives back puts the tracker in its place again
    /// (`restore_tracker`).
    pub fn remove_tracker(
        &self,
        hash: &str,
        id: u64,
    ) -> impl Future<Output = anyhow::Result<RemovedTracker>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        self.on_rt(async move { sh.remove_tracker(&hash, id).await })
    }

    /// Puts a tracker taken off by `remove_tracker` back where it stood.
    pub fn restore_tracker(
        &self,
        hash: &str,
        tracker: RemovedTracker,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        self.on_rt(async move { sh.restore_tracker(&hash, tracker).await })
    }

    /// Announces to every tracker of a running torrent now.
    pub fn reannounce(&self, hash: &str) -> anyhow::Result<()> {
        let kind = self.shared.seed(hash)?.kind;
        let session = self.shared.require_session(kind)?;
        let handle = torrent_handle(Some(&session), hash)
            .context("The torrent is not open in the session yet. Try again in a moment")?;
        ensure!(
            handle.live().is_some(),
            "The torrent is not running. Start it, then announce again"
        );
        handle.reannounce();
        Ok(())
    }

    /// Moves a download's files to another folder (also on another drive) and goes on from
    /// there with its saved pieces. Returns when the move is done.
    pub fn move_storage(
        &self,
        hash: &str,
        folder: PathBuf,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        self.on_rt(async move { sh.move_storage(&hash, folder).await })
    }

    /// Air only: seeds the torrent from another folder that already holds its files (the
    /// owner moved them himself). Checked like an add, verified again, counters kept.
    pub fn relocate(
        &self,
        hash: &str,
        folder: PathBuf,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        self.on_rt(async move { sh.relocate(&hash, folder).await })
    }

    /// Seeding stops at whichever comes first: the ratio or the seeding time.
    pub fn set_seed_limits(
        &self,
        hash: &str,
        ratio: Option<f32>,
        seed_time_mins: Option<u32>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        self.on_rt(async move { sh.set_seed_limits(&hash, ratio, seed_time_mins).await })
    }

    /// A forced download starts now and ignores the download and seed queues until paused.
    pub fn set_forced(
        &self,
        hash: &str,
        forced: bool,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        self.on_rt(async move { sh.set_forced(&hash, forced).await })
    }

    /// The name shown in the list (None = the torrent's own; files are not renamed), the
    /// category (one of the engine's) and the tags.
    pub fn set_torrent_meta(
        &self,
        hash: &str,
        name: Option<String>,
        category: Option<String>,
        tags: Vec<String>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        // A download in automatic mode follows its new category (`placing.rs`).
        self.on_rt(async move {
            let edit = TorrentMeta {
                hash,
                name,
                category,
                tags,
            };
            sh.set_meta_following(vec![edit]).await?.one().map(drop)
        })
    }

    pub fn torrent_info(&self, hash: &str) -> anyhow::Result<TorrentInfo> {
        let meta = self.shared.metainfo(hash)?;
        Ok(TorrentInfo {
            comment: meta.comment.clone(),
            created_by: meta.created_by.clone(),
            creation_unix: meta.creation_unix,
            piece_length: meta.piece_length,
            pieces: meta.pieces,
            private: meta.private,
            info_hash_v2: meta.info_hash_v2.clone(),
        })
    }

    /// For each torrent a number that changes when `torrent_info`, `files`, `trackers` or
    /// `magnet_link` may say something new of it (its files renamed, its trackers changed,
    /// another .torrent file): who keeps a copy of them sees when to read them again.
    pub fn info_marks(&self) -> HashMap<String, u64> {
        let mut marks: HashMap<String, u64> = self
            .shared
            .store
            .lock()
            .seeds
            .iter()
            .map(|seed| (seed.info_hash.clone(), seed_mark(seed)))
            .collect();
        for (hash, meta) in self.shared.metadata.lock().iter() {
            if let Some(mark) = marks.get_mut(hash) {
                *mark = with_metainfo(*mark, meta);
            }
        }
        marks
    }

    /// `info_marks` of one torrent; 0 for an unknown one.
    pub fn info_mark(&self, hash: &str) -> u64 {
        let Some(mark) = self.shared.store.lock().find(hash).map(seed_mark) else {
            return 0;
        };
        match self.shared.metainfo(hash) {
            Ok(meta) => with_metainfo(mark, &meta),
            Err(_) => mark,
        }
    }

    /// A magnet link with the torrent's name and its trackers (personal keys included: the
    /// link is for the user to copy).
    pub fn magnet_link(&self, hash: &str) -> anyhow::Result<String> {
        let seed = self.shared.seed(hash)?;
        let meta = self.shared.metainfo(hash)?;
        let encode =
            |s: &str| url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
        // BEP 52: a hybrid torrent has both hashes in its link; a pure v2 one only `btmh`.
        let mut link = match meta.info_hash_v2.as_deref() {
            Some(v2) if meta.v2_only => format!("magnet:?xt=urn:btmh:1220{v2}"),
            Some(v2) => format!("magnet:?xt=urn:btih:{}&xt=urn:btmh:1220{v2}", seed.info_hash),
            None => format!("magnet:?xt=urn:btih:{}", seed.info_hash),
        };
        if !meta.name.is_empty() {
            link.push_str("&dn=");
            link.push_str(&encode(&meta.name));
        }
        for tracker in effective_trackers(&seed, &meta) {
            link.push_str("&tr=");
            link.push_str(&encode(&tracker.url));
        }
        Ok(link)
    }

    /// Sets the engine-wide options at once. A changed session-wide peer cap restarts both
    /// sessions; a changed proxy restarts Intake; a changed blocklist is loaded first and
    /// applied without a restart.
    pub fn set_engine_options(
        &self,
        opts: EngineOptions,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        self.on_rt(async move { sh.set_engine_options(opts).await })
    }

    /// Replaces the categories. Torrents in a category that is gone lose their category.
    pub fn set_categories(
        &self,
        categories: Vec<Category>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        // Downloads in automatic mode follow a changed category folder (`placing.rs`).
        self.on_rt(async move { sh.set_categories_following(categories).await })
    }

    /// Renames a category with all that is filed under it: its torrents, the watched folders
    /// that use it and the categories inside it ("Films/Old" of "Films").
    pub fn rename_category(
        &self,
        from: &str,
        to: &str,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let (from, to) = (from.to_owned(), to.to_owned());
        self.on_rt(async move { sh.rename_category(&from, &to).await })
    }

    /// Replaces the categories like [`Engine::set_categories`] and files torrents as `filed`
    /// says they were: what taking back the removal of a category needs.
    pub fn restore_categories(
        &self,
        categories: Vec<Category>,
        filed: Vec<Filed>,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        self.on_rt(async move { sh.restore_categories(categories, filed).await })
    }

    /// Refuses this peer (an IP, or IP:port) in both sessions from now on and disconnects it.
    pub fn ban_peer(
        &self,
        addr: &str,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let addr = addr.to_owned();
        self.on_rt(async move { sh.set_ban(&addr, true).await })
    }

    pub fn unban_peer(
        &self,
        ip: &str,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let ip = ip.to_owned();
        self.on_rt(async move { sh.set_ban(&ip, false).await })
    }

    /// Stops both sessions and saves state. Call before the program exits.
    pub async fn shutdown(&self) {
        self.shared.shutdown.cancel();
        self.finish_shutdown().await;
        self.drain_moves().await;
    }

    /// Limit the network goodbye, never the copy, rollback or commit of a file move.
    pub async fn shutdown_with_timeout(&self, wait: Duration) {
        self.shared.shutdown.cancel();
        self.save_now();
        if tokio::time::timeout(wait, self.finish_shutdown())
            .await
            .is_err()
        {
            tracing::warn!("The sessions did not close in {} s", wait.as_secs());
        }
        self.drain_moves().await;
    }

    async fn finish_shutdown(&self) {
        let task = self.shared.supervisor.lock().take();
        if let Some(task) = task {
            let _ = task.await;
        }
        self.stop_extras().await;
    }

    /// Whether a download's files are on their way to another folder now. `shutdown` waits for that,
    /// and between two disks it can take an hour.
    pub fn moves_running(&self) -> bool {
        self.shared.moves_in_flight.try_write().is_err()
    }

    /// BoltTorrent quits as soon as `moves_running` is over: finished downloads that wait for
    /// their move stay where they are, and move after the next start.
    pub fn hold_new_moves(&self) {
        self.shared.moves_held.store(true, Ordering::SeqCst);
    }

    async fn drain_moves(&self) {
        // No new move can start after cancellation. Do not hold op_lock here: each
        // move needs it once more to save its new path or roll the files back.
        let _drained = self.shared.moves_in_flight.write().await;
    }
}

async fn supervise(sh: Arc<Shared>) {
    // Publishing and saving run in their own task: the link loop below may spend seconds
    // starting a session, and a `select!` would cancel that work half-way.
    let background = tokio::spawn({
        let sh = sh.clone();
        async move {
            // Two snapshots a second, evenly: `tick` publishes on the whole seconds (after it has
            // collected the counters), this one on the halves in between. A 500 ms interval of
            // its own met the tick on every whole second and built the snapshot twice there.
            let second = Duration::from_secs(1);
            let now = tokio::time::Instant::now();
            let mut publish = tokio::time::interval_at(now + second / 2, second);
            publish.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut sample = tokio::time::interval_at(now + second, second);
            sample.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut save = tokio::time::interval(Duration::from_secs(30));
            save.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut trend = tokio::time::interval_at(now + TREND_EVERY, TREND_EVERY);
            trend.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = sh.shutdown.cancelled() => break,
                    _ = publish.tick() => sh.publish(),
                    _ = sample.tick() => sh.tick().await,
                    _ = save.tick() => sh.save_logged().await,
                    _ = trend.tick() => {
                        let sh = sh.clone();
                        tokio::task::spawn_blocking(move || sh.save_trend());
                    }
                }
            }
        }
    });

    // The blocklist may come over the network: the sessions start with the copy of last time
    // and take the new one when it is loaded.
    sh.load_blocklist_copy().await;
    tokio::spawn({
        let sh = sh.clone();
        async move { sh.keep_blocklist().await }
    });
    sh.check_intake().await;
    let period = Duration::from_millis(sh.cfg.check_interval_ms.max(100));
    let mut check = tokio::time::interval(period);
    check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let before = SystemTime::now();
        tokio::select! {
            _ = sh.shutdown.cancelled() => break,
            _ = check.tick() => {}
        }
        if slept(before, SystemTime::now(), period) {
            sh.after_sleep();
        }
        // Not inside `select!`: this must run to the end.
        sh.check_link().await;
        sh.check_intake().await;
    }
    let _ = background.await;
    let _guard = sh.op_lock.lock().await;
    tokio::join!(
        sh.stop_session(Kind::Air, "BoltTorrent closed"),
        sh.stop_session(Kind::Intake, "BoltTorrent closed"),
    );
    sh.publish();
    drop(_guard);
    let _ = tokio::task::spawn_blocking(move || sh.save_trend()).await;
}

/// How often the chart's long history is written: losing the last minutes of it to a power cut
/// costs little.
const TREND_EVERY: Duration = Duration::from_secs(600);

/// Whether the computer slept during a wait of `period` (a clock set forward looks the same and
/// does no harm).
fn slept(before: SystemTime, now: SystemTime, period: Duration) -> bool {
    now.duration_since(before)
        .is_ok_and(|waited| waited > period + Duration::from_secs(30))
}

impl Shared {
    /// The peers and trackers have forgotten this computer while it slept: every running
    /// torrent announces and looks in the DHT now, and the router forwards the port again.
    fn after_sleep(&self) {
        tracing::info!("The computer was asleep: announcing again");
        let sessions = self.view.lock().sessions.clone();
        for session in [sessions.air, sessions.intake].into_iter().flatten() {
            if let Some(dht) = session.get_dht() {
                dht.wake();
            }
            session.with_torrents(|all| {
                for (_, handle) in all {
                    if handle.live().is_some() {
                        handle.reannounce();
                    }
                }
            });
        }
        self.extras.forward_again();
    }

    fn set_notice(&self, text: Option<String>) {
        *self.notice.lock() = text;
    }

    async fn check_link(self: &Arc<Self>) {
        let _guard = self.op_lock.lock().await;
        if self.shutdown.is_cancelled() {
            return;
        }
        // Asked with the lock held: what was seen before waiting for it may be the adapter Air
        // was bound to before the user chose another, and Air would start on the old one.
        let probe = self.probe.probe();
        let current = {
            let v = self.view.lock();
            match (&v.link, &v.sessions.air) {
                (Link::Up { adapter, .. }, Some(_)) => Some(adapter.clone()),
                _ => None,
            }
        };
        match (current, probe) {
            (Some(cur), Ok(now)) if cur.same_for_air(&now, self.cfg.ipv6) => {
                if cur != now
                    && let Link::Up { adapter, .. } = &mut self.view.lock().link
                {
                    *adapter = now;
                }
            }
            (Some(_), Ok(now)) => {
                self.adapter_lost("Adapter address changed");
                self.stop_session(Kind::Air, "Adapter address changed")
                    .await;
                self.start_air(now).await;
            }
            (Some(_), Err(reason)) => {
                self.adapter_lost(&reason);
                self.stop_session(Kind::Air, &reason).await;
            }
            (None, Ok(now)) => {
                let due = self
                    .next_air_start_after
                    .lock()
                    .map(|t| Instant::now() >= t)
                    .unwrap_or(true);
                if due {
                    self.start_air(now).await;
                }
            }
            (None, Err(reason)) => {
                *self.adapter_was_down.lock() = true;
                let mut v = self.view.lock();
                v.link = Link::Waiting { reason };
            }
        }
    }

    async fn check_intake(self: &Arc<Self>) {
        let _guard = self.op_lock.lock().await;
        let due = self
            .next_intake_start_after
            .lock()
            .is_none_or(|t| Instant::now() >= t);
        if self.shutdown.is_cancelled() {
            return;
        }
        if self.session(Kind::Intake).is_none() {
            if due {
                self.start_intake().await;
            }
        } else {
            let current = self.view.lock().intake_binding.clone();
            if let Some(current) = current
                && !self
                    .intake_binding()
                    .is_ok_and(|now| now.is_some_and(|now| current.still_holds(&now)))
            {
                self.restart_session(Kind::Intake, "The adapter changed")
                    .await;
            }
        }
    }

    async fn stop_session(&self, kind: Kind, reason: &str) {
        let session = {
            let mut v = self.view.lock();
            match kind {
                Kind::Air => {
                    v.link = Link::Waiting {
                        reason: reason.to_owned(),
                    };
                    v.air_up_since_unix = None;
                    v.sessions.air.take()
                }
                Kind::Intake => {
                    v.intake_link = IntakeLink::Starting {
                        reason: reason.to_owned(),
                    };
                    v.intake_binding = None;
                    v.sessions.intake.take()
                }
            }
        };
        if let Some(session) = session {
            tracing::info!(?kind, "stopping session: {reason}");
            // Cancel first: everything stops now. `stop` then pauses torrents and waits a bit.
            session.cancellation_token().cancel();
            self.collect(kind, &session);
            self.publish();
            session.stop().await;
            self.collect(kind, &session);
            self.reset_observations(kind);
        }
        // Its spells of uploading end with it (closing the app included).
        self.telemetry.lock().close_spells(kind);
        self.flush_sample();
        self.save_logged().await;
    }

    fn network(&self) -> (bool, bool) {
        let store = self.store.lock();
        (
            store.settings.dht.unwrap_or(self.cfg.dht),
            store.settings.utp.unwrap_or(self.cfg.utp),
        )
    }

    async fn set_network(
        self: &Arc<Self>,
        kind: Kind,
        dht: bool,
        utp: bool,
        lsd: bool,
        upnp: bool,
    ) -> anyhow::Result<()> {
        ensure!(
            kind != Kind::Air || !(lsd || upnp),
            "LSD and UPnP are not available on Air: they would bypass the adapter"
        );
        let _guard = self.op_lock.lock().await;
        ensure!(!self.shutdown.is_cancelled(), "Engine stopped");
        let air_before = self.network();
        let changed = {
            let mut store = self.store.lock();
            let previous = store.settings.clone();
            match kind {
                // Only the one switched becomes the window's: config.toml still holds the other.
                Kind::Air => {
                    if dht != air_before.0 {
                        store.settings.dht = Some(dht);
                    }
                    if utp != air_before.1 {
                        store.settings.utp = Some(utp);
                    }
                }
                Kind::Intake => {
                    store.settings.intake_dht = dht;
                    store.settings.intake_utp = utp;
                    store.settings.intake_lsd = lsd;
                    store.settings.intake_upnp = upnp;
                }
            }
            if let Err(e) = store.save() {
                store.settings = previous;
                return Err(e);
            }
            match kind {
                Kind::Air => air_before != (dht, utp),
                Kind::Intake => previous != store.settings,
            }
        };
        if changed {
            let reason = match kind {
                Kind::Air => "Changing Air network settings",
                Kind::Intake => "Changing the network settings",
            };
            self.restart_session(kind, reason).await;
        }
        self.publish();
        Ok(())
    }

    async fn set_ports(
        self: &Arc<Self>,
        air: Option<i64>,
        intake: Option<i64>,
    ) -> anyhow::Result<()> {
        let air = validate_port(air)?;
        let intake = validate_port(intake)?;
        let _guard = self.op_lock.lock().await;
        ensure!(!self.shutdown.is_cancelled(), "Engine stopped");

        let previous = self.store.lock().settings.clone();
        // A port set in config.toml is the one used: another one would be saved, never opened.
        for (key, fixed, had, want) in [
            ("listen_port", self.cfg.listen_port, previous.air_port, air),
            ("intake_listen_port", self.cfg.intake_listen_port, previous.intake_port, intake),
        ] {
            ensure!(
                fixed == 0 || want.is_none_or(|p| p == fixed || Some(p) == had),
                "The port is set in config.toml ({key} = {fixed}). Change it there and restart BoltTorrent"
            );
        }
        let keep = |fixed: u16, had: Option<u16>, want: Option<u16>| match fixed {
            0 => want,
            fixed => want.or(had).or(Some(fixed)),
        };
        let air = keep(self.cfg.listen_port, previous.air_port, air);
        let intake = keep(self.cfg.intake_listen_port, previous.intake_port, intake);
        let air_ip = self.probe.probe().ok().and_then(|a| a.ipv4);
        let intake_ip = self
            .intake_binding()
            .ok()
            .flatten()
            .and_then(|b| b.adapter.ipv4);
        let pick = |ip, exclude: [Option<u16>; 2]| {
            port_free_for_tcp_and_udp(ip, &exclude)
                .context("Could not find a free TCP and UDP port")
        };
        let air = match air {
            Some(port) => port,
            None => pick(
                port_probe_ip(Kind::Air, air_ip),
                [previous.air_port, intake],
            )?,
        };
        let intake = match intake {
            Some(port) => port,
            None => pick(
                port_probe_ip(Kind::Intake, intake_ip),
                [previous.intake_port, Some(air)],
            )?,
        };
        {
            let mut store = self.store.lock();
            store.settings.air_port = Some(air);
            store.settings.intake_port = Some(intake);
            // A port the owner sets is the one to keep from now on.
            if previous.air_port != Some(air) {
                store.settings.air_port_lost = None;
            }
            if previous.intake_port != Some(intake) {
                store.settings.intake_port_lost = None;
            }
            if let Err(e) = store.save() {
                store.settings = previous;
                return Err(e);
            }
        }

        let air_changed = self.cfg.listen_port == 0 && previous.air_port != Some(air);
        let intake_changed =
            self.cfg.intake_listen_port == 0 && previous.intake_port != Some(intake);
        let restart_air = air_changed && self.session(Kind::Air).is_some();
        if restart_air {
            self.stop_session(Kind::Air, "Changing Air's port").await;
        }
        if intake_changed {
            self.restart_session(Kind::Intake, "Changing the port")
                .await;
        }
        if restart_air {
            self.resume_air().await;
        }
        self.publish();
        Ok(())
    }

    async fn set_intake_port(self: &Arc<Self>, port: i64) -> anyhow::Result<()> {
        let port = validate_port(Some(port))?;
        let _guard = self.op_lock.lock().await;
        ensure!(!self.shutdown.is_cancelled(), "Engine stopped");
        // A port set in config.toml is the one used: another one would be saved, never opened.
        let fixed = self.cfg.intake_listen_port;
        if fixed != 0 && port == Some(fixed) {
            return Ok(());
        }
        ensure!(
            fixed == 0,
            "The port is set in config.toml (intake_listen_port = {fixed}). Change it there and restart BoltTorrent"
        );
        {
            let mut store = self.store.lock();
            if store.settings.intake_port == port {
                return Ok(());
            }
            ensure!(
                store.settings.air_port != port,
                "Air uses this port: choose another one for downloads"
            );
            let previous = store.settings.clone();
            store.settings.intake_port = port;
            store.settings.intake_port_lost = None;
            if let Err(e) = store.save() {
                store.settings = previous;
                return Err(e);
            }
        }
        self.restart_session(Kind::Intake, "Changing the port")
            .await;
        self.publish();
        Ok(())
    }

    /// The name of Air's adapter: the one chosen in the window, else config.toml's.
    fn air_adapter(&self) -> String {
        self.store
            .lock()
            .settings
            .air_adapter
            .clone()
            .unwrap_or_else(|| self.cfg.interface.clone())
    }

    async fn set_air_adapter(self: &Arc<Self>, name: Option<String>) -> anyhow::Result<()> {
        // config.toml's own adapter is no choice of the window's: a later edit of the file holds.
        let name = name
            .map(|n| n.trim().to_owned())
            .filter(|n| !n.eq_ignore_ascii_case(self.cfg.interface.trim()));
        ensure!(
            name.as_deref() != Some(""),
            "Choose a network adapter for Air"
        );
        let _guard = self.op_lock.lock().await;
        ensure!(!self.shutdown.is_cancelled(), "Engine stopped");
        let wanted = name.clone().unwrap_or_else(|| self.cfg.interface.clone());
        let intake = self.store.lock().settings.intake_adapter.clone();
        ensure!(
            !intake.is_some_and(|intake| adapter::same_adapter(&wanted, &intake)),
            "Downloads use this adapter: choose another one for them first"
        );
        {
            let mut store = self.store.lock();
            if store.settings.air_adapter == name {
                return Ok(());
            }
            let previous = std::mem::replace(&mut store.settings.air_adapter, name);
            if let Err(e) = store.save() {
                store.settings.air_adapter = previous;
                return Err(e);
            }
        }
        // Air leaves the old adapter before anything looks at the new one.
        if self.session(Kind::Air).is_some() {
            self.stop_session(Kind::Air, "Changing Air's adapter").await;
        }
        self.probe.look_at(&wanted);
        *self.next_air_start_after.lock() = None;
        match self.probe.probe() {
            Ok(adapter) => self.start_air(adapter).await,
            Err(reason) => self.view.lock().link = Link::Waiting { reason },
        }
        self.publish();
        Ok(())
    }

    async fn set_intake_adapter(self: &Arc<Self>, name: Option<String>) -> anyhow::Result<()> {
        let name = name.map(|n| n.trim().to_owned());
        ensure!(
            name.as_deref() != Some(""),
            "Choose an adapter or use system routing"
        );
        let _guard = self.op_lock.lock().await;
        ensure!(!self.shutdown.is_cancelled(), "Engine stopped");
        if let Some(name) = name.as_deref() {
            ensure!(
                !adapter::same_adapter(&self.air_adapter(), name),
                "Downloads cannot use Air's adapter"
            );
        }
        {
            let mut store = self.store.lock();
            if store.settings.intake_adapter == name {
                return Ok(());
            }
            let previous = std::mem::replace(&mut store.settings.intake_adapter, name);
            if let Err(e) = store.save() {
                store.settings.intake_adapter = previous;
                return Err(e);
            }
        }
        self.restart_session(Kind::Intake, "Changing the adapter")
            .await;
        self.publish();
        Ok(())
    }

    async fn set_encryption(
        self: &Arc<Self>,
        kind: Kind,
        mode: EncryptionMode,
    ) -> anyhow::Result<()> {
        let _guard = self.op_lock.lock().await;
        ensure!(!self.shutdown.is_cancelled(), "Engine stopped");
        let changed = {
            let mut store = self.store.lock();
            let previous = store.settings.clone();
            let slot = match kind {
                Kind::Air => &mut store.settings.air_encryption,
                Kind::Intake => &mut store.settings.intake_encryption,
            };
            let changed = *slot != mode;
            *slot = mode;
            if let Err(e) = store.save() {
                store.settings = previous;
                return Err(e);
            }
            changed
        };
        if changed {
            let reason = match kind {
                Kind::Air => "Changing Air encryption",
                Kind::Intake => "Changing encryption",
            };
            self.restart_session(kind, reason).await;
        }
        self.publish();
        Ok(())
    }

    async fn set_super_seeding(&self, hash: &str, on: bool) -> anyhow::Result<()> {
        let _guard = self.op_lock.lock().await;
        let seed = self.edit_seed(hash, |seed| {
            seed.super_seeding = on;
            Ok(())
        })?;
        if let Some(handle) = torrent_handle(self.session(seed.kind).as_ref(), hash) {
            handle.set_super_seeding(on);
        }
        self.publish();
        Ok(())
    }

    /// Stops a running session and starts it again with the current settings. Air restarts
    /// only while it runs (otherwise the supervisor starts it when the adapter is up).
    /// Call with `op_lock` held.
    async fn restart_session(self: &Arc<Self>, kind: Kind, reason: &str) {
        match kind {
            Kind::Air => {
                if self.session(Kind::Air).is_none() {
                    return;
                }
                self.stop_session(Kind::Air, reason).await;
                self.resume_air().await;
            }
            Kind::Intake => {
                self.stop_session(Kind::Intake, reason).await;
                self.start_intake().await;
            }
        }
    }

    async fn resume_air(self: &Arc<Self>) {
        match self.probe.probe() {
            Ok(adapter) => self.start_air(adapter).await,
            Err(reason) => {
                self.adapter_lost(&reason);
                self.view.lock().link = Link::Waiting { reason };
            }
        }
    }

    fn peer_details(
        &self,
        live: &librqbit::TorrentStateLive,
        meta: Option<&Metainfo>,
    ) -> Vec<PeerDetail> {
        let total_bytes = meta.map_or(0, |m| m.total_bytes);
        let file_name = |index: usize| -> Option<String> {
            let m = meta?;
            let pos = m.files.binary_search_by_key(&index, |f| f.index).ok()?;
            m.files[pos].path.last().cloned()
        };
        let snapshot = live.per_peer_stats_snapshot(PeerStatsFilter {
            state: PeerStatsFilterState::All,
        });
        let id = live.info_hash();
        let at = Instant::now();
        let mut samples = self.peer_detail_samples.lock();
        let mut fresh = Vec::with_capacity(snapshot.peers.len());
        let mut rows = Vec::with_capacity(snapshot.peers.len());
        for (addr, peer) in snapshot.peers {
            let key = (id, addr);
            let previous = samples.get(&key).copied();
            let sample = PeerTrafficSample {
                downloaded_bytes: peer.counters.fetched_bytes,
                uploaded_bytes: peer.counters.uploaded_bytes,
                at,
            };
            let connected = peer.conn_kind.is_some();
            let flags = if connected {
                crate::peer_facts::flags(&crate::peer_facts::FlagInput {
                    am_interested: peer.am_interested,
                    peer_choking: peer.peer_choking,
                    peer_interested: peer.peer_interested,
                    am_choking: peer.am_choking,
                    incoming: peer.incoming,
                    encrypted: peer.encrypted,
                    utp: matches!(peer.conn_kind, Some(ConnectionKind::Utp)),
                    sources: peer.sources,
                })
            } else {
                String::new()
            };
            rows.push(PeerDetail {
                flags,
                relevance: peer.relevance,
                files: peer.files.iter().filter_map(|&i| file_name(i)).collect(),
                contribution: crate::peer_facts::contribution(
                    sample.uploaded_bytes,
                    peer.progress,
                    total_bytes,
                ),
                country: None,
                host: None,
                // An I2P peer shows as its `.b32.i2p` address.
                addr: crate::i2p::peer_address(&key.1).unwrap_or_else(|| key.1.clone()),
                client: peer.client_name,
                conn_kind: peer.conn_kind.map(|kind| {
                    match kind {
                        ConnectionKind::Tcp => "tcp",
                        ConnectionKind::Utp => "utp",
                        ConnectionKind::Socks => "socks",
                        ConnectionKind::I2p => "i2p",
                    }
                    .to_owned()
                }),
                encrypted: peer.encrypted,
                state: peer.state.replace(' ', "_"),
                progress: peer.progress,
                downloaded_bytes: sample.downloaded_bytes,
                uploaded_bytes: sample.uploaded_bytes,
                down_bps: counter_rate(
                    previous.map(|p| (p.downloaded_bytes, p.at)),
                    sample.downloaded_bytes,
                    at,
                ),
                up_bps: counter_rate(
                    previous.map(|p| (p.uploaded_bytes, p.at)),
                    sample.uploaded_bytes,
                    at,
                ),
            });
            fresh.push((key, sample));
        }
        samples.retain(|(hash, _), _| *hash != id);
        samples.extend(fresh);
        rows.sort_by(|a, b| {
            (b.state == "live")
                .cmp(&(a.state == "live"))
                .then_with(|| (b.up_bps + b.down_bps).cmp(&(a.up_bps + a.down_bps)))
                .then_with(|| b.uploaded_bytes.cmp(&a.uploaded_bytes))
                .then_with(|| a.addr.cmp(&b.addr))
        });
        rows
    }

    async fn create_torrent(self: &Arc<Self>, req: CreateRequest) -> anyhow::Result<Created> {
        ensure!(!self.shutdown.is_cancelled(), "Engine stopped");
        let path = std::path::absolute(&req.path)
            .with_context(|| format!("Invalid path: {}", req.path.display()))?;
        let source = tokio::fs::metadata(&path)
            .await
            .with_context(|| format!("Path not found: {}", path.display()))?;
        ensure!(
            source.is_file() || source.is_dir(),
            "{} is neither a file nor a folder",
            path.display()
        );
        let name = req
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        if let Some(name) = name {
            validate_component(name)?;
            ensure!(
                !(source.is_file()
                    && req.seed.is_some()
                    && path.file_name() != Some(name.as_ref())),
                "To seed a file, the torrent name must match the file name"
            );
        }
        let mut trackers = Vec::new();
        let mut tracker_tiers = Vec::new();
        for (i, tracker) in req.trackers.iter().enumerate() {
            let tracker = tracker.trim();
            if tracker.is_empty() {
                continue;
            }
            let url = url::Url::parse(tracker)
                .ok()
                .filter(|u| matches!(u.scheme(), "http" | "https" | "udp") && u.has_host());
            ensure!(url.is_some(), "Invalid tracker URL: {}", sanitize(tracker));
            if !trackers.iter().any(|t| t == tracker) {
                trackers.push(tracker.to_owned());
                // No tiers given: each tracker its own tier (as before).
                tracker_tiers.push(req.tracker_tiers.get(i).copied().unwrap_or(i as u32));
            }
        }
        let mut web_seeds = Vec::new();
        for seed in req.web_seeds.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
            let url = url::Url::parse(seed)
                .ok()
                .filter(|u| matches!(u.scheme(), "http" | "https") && u.has_host());
            ensure!(url.is_some(), "Invalid web seed URL: {}", sanitize(seed));
            if !web_seeds.iter().any(|s| s == seed) {
                web_seeds.push(seed.to_owned());
            }
        }
        if let Some(length) = req.piece_length {
            ensure!(
                length.is_power_of_two() && (16 * 1024..=64 * 1024 * 1024).contains(&length),
                "Piece size must be a power of two from 16 KiB to 64 MiB"
            );
        }
        let output = std::path::absolute(&req.output)
            .with_context(|| format!("Invalid path: {}", req.output.display()))?;
        ensure!(
            output.file_name().is_some() && !output.is_dir(),
            "Choose an output .torrent file"
        );
        {
            let _guard = self.op_lock.lock().await;
            self.check_torrent_output(&path, source.is_dir(), &output)?;
        }

        let progress = Arc::new(CreateTorrentProgress::default());
        {
            let mut creating = self.creating.lock();
            ensure!(
                creating.is_none(),
                "Another torrent is already being created"
            );
            *creating = Some(progress.clone());
        }
        let _slot = CreatingSlot(&self.creating);
        let created = create_torrent(
            &path,
            CreateTorrentOptions {
                name,
                trackers,
                piece_length: req.piece_length,
                private: req.private,
                comment: req
                    .comment
                    .as_deref()
                    .map(str::trim)
                    .filter(|c| !c.is_empty())
                    .map(str::to_owned),
                progress: Some(progress),
                web_seeds,
                format: req.format,
                tracker_tiers,
                source: req.source.clone(),
                ignore_dotfiles: req.ignore_dotfiles,
                align_files_from: req.align_files_from,
            },
            &BlockingSpawner::new(1),
        )
        .await
        .map_err(|e| {
            if e.is::<librqbit::CreateTorrentCancelled>() {
                anyhow!("Torrent creation cancelled")
            } else {
                anyhow!("Could not create torrent: {e:#}")
            }
        })?;
        let bytes = created.as_bytes()?;
        let piece_length = created.meta.info.data.piece_length;
        let meta = Metainfo::from_torrent(created.meta)?;
        let pieces = meta.pieces;
        let path = {
            let _guard = self.op_lock.lock().await;
            ensure!(!self.shutdown.is_cancelled(), "Engine stopped");
            let output = output.clone();
            let shared = self.clone();
            let is_dir = source.is_dir();
            tokio::task::spawn_blocking(move || {
                shared.check_torrent_output(&path, is_dir, &output)?;
                write_torrent_output(&output, &bytes)?;
                anyhow::Ok(path)
            })
            .await??
        };
        let mut result = Created {
            seed_error: None,
            info_hash_v2: meta.info_hash_v2.clone(),
            info_hash: meta.info_hash,
            name: meta.name,
            total_bytes: meta.total_bytes,
            piece_length,
            pieces,
            file: output.clone(),
        };
        if let Some(kind) = req.seed {
            let seeded = self
                .add_request(own_files(Source::File(output), kind, path, source.is_dir()))
                .await;
            // Hours of hashing are done and the file is there: that is no failure to make it.
            if let Err(e) = seeded {
                tracing::warn!("\"{}\" was created but not added: {e:#}", result.name);
                result.seed_error = Some(format!("{e:#}"));
            }
        }
        Ok(result)
    }

    fn adapter_lost(&self, reason: &str) {
        *self.adapter_was_down.lock() = true;
        self.link_event(EventKind::AdapterLost, Kind::Air, reason);
    }

    async fn start_air(self: &Arc<Self>, adapter: AdapterInfo) {
        {
            let mut v = self.view.lock();
            v.link = Link::Starting {
                reason: "Starting session…".to_owned(),
            };
        }
        match self
            .build_session(Kind::Air, adapter.ipv4, |port| {
                self.air_options(&adapter, port)
            })
            .await
        {
            Ok((session, notice)) => {
                let up_since = unix_now();
                self.restore(Kind::Air, &session).await;
                let listen = session.listen_addr();
                {
                    let mut v = self.view.lock();
                    v.link = Link::Up { adapter, listen };
                    v.air_up_since_unix = Some(up_since);
                    v.sessions.air = Some(session.clone());
                }
                // A blocklist or ban that arrived while the session was starting reached only
                // the published sessions; this one is published now.
                self.apply_filters(&session);
                *self.next_air_start_after.lock() = None;
                if std::mem::take(&mut *self.adapter_was_down.lock()) {
                    self.link_event(EventKind::AdapterBack, Kind::Air, "Adapter available again");
                }
                if let Some(text) = &notice {
                    self.link_event(EventKind::PortFallback, Kind::Air, text);
                }
                self.set_notice(notice);
                self.save_logged().await;
                self.publish();
            }
            Err(e) => {
                let reason = format!("Could not start session: {}", sanitize(&format!("{e:#}")));
                tracing::error!("{reason}");
                *self.next_air_start_after.lock() = Some(Instant::now() + Duration::from_secs(5));
                let mut v = self.view.lock();
                v.link = Link::Waiting { reason };
            }
        }
    }

    fn air_options(&self, adapter: &AdapterInfo, listen_port: u16) -> SessionOptions {
        let cfg = &self.cfg;
        let mut peer_id = None;
        if let Some(prefix) = &cfg.peer_id_prefix {
            let mut id = [0u8; 20];
            id[..8].copy_from_slice(prefix.as_bytes());
            for b in &mut id[8..] {
                *b = rand::random_range(b'0'..=b'9');
            }
            peer_id = Some(Id20::new(id));
        }
        let (dht, utp) = self.network();
        let mut opts = SessionOptions {
            // Off by default. When on: bound to the adapter, bootstrap names resolved by the
            // adapter's DNS client, never asked about private torrents.
            dht: dht.then(|| DhtSessionConfig {
                bootstrap_addrs: Some(DHT_BOOTSTRAP.iter().map(|&a| a.to_owned()).collect()),
                port: None,
                persistence: Some(DhtPersistenceConfig {
                    dump_interval: None,
                    config_filename: Some(self.data_dir.join("dht.json")),
                }),
            }),
            bind_device_name: Some(adapter.name.clone()),
            fastresume: true,
            disable_persistence_restore: true,
            persistence: Some(SessionPersistenceConfig::Json {
                folder: Some(self.data_dir.join("session")),
            }),
            peer_id,
            listen: Some(ListenerOptions {
                // uTP listens on the UDP port with the TCP port's number, on the adapter's
                // address; outgoing uTP uses the same socket.
                mode: if utp {
                    ListenerMode::TcpAndUtp
                } else {
                    ListenerMode::TcpOnly
                },
                listen_addr: SocketAddr::from((Ipv4Addr::UNSPECIFIED, listen_port)),
                enable_upnp_port_forwarding: false,
                utp_opts: None,
                announce_port: cfg.announce_port,
                ipv4_only: !cfg.ipv6 || adapter.ipv6.is_none(),
                ..Default::default()
            }),
            connect: Some(ConnectionOptions {
                enable_tcp: true,
                proxy_url: None,
                peer_opts: Some(PeerConnectionOptions {
                    connect_timeout: cfg.peer_connect_timeout_secs.map(Duration::from_secs),
                    read_write_timeout: cfg.peer_read_write_timeout_secs.map(Duration::from_secs),
                    ..Default::default()
                }),
            }),
            default_storage_factory: Some(ReadOnlyStorageFactory::default().boxed()),
            disable_local_service_discovery: true,
            ipv4_only: !cfg.ipv6 || adapter.ipv6.is_none(),
            dns_servers: cfg.dns.iter().map(|d| d.0).collect(),
            shared_upload_limit: Some(self.upload_limiter.clone()),
            // Before `encryption`: its lock of the store lasts to the end of this expression.
            peer_rules: self.session_rules(Kind::Air),
            max_connected_peers: self.peer_limit_global(),
            encryption: self.store.lock().settings.air_encryption,
            ..Default::default()
        };
        // Peer timeouts and DHT entry points of the Advanced page (`session_ctl.rs`).
        let settings = self.store.lock().settings.clone();
        self.apply_behaviour(Kind::Air, &mut opts, &settings);
        opts
    }

    fn peer_limit_global(&self) -> Option<usize> {
        self.store
            .lock()
            .settings
            .peer_limit_global
            .map(|n| n as usize)
    }

    async fn build_session(
        &self,
        kind: Kind,
        ipv4: Option<Ipv4Addr>,
        options: impl Fn(u16) -> SessionOptions,
    ) -> anyhow::Result<(Arc<Session>, Option<String>)> {
        let (fixed, remembered, label) = match kind {
            Kind::Air => (
                self.cfg.listen_port,
                self.store.lock().settings.air_port,
                "Air port",
            ),
            Kind::Intake => (
                self.cfg.intake_listen_port,
                self.store.lock().settings.intake_port,
                "Port",
            ),
        };
        let wanted = if fixed != 0 { Some(fixed) } else { remembered };
        let ip = port_probe_ip(kind, ipv4);
        if let Some(port) = wanted {
            // Check UDP even when uTP is off so enabling it later can keep this port.
            let available = probe_listen_port(SocketAddr::new(ip, port), fixed == 0);
            let result = match available {
                Ok(()) => self.open_session(options(port)).await,
                Err(e) => Err(e.into()),
            };
            match result {
                Ok(session) => return Ok((session, None)),
                Err(e) if port_unavailable(&e) => {
                    tracing::warn!("{label} {port} is unavailable: {e:#}")
                }
                Err(e) => return Err(e),
            }
        }

        for _ in 0..20 {
            let port = port_free_for_tcp_and_udp(ip, &[wanted])
                .context("Could not find a free TCP and UDP port")?;
            match self.open_session(options(port)).await {
                Ok(session) => {
                    if fixed == 0 {
                        let mut store = self.store.lock();
                        let before = store.settings.clone();
                        let s = &mut store.settings;
                        let (slot, lost) = match kind {
                            Kind::Air => (&mut s.air_port, &mut s.air_port_lost),
                            Kind::Intake => (&mut s.intake_port, &mut s.intake_port_lost),
                        };
                        *slot = Some(port);
                        // Busy twice in a row: the first one is the one that was chosen.
                        *lost = lost.or(remembered);
                        if let Err(e) = store.save() {
                            store.settings = before;
                            session.cancellation_token().cancel();
                            return Err(e);
                        }
                    }
                    let notice = wanted.map(|old| {
                        format!("{label} {old} is reserved or in use. Using port {port}.")
                    });
                    return Ok((session, notice));
                }
                Err(e) if port_unavailable(&e) => tracing::debug!("{label} {port}: {e:#}"),
                Err(e) => return Err(e),
            }
        }
        bail!("Could not open a free TCP and UDP port")
    }

    async fn start_intake(self: &Arc<Self>) {
        let failing = matches!(self.view.lock().intake_link, IntakeLink::Error { .. });
        self.view.lock().intake_link = IntakeLink::Starting {
            reason: "Starting the download session".to_owned(),
        };
        self.publish();
        match self.build_intake().await {
            Ok((session, binding, notice)) => {
                self.restore(Kind::Intake, &session).await;
                {
                    let mut v = self.view.lock();
                    v.intake_link = IntakeLink::Up {
                        listen_port: session.listen_addr().map(|addr| addr.port()),
                    };
                    v.intake_binding = binding;
                    v.sessions.intake = Some(session.clone());
                }
                // See `start_air`: what changed during the start reaches this session too.
                self.apply_filters(&session);
                *self.next_intake_start_after.lock() = None;
                if let Some(text) = &notice {
                    self.link_event(EventKind::PortFallback, Kind::Intake, text);
                }
            }
            Err(e) => {
                let reason = format!(
                    "Could not start the download session: {}",
                    sanitize(&format!("{e:#}"))
                );
                tracing::error!("{reason}");
                if !failing {
                    self.link_event(EventKind::SessionError, Kind::Intake, &reason);
                }
                self.view.lock().intake_link = IntakeLink::Error { reason };
                *self.next_intake_start_after.lock() =
                    Some(Instant::now() + Duration::from_secs(5));
            }
        }
        self.save_logged().await;
        self.publish();
    }

    fn intake_options(
        &self,
        listen_port: u16,
        persistence: PathBuf,
        binding: Option<&IntakeBinding>,
    ) -> SessionOptions {
        let settings = self.store.lock().settings.clone();
        let net = IntakeNet::of(&settings);
        let mut listen = ListenerOptions::default();
        listen.listen_addr.set_port(listen_port);
        if binding.is_some() {
            listen.listen_addr = (Ipv4Addr::UNSPECIFIED, listen_port).into();
        }
        if net.utp {
            listen.mode = ListenerMode::TcpAndUtp;
            listen.require_utp = true;
        }
        listen.enable_upnp_port_forwarding = net.upnp;
        let mut opts = SessionOptions {
            dht: net.dht.then(|| DhtSessionConfig {
                persistence: Some(DhtPersistenceConfig {
                    config_filename: Some(self.data_dir.join("dht-intake.json")),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            bind_device_name: binding.map(|b| b.adapter.name.clone()),
            dns_servers: binding.map_or_else(Vec::new, |b| b.dns.clone()),
            // an adapter without IPv6 (most Wi-Fi at home) can't take the dual-stack [::] sockets
            ipv4_only: binding.is_some_and(|b| b.adapter.ipv6.is_none()),
            fastresume: true,
            disable_persistence_restore: true,
            persistence: Some(SessionPersistenceConfig::Json {
                folder: Some(persistence),
            }),
            listen: Some(listen),
            disable_local_service_discovery: !net.lsd,
            ratelimits: LimitsConfig {
                download_bps: kib_to_bps(crate::speed_rules::download_kib(&settings)),
                ..Default::default()
            },
            peer_rules: settings.rules.for_session(Kind::Intake),
            shared_upload_limit: Some(self.upload_limiter.clone()),
            max_connected_peers: settings.peer_limit_global.map(|n| n as usize),
            // Peers and HTTP trackers through the proxy; what cannot go through it is off
            // (`IntakeNet`), udp:// trackers are skipped (`session_trackers`). Air never gets one.
            connect: settings
                .intake_proxy
                .clone()
                .map(|proxy_url| ConnectionOptions {
                    proxy_url: Some(proxy_url),
                    ..Default::default()
                }),
            encryption: settings.intake_encryption,
            ..Default::default()
        };
        // Anonymous mode, tracker behaviour (`extras.rs`).
        self.intake_extras(&mut opts, &settings);
        // I2P (`i2p_api.rs`): Intake only.
        opts.i2p = settings.i2p.session_options(&self.data_dir);
        self.apply_behaviour(Kind::Intake, &mut opts, &settings);
        opts
    }

    fn intake_binding(&self) -> anyhow::Result<Option<IntakeBinding>> {
        let name = self.store.lock().settings.intake_adapter.clone();
        name.map(|name| {
            ensure!(
                !adapter::same_adapter(&self.air_adapter(), &name),
                "Downloads cannot use Air's adapter"
            );
            adapter::intake_binding(&name)
        })
        .transpose()
    }

    async fn build_intake(
        &self,
    ) -> anyhow::Result<(Arc<Session>, Option<IntakeBinding>, Option<String>)> {
        let binding = self.intake_binding()?;
        let persistence = self.data_dir.join("session-intake");
        self.move_intake_fastresume(&persistence).await?;
        let ipv4 = binding.as_ref().and_then(|b| b.adapter.ipv4);
        let (session, notice) = self
            .build_session(Kind::Intake, ipv4, |port| {
                self.intake_options(port, persistence.clone(), binding.as_ref())
            })
            .await?;
        Ok((session, binding, notice))
    }

    async fn open_session(&self, mut opts: SessionOptions) -> anyhow::Result<Arc<Session>> {
        let token = self.shutdown.child_token();
        let cancel_on_error = token.clone().drop_guard();
        opts.cancellation_token = Some(token);
        let session = Session::new_with_opts(self.data_dir.join("unused-downloads"), opts)
            .await
            .context("session")?;
        cancel_on_error.disarm();
        // Before any torrent is added to it.
        self.apply_filters(&session);
        Ok(session)
    }

    /// Gives the session the loaded blocklist and the banned addresses.
    fn apply_filters(&self, session: &Session) {
        let list = self
            .blocklist
            .lock()
            .as_ref()
            .map_or_else(|| Arc::new(IpRanges::default()), |(_, list)| list.clone());
        session.set_blocklist(list);
        let (banned, ranges) = crate::netx::split_bans(&self.store.lock().settings.banned);
        session.set_banned(banned);
        session.set_banned_ranges(Arc::new(ranges));
    }

    fn apply_filters_to_sessions(&self) {
        let sessions = self.view.lock().sessions.clone();
        for session in [sessions.air, sessions.intake].into_iter().flatten() {
            self.apply_filters(&session);
        }
    }

    /// Whether Intake goes through a proxy: then nothing of Intake's may go around it.
    fn intake_proxied(&self) -> bool {
        self.store.lock().settings.intake_proxy.is_some()
    }

    fn log_retracker_skip(&self, hash: &str, name: &str) {
        if self.retracker_skipped.lock().insert(hash.to_owned()) {
            tracing::info!("{name:?}: retracker.local skipped on Air");
        }
    }

    fn session_trackers(&self, seed: &Seed, mut urls: Vec<String>) -> Vec<String> {
        if seed.kind == Kind::Air {
            let count = urls.len();
            urls.retain(|url| !is_retracker(url));
            if urls.len() < count {
                self.log_retracker_skip(&seed.info_hash, seed.shown_name());
            }
            return urls;
        }
        if !self.intake_proxied() {
            return urls;
        }
        let (kept, skipped) = without_udp_trackers(urls);
        if skipped > 0 && self.udp_skipped.lock().insert(seed.info_hash.clone()) {
            tracing::info!(
                "\"{}\": {skipped} udp:// tracker(s) skipped while downloads use a proxy",
                seed.shown_name()
            );
        }
        kept
    }

    async fn move_intake_fastresume(&self, persistence: &Path) -> anyhow::Result<()> {
        tokio::fs::create_dir_all(persistence)
            .await
            .context("Could not create the download session's storage")?;
        let hashes: Vec<_> = self
            .store
            .lock()
            .seeds
            .iter()
            .filter(|seed| seed.kind == Kind::Intake)
            .filter_map(|seed| Id20::from_str(&seed.info_hash).ok())
            .collect();
        for hash in hashes {
            let file = format!("{hash:?}.bitv");
            let old = self.data_dir.join("session").join(&file);
            let new = persistence.join(file);
            if tokio::fs::try_exists(&new).await? {
                continue;
            }
            if let Err(e) = tokio::fs::rename(&old, &new).await
                && e.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(
                    "Could not move saved piece data of {hash:?} to the download session ({e}); it will be checked again"
                );
            }
        }
        Ok(())
    }

    async fn restore(&self, kind: Kind, session: &Arc<Session>) {
        let seeds: Vec<_> = self
            .store
            .lock()
            .seeds
            .iter()
            .filter(|seed| seed.kind == kind)
            .cloned()
            .collect();
        // Every Intake is registered with the right storage but with verification deferred.
        // Only the queue is allowed to start it.
        let conflicts = self.saved_download_conflicts(&seeds);
        let _air_files = (kind == Kind::Intake).then(|| self.remember_air_files());
        for seed in &seeds {
            if let Some(path) = conflicts.get(&seed.info_hash) {
                self.record_fault(
                    seed,
                    anyhow!(
                        "Two downloads use {}. Remove one from the list and keep its files",
                        path.display()
                    ),
                );
                continue;
            }
            self.attach(session, seed, Vec::new(), false).await;
        }
        self.collect(kind, session);
        self.reconcile(kind, Some(session)).await;
    }

    fn reset_observations(&self, kind: Kind) {
        let store = self.store.lock();
        let hashes: HashSet<_> = store
            .seeds
            .iter()
            .filter(|seed| seed.kind == kind)
            .map(|seed| seed.info_hash.as_str())
            .collect();
        let mut telemetry = self.telemetry.lock();
        for hash in &hashes {
            telemetry.observed.remove(*hash);
        }
        if kind == Kind::Air {
            telemetry.air_stopped();
        }
        drop(telemetry);
        self.seed_errors
            .lock()
            .retain(|hash, _| !hashes.contains(hash.as_str()));
        self.peer_detail_samples
            .lock()
            .retain(|(hash, _), _| !hashes.contains(hash.as_string().as_str()));
    }

    fn session(&self, kind: Kind) -> Option<Arc<Session>> {
        self.view.lock().sessions.get(kind).cloned()
    }

    fn require_session(&self, kind: Kind) -> anyhow::Result<Arc<Session>> {
        self.session(kind).context(network_unavailable(kind))
    }

    fn seed(&self, hash: &str) -> anyhow::Result<Seed> {
        self.store
            .lock()
            .find(hash)
            .cloned()
            .context("Torrent not found in the list")
    }

    fn metainfo(&self, hash: &str) -> anyhow::Result<Arc<Metainfo>> {
        self.metadata
            .lock()
            .get(hash)
            .cloned()
            .context("Torrent metadata unavailable")
    }

    fn event(&self, kind: EventKind, seed: Option<&Seed>, text: &str) {
        self.telemetry.lock().record_event(kind, seed, text);
    }

    fn link_event(&self, kind: EventKind, scope: Kind, text: &str) {
        self.telemetry.lock().record_link_event(kind, scope, text);
    }

    fn check_torrent_output(
        &self,
        source: &Path,
        is_dir: bool,
        output: &Path,
    ) -> anyhow::Result<()> {
        let source_key = path_key(source)?;
        let output_key = path_key(output)?;
        // Renaming replaces the directory entry, even when it points outside the source.
        let entry_key = path_key(
            output
                .parent()
                .context("Choose an output folder for the .torrent file")?,
        )?
        .join(normalize_path_case(
            output
                .file_name()
                .context("Choose an output .torrent file")?,
        ));
        if is_dir {
            ensure!(
                !output_key.starts_with(&source_key) && !entry_key.starts_with(&source_key),
                "The .torrent file cannot be saved inside the source folder"
            );
        } else {
            ensure!(
                output_key != source_key && entry_key != source_key,
                "The .torrent file cannot be the source file"
            );
        }
        let air = self.files_for_kind(Kind::Air);
        for key in [&output_key, &entry_key] {
            if let Some(name) = key.ancestors().find_map(|path| air.owner(path)) {
                bail!(
                    "{} is being seeded in Air ({name}). Choose a different output .torrent file",
                    output.display()
                );
            }
        }
        Ok(())
    }

    fn record_fault(&self, seed: &Seed, error: anyhow::Error) {
        let text = sanitize(&format!("{error:#}"));
        let mut errors = self.seed_errors.lock();
        if errors
            .insert(seed.info_hash.clone(), text.clone())
            .is_none()
        {
            self.event(EventKind::TorrentError, Some(seed), &text);
        }
    }

    fn cached_magnet(&self, kind: Kind, hash: Id20) -> Option<ResolvedMagnet> {
        self.magnets
            .lock()
            .iter()
            .find(|(k, id, _)| *k == kind && *id == hash)
            .map(|(_, _, cached)| cached.clone())
    }

    fn remember(&self, kind: Kind, hash: Id20, resolved: ResolvedMagnet) {
        let mut magnets = self.magnets.lock();
        magnets.retain(|(k, id, _)| *k != kind || *id != hash);
        magnets.push_front((kind, hash, resolved));
        magnets.truncate(32);
    }

    async fn load_source(
        &self,
        kind: Kind,
        source: &Source,
        preview: bool,
    ) -> anyhow::Result<ResolvedMagnet> {
        match source {
            Source::File(path) => {
                let text = path.to_string_lossy();
                let path = match link_scheme(&text)? {
                    LinkScheme::Http => return self.load_url(kind, &text).await,
                    LinkScheme::Magnet => return self.load_magnet(kind, &text, preview).await,
                    LinkScheme::File => url::Url::parse(text.trim())
                        .ok()
                        .and_then(|u| u.to_file_path().ok())
                        .context("Invalid file:// link")?,
                    LinkScheme::None => path.clone(),
                };
                let bytes = tokio::fs::read(&path)
                    .await
                    .with_context(|| format!("Could not read {}", path.display()))?;
                Ok(ResolvedMagnet {
                    bytes: bytes.into(),
                    peers: Vec::new(),
                })
            }
            Source::Magnet(url) => match link_scheme(url)? {
                LinkScheme::Http => self.load_url(kind, url).await,
                _ => self.load_magnet(kind, url, preview).await,
            },
            Source::Url(url) => {
                ensure!(
                    link_scheme(url)? == LinkScheme::Http,
                    "Expected an http:// or https:// link to a .torrent file"
                );
                self.load_url(kind, url).await
            }
        }
    }

    /// Fetch once per session kind for preview and add.
    async fn load_url(&self, kind: Kind, url: &str) -> anyhow::Result<ResolvedMagnet> {
        let session = self.require_session(kind)?;
        let url = url.trim();
        let cached = self
            .urls
            .lock()
            .iter()
            .find(|f| f.kind == kind && f.url == url && f.at.elapsed() < FETCHED_URL_LIFE)
            .map(|f| f.bytes.clone());
        if let Some(bytes) = cached {
            return Ok(ResolvedMagnet {
                bytes,
                peers: Vec::new(),
            });
        }
        let token = session.cancellation_token().clone();
        let local = kind == Kind::Intake && is_loopback_url(url) && {
            let store = self.store.lock();
            store.settings.intake_proxy.is_some() && store.settings.intake_adapter.is_none()
        };
        let fetch = async {
            if local {
                // A local indexer (Jackett, Prowlarr) is on this computer, not behind the
                // proxy: it is asked directly, and only a redirect away from this computer
                // goes through the proxy.
                match fetch_local_torrent(url).await? {
                    LocalFetch::Body(bytes) => return Ok(bytes),
                    LocalFetch::Elsewhere(next) => {
                        return session
                            .fetch_torrent_url(&next, MAX_TORRENT_DOWNLOAD, MAX_TORRENT_REDIRECTS)
                            .await;
                    }
                }
            }
            session
                .fetch_torrent_url(url, MAX_TORRENT_DOWNLOAD, MAX_TORRENT_REDIRECTS)
                .await
        };
        let bytes = tokio::select! {
            biased;
            _ = token.cancelled() => bail!(network_unavailable(kind)),
            result = tokio::time::timeout(Duration::from_secs(60), fetch) => result
                .context("The server did not send the .torrent file within 60 seconds")?
                .map_err(|e| anyhow!("Could not download .torrent file: {}", sanitize(&format!("{e:#}"))))?,
        };
        drop(session);
        // A .torrent is a bencoded dictionary: anything else is most often a web page.
        ensure!(
            bytes.first() == Some(&b'd'),
            "The link gives something other than a .torrent file, most often a web page or a sign-in page"
        );
        let meta = Metainfo::parse(&bytes)?;
        let hash = Id20::from_str(&meta.info_hash).map_err(|e| anyhow!("{e}"))?;
        let resolved = ResolvedMagnet {
            bytes,
            peers: Vec::new(),
        };
        let mut urls = self.urls.lock();
        urls.retain(|f| f.kind != kind || f.url != url);
        urls.push_front(FetchedUrl {
            kind,
            url: url.to_owned(),
            hash,
            bytes: resolved.bytes.clone(),
            at: Instant::now(),
        });
        urls.truncate(32);
        Ok(resolved)
    }

    /// The torrent is in the list now: its link is asked again the next time.
    fn forget_urls(&self, info_hash: &str) {
        self.urls.lock().retain(|f| f.hash.as_string() != info_hash);
    }

    async fn load_magnet(
        &self,
        kind: Kind,
        url: &str,
        preview: bool,
    ) -> anyhow::Result<ResolvedMagnet> {
        let url = url.trim();
        ensure!(url.starts_with("magnet:"), "Expected a magnet: link");
        // BEP 52: a link with only a v2 hash (`btmh`) is known by it truncated to 20 bytes.
        let magnet = Magnet::parse(url).context("Invalid magnet link")?;
        let hash = magnet
            .as_id20()
            .or_else(|| magnet.as_id32().map(|h| h.truncate_for_dht()))
            .context("Magnet link has no info hash")?;
        let minute = Duration::from_secs(60);
        let timeout_message = "Could not fetch magnet metadata within 60 seconds";
        // Somebody waits in front of a preview: it stands in no queue.
        let mut _slot = None;
        if preview {
            self.require_session(kind)?;
        } else if self.cached_magnet(kind, hash).is_none() {
            let slots = match kind {
                Kind::Air => &self.air_magnet_slots,
                Kind::Intake => &self.intake_magnet_slots,
            };
            _slot = Some(slots.acquire().await?);
        }
        let lock = {
            let mut locks = self.magnet_locks.lock();
            locks.retain(|_, lock| Arc::strong_count(lock) > 1);
            locks.entry((kind, hash)).or_default().clone()
        };
        let _guard = tokio::time::timeout(minute, lock.lock())
            .await
            .context(timeout_message)?;
        let session = self.session(kind);
        if preview {
            ensure!(session.is_some(), network_unavailable(kind));
        }
        if let Some(cached) = self.cached_magnet(kind, hash) {
            return Ok(cached);
        }
        let existing = self
            .store
            .lock()
            .find(&hash.as_string())
            .map(|s| s.torrent_file.clone());
        if let Some(path) = existing {
            return Ok(ResolvedMagnet {
                bytes: tokio::fs::read(path).await?.into(),
                peers: Vec::new(),
            });
        }
        let session = session.context(network_unavailable(kind))?;
        let mut link = url.to_owned();
        if kind == Kind::Air {
            let skipped;
            (link, skipped) = filter_magnet_trackers(url, is_retracker);
            if skipped > 0 {
                self.log_retracker_skip(&hash.as_string(), &hash.as_string());
            }
        } else if self.intake_proxied() {
            let skipped;
            (link, skipped) = filter_magnet_trackers(url, is_udp_tracker);
            if skipped > 0 && self.udp_skipped.lock().insert(hash.as_string()) {
                tracing::info!(
                    "Magnet link {}: {skipped} udp:// tracker(s) skipped while downloads use a proxy",
                    hash.as_string()
                );
            }
        }
        let token = session.cancellation_token();
        let resolved = tokio::select! {
            biased;
            _ = token.cancelled() => bail!(network_unavailable(kind)),
            result = tokio::time::timeout(minute, session.add_torrent(
                AddTorrent::from_url(link),
                Some(AddTorrentOptions {
                    list_only: true,
                    output_folder: Some(self.data_dir.to_string_lossy().into_owned()),
                    ..Default::default()
                }),
            )) => {
                result.context(timeout_message)?
                    .context("Could not fetch magnet metadata")?
            }
        };
        let AddTorrentResponse::ListOnly(resolved) = resolved else {
            bail!("The session did not return magnet metadata");
        };
        ensure!(
            resolved.info_hash == hash,
            "Magnet metadata does not match the link"
        );
        let meta = Metainfo::parse(&resolved.torrent_bytes)?;
        let cached = ResolvedMagnet {
            bytes: resolved.torrent_bytes,
            peers: if meta.private {
                Vec::new()
            } else {
                resolved.seen_peers
            },
        };
        self.remember(kind, hash, cached.clone());
        Ok(cached)
    }

    async fn preview(
        &self,
        kind: Kind,
        source: Source,
        air_folder: Option<PathBuf>,
    ) -> anyhow::Result<Preview> {
        let bytes = self.load_source(kind, &source, true).await?.bytes;
        let source_for_so = source.clone();
        let (meta, air) = tokio::task::spawn_blocking(move || {
            let meta = Metainfo::parse(&bytes)?;
            if air_folder.is_some() {
                meta.ensure_names_fit()?;
            }
            let air = air_folder
                .as_deref()
                .map(|folder| analyze_metainfo(&meta, folder))
                .transpose()?;
            anyhow::Ok((meta, air))
        })
        .await??;
        let already = self.store.lock().find(&meta.info_hash).map(|s| s.kind);
        let select_only = (kind == Kind::Intake)
            .then(|| magnet_select_only(&source_for_so, &meta.files))
            .flatten();
        Ok(Preview {
            select_only,
            info_hash_v2: meta.info_hash_v2,
            info_hash: meta.info_hash,
            name: meta.name,
            total_bytes: meta.total_bytes,
            private: meta.private,
            tracker_hosts: meta
                .tracker_hosts
                .into_iter()
                .filter(|host| kind != Kind::Air || !is_retracker_host(host))
                .collect(),
            files: meta.files,
            already,
            air,
        })
    }

    async fn add_request(&self, mut req: AddRequest) -> anyhow::Result<(String, Option<Analysis>)> {
        let source = self.load_source(req.kind, &req.source, false).await?;
        let meta = Arc::new(Metainfo::parse(&source.bytes)?);
        if req.kind == Kind::Air {
            meta.ensure_names_fit()?;
        }
        if let Some(hash) = self.merge_duplicate(&req, &meta).await? {
            self.forget_urls(&hash);
            return Ok((hash, None));
        }
        // A magnet's `so=` chooses the files when the caller did not (read before the excluded
        // names fill `only_files`).
        let so = (req.kind == Kind::Intake && req.only_files.is_none() && !req.opts.files_chosen)
            .then(|| magnet_select_only(&req.source, &meta.files))
            .flatten();
        let plan = self.plan_add(&mut req, &meta)?;
        if req.kind == Kind::Intake {
            validate_ratio(req.ratio_limit)?;
            if let Some(so) = so {
                // The excluded names apply after the link's choice, as in qBittorrent (they
                // skip files the selection took). When they leave nothing, the add is refused
                // rather than fetching files the settings exclude.
                let files: Vec<usize> = match &req.only_files {
                    Some(keep) => so.iter().copied().filter(|i| keep.contains(i)).collect(),
                    None => so,
                };
                ensure!(
                    !files.is_empty(),
                    "Every file the magnet link chooses has an excluded name, so there is nothing to download"
                );
                req.only_files = Some(files);
            }
            if let Some(files) = &mut req.only_files {
                meta.validate_selection(files)?;
            }
        } else {
            req.only_files = None;
            req.ratio_limit = None;
        }
        let hash = meta.info_hash.clone();
        let air = if req.kind == Kind::Air {
            let meta = meta.clone();
            let folder = req.folder.clone();
            let analysis =
                tokio::task::spawn_blocking(move || analyze_metainfo(&meta, &folder)).await??;
            if let Some(problem) = analysis.problem() {
                bail!(problem);
            }
            Some(analysis)
        } else {
            None
        };
        // What it brings from another client says where its files are: it stays there.
        let carried = (req.kind == Kind::Intake)
            .then(|| req.opts.carried.take())
            .flatten();
        let meta = match &carried {
            Some(c) if !c.renames.is_empty() => {
                let mut named = (*meta).clone();
                crate::disk::apply_renames(&mut named, &c.renames);
                Arc::new(named)
            }
            _ => meta,
        };
        let final_folder = (req.kind == Kind::Intake
            && carried.is_none()
            && qb_disk::starts_incomplete(
                plan.skip_check,
                plan.layout.unwrap_or_default(),
                &meta,
                &req.folder,
            ))
        .then(|| self.incomplete_target(&mut req.folder))
        .flatten();
        let folder = if let Some(analysis) = &air {
            analysis.folder.clone()
        } else {
            crate::adding::content_folder(plan.layout.unwrap_or_default(), &meta, &req.folder)
        };
        // Removed with its files a moment ago and added again: they are gone in a moment.
        for _ in 0..40 {
            if self.ensure_not_deleting(&folder, &meta).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let _guard = self.op_lock.lock().await;
        ensure!(!self.shutdown.is_cancelled(), "Engine stopped");
        if req.kind == Kind::Intake {
            self.check_download_paths(&folder, &meta)?;
            if let Some(target) = &final_folder {
                // Where it moves when finished must not be Air's either.
                let moved_to =
                    crate::adding::content_folder(plan.layout.unwrap_or_default(), &meta, target);
                self.ensure_apart_from_air(&moved_to, &meta)?;
            }
        } else {
            self.ensure_apart_from_intake(&folder, &meta)?;
        }
        ensure!(
            self.store.lock().find(&hash).is_none(),
            "\"{}\" is already in the list",
            meta.name
        );
        let copy = self
            .data_dir
            .join("torrents")
            .join(format!("{hash}.torrent"));
        // Flushed, like the list: after a power cut a copy full of zeros stopped the torrent.
        crate::store::write_atomic(&copy, &source.bytes)
            .with_context(|| format!("Could not save {}", copy.display()))?;
        let (peer_limit, seed_time_limit_mins, default_ratio) = {
            let settings = &self.store.lock().settings;
            (
                settings.peer_limit_default,
                if req.kind == Kind::Intake {
                    settings.default_seed_time_mins
                } else {
                    None
                },
                settings.default_ratio_limit,
            )
        };
        let added_unix = unix_now();
        let mut seed = Seed {
            info_hash: hash.clone(),
            name: meta.name.clone(),
            total_bytes: meta.total_bytes,
            folder,
            torrent_file: copy,
            added_unix,
            uploaded_total: 0,
            paused: req.start_paused,
            kind: req.kind,
            only_files: req.only_files,
            queue_pos: 0,
            ratio_limit: req.ratio_limit,
            downloaded_total: 0,
            finished_unix: None,
            first_copy_unix: None,
            copy_marks_since: Some(added_unix),
            pause_reason: req.start_paused.then_some(PauseReason::Manual),
            magnet: match req.source {
                Source::Magnet(url) if url.trim_start().starts_with("magnet:") => Some(url),
                _ => None,
            },
            peer_limit,
            seed_time_limit_mins,
            final_folder,
            layout: plan.layout,
            auto_tmm: plan.auto_tmm,
            category: plan.category.clone(),
            stop_when_checked: plan.stop_when_checked,
            ..Seed::default()
        };
        if let Some(carried) = carried {
            carried.apply(&mut seed);
            // The copies it gave away before are marks without a date, not events.
            seed.copy_marks_since = None;
            let selected = meta.selected_bytes(seed.only_files.as_deref());
            self.telemetry
                .lock()
                .update_copy_marks(&mut seed, selected, added_unix);
        } else {
            // "Automatically add these trackers to new downloads" (`extras.rs`).
            self.add_auto_trackers(&mut seed, &meta);
            // A download added with the default limits follows the global ones (qBittorrent).
            crate::share::follow_defaults(&mut seed, default_ratio);
        }
        {
            let mut store = self.store.lock();
            let queue_before: Vec<u32> = store.seeds.iter().map(|s| s.queue_pos).collect();
            if seed.kind == Kind::Intake && plan.add_to_top {
                // First in the queue: every other download moves one place down.
                for s in store.seeds.iter_mut().filter(|s| s.kind == Kind::Intake) {
                    s.queue_pos = s.queue_pos.saturating_add(1);
                }
            } else if seed.kind == Kind::Intake {
                seed.queue_pos = store
                    .seeds
                    .iter()
                    .filter(|s| s.kind == Kind::Intake)
                    .map(|s| s.queue_pos)
                    .max()
                    .map_or(0, |p| p.saturating_add(1));
            }
            // Added while its session is paused: it waits for the session, like the others.
            Shared::added_while_session_paused(&store.paused_sessions, &mut seed);
            store.seeds.push(seed.clone());
            if let Err(e) = store.save() {
                store.seeds.pop();
                for (s, pos) in store.seeds.iter_mut().zip(queue_before) {
                    s.queue_pos = pos;
                }
                let _ = std::fs::remove_file(&seed.torrent_file);
                return Err(e);
            }
        }
        self.metadata.lock().insert(hash.clone(), meta.clone());
        self.forget_urls(&hash);
        self.event(EventKind::Added, Some(&seed), "Torrent added");
        let session = self.session(seed.kind);
        self.after_add(&seed, &meta, &source.bytes, &plan, session.as_ref())
            .await;
        if let Some(session) = &session {
            self.attach(session, &seed, source.peers, false).await;
        }
        self.finish_action(seed.kind, session.as_ref()).await?;
        Ok((hash, air))
    }

    async fn attach(
        &self,
        session: &Arc<Session>,
        seed: &Seed,
        peers: Vec<SocketAddr>,
        recheck: bool,
    ) {
        let held = self.held_moves.lock().get(&seed.info_hash).cloned();
        if let Some(reason) = held {
            self.record_fault(seed, anyhow!(reason));
            return;
        }
        if self.moving.lock().contains_key(&seed.info_hash) {
            // Its files are on their way; the move attaches it when done.
            return;
        }
        if let Err(e) = self
            .add_seed_to_session(session, seed, peers, recheck)
            .await
        {
            self.record_fault(seed, e);
        }
    }

    async fn add_seed_to_session(
        &self,
        session: &Arc<Session>,
        seed: &Seed,
        peers: Vec<SocketAddr>,
        recheck: bool,
    ) -> anyhow::Result<()> {
        let (bytes, meta) = read_seed_metainfo(seed)?;
        let intake = seed.kind == Kind::Intake;
        let mut only_files = if intake {
            seed.only_files.clone()
        } else {
            None
        };
        if intake {
            // Restore checks ownership once for the whole list. New and moved downloads
            // reserve their paths before attaching. A recheck can retry a blocked entry.
            if recheck {
                self.check_download_paths(&seed.folder, &meta)?;
            } else {
                check_output_paths(&seed.folder, &meta)?;
                self.ensure_apart_from_air(&seed.folder, &meta)?;
            }
            if let Some(selection) = &mut only_files {
                meta.validate_selection(selection)?;
            }
            if !recheck && seed.finished_unix.is_some() {
                paths::ensure_files_in_place(seed, &meta)?;
            }
        }
        let initial_peers = (!meta.private && !peers.is_empty()).then_some(peers);
        let trackers = if !intake || self.intake_proxied() {
            let all = configured_trackers(seed, &meta)
                .into_iter()
                .map(|t| t.url)
                .collect();
            Some(self.session_trackers(seed, all))
        } else {
            seed.trackers
                .as_ref()
                .map(|list| list.iter().map(|t| t.url.clone()).collect::<Vec<_>>())
        };
        let tracker_tiers = trackers
            .as_ref()
            .map(|urls| Shared::tracker_tiers_of(seed, &meta, urls));
        let layout = intake.then(|| self.disk_layout(seed, &meta));
        self.metadata
            .lock()
            .insert(seed.info_hash.clone(), Arc::new(meta));
        let options = AddTorrentOptions {
            ratelimits: torrent_limits(seed),
            peer_limit: seed.peer_limit.map(|n| n as usize),
            replace_trackers: trackers.is_some(),
            trackers,
            tracker_tiers,
            output_folder: Some(
                seed.folder
                    .to_str()
                    .context("Path must be valid Unicode")?
                    .to_owned(),
            ),
            overwrite: true,
            paused: intake || seed.paused,
            seed_only: !intake,
            defer_initial_check: intake
                && !(recheck
                    && matches!(
                        seed.pause_reason,
                        Some(PauseReason::Manual | PauseReason::Ratio)
                    )),
            only_files,
            initial_peers,
            storage_factory: layout.map(|l| crate::disk::DiskStorageFactory::new(l).boxed()),
            super_seeding: seed.super_seeding,
            web_seeds: if intake { seed.web_seeds.clone() } else { None },
            http_seeds: if intake {
                seed.http_seeds.clone()
            } else {
                None
            },
            piece_order: piece_order(seed),
            ..Default::default()
        };
        let checking = !options.paused || !options.defer_initial_check;
        let handle = session
            .add_torrent(AddTorrent::from_bytes(bytes), Some(options))
            .await
            .context("Could not add torrent to the session")?
            .into_handle();
        if intake
            && !seed.high_files.is_empty()
            && let Some(handle) = handle
        {
            handle.set_high_priority_files(&seed.high_files);
        }
        if checking {
            self.telemetry
                .lock()
                .observed
                .entry(seed.info_hash.clone())
                .or_default()
                .checking = true;
        }
        Ok(())
    }

    fn edit_seed(
        &self,
        hash: &str,
        update: impl FnOnce(&mut Seed) -> anyhow::Result<()>,
    ) -> anyhow::Result<Seed> {
        let mut store = self.store.lock();
        let seed = store
            .find_mut(hash)
            .context("Torrent not found in the list")?;
        let previous = seed.clone();
        if let Err(e) = update(seed) {
            *seed = previous;
            return Err(e);
        }
        let seed = seed.clone();
        if let Err(e) = store.save() {
            *store.find_mut(hash).expect("edited seed still exists") = previous;
            return Err(e);
        }
        Ok(seed)
    }

    fn ensure_not_moving(&self, hash: &str) -> anyhow::Result<()> {
        ensure!(
            !self.moving.lock().contains_key(hash),
            "The files of this download are being moved. Wait until the move finishes"
        );
        Ok(())
    }

    async fn remove(&self, hash: &str, delete_files: bool, attended: bool) -> anyhow::Result<()> {
        // Taken before the list changes: closing the program then waits for the files too.
        let _in_flight = self.moves_in_flight.read().await;
        let deletion = {
            let _guard = self.op_lock.lock().await;
            ensure!(!self.shutdown.is_cancelled(), "Engine stopped");
            let kind = self.seed(hash)?.kind;
            if let Some(session) = self.session(kind) {
                self.collect(kind, &session);
            }
            self.remove_locked(hash, delete_files, attended).await?
        };
        self.delete_content(deletion).await
    }

    /// The torrent as it may be removed now, and what is to be done with its files (None: they
    /// stay on the disk). `attended`: the user asked for it here and can answer a question of
    /// Windows. Call with `op_lock` held.
    fn removal_of(
        &self,
        hash: &str,
        delete_files: bool,
        attended: bool,
    ) -> anyhow::Result<Option<placing::Deletion>> {
        self.settle_held_move(hash, delete_files)?;
        self.ensure_not_moving(hash)?;
        let seed = self.seed(hash)?;
        ensure!(
            !delete_files || seed.kind == Kind::Intake,
            "Files seeded in Air cannot be deleted"
        );
        let deletion = if delete_files {
            let meta = match self.metainfo(hash) {
                Ok(meta) => meta,
                Err(_) => Arc::new(read_seed_metainfo(&seed)?.1),
            };
            self.check_download_paths(&seed.folder, &meta)?;
            let mode = self.store.lock().settings.adding.remove_mode;
            if mode == crate::adding::RemoveMode::RecycleBin {
                // Before the list changes, so the torrent stays there with its files.
                crate::adding::ensure_recycle_bin(&seed.folder)?;
            }
            Some(placing::Deletion {
                seed: seed.clone(),
                meta,
                mode,
                attended,
            })
        } else {
            None
        };
        Ok(deletion)
    }

    /// Takes a torrent off the list. Called after collecting the latest stats, with `op_lock`
    /// held. Its files are left to `delete_content`, after the lock: deleting them can take
    /// long, and meanwhile the adapter must be checked and commands must run.
    async fn remove_locked(
        &self,
        hash: &str,
        delete_files: bool,
        attended: bool,
    ) -> anyhow::Result<Option<placing::Deletion>> {
        let deletion = self.removal_of(hash, delete_files, attended)?;
        let seed = {
            let mut store = self.store.lock();
            let pos = store
                .seeds
                .iter()
                .position(|s| s.info_hash == hash)
                .context("Torrent not found in the list")?;
            let seed = store.seeds.remove(pos);
            if let Err(e) = store.save() {
                store.seeds.insert(pos, seed);
                return Err(e);
            }
            seed
        };
        let session = self.session(seed.kind);
        self.after_removal(&seed, session.as_ref(), deletion.as_ref())
            .await;
        // The list without it is saved already.
        if let Err(e) = self.finish_action(seed.kind, session.as_ref()).await {
            tracing::warn!("{e:#}");
        }
        Ok(deletion)
    }

    /// The torrent is out of the saved list: out of the session too. The names of the files that
    /// are to go stay taken until `delete_content` is done with them.
    async fn after_removal(
        &self,
        seed: &Seed,
        session: Option<&Arc<Session>>,
        deletion: Option<&placing::Deletion>,
    ) {
        let hash = seed.info_hash.as_str();
        self.telemetry.lock().remove_seed(hash);
        self.pending_moves.lock().retain(|p| p.hash != hash);
        self.move_shares.lock().remove(hash);
        self.move_failures.lock().remove(hash);

        if let Some(session) = session {
            if let Some(handle) = torrent_handle(Some(session), hash) {
                let id = TorrentIdOrHash::Hash(handle.info_hash());
                if let Err(e) = session.delete(id, false).await {
                    tracing::warn!("\"{}\": {e:#}", seed.shown_name());
                }
            } else if let Ok(hash) = hash.parse() {
                let _ = session.clear_fastresume(hash).await;
            }
        }
        let _ = tokio::fs::remove_file(&seed.torrent_file).await;
        self.metadata.lock().remove(hash);
        self.layouts.lock().remove(hash);
        self.seed_errors.lock().remove(hash);
        self.event(EventKind::Removed, Some(seed), "Torrent removed");
        if let Some(deletion) = deletion {
            self.deleting
                .lock()
                .insert(hash.to_owned(), (seed.folder.clone(), deletion.meta.clone()));
        }
    }

    async fn set_disk_guard_paused(
        &self,
        hash: &str,
        folder: &Path,
        paused: bool,
    ) -> anyhow::Result<bool> {
        let _guard = self.op_lock.lock().await;
        let session = self.session(Kind::Intake);
        if let Some(session) = &session {
            self.collect(Kind::Intake, session);
        }
        let guard = Some(PauseReason::DiskGuard);
        {
            let mut store = self.store.lock();
            let Some(seed) = store.find_mut(hash) else {
                return Ok(false);
            };
            if seed.kind != Kind::Intake
                || seed.folder != folder
                || seed.pause_reason != if paused { None } else { guard }
                || paused
                    && (seed.finished_unix.is_some()
                        || !torrent_handle(session.as_ref(), hash).is_some_and(|handle| {
                            matches!(handle.stats().state, TorrentStatsState::Live)
                        }))
            {
                return Ok(false);
            }
            seed.set_pause_reason(if paused { guard } else { None });
        }
        // The data folder may be on the full drive too, so pausing cannot depend on saving it.
        if let Err(e) = self.finish_action(Kind::Intake, session.as_ref()).await {
            tracing::warn!("Could not save disk guard state for {hash}: {e:#}");
        }
        Ok(true)
    }

    async fn recheck(&self, hash: &str) -> anyhow::Result<()> {
        let _guard = self.op_lock.lock().await;
        self.recheck_locked(hash).await
    }

    /// `recheck` with `op_lock` already held.
    async fn recheck_locked(&self, hash: &str) -> anyhow::Result<()> {
        let kind = self.seed(hash)?.kind;
        if let Some(session) = self.session(kind) {
            self.collect(kind, &session);
        }
        self.check_again(hash).await?;
        self.finish_action(kind, self.session(kind).as_ref()).await
    }

    /// Puts the torrent into its session anew, every piece to be checked. The caller collects
    /// the counters first and lets the queue decide afterwards.
    async fn check_again(&self, hash: &str) -> anyhow::Result<()> {
        let seed = self.seed(hash)?;
        let session = self.require_session(seed.kind)?;
        self.settle_held_move(hash, true)?;
        self.ensure_not_moving(hash)?;
        let id = Id20::from_str(hash).map_err(|e| anyhow!("{e}"))?;
        if session.get(TorrentIdOrHash::Hash(id)).is_some() {
            session.delete(TorrentIdOrHash::Hash(id), false).await?;
        } else if let Err(e) = session.clear_fastresume(id).await
            && !e
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(e.context("Could not clear the saved piece verification data"));
        }
        self.seed_errors.lock().remove(hash);
        self.telemetry.lock().observed.remove(hash);
        if let Some(seed) = self.store.lock().find_mut(hash) {
            seed.stalled_secs = 0;
        }
        // Keep a ratio stop until the recheck can verify the selected files again.
        self.attach(&session, &seed, Vec::new(), true).await;
        Ok(())
    }

    async fn set_only_files(&self, hash: &str, files: Vec<usize>) -> anyhow::Result<()> {
        let _guard = self.op_lock.lock().await;
        self.select_files(hash, files).await
    }

    /// Changes the files a download fetches. Call with `op_lock` held.
    async fn select_files(&self, hash: &str, mut files: Vec<usize>) -> anyhow::Result<()> {
        self.ensure_not_moving(hash)?;
        let seed = self.seed(hash)?;
        ensure!(
            seed.kind == Kind::Intake,
            "File selection is available only for downloads"
        );
        self.metainfo(hash)?.validate_selection(&mut files)?;
        if seed.only_files.as_ref() == Some(&files) {
            return Ok(());
        }
        let session = self.session(seed.kind);
        if let Some(session) = &session {
            self.collect(seed.kind, session);
        }
        let handle = torrent_handle(session.as_ref(), hash);
        if let (Some(session), Some(handle)) = (&session, &handle) {
            if !handle.is_paused() && !matches!(handle.stats().state, TorrentStatsState::Error) {
                session.pause(handle).await?;
            }
            session
                .update_only_files(handle, &files.iter().copied().collect())
                .await?;
        }
        let verified_complete = handle.as_ref().is_some_and(|h| h.stats().finished);
        let result = self.edit_seed(hash, |seed| {
            seed.high_files.retain(|i| files.contains(i));
            seed.only_files = Some(files);
            if !verified_complete {
                seed.finished_unix = None;
                if seed.pause_reason == Some(PauseReason::Ratio) {
                    seed.set_pause_reason(None);
                }
            }
            Ok(())
        });
        if let Err(error) = &result
            && let (Some(session), Some(handle)) = (&session, &handle)
        {
            let old = match &seed.only_files {
                Some(files) => files.iter().copied().collect(),
                None => self.metainfo(hash)?.files.iter().map(|f| f.index).collect(),
            };
            if let Err(rollback) = session.update_only_files(handle, &old).await {
                tracing::warn!("failed to roll back file selection after {error:#}: {rollback:#}");
            }
        }
        if let Some(obs) = self.telemetry.lock().observed.get_mut(hash) {
            obs.finished = None;
        }
        self.finish_action(seed.kind, session.as_ref()).await?;
        result.map(|_| ())
    }

    async fn move_in_queue(&self, hash: &str, new_pos: usize) -> anyhow::Result<()> {
        let _guard = self.op_lock.lock().await;
        let session = self.session(Kind::Intake);
        if let Some(session) = &session {
            self.collect(Kind::Intake, session);
        }
        {
            let mut store = self.store.lock();
            let mut indices: Vec<_> = store
                .seeds
                .iter()
                .enumerate()
                .filter(|(_, s)| s.kind == Kind::Intake && s.finished_unix.is_none())
                .map(|(i, _)| i)
                .collect();
            indices.sort_by_key(|&i| store.seeds[i].queue_pos);
            let current = indices
                .iter()
                .position(|&i| store.seeds[i].info_hash == hash)
                .context("Only incomplete downloads can be moved in the queue")?;
            let positions: Vec<_> = indices
                .iter()
                .map(|&i| (i, store.seeds[i].queue_pos))
                .collect();
            let i = indices.remove(current);
            indices.insert(new_pos.min(indices.len()), i);
            for (i, &(_, rank)) in indices.into_iter().zip(&positions) {
                store.seeds[i].queue_pos = rank;
            }
            if let Err(e) = store.save() {
                for (i, rank) in positions {
                    store.seeds[i].queue_pos = rank;
                }
                return Err(e);
            }
        }
        self.finish_action(Kind::Intake, session.as_ref()).await
    }

    async fn set_ratio_limit(&self, hash: &str, limit: Option<f32>) -> anyhow::Result<()> {
        validate_ratio(limit)?;
        let _guard = self.op_lock.lock().await;
        let metadata = self.metainfo(hash)?;
        let settings = self.store.lock().settings.clone();
        self.edit_seed(hash, |seed| {
            ensure!(
                seed.kind == Kind::Intake,
                "The ratio limit is available only for downloads"
            );
            seed.ratio_limit = limit;
            seed.share.ratio_global = false;
            if seed.pause_reason == Some(PauseReason::Ratio)
                && !seed_limit_reached(
                    seed,
                    metadata.selected_bytes(seed.only_files.as_deref()),
                    &settings,
                )
            {
                seed.set_pause_reason(None);
            }
            Ok(())
        })?;
        self.finish_action(Kind::Intake, self.session(Kind::Intake).as_ref())
            .await
    }

    async fn set_seed_limits(
        &self,
        hash: &str,
        ratio: Option<f32>,
        seed_time_mins: Option<u32>,
    ) -> anyhow::Result<()> {
        validate_ratio(ratio)?;
        let _guard = self.op_lock.lock().await;
        let metadata = self.metainfo(hash)?;
        let settings = self.store.lock().settings.clone();
        self.edit_seed(hash, |seed| {
            ensure!(
                seed.kind == Kind::Intake,
                "Seeding limits are available only for downloads. Air seeds your files until you pause it"
            );
            seed.ratio_limit = ratio;
            seed.seed_time_limit_mins = seed_time_mins;
            seed.share.ratio_global = false;
            seed.share.seed_time_global = false;
            if seed.pause_reason == Some(PauseReason::Ratio)
                && !seed_limit_reached(
                    seed,
                    metadata.selected_bytes(seed.only_files.as_deref()),
                    &settings,
                )
            {
                seed.set_pause_reason(None);
            }
            Ok(())
        })?;
        self.finish_action(Kind::Intake, self.session(Kind::Intake).as_ref())
            .await
    }

    async fn set_forced(&self, hash: &str, forced: bool) -> anyhow::Result<()> {
        let _guard = self.op_lock.lock().await;
        let session = self.session(Kind::Intake);
        if let Some(session) = &session {
            self.collect(Kind::Intake, session);
        }
        let settings = self.store.lock().settings.clone();
        let metadata = self.metadata.lock().clone();
        self.edit_seed(hash, |seed| {
            ensure!(
                seed.kind == Kind::Intake,
                "Force start is available only for downloads. Air torrents never wait in a queue"
            );
            seed.forced = forced;
            if forced && seed.paused {
                // Force start starts it, like resuming.
                batch::resume_past_limits(seed, &metadata, &settings);
                seed.set_pause_reason(None);
            }
            Ok(())
        })?;
        self.finish_action(Kind::Intake, session.as_ref()).await
    }

    async fn set_torrent_limits(
        &self,
        hash: &str,
        up_kib: Option<u32>,
        down_kib: Option<u32>,
        peer_limit: Option<u32>,
    ) -> anyhow::Result<()> {
        ensure!(
            peer_limit != Some(0),
            "The peer limit must be at least 1. Leave it empty for no limit"
        );
        let _guard = self.op_lock.lock().await;
        let seed = self.edit_seed(hash, |seed| {
            seed.up_limit_kib = up_kib.filter(|&k| k > 0);
            seed.down_limit_kib = down_kib.filter(|&k| k > 0);
            seed.peer_limit = peer_limit;
            Ok(())
        })?;
        if let Some(handle) = torrent_handle(self.session(seed.kind).as_ref(), hash) {
            handle.set_ratelimits(torrent_limits(&seed));
            handle.set_peer_limit(seed.peer_limit.map(|n| n as usize));
        }
        self.publish();
        Ok(())
    }

    async fn set_file_priority(
        &self,
        hash: &str,
        mut indices: Vec<usize>,
        priority: FilePriority,
    ) -> anyhow::Result<()> {
        let _guard = self.op_lock.lock().await;
        let seed = self.seed(hash)?;
        ensure!(
            seed.kind == Kind::Intake,
            "File priority is available only for downloads. Air seeds every file it has"
        );
        let meta = self.metainfo(hash)?;
        indices.sort_unstable();
        indices.dedup();
        for index in &indices {
            ensure!(
                meta.files.iter().any(|f| f.index == *index),
                "No file at position {index} in this torrent. Refresh the file list and try again"
            );
        }
        let mut selected: Vec<usize> = match &seed.only_files {
            Some(files) => files.clone(),
            None => meta.files.iter().map(|f| f.index).collect(),
        };
        let mut high = seed.high_files.clone();
        match priority {
            FilePriority::Skip => {
                selected.retain(|i| !indices.contains(i));
                high.retain(|i| !indices.contains(i));
            }
            FilePriority::Normal => {
                selected.extend(&indices);
                high.retain(|i| !indices.contains(i));
            }
            FilePriority::High => {
                selected.extend(&indices);
                high.extend(&indices);
            }
        }
        selected.sort_unstable();
        selected.dedup();
        high.sort_unstable();
        high.dedup();
        ensure!(
            !selected.is_empty(),
            "At least one file must be downloaded. To stop the whole download, pause it"
        );
        self.select_files(hash, selected).await?;
        let seed = self.edit_seed(hash, |seed| {
            seed.high_files = high;
            Ok(())
        })?;
        if let Some(handle) = torrent_handle(self.session(Kind::Intake).as_ref(), hash) {
            handle.set_high_priority_files(&seed.high_files);
        }
        self.publish();
        Ok(())
    }

    async fn add_trackers(&self, hash: &str, urls: Vec<String>) -> anyhow::Result<()> {
        let _guard = self.op_lock.lock().await;
        let seed = self.seed(hash)?;
        let meta = self.metainfo(hash)?;
        let mut list = configured_trackers(&seed, &meta);
        let mut tier = list.iter().map(|t| t.tier + 1).max().unwrap_or(0);
        let mut added = false;
        for url in urls.iter().map(|u| u.trim()).filter(|u| !u.is_empty()) {
            ensure!(
                parse_tracker_url(url).is_some(),
                "\"{}\" is not a tracker address. Use an http://, https:// or udp:// announce URL",
                sanitize(url)
            );
            if list.iter().any(|t| t.url == url) {
                continue;
            }
            list.push(TrackerEntry {
                url: url.to_owned(),
                tier,
            });
            tier += 1;
            added = true;
        }
        if added {
            self.apply_trackers(&seed, list).await?;
        }
        Ok(())
    }

    async fn remove_tracker(&self, hash: &str, id: u64) -> anyhow::Result<RemovedTracker> {
        let _guard = self.op_lock.lock().await;
        let seed = self.seed(hash)?;
        let meta = self.metainfo(hash)?;
        let mut list = configured_trackers(&seed, &meta);
        // By its address: the list may have changed since it was shown (automatic trackers, the
        // Web UI, another window), and a place in it would name another tracker.
        let at = list
            .iter()
            .position(|t| {
                tracker_id(&t.url) == id && (seed.kind != Kind::Air || !is_retracker(&t.url))
            })
            .context("This tracker is not on the list any more")?;
        ensure!(
            !(seed.kind == Kind::Air
                && meta.private
                && effective_trackers(&seed, &meta).len() == 1),
            "This private torrent has only this tracker. Without it, nobody could find your seed, so it stays"
        );
        let entry = list.remove(at);
        // A file may list one address twice: it goes as a whole.
        list.retain(|t| t.url != entry.url);
        self.apply_trackers(&seed, list).await?;
        Ok(RemovedTracker { entry, at })
    }

    async fn restore_tracker(&self, hash: &str, tracker: RemovedTracker) -> anyhow::Result<()> {
        let _guard = self.op_lock.lock().await;
        let seed = self.seed(hash)?;
        let meta = self.metainfo(hash)?;
        let mut list = configured_trackers(&seed, &meta);
        if list.iter().any(|t| t.url == tracker.entry.url) {
            return Ok(());
        }
        list.insert(tracker.at.min(list.len()), tracker.entry);
        self.apply_trackers(&seed, list).await
    }

    /// Saves the tracker list and gives it to the torrent in its session (a live torrent
    /// restarts its announces). Call with `op_lock` held.
    async fn apply_trackers(&self, seed: &Seed, list: Vec<TrackerEntry>) -> anyhow::Result<()> {
        let tiers: HashMap<&str, u32> = list.iter().map(|t| (t.url.as_str(), t.tier)).collect();
        let urls: Vec<(url::Url, usize)> = self
            .session_trackers(seed, list.iter().map(|t| t.url.clone()).collect())
            .iter()
            .filter_map(|url| {
                let tier = tiers.get(url.as_str()).copied().unwrap_or(u32::MAX / 2) as usize;
                parse_tracker_url(url).map(|u| (u, tier))
            })
            .collect();
        self.edit_seed(&seed.info_hash, |s| {
            s.trackers = Some(list);
            Ok(())
        })?;
        let session = self.session(seed.kind);
        if let (Some(session), Some(handle)) =
            (&session, torrent_handle(session.as_ref(), &seed.info_hash))
        {
            self.collect(seed.kind, session);
            session.update_trackers_tiered(&handle, urls).await.context(
                "Saved, but the torrent could not switch to the new trackers. Pause and resume it",
            )?;
        }
        self.finish_action(seed.kind, session.as_ref()).await
    }

    async fn set_web_seeds(
        &self,
        hash: &str,
        urls: Vec<crate::web_seeds::HttpSource>,
    ) -> anyhow::Result<()> {
        let _guard = self.op_lock.lock().await;
        let seed = self.seed(hash)?;
        ensure!(
            seed.kind == Kind::Intake,
            "Air does not use web seeds: they would go around the adapter"
        );
        let (web, http) = crate::web_seeds::clean_sources(urls)?;
        self.edit_seed(&seed.info_hash, |s| {
            s.web_seeds = Some(web.clone());
            s.http_seeds = Some(http.clone());
            Ok(())
        })?;
        let session = self.session(seed.kind);
        if let (Some(session), Some(handle)) =
            (&session, torrent_handle(session.as_ref(), &seed.info_hash))
        {
            self.collect(seed.kind, session);
            session.update_web_seeds(&handle, web, http).await.context(
                "Saved, but the torrent could not switch to the new web seeds. Pause and resume it",
            )?;
        }
        self.finish_action(seed.kind, session.as_ref()).await
    }

    /// The categories with their names trimmed, or what is wrong with them.
    fn clean_categories(categories: Vec<Category>) -> anyhow::Result<Vec<Category>> {
        let mut clean: Vec<Category> = Vec::new();
        for category in categories {
            let name = category.name.trim().to_owned();
            ensure!(!name.is_empty(), "Give every category a name");
            ensure!(
                !clean.iter().any(|c| c.name.eq_ignore_ascii_case(&name)),
                "There are two categories named \"{name}\". Give them different names"
            );
            let folder = category.folder.filter(|f| !f.as_os_str().is_empty());
            if let Some(folder) = &folder {
                ensure!(
                    folder.is_absolute(),
                    "The folder of category \"{name}\" must be a full path, such as {EXAMPLE_DIR}Downloads{MAIN_SEPARATOR}{name}"
                );
            }
            clean.push(Category { name, folder });
        }
        Ok(clean)
    }

    /// Keeps the categories; torrents whose category is gone lose it, and those of `filed` get
    /// back what they had.
    async fn set_categories(
        &self,
        categories: Vec<Category>,
        filed: &[Filed],
    ) -> anyhow::Result<()> {
        let clean = Self::clean_categories(categories)?;
        let _guard = self.op_lock.lock().await;
        {
            let mut store = self.store.lock();
            let before = (store.settings.categories.clone(), store.seeds.clone());
            store.settings.categories = clean;
            let names: HashSet<String> = store
                .settings
                .categories
                .iter()
                .map(|c| c.name.clone())
                .collect();
            for f in filed {
                // Filed elsewhere since: that stays.
                if let Some(seed) = store.seeds.iter_mut().find(|s| s.info_hash == f.info_hash)
                    && seed.category.as_ref().is_none_or(|c| *c == f.category)
                {
                    seed.category = Some(f.category.clone());
                    seed.auto_tmm |= f.auto_tmm;
                }
            }
            for seed in &mut store.seeds {
                if seed.category.as_ref().is_some_and(|c| !names.contains(c)) {
                    seed.category = None;
                }
            }
            if let Err(e) = store.save() {
                (store.settings.categories, store.seeds) = before;
                return Err(e);
            }
        }
        self.publish();
        Ok(())
    }

    async fn set_engine_options(self: &Arc<Self>, opts: EngineOptions) -> anyhow::Result<()> {
        ensure!(
            opts.peer_limit_global != Some(0) && opts.peer_limit_default != Some(0),
            "Peer limits must be at least 1. Leave the field empty for no limit"
        );
        let move_completed_to = opts.move_completed_to.filter(|p| !p.as_os_str().is_empty());
        if let Some(folder) = &move_completed_to {
            ensure!(
                folder.is_absolute(),
                "Choose a full folder path to move finished downloads to, such as {EXAMPLE_DIR}Done"
            );
        }
        let blocklist = opts
            .blocklist
            .map(|b| b.trim().to_owned())
            .filter(|b| !b.is_empty());
        let intake_proxy = opts
            .intake_proxy
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty());
        if let Some(proxy) = &intake_proxy {
            validate_proxy(proxy)?;
        }
        // One change at a time from here to the save, so two quick saves cannot undo each other;
        // not under `op_lock`, which a slow blocklist download must never hold up.
        let _options = self.options_lock.lock().await;
        let old_blocklist = self.store.lock().settings.blocklist.clone();
        let mut new_list = None;
        if let Some(source) = &blocklist
            && blocklist != old_blocklist
            && !self
                .blocklist
                .lock()
                .as_ref()
                .is_some_and(|(loaded, _)| loaded == source)
        {
            // A new address is loaded before it is kept: one that does not work is refused.
            // The saved one is not loaded again, so a dead saved address never blocks saving
            // the other options.
            new_list = Some(blocklist::fetch_blocklist(source).await?);
        }

        let _guard = self.op_lock.lock().await;
        ensure!(!self.shutdown.is_cancelled(), "Engine stopped");
        let (before, after) = {
            let mut store = self.store.lock();
            let before = store.settings.clone();
            let s = &mut store.settings;
            s.peer_limit_global = opts.peer_limit_global;
            s.peer_limit_default = opts.peer_limit_default;
            s.max_active_seeds = opts.max_active_seeds;
            s.default_seed_time_mins = opts.default_seed_time_mins;
            s.move_completed_to = move_completed_to;
            s.blocklist = blocklist;
            s.intake_proxy = intake_proxy;
            if let Err(e) = store.save() {
                store.settings = before;
                return Err(e);
            }
            (before, store.settings.clone())
        };
        if after.blocklist != old_blocklist {
            if let (Some(source), Some(list)) = (&after.blocklist, new_list) {
                self.install_blocklist(source, list);
            } else if after.blocklist.is_none() {
                self.drop_blocklist();
            }
            self.blocklist_changed.notify_one();
        }
        if before.intake_proxy != after.intake_proxy {
            self.udp_skipped.lock().clear();
        }
        if before.peer_limit_global != after.peer_limit_global {
            self.restart_session(Kind::Air, "Changing the peer limit")
                .await;
            self.restart_session(Kind::Intake, "Changing the peer limit")
                .await;
        } else if before.intake_proxy != after.intake_proxy {
            self.restart_session(Kind::Intake, "Changing the proxy")
                .await;
        }
        let session = self.session(Kind::Intake);
        self.finish_action(Kind::Intake, session.as_ref()).await
    }

    async fn set_ban(&self, addr: &str, banned: bool) -> anyhow::Result<()> {
        // An address, a CIDR block or a from-to range (qBittorrent 5.3).
        let rule = crate::netx::BanRule::parse(addr)?;
        let _guard = self.op_lock.lock().await;
        {
            let mut store = self.store.lock();
            let before = store.settings.banned.clone();
            let list = &mut store.settings.banned;
            list.retain(|known| crate::netx::BanRule::parse(known).ok() != Some(rule));
            if banned {
                list.push(rule.to_text());
                tracing::info!("Banned {} in both sessions", rule.to_text());
            }
            if *list == before {
                return Ok(());
            }
            if let Err(e) = store.save() {
                store.settings.banned = before;
                return Err(e);
            }
        }
        self.apply_filters_to_sessions();
        self.publish();
        Ok(())
    }

    /// Points an Air torrent at `target`, where the owner has put its files (another disk, a
    /// renamed folder). The folder is checked as when the torrent was added, nothing on disk
    /// changes, the counters stay, and the pieces are verified again from the new place.
    async fn relocate(&self, hash: &str, target: PathBuf) -> anyhow::Result<()> {
        ensure!(
            !target.as_os_str().is_empty(),
            "Choose the folder that holds the files"
        );
        let target = std::path::absolute(&target)
            .with_context(|| format!("{} is not a valid folder path", target.display()))?;
        let seed = self.seed(hash)?;
        ensure!(
            seed.kind == Kind::Air,
            "A download's files are moved with \"Move files\", which carries them over"
        );
        let meta = match self.metainfo(hash) {
            Ok(meta) => meta,
            Err(_) => Arc::new(read_seed_metainfo(&seed)?.1),
        };
        // Reading the files' sizes may take a while on a slow disk: outside the lock.
        let m = meta.clone();
        let analysis = tokio::task::spawn_blocking(move || analyze_metainfo(&m, &target))
            .await
            .map_err(|e| anyhow!("Internal error: {e}"))??;
        if let Some(problem) = analysis.problem() {
            bail!(problem);
        }
        let folder = analysis.folder;

        let _guard = self.op_lock.lock().await;
        ensure!(!self.shutdown.is_cancelled(), "Engine stopped");
        let seed = self.seed(hash)?;
        ensure!(
            path_key(&folder)? != path_key(&seed.folder)?,
            "Air already seeds it from {}",
            folder.display()
        );
        self.ensure_apart_from_intake(&folder, &meta)?;
        let session = self.require_session(Kind::Air)?;
        let id = Id20::from_str(hash).map_err(|e| anyhow!("{e}"))?;
        self.collect(Kind::Air, &session);
        if session.get(TorrentIdOrHash::Hash(id)).is_some() {
            session.delete(TorrentIdOrHash::Hash(id), false).await?;
        } else if let Err(e) = session.clear_fastresume(id).await
            && !e
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(e.context("Could not clear the saved piece verification data"));
        }
        self.seed_errors.lock().remove(hash);
        self.telemetry.lock().observed.remove(hash);
        let moved = match self.edit_seed(hash, |s| {
            s.folder = folder.clone();
            Ok(())
        }) {
            Ok(moved) => moved,
            Err(e) => {
                // The list still names the old folder: seed from there again.
                self.attach(&session, &seed, Vec::new(), true).await;
                self.finish_action(Kind::Air, Some(&session)).await?;
                return Err(e);
            }
        };
        self.attach(&session, &moved, Vec::new(), true).await;
        self.finish_action(Kind::Air, Some(&session)).await
    }

    async fn finish_action(
        &self,
        kind: Kind,
        session: Option<&Arc<Session>>,
    ) -> anyhow::Result<()> {
        if let Some(session) = session {
            self.collect(kind, session);
        }
        self.reconcile(kind, session).await;
        let result = self.save().await;
        self.publish();
        result
    }

    async fn tick(self: &Arc<Self>) {
        let _guard = self.op_lock.lock().await;
        let sessions = self.view.lock().sessions.clone();
        let mut changed = false;
        for kind in [Kind::Air, Kind::Intake] {
            let session = sessions.get(kind);
            changed |= session.is_some_and(|s| self.collect(kind, s));
            changed |= self.reconcile(kind, session).await;
        }
        self.sync_disk_names(sessions.get(Kind::Intake));
        changed |= self.run_placing().await;
        self.run_motw();
        self.flush_sample();
        if changed {
            self.save_logged().await;
        } else {
            self.save_events();
        }
        self.publish();
        self.start_recoveries();
        self.start_pending_moves();
        self.start_share_removals();
    }

    fn flush_sample(&self) {
        let local = chrono::Local::now();
        let (sample, detail) = self.telemetry.lock().tick(local.timestamp().max(0) as u64);
        let mut store = self.store.lock();
        let day = store
            .daily
            .entry(local.format("%Y-%m-%d").to_string())
            .or_default();
        day.add_traffic(
            sample.up,
            sample.down,
            detail.air,
            chrono::Timelike::hour(&local),
            detail.peers,
        );
        store.trim_daily();
    }

    async fn save(&self) -> anyhow::Result<()> {
        let receipt = self.store.lock().enqueue()?;
        receipt.await.context("Torrent list writer stopped")?.context("Could not save seeds.json")?;
        self.save_events();
        Ok(())
    }

    /// The journal is written again with the next change or second: that it could not be written
    /// now (an antivirus holds the file) fails no command that worked.
    fn save_events(&self) {
        if let Err(e) = self.telemetry.lock().save_events() {
            tracing::warn!("Could not save events.json: {e:#}");
        }
    }

    /// Writes the chart's long history; blocks, so never on the tick.
    fn save_trend(&self) {
        let _file = self.trend_file.lock();
        let trend = self.telemetry.lock().trend();
        if let Err(e) = trend.save(&self.data_dir) {
            tracing::warn!("Could not save speeds.json: {e:#}");
        }
    }

    async fn save_logged(&self) {
        if let Err(e) = self.save().await {
            tracing::warn!("{e:#}");
        }
    }

    fn collect(&self, kind: Kind, session: &Arc<Session>) -> bool {
        let mut store = self.store.lock();
        let move_done_to = store.settings.move_completed_to.is_some();
        let adding = store.settings.adding.clone();
        let motw = store.settings.behaviour.mark_of_the_web;
        let metadata = self.metadata.lock();
        let mut telemetry = self.telemetry.lock();
        let mut changed = false;
        let now = Instant::now();
        let at_unix = unix_now();
        for seed in store.seeds.iter_mut().filter(|seed| seed.kind == kind) {
            let Some(handle) = torrent_handle(Some(session), &seed.info_hash) else {
                continue;
            };
            let stats = handle.stats();
            let peers = stats
                .live
                .as_ref()
                .map_or(0, |live| live.snapshot.peer_stats.live);
            let (up_before, seeding_before) = (seed.uploaded_total, seed.seeding_secs);
            let down_before = seed.downloaded_total;
            telemetry.add_traffic(seed, handle.traffic_totals(), peers, at_unix);

            let obs = telemetry
                .observed
                .get_mut(&seed.info_hash)
                .expect("traffic registers the observation");
            let checking = matches!(stats.state, TorrentStatsState::Initializing { .. });
            let has_pieces = matches!(
                stats.state,
                TorrentStatsState::Live | TorrentStatsState::Paused
            );
            let check_done = obs.checking && has_pieces;
            obs.checking = (obs.checking && checking)
                || matches!(
                    stats.state,
                    TorrentStatsState::Initializing { paused: false }
                );
            let previous_finished = obs.finished;
            if has_pieces {
                obs.finished = Some(stats.finished);
            }
            let errored = matches!(stats.state, TorrentStatsState::Error);
            let new_error = errored && !obs.errored;
            obs.errored = errored;
            let seeding = matches!(stats.state, TorrentStatsState::Live)
                && stats.finished
                && !handle.is_paused();
            obs.count_seeding(seed, seeding, now);
            crate::share::count_idle(
                seed,
                seed.seeding_secs.saturating_sub(seeding_before),
                seed.uploaded_total > up_before,
            );
            let live = matches!(stats.state, TorrentStatsState::Live) && !handle.is_paused();
            obs.note_running(live, now);
            let fetching = if seed.paused || errored || (has_pieces && stats.finished) {
                Fetching::Over
            } else if live {
                Fetching::Going
            } else {
                Fetching::Held
            };
            obs.count_stall(seed, fetching, seed.downloaded_total > down_before, now);
            if check_done {
                telemetry.record_event(EventKind::CheckDone, Some(seed), "File check complete");
            }
            if new_error {
                telemetry.record_event(
                    EventKind::TorrentError,
                    Some(seed),
                    stats.error.as_deref().unwrap_or("Torrent error"),
                );
            }
            for (tracker, error) in handle.take_tracker_failures() {
                let text = format!("{} · {}", host_of(&tracker), sanitize(&error));
                telemetry.record_event(EventKind::TrackerError, Some(seed), &text);
            }
            // Completed now: the first time this download has every chosen piece (a fast
            // download can finish between two looks, so not only after a look that saw it
            // unfinished).
            let completed = has_pieces
                && stats.finished
                && seed.kind == Kind::Intake
                && seed.finished_unix.is_none();
            changed |= self.placing_collected(
                seed,
                matches!(stats.state, TorrentStatsState::Live),
                completed,
                &adding,
            );
            if completed && motw {
                self.motw_due(seed);
            }
            if has_pieces && stats.finished {
                // Finished now, and by downloading: files that were there already (a torrent
                // added over them, a check of all of them) are no "Download complete".
                let just_done = seed.kind == Kind::Intake
                    && seed.finished_unix.is_none()
                    && seed.downloaded_total > 0;
                let mut queued = false;
                if seed.finished_unix.is_none() {
                    seed.finished_unix = Some(at_unix);
                    changed = true;
                    if seed.kind == Kind::Intake && (move_done_to || seed.final_folder.is_some()) {
                        seed.move_due = true;
                        seed.done_due = just_done;
                        // Reported done after the move (`report_done`), so what runs on
                        // completion finds the files where they stay.
                        self.waits_to_move(&seed.info_hash);
                        self.pending_moves.lock().push_back(PendingMove {
                            hash: seed.info_hash.clone(),
                            from: seed.folder.clone(),
                            finished_unix: at_unix,
                            done_event: just_done,
                        });
                        queued = true;
                    }
                } else if let Some(finished_unix) = seed.finished_unix
                    && (seed.final_folder.is_some() || seed.move_due)
                    && self.final_move_due(&seed.info_hash, previous_finished.is_none())
                {
                    // Finished before the program stopped, and not moved yet; or its move
                    // failed and is tried again.
                    if seed.done_due {
                        self.waits_to_move(&seed.info_hash);
                    }
                    if motw && seed.move_due && previous_finished.is_none() {
                        // It waited for the move too.
                        self.motw_due(seed);
                    }
                    self.pending_moves.lock().push_back(PendingMove {
                        hash: seed.info_hash.clone(),
                        from: seed.folder.clone(),
                        finished_unix,
                        done_event: seed.done_due,
                    });
                }
                if just_done && !queued {
                    telemetry.record_event(
                        EventKind::DownloadDone,
                        Some(seed),
                        "Download complete",
                    );
                }
            } else if has_pieces {
                changed |= seed.finished_unix.take().is_some();
                (seed.move_due, seed.done_due) = (false, false);
                if seed.pause_reason == Some(PauseReason::Ratio) {
                    seed.set_pause_reason(None);
                    changed = true;
                }
            }
            let selected_bytes = selected_seed_bytes(seed, &metadata);
            changed |= telemetry.update_copy_marks(seed, selected_bytes, at_unix);
        }
        if kind == Kind::Air {
            let incoming = session.stats_snapshot().counters.incoming;
            telemetry.count_air(&mut store.air_hours, incoming, at_unix);
        }
        changed
    }

    async fn reconcile(&self, kind: Kind, session: Option<&Arc<Session>>) -> bool {
        let mut changed = false;
        let (pause, resume, superseed) = {
            // Taken before the store: downloads whose files are being moved right now.
            let moving: HashSet<String> = self.moving.lock().keys().cloned().collect();
            let mut store = self.store.lock();
            let max_active = store.settings.max_active_downloads;
            let max_seeds = store.settings.max_active_seeds;
            let session_paused = store.paused_sessions.contains(&kind);
            // Share limits, the overall queue cap and slow torrents (`share`).
            let settings = store.settings.clone();
            let share = &settings.share;
            let total_ok = |total: u32| share.max_active_torrents.is_none_or(|max| total < max);
            let mut watch = self.share_watch.lock();
            let now = Instant::now();
            let metadata = self.metadata.lock();
            let errors = self.seed_errors.lock();
            let mut telemetry = self.telemetry.lock();
            let mut seeds: Vec<_> = store
                .seeds
                .iter_mut()
                .filter(|seed| seed.kind == kind)
                .collect();
            // Downloads first: with a cap on all active torrents they get the places first.
            seeds.sort_by_key(|s| (s.finished_unix.is_some(), s.queue_pos));
            let mut occupied = 0;
            let mut seeding = 0;
            let mut total = 0u32;
            let mut pause = Vec::new();
            let mut resume = Vec::new();
            let mut superseed = Vec::new();
            for seed in seeds {
                let obs = telemetry.observed.get(&seed.info_hash);
                let errored =
                    errors.contains_key(&seed.info_hash) || obs.is_some_and(|o| o.errored);
                let seen_finished = obs.and_then(|o| o.finished);
                let before = seed.pause_reason;
                // A manual resume, force start or release by the disk guard only lifts
                // that hold. The session itself still has to be resumed.
                if session_paused && session_ctl::session_may_stop(seed) {
                    seed.set_pause_reason(Some(PauseReason::Session));
                }
                let held = matches!(
                    seed.pause_reason,
                    Some(
                        PauseReason::Manual
                            | PauseReason::Ratio
                            | PauseReason::DiskGuard
                            | PauseReason::Session
                    )
                );
                let selected_bytes = metadata
                    .get(&seed.info_hash)
                    .map_or(seed.total_bytes, |meta| {
                        meta.selected_bytes(seed.only_files.as_deref())
                    });
                let mut stopped = false;
                if before == Some(PauseReason::Ratio)
                    && seed.kind == Kind::Intake
                    && seed.finished_unix.is_some()
                    && !moving.contains(&seed.info_hash)
                {
                    // Stopped at its limits by a removing action that did not happen (it
                    // failed, the files were being moved, the program stopped first): again.
                    crate::share::retry_removal(&mut watch, seed, selected_bytes, &settings, now);
                }
                if !held && seed.finished_unix.is_some() {
                    let limits = crate::share::resolve(seed, &settings);
                    if let Some(hit) = crate::share::reached(seed, selected_bytes, &limits) {
                        use crate::share::ShareAction;
                        let text = match limits.action {
                            ShareAction::SuperSeed if seed.super_seeding => None,
                            ShareAction::SuperSeed => {
                                seed.super_seeding = true;
                                superseed.push(seed.info_hash.clone());
                                changed = true;
                                Some(format!("{} · super seeding on", hit.text()))
                            }
                            action => {
                                seed.set_pause_reason(Some(PauseReason::Ratio));
                                stopped = true;
                                let files = action == ShareAction::RemoveWithFiles;
                                if action != ShareAction::Stop {
                                    watch.queue_removal(&seed.info_hash, files, now);
                                }
                                Some(match action {
                                    ShareAction::Remove => format!("{} · removing", hit.text()),
                                    ShareAction::RemoveWithFiles => {
                                        format!("{} · removing with files", hit.text())
                                    }
                                    _ => hit.text().to_owned(),
                                })
                            }
                        };
                        if let Some(text) = text {
                            telemetry.record_event(EventKind::RatioReached, Some(seed), &text);
                        }
                    }
                }
                if seed.kind == Kind::Intake && !held && !stopped {
                    // Until this session has looked at the pieces (new session, recheck), the
                    // stored state stands: a finished download must not take a queue slot or
                    // wait in the queue just because it has not been checked again yet.
                    let finished = seen_finished.unwrap_or(seed.finished_unix.is_some());
                    // Running slower than the thresholds for a while: takes no place.
                    let rates = (before.is_none() && share.skip_slow)
                        .then(|| live_rates(session, &seed.info_hash))
                        .flatten();
                    let slow = watch.slow(
                        &seed.info_hash,
                        rates.is_some(),
                        rates.unwrap_or_default(),
                        share,
                        now,
                    );
                    if errored || seed.forced || slow {
                        // A forced one ignores the queues and takes no place in them.
                        seed.set_pause_reason(None);
                    } else if !finished {
                        if occupied < max_active && total_ok(total) {
                            occupied += 1;
                            total += 1;
                            seed.set_pause_reason(None);
                        } else {
                            seed.set_pause_reason(Some(PauseReason::Queue));
                        }
                    } else if max_seeds.is_none_or(|max| seeding < max) && total_ok(total) {
                        // Finished and under its limits: seeds while there is a place.
                        seeding += 1;
                        total += 1;
                        seed.set_pause_reason(None);
                    } else {
                        seed.set_pause_reason(Some(PauseReason::Queue));
                    }
                } else {
                    watch.forget(&seed.info_hash);
                }
                changed |= before != seed.pause_reason;
                if let Some(handle) = torrent_handle(session, &seed.info_hash) {
                    if seed.paused && !handle.is_paused() && !errored {
                        pause.push((seed.clone(), handle));
                    } else if !seed.paused && handle.is_paused() && !errored {
                        resume.push((seed.clone(), handle));
                    }
                }
            }
            (pause, resume, superseed)
        };
        for hash in superseed {
            if let Some(handle) = torrent_handle(session, &hash) {
                handle.set_super_seeding(true);
            }
        }
        if let Some(session) = session {
            for (seed, handle) in pause {
                if let Err(e) = session.pause(&handle).await {
                    self.record_fault(&seed, e.context("Could not pause torrent"));
                }
            }
            for (seed, handle) in resume {
                // One waiting for its check is let through: the user may have asked for it.
                if kind == Kind::Intake
                    && seed.finished_unix.is_some()
                    && matches!(handle.stats().state, TorrentStatsState::Paused)
                    && let Ok(meta) = self.metainfo(&seed.info_hash)
                    && let Err(e) = paths::ensure_files_in_place(&seed, &meta)
                {
                    self.record_fault(&seed, e);
                    continue;
                }
                if matches!(handle.stats().state, TorrentStatsState::Initializing { .. }) {
                    self.telemetry
                        .lock()
                        .observed
                        .entry(seed.info_hash.clone())
                        .or_default()
                        .checking = true;
                }
                if let Err(e) = session.unpause(&handle).await {
                    self.record_fault(&seed, e.context("Could not start torrent"));
                }
            }
        }
        changed
    }

    fn publish(&self) {
        // Periodic and user-triggered publishes share the upload samples.
        let mut samples = self.peer_upload_samples.lock();
        let previous = std::mem::take(&mut *samples);
        let snap = self.build_snapshot(&previous, &mut samples);
        self.snap_tx.send_replace(Arc::new(snap));
    }

    fn build_snapshot(
        &self,
        previous: &PeerUploadSamples,
        samples: &mut PeerUploadSamples,
    ) -> Snapshot {
        let (link, intake_link, sessions, up_since_unix) = {
            let v = self.view.lock();
            (
                v.link.clone(),
                v.intake_link.clone(),
                v.sessions.clone(),
                v.air_up_since_unix,
            )
        };
        let now = SystemTime::now();
        let at_unix = now
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        // Before the list: a torrent whose event is counted here is in the rows below.
        let events_rev = self.telemetry.lock().events_rev();
        let (seeds, settings, air_hours) = {
            let store = self.store.lock();
            (
                store.seeds.clone(),
                store.settings.clone(),
                store.air_hours.aligned(at_unix),
            )
        };
        let air_reach = AirReach {
            incoming: sessions
                .air
                .as_ref()
                .map_or(0, |s| s.stats_snapshot().counters.incoming),
            private_address: matches!(&link, Link::Up { adapter, .. }
                if adapter.ipv4.is_some_and(private_address)),
            up_since_unix,
            hours: air_hours,
        };
        let running: HashMap<String, u64> = {
            let now = Instant::now();
            let telemetry = self.telemetry.lock();
            let secs = |(hash, obs): (&String, &Observation)| (hash.clone(), obs.running_secs(now));
            telemetry.observed.iter().map(secs).collect()
        };
        // Moving with how far it is, or only waiting for its turn.
        let moves: HashMap<String, Option<f32>> = {
            let moving = self.moving.lock();
            let shares = self.move_shares.lock();
            let of = |(hash, share): (&String, &Arc<moves::MoveShare>)| {
                let fraction = moving.contains_key(hash).then(|| share.fraction());
                (hash.clone(), fraction)
            };
            shares.iter().map(of).collect()
        };
        let metadata = self.metadata.lock().clone();
        let errors = self.seed_errors.lock().clone();
        let mut rows = Vec::with_capacity(seeds.len());
        let mut total_up_speed_bps = 0u64;
        let mut total_down_speed_bps = 0u64;
        let mut tab_speeds = [(0u64, 0u64); 2];
        for seed in &seeds {
            let session = sessions.get(seed.kind);
            let pause_state = match seed.pause_reason {
                Some(PauseReason::Manual | PauseReason::DiskGuard | PauseReason::Session) => {
                    Some(SeedState::Paused)
                }
                Some(PauseReason::Queue) => Some(SeedState::Queued),
                Some(PauseReason::Ratio) => Some(SeedState::Done),
                None => None,
            };
            let selected_bytes = selected_seed_bytes(seed, &metadata);
            let limits = crate::share::resolve(seed, &settings);
            let mut row = TorrentRow {
                info_hash: seed.info_hash.clone(),
                name: seed.shown_name().to_owned(),
                original_name: seed.name.clone(),
                display_name: seed.display_name.clone(),
                up_limit_kib: seed.up_limit_kib,
                down_limit_kib: seed.down_limit_kib,
                peer_limit: seed.peer_limit,
                seed_time_limit_mins: limits.seed_time_mins,
                seeding_secs: seed.seeding_secs,
                forced: seed.forced,
                category: seed.category.clone(),
                tags: seed.tags.clone(),
                kind: seed.kind,
                state: match seed.kind {
                    Kind::Air => pause_state.clone().unwrap_or(SeedState::WaitingAdapter),
                    Kind::Intake => pause_state.clone().unwrap_or(SeedState::WaitingNetwork),
                },
                total_bytes: seed.total_bytes,
                selected_bytes,
                progress_bytes: if seed.finished_unix.is_some() {
                    selected_bytes
                } else {
                    0
                },
                uploaded_bytes: seed.uploaded_total,
                downloaded_bytes: seed.downloaded_total,
                added_unix: seed.added_unix,
                folder: seed.folder.clone(),
                finished: seed.finished_unix.is_some(),
                finished_unix: seed.finished_unix,
                first_copy_unix: seed.first_copy_unix,
                copy_marks: seed.copy_marks.clone(),
                up_hours: seed.up_hours.aligned(at_unix).to_vec(),
                ratio_limit: limits.ratio,
                pause_reason: seed.pause_reason,
                super_seeding: seed.super_seeding,
                web_seeds: match (&seed.web_seeds, &seed.http_seeds) {
                    (Some(web), Some(http)) => {
                        u32::try_from(web.len() + http.len()).unwrap_or(u32::MAX)
                    }
                    _ => metadata
                        .get(&seed.info_hash)
                        .map_or(0, |meta| meta.web_seeds),
                },
                sequential: seed.sequential,
                first_last_pieces: seed.first_last_pieces,
                final_folder: seed.final_folder.clone(),
                share: seed.share_limits(),
                inactive_limit_mins: limits.inactive_mins,
                idle_secs: seed.share.idle_secs,
                stalled_secs: seed.stalled_secs,
                share_action: limits.action,
                auto_tmm: seed.auto_tmm,
                info_hash_v2: metadata
                    .get(&seed.info_hash)
                    .and_then(|meta| meta.info_hash_v2.clone()),
                ..TorrentRow::default()
            };
            if let Some(handle) = torrent_handle(session, &seed.info_hash) {
                let stats = handle.stats();
                row.running_secs = running.get(&seed.info_hash).copied().unwrap_or(0);
                row.state = match stats.state {
                    TorrentStatsState::Error => SeedState::Error,
                    state => pause_state.unwrap_or_else(|| match state {
                        TorrentStatsState::Initializing { paused: true }
                        | TorrentStatsState::Paused => SeedState::Paused,
                        TorrentStatsState::Initializing { paused: false } => SeedState::Checking {
                            fraction: if stats.total_bytes == 0 {
                                0.0
                            } else {
                                (stats.progress_bytes as f32 / stats.total_bytes as f32).min(1.0)
                            },
                        },
                        TorrentStatsState::Live if stats.finished => SeedState::Seeding,
                        TorrentStatsState::Live => SeedState::Downloading,
                        TorrentStatsState::Error => SeedState::Error,
                    }),
                };
                if matches!(
                    stats.state,
                    TorrentStatsState::Live | TorrentStatsState::Paused
                ) {
                    row.finished = stats.finished;
                    row.progress_bytes = match &seed.only_files {
                        Some(files) => files
                            .iter()
                            .filter_map(|&i| stats.file_progress.get(i))
                            .sum(),
                        None => stats.file_progress.iter().sum::<u64>().min(selected_bytes),
                    };
                }
                row.error = stats.error.as_deref().map(sanitize);
                if let Some(live) = &stats.live {
                    row.up_speed_bps = live.upload_speed.as_bytes();
                    row.down_speed_bps = live.download_speed.as_bytes();
                    row.eta_secs = live.time_remaining.as_ref().map(|eta| eta.as_secs());
                    row.peers_connected = live.snapshot.peer_stats.live;
                    if !seed.paused {
                        row.peers = snapshot_peers(&handle, previous, samples);
                    }
                    if let Some(l) = handle.live() {
                        let copies = l.piece_availability();
                        row.availability = crate::peer_facts::distributed_copies(&copies);
                        row.lone_pieces = handle.pieces_without_a_source(&copies).ok();
                    }
                }
                for t in handle.tracker_statuses() {
                    row.trackers.push(TrackerRow {
                        host: host_of(&t.url),
                        seeders: t.seeders,
                        leechers: t.leechers,
                        last_ok_secs: t
                            .last_ok
                            .and_then(|ok| now.duration_since(ok).ok())
                            .map(|d| d.as_secs()),
                        next_announce_secs: next_announce_secs(&t, now),
                        error: t.error.as_deref().map(sanitize),
                        contacted: t.last_attempt.is_some(),
                        warning: t.warning.as_deref().map(sanitize),
                    });
                }
                row.seeders = row.trackers.iter().filter_map(|t| t.seeders).max();
                row.leechers = row.trackers.iter().filter_map(|t| t.leechers).max();
            }
            match moves.get(&seed.info_hash) {
                Some(&Some(fraction)) => row.state = SeedState::Moving { fraction },
                waits => row.move_waits = waits.is_some(),
            }
            if let Some(error) = errors.get(&seed.info_hash)
                && (seed.kind == Kind::Air || session.is_some())
            {
                row.state = SeedState::Error;
                row.error = Some(error.clone());
            }
            if seed.kind == Kind::Intake && !row.finished {
                row.queue_pos = Some(seed.queue_pos);
            }
            total_up_speed_bps = total_up_speed_bps.saturating_add(row.up_speed_bps);
            total_down_speed_bps = total_down_speed_bps.saturating_add(row.down_speed_bps);
            let (up, down) = &mut tab_speeds[usize::from(seed.kind == Kind::Intake)];
            *up = up.saturating_add(row.up_speed_bps);
            *down = down.saturating_add(row.down_speed_bps);
            rows.push(row);
        }
        let [air, intake] = tab_speeds.map(|(up, down)| up.max(down));
        if air.max(intake) > 0 {
            let local = chrono::DateTime::<chrono::Local>::from(now);
            let mut store = self.store.lock();
            let day = store
                .daily
                .entry(local.format("%Y-%m-%d").to_string())
                .or_default();
            let bytes_per_sec = air.max(intake);
            if day
                .peak
                .is_none_or(|peak| bytes_per_sec > peak.bytes_per_sec)
            {
                day.peak = Some(DayPeak {
                    bytes_per_sec,
                    at_unix: local.timestamp().max(0) as u64,
                    kind: if air >= intake {
                        Kind::Air
                    } else {
                        Kind::Intake
                    },
                });
            }
            store.trim_daily();
        }
        let telemetry = self.telemetry.lock();
        Snapshot {
            link,
            intake_link,
            air_reach,
            torrents: rows,
            total_up_speed_bps,
            total_down_speed_bps,
            updated: now,
            notice: self.notice.lock().clone(),
            settings,
            events_rev,
            sample: telemetry.sample(),
            blocklist_count: self
                .blocklist
                .lock()
                .as_ref()
                .map_or(0, |(_, list)| list.len()),
        }
    }
}

fn network_unavailable(kind: Kind) -> &'static str {
    match kind {
        Kind::Air => "Adapter unavailable",
        Kind::Intake => "The download session is unavailable",
    }
}

fn upload_limit(cfg: &Config, settings: &EngineSettings) -> Option<NonZeroU32> {
    let full = settings.upload_limit_kib.filter(|&k| k > 0);
    kib_to_bps(match settings.speed_mode {
        SpeedMode::Full => full,
        SpeedMode::Quiet => {
            let _ = full;
            Some(crate::speed_rules::quiet_upload_kib(
                settings,
                cfg.quiet_upload_kib,
            ))
        }
    })
}

fn torrent_handle(session: Option<&Arc<Session>>, hash: &str) -> Option<Arc<ManagedTorrent>> {
    session?.get(TorrentIdOrHash::Hash(hash.parse().ok()?))
}

/// (upload, download) bytes per second of a live torrent; None when it is not live.
fn live_rates(session: Option<&Arc<Session>>, hash: &str) -> Option<(u64, u64)> {
    let stats = torrent_handle(session, hash)?.stats();
    let live = stats.live.as_ref()?;
    Some((live.upload_speed.as_bytes(), live.download_speed.as_bytes()))
}

fn read_seed_metainfo(seed: &Seed) -> anyhow::Result<(Bytes, Metainfo)> {
    let bytes = std::fs::read(&seed.torrent_file)
        .with_context(|| format!("File not found: {}", seed.torrent_file.display()))?;
    let mut meta = Metainfo::parse(&bytes)?;
    ensure!(
        meta.info_hash == seed.info_hash,
        "Saved .torrent file does not match the record"
    );
    crate::disk::apply_renames(&mut meta, &seed.renames);
    Ok((bytes.into(), meta))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkScheme {
    /// Not a link: a path.
    None,
    Http,
    Magnet,
    File,
}

/// What kind of link `source` is. Only http(s), magnet and file links are accepted.
fn link_scheme(source: &str) -> anyhow::Result<LinkScheme> {
    let source = source.trim_start();
    if source
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("magnet:"))
    {
        return Ok(LinkScheme::Magnet);
    }
    let Some((scheme, _)) = source.split_once("://") else {
        return Ok(LinkScheme::None);
    };
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" => Ok(LinkScheme::Http),
        "file" => Ok(LinkScheme::File),
        _ => bail!(
            "Unsupported link scheme {}://. Use HTTP(S), a magnet link, or a .torrent file",
            sanitize(scheme)
        ),
    }
}

fn kib_to_bps(kib: Option<u32>) -> Option<NonZeroU32> {
    // The limiter hands out whole 16 KiB blocks: a smaller budget would stall every transfer.
    kib.filter(|&k| k > 0)
        .and_then(|k| NonZeroU32::new(k.max(16).saturating_mul(1024)))
}

fn validate_ratio(limit: Option<f32>) -> anyhow::Result<()> {
    ensure!(
        limit.is_none_or(|r| r.is_finite() && r >= 0.0),
        "The ratio limit must be a finite, non-negative number"
    );
    Ok(())
}

/// What of a torrent's record its files, trackers and magnet link depend on (`info_marks`).
fn seed_mark(seed: &Seed) -> u64 {
    use std::hash::{DefaultHasher, Hash as _, Hasher as _};
    let mut h = DefaultHasher::new();
    (seed.kind == Kind::Air, seed.added_unix, &seed.torrent_file, &seed.renames).hash(&mut h);
    for t in seed.trackers.iter().flatten() {
        (&t.url, t.tier).hash(&mut h);
    }
    seed.trackers.is_some().hash(&mut h);
    h.finish()
}

fn with_metainfo(mark: u64, meta: &Arc<Metainfo>) -> u64 {
    mark.rotate_left(1) ^ (Arc::as_ptr(meta) as usize as u64)
}

fn selected_seed_bytes(seed: &Seed, metadata: &HashMap<String, Arc<Metainfo>>) -> u64 {
    metadata
        .get(&seed.info_hash)
        .map_or(seed.total_bytes, |meta| {
            meta.selected_bytes(seed.only_files.as_deref())
        })
}

/// The torrent is due for its share limit action (`share`).
fn seed_limit_reached(seed: &Seed, selected_bytes: u64, settings: &EngineSettings) -> bool {
    crate::share::reached(seed, selected_bytes, &crate::share::resolve(seed, settings)).is_some()
}

/// The torrent's own speed limits for the library.
fn torrent_limits(seed: &Seed) -> LimitsConfig {
    LimitsConfig {
        upload_bps: kib_to_bps(seed.up_limit_kib),
        download_bps: kib_to_bps(seed.down_limit_kib),
    }
}

/// The trackers a torrent announces to: as changed from the window, else its file's.
fn effective_trackers(seed: &Seed, meta: &Metainfo) -> Vec<TrackerEntry> {
    let mut list = configured_trackers(seed, meta);
    if seed.kind == Kind::Air {
        list.retain(|t| !is_retracker(&t.url));
    }
    list
}

fn configured_trackers(seed: &Seed, meta: &Metainfo) -> Vec<TrackerEntry> {
    seed.trackers.clone().unwrap_or_else(|| {
        meta.trackers
            .iter()
            .map(|(url, tier)| TrackerEntry {
                url: url.clone(),
                tier: *tier,
            })
            .collect()
    })
}

/// What names a tracker to the window: its address in a number, since the address itself may
/// hold a personal key and is shown masked. The same in one run of the program, never saved.
fn tracker_id(url: &str) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut h = DefaultHasher::new();
    url.hash(&mut h);
    h.finish()
}

fn parse_tracker_url(url: &str) -> Option<url::Url> {
    url::Url::parse(url.trim())
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https" | "udp") && u.has_host())
}

/// Checks that a SOCKS5 proxy URL has a valid scheme, host, and non-zero port.
pub fn validate_proxy(proxy: &str) -> anyhow::Result<()> {
    let url = url::Url::parse(proxy).ok();
    ensure!(
        url.as_ref().is_some_and(|u| {
            matches!(u.scheme(), "socks5" | "socks5h")
                && u.has_host()
                && u.port().is_some_and(|p| p > 0)
        }),
        "The proxy must look like socks5://host:port or socks5h://host:port"
    );
    Ok(())
}

/// Adds a torrent just made from `path`, seeding the files from where they are. Air does that
/// by itself; on the regular network they are a download that is already there. The options for
/// new downloads are not for the user's originals, so none of them applies: no folder of their
/// own, no automatic folder, no move once finished, no share limit whose action could delete
/// them.
fn own_files(source: Source, kind: Kind, path: PathBuf, is_dir: bool) -> AddRequest {
    let (folder, opts) = match kind {
        Kind::Air => (path, Default::default()),
        Kind::Intake => {
            let base = if is_dir {
                path
            } else {
                path.parent().map(Path::to_owned).unwrap_or(path)
            };
            let opts = crate::adding::AddOptions {
                layout: Some(crate::adding::ContentLayout::NoSubfolder),
                auto_tmm: Some(false),
                stop_condition: Some(crate::adding::StopCondition::None),
                files_chosen: true,
                carried: Some(Box::new(crate::adding::Carried {
                    finished_unix: Some(unix_now()),
                    limits: crate::share::SeedLimits {
                        ratio: crate::share::LimitChoice::Unlimited,
                        seed_time_mins: crate::share::LimitChoice::Unlimited,
                        inactive_mins: crate::share::LimitChoice::Unlimited,
                        action: None,
                    },
                    ..Default::default()
                })),
                ..Default::default()
            };
            (base, opts)
        }
    };
    AddRequest {
        source,
        kind,
        folder,
        only_files: None,
        start_paused: false,
        ratio_limit: None,
        opts,
    }
}

/// Intake's DHT, uTP, LSD and UPnP as they apply. While a proxy is set all four are off: they
/// use UDP or the local network directly, around the proxy. The saved switches stay as they
/// are and apply again once the proxy is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IntakeNet {
    dht: bool,
    utp: bool,
    lsd: bool,
    upnp: bool,
}

impl IntakeNet {
    fn of(settings: &EngineSettings) -> Self {
        let direct = settings.intake_proxy.is_none();
        Self {
            dht: settings.intake_dht && direct,
            utp: settings.intake_utp && direct,
            lsd: settings.intake_lsd && direct,
            upnp: settings.intake_upnp && direct,
        }
    }
}

fn is_retracker_host(host: &str) -> bool {
    host.trim_end_matches('.')
        .eq_ignore_ascii_case("retracker.local")
}

fn is_retracker(url: &str) -> bool {
    parse_tracker_url(url).is_some_and(|url| url.host_str().is_some_and(is_retracker_host))
}

fn is_udp_tracker(url: &str) -> bool {
    url.trim_start()
        .get(..6)
        .is_some_and(|p| p.eq_ignore_ascii_case("udp://"))
}

/// The tracker list without its udp:// trackers, and how many were left out.
fn without_udp_trackers(urls: Vec<String>) -> (Vec<String>, usize) {
    let before = urls.len();
    let kept: Vec<String> = urls.into_iter().filter(|u| !is_udp_tracker(u)).collect();
    let skipped = before - kept.len();
    (kept, skipped)
}

/// A magnet link without its udp:// trackers (`tr`, `tr.1`, …), the rest as it was, and how
/// many were left out.
fn filter_magnet_trackers(link: &str, skip: impl Fn(&str) -> bool) -> (String, usize) {
    let link = link.trim();
    let Some((head, query)) = link.split_once('?') else {
        return (link.to_owned(), 0);
    };
    let mut skipped = 0;
    let kept: Vec<&str> = query
        .split('&')
        .filter(|part| {
            let skip = url::form_urlencoded::parse(part.as_bytes())
                .next()
                .is_some_and(|(key, value)| {
                    (key == "tr" || key.starts_with("tr.")) && skip(&value)
                });
            skipped += usize::from(skip);
            !skip
        })
        .collect();
    (format!("{head}?{}", kept.join("&")), skipped)
}

/// Whether the link points at this computer (localhost, 127.x.x.x, ::1).
fn is_loopback_url(link: &str) -> bool {
    url::Url::parse(link.trim()).is_ok_and(|u| match u.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    })
}

enum LocalFetch {
    Body(Bytes),
    /// A redirect away from this computer: fetched through the session.
    Elsewhere(String),
}

/// Downloads a .torrent file from this computer directly, never through a proxy, following
/// redirects only while they stay on this computer. Same limits as the session's download.
async fn fetch_local_torrent(link: &str) -> anyhow::Result<LocalFetch> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .build()
        .context("Could not set up the HTTP client")?;
    let mut url = url::Url::parse(link.trim()).context("invalid URL")?;
    for _ in 0..=MAX_TORRENT_REDIRECTS {
        let mut response = client
            .get(url.clone())
            .send()
            .await
            .context("error downloading the .torrent file")?;
        let status = response.status();
        if status.is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .context("the server redirected without saying where")?;
            let next = url
                .join(location)
                .context("the server redirected to a bad address")?;
            if is_loopback_url(next.as_str()) {
                url = next;
                continue;
            }
            return Ok(LocalFetch::Elsewhere(next.into()));
        }
        ensure!(
            status.is_success(),
            "the server answered with HTTP status {status}"
        );
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            ensure!(
                body.len() + chunk.len() <= MAX_TORRENT_DOWNLOAD,
                "the file is larger than {MAX_TORRENT_DOWNLOAD} bytes"
            );
            body.extend_from_slice(&chunk);
        }
        return Ok(LocalFetch::Body(body.into()));
    }
    bail!("too many redirects")
}

/// The `so=` file selection of a magnet link (BEP 53). Its indices count every file of the
/// .torrent, padding files included, like `PreviewFile::index`: only those of real files are
/// kept (a padding file's index, or one past the end, is ignored).
fn magnet_select_only(source: &Source, files: &[PreviewFile]) -> Option<Vec<usize>> {
    let link = match source {
        Source::Magnet(link) => link.as_str(),
        Source::File(path) => path.to_str()?,
        Source::Url(_) => return None,
    };
    let link = link.trim();
    if !link.starts_with("magnet:") {
        return None;
    }
    let mut so = Magnet::parse(link).ok()?.get_select_only()?;
    so.retain(|&i| files.iter().any(|f| f.index == i));
    so.sort_unstable();
    so.dedup();
    (!so.is_empty()).then_some(so)
}

fn write_torrent_output(output: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let dir = output
        .parent()
        .context("Choose an output folder for the .torrent file")?;
    std::fs::create_dir_all(dir).with_context(|| format!("Could not create {}", dir.display()))?;
    let write = || -> std::io::Result<()> {
        let mut tmp = tempfile::Builder::new()
            .prefix(".bolttorrent-")
            .tempfile_in(dir)?;
        tmp.write_all(bytes)?;
        tmp.as_file().sync_all()?;
        tmp.persist(output).map_err(|e| e.error)?;
        Ok(())
    };
    write().with_context(|| format!("Could not write {}", output.display()))
}

fn next_announce_secs(tracker: &TrackerStatus, now: SystemTime) -> Option<u64> {
    if tracker.error.is_some() {
        return None;
    }
    let interval = tracker.interval?;
    let remaining = match now.duration_since(tracker.last_ok?) {
        Ok(elapsed) => interval.saturating_sub(elapsed),
        Err(until_last_ok) => interval.saturating_add(until_last_ok.duration()),
    };
    Some(remaining.as_secs())
}

fn snapshot_peers(
    handle: &ManagedTorrent,
    previous: &PeerUploadSamples,
    samples: &mut PeerUploadSamples,
) -> Vec<PeerRow> {
    let Some(live) = handle.live() else {
        return Vec::new();
    };
    let snapshot = live.per_peer_stats_snapshot(Default::default());
    let at = Instant::now();
    let mut peers = Vec::with_capacity(snapshot.peers.len());
    for (addr, peer) in snapshot.peers {
        let key = (handle.info_hash(), addr);
        let sample = PeerUploadSample {
            uploaded_bytes: peer.counters.uploaded_bytes,
            at,
        };
        let up_bps = peer_upload_bps(previous.get(&key).copied(), sample);
        samples.insert(key, sample);
        peers.push(PeerRow {
            progress: peer.progress,
            up_bps,
        });
    }
    peers.sort_unstable_by(|a, b| {
        b.up_bps.cmp(&a.up_bps).then_with(|| {
            b.progress
                .partial_cmp(&a.progress)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
    });
    peers.truncate(50);
    peers
}

fn peer_upload_bps(previous: Option<PeerUploadSample>, sample: PeerUploadSample) -> u64 {
    counter_rate(
        previous.map(|p| (p.uploaded_bytes, p.at)),
        sample.uploaded_bytes,
        sample.at,
    )
}

/// Bytes per second from two readings of a counter; 0 for the first reading or after a reset.
fn counter_rate(previous: Option<(u64, Instant)>, bytes: u64, at: Instant) -> u64 {
    let Some((previous_bytes, previous_at)) = previous else {
        return 0;
    };
    let bytes = bytes.saturating_sub(previous_bytes);
    let nanos = at.saturating_duration_since(previous_at).as_nanos();
    let bps = (u128::from(bytes) * 1_000_000_000)
        .checked_div(nanos)
        .unwrap_or_default();
    u64::try_from(bps).unwrap_or(u64::MAX)
}

fn validate_port(port: Option<i64>) -> anyhow::Result<Option<u16>> {
    port.map(|port| {
        ensure!(
            (1024..=65535).contains(&port),
            "Port must be between 1024 and 65535"
        );
        Ok(port as u16)
    })
    .transpose()
}

fn private_address(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    ip.is_private() || ip.is_link_local() || (a == 100 && (64..=127).contains(&b))
}

fn port_probe_ip(kind: Kind, ipv4: Option<Ipv4Addr>) -> IpAddr {
    ipv4.map(IpAddr::V4).unwrap_or(match kind {
        Kind::Air => Ipv4Addr::UNSPECIFIED.into(),
        Kind::Intake => Ipv6Addr::UNSPECIFIED.into(),
    })
}

/// A port on `ip` that both a TCP listener and a UDP socket can take right now.
fn port_free_for_tcp_and_udp(ip: IpAddr, exclude: &[Option<u16>]) -> Option<u16> {
    for _ in 0..64 {
        // Windows hands out blocks of ephemeral ports that can include excluded ranges.
        // Try explicit, independently chosen ports so one reserved block cannot stall startup.
        let port = rand::random_range(32768..=65535);
        if exclude.contains(&Some(port)) {
            continue;
        }
        if probe_listen_port(SocketAddr::new(ip, port), true).is_ok() {
            return Some(port);
        }
    }
    None
}

/// WSAEACCES (10013, reserved port range) or WSAEADDRINUSE (10048) while binding the listener.
fn port_unavailable(e: &anyhow::Error) -> bool {
    if e.chain()
        .filter_map(|cause| cause.downcast_ref::<std::io::Error>())
        .any(|io| {
            io.kind() == std::io::ErrorKind::AddrInUse
                || matches!(io.raw_os_error(), Some(10013 | 10048))
        })
    {
        return true;
    }
    let text = format!("{e:#}");
    text.contains("os error 10013") || text.contains("os error 10048")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_gap_in_a_short_wait_is_sleep() {
        let before = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let second = Duration::from_secs(1);
        let after = |secs| slept(before, before + Duration::from_secs(secs), second);
        assert!(!after(1) && !after(20), "a slow computer");
        assert!(after(60) && after(8 * 3600));
        assert!(!slept(before, before - second, second), "the clock was set back");
    }
    use std::time::UNIX_EPOCH;

    #[test]
    fn magnet_so_counts_padding_files() {
        // Files 0, 2 and 4 are real; 1 and 3 are padding.
        let files: Vec<PreviewFile> = [0, 2, 4]
            .into_iter()
            .map(|index| PreviewFile {
                index,
                path: vec![format!("f{index}")],
                length: 1,
            })
            .collect();
        let link = |so: &str| {
            Source::Magnet(format!(
                "magnet:?xt=urn:btih:{}&so={so}",
                "ab".repeat(20)
            ))
        };
        assert_eq!(magnet_select_only(&link("4"), &files), Some(vec![4]));
        assert_eq!(magnet_select_only(&link("1-4"), &files), Some(vec![2, 4]));
        assert_eq!(magnet_select_only(&link("3"), &files), None, "padding only");
        assert_eq!(magnet_select_only(&link("5,9"), &files), None);
    }

    #[test]
    fn failed_moves_wait_longer_each_time() {
        let mins = |n| move_retry_delay(n).as_secs() / 60;
        assert_eq!([mins(1), mins(2), mins(3), mins(4)], [5, 10, 20, 40]);
        assert_eq!(mins(8), 360);
        assert_eq!(mins(u32::MAX), 360);
    }

    #[tokio::test]
    async fn legacy_snapshot_backfills_copy_marks_without_events() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seeds.json");
        std::fs::write(
            &path,
            r#"{"seeds":[{"info_hash":"legacy","name":"Legacy","total_bytes":100,"folder":"data",
                "torrent_file":"missing.torrent","added_unix":1,"uploaded_total":550,"paused":false,
                "first_copy_unix":42}]}"#,
        )
        .unwrap();
        let store = Store::load(path.clone()).unwrap();
        assert!(store.seeds[0].copy_marks.is_empty());
        assert_eq!(store.seeds[0].copy_marks_since, None);
        let config = Config {
            data_dir: Some(dir.path().into()),
            ..Config::default()
        };
        let probe = Arc::new(crate::SystemProbe::new(config.interface.clone()));
        let engine =
            Engine::start_offline(config, probe, tokio::runtime::Handle::current()).unwrap();
        let snapshot = engine.snapshot();
        let row = &snapshot.torrents[0];
        let expected = [
            crate::store::CopyMark {
                copies: 1,
                at_unix: Some(42),
            },
            crate::store::CopyMark {
                copies: 2,
                at_unix: None,
            },
            crate::store::CopyMark {
                copies: 5,
                at_unix: None,
            },
        ];
        assert_eq!(row.copy_marks, expected);
        assert_eq!(row.up_hours, [0; 24]);
        assert!(engine.events().is_empty());

        engine.shared.save().await.unwrap();
        let store = Store::load(path).unwrap();
        assert_eq!(store.seeds[0].copy_marks, expected);
        assert!(store.seeds[0].copy_marks_since.is_some());
    }

    /// Versions up to 2.3 marked no milestone past a thousand: the first start of a newer one
    /// marks what was passed long ago, and tells nobody of it as news.
    #[tokio::test]
    async fn milestones_passed_before_they_were_marked_are_no_news() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("seeds.json"),
            r#"{"seeds":[{"info_hash":"old","name":"Old","total_bytes":100,"folder":"data",
                "torrent_file":"missing.torrent","added_unix":1,"uploaded_total":530000,
                "paused":false,"first_copy_unix":42,"copy_marks_since":1,
                "copy_marks":[{"copies":500,"at_unix":50},{"copies":1000,"at_unix":60}]}]}"#,
        )
        .unwrap();
        let config = Config {
            data_dir: Some(dir.path().into()),
            ..Config::default()
        };
        let probe = Arc::new(crate::SystemProbe::new(config.interface.clone()));
        let engine =
            Engine::start_offline(config, probe, tokio::runtime::Handle::current()).unwrap();
        let marks: Vec<_> = engine.snapshot().torrents[0]
            .copy_marks
            .iter()
            .map(|m| (m.copies, m.at_unix))
            .collect();
        assert_eq!(
            marks,
            [(500, Some(50)), (1000, Some(60)), (2000, None), (5000, None)]
        );
        assert!(engine.events().is_empty());
    }

    #[test]
    fn next_announce_is_estimated_from_the_last_success() {
        let last_ok = UNIX_EPOCH + Duration::from_secs(100);
        let mut tracker = TrackerStatus {
            last_ok: Some(last_ok),
            interval: Some(Duration::from_secs(60)),
            ..Default::default()
        };
        let now = last_ok + Duration::from_secs(25);
        assert_eq!(next_announce_secs(&tracker, now), Some(35));
        assert_eq!(
            next_announce_secs(&tracker, last_ok + Duration::from_secs(61)),
            Some(0)
        );
        tracker.error = Some("timeout".to_owned());
        assert_eq!(next_announce_secs(&tracker, now), None);
        tracker.error = None;
        tracker.interval = None;
        assert_eq!(next_announce_secs(&tracker, now), None);
        tracker.interval = Some(Duration::from_secs(60));
        tracker.last_ok = None;
        assert_eq!(next_announce_secs(&tracker, now), None);
    }

    #[test]
    fn link_schemes() {
        assert_eq!(link_scheme("C:\\x\\a.torrent").unwrap(), LinkScheme::None);
        assert_eq!(
            link_scheme(" https://h/a.torrent").unwrap(),
            LinkScheme::Http
        );
        assert_eq!(link_scheme("HTTP://h/a.torrent").unwrap(), LinkScheme::Http);
        assert_eq!(
            link_scheme("magnet:?xt=urn:btih:00").unwrap(),
            LinkScheme::Magnet
        );
        assert_eq!(
            link_scheme("file:///C:/a.torrent").unwrap(),
            LinkScheme::File
        );
        assert!(link_scheme("ftp://h/a.torrent").is_err());
    }

    #[test]
    fn intake_sends_nothing_around_its_proxy() {
        let mut s = EngineSettings {
            intake_dht: true,
            intake_utp: true,
            intake_lsd: true,
            intake_upnp: true,
            ..Default::default()
        };
        let all = IntakeNet {
            dht: true,
            utp: true,
            lsd: true,
            upnp: true,
        };
        assert_eq!(IntakeNet::of(&s), all);
        s.intake_proxy = Some("socks5h://127.0.0.1:1080".into());
        let off = IntakeNet {
            dht: false,
            utp: false,
            lsd: false,
            upnp: false,
        };
        assert_eq!(IntakeNet::of(&s), off);
        assert!(s.intake_dht && s.intake_utp, "the saved switches stay");

        let (kept, skipped) = without_udp_trackers(vec![
            "udp://tracker.example:6969/announce".into(),
            "http://tracker.example/announce".into(),
            " UDP://other:1/announce".into(),
            "https://t.example/a?passkey=1".into(),
        ]);
        assert_eq!(skipped, 2);
        assert_eq!(
            kept,
            [
                "http://tracker.example/announce",
                "https://t.example/a?passkey=1"
            ]
        );

        let (link, skipped) = filter_magnet_trackers(
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=A%20B\
             &tr=udp%3A%2F%2Ft1%3A6969%2Fannounce&tr=http%3A%2F%2Ft2%2Fannounce\
             &tr.1=udp://t3:1/announce",
            is_udp_tracker,
        );
        assert_eq!(skipped, 2);
        assert_eq!(
            link,
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=A%20B\
             &tr=http%3A%2F%2Ft2%2Fannounce"
        );
        let parsed = Magnet::parse(&link).unwrap();
        assert_eq!(parsed.trackers, ["http://t2/announce"]);

        for local in [
            "http://127.0.0.1:9117/dl/x?file=1",
            "http://localhost:9696/api",
            "https://LOCALHOST/x",
            "http://[::1]:9117/x",
            "http://127.5.0.1/x",
        ] {
            assert!(is_loopback_url(local), "{local}");
        }
        for remote in [
            "http://192.168.1.2:9117/x",
            "https://tracker.example/x.torrent",
            "http://localhost.example.com/x",
            "not a url",
        ] {
            assert!(!is_loopback_url(remote), "{remote}");
        }
    }

    #[test]
    fn limits_in_kib_become_bytes_per_second() {
        assert_eq!(kib_to_bps(None), None);
        assert_eq!(kib_to_bps(Some(0)), None);
        assert_eq!(kib_to_bps(Some(1)), NonZeroU32::new(16 * 1024));
        assert_eq!(kib_to_bps(Some(256)), NonZeroU32::new(256 * 1024));
    }

    #[test]
    fn peer_upload_speed_uses_the_counter_delta_and_handles_resets() {
        let start = Instant::now();
        let sample = |millis, uploaded_bytes| PeerUploadSample {
            uploaded_bytes,
            at: start + Duration::from_millis(millis),
        };
        let first = sample(0, 1000);
        let second = sample(500, 1400);
        let reset = sample(1000, 100);
        assert_eq!(peer_upload_bps(None, first), 0);
        assert_eq!(peer_upload_bps(Some(first), second), 800);
        assert_eq!(peer_upload_bps(Some(second), reset), 0);
        assert_eq!(peer_upload_bps(Some(reset), sample(1250, 300)), 800);
        assert_eq!(peer_upload_bps(Some(reset), sample(1000, 300)), 0);
    }
}
