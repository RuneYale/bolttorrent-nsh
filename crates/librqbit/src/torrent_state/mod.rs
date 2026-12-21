pub mod initializing;
pub mod live;
pub mod paused;
pub mod stats;
mod streaming;
pub mod utils;

use std::collections::{HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Context;
use anyhow::bail;
use arc_swap::ArcSwapOption;
use buffers::ByteBufOwned;
use bytes::Bytes;
use futures::FutureExt;
use futures::future::BoxFuture;
use librqbit_core::hash_id::Id20;
use librqbit_core::lengths::Lengths;

use librqbit_core::spawn_utils::spawn_with_cancel;
use librqbit_core::torrent_metainfo::ValidatedTorrentMetaV1Info;
pub use live::*;
use parking_lot::RwLock;

use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_stream::StreamExt;
use tokio_util::sync::CancellationToken;
use tracing::debug;
use tracing::debug_span;
use tracing::trace;
use tracing::warn;

use crate::Session;
use crate::chunk_tracker::ChunkTracker;
use crate::file_info::FileInfo;
use crate::limits::{Limits, LimitsConfig};
use crate::session::TorrentId;
use crate::spawn_utils::BlockingSpawner;
use crate::storage::BoxStorageFactory;
use crate::stream_connect::StreamConnector;
use crate::torrent_state::stats::LiveStats;
use crate::type_aliases::FileInfos;
use crate::type_aliases::PeerStream;

use initializing::TorrentStateInitializing;

use self::paused::TorrentStatePaused;
pub use self::stats::{TorrentStats, TorrentStatsState};
pub use self::streaming::FileStream;

// State machine transitions.
//
// - error -> initializing
// - initializing -> paused
// - paused -> live
// - live -> paused
//
// - initializing -> error
// - live -> error
pub enum ManagedTorrentState {
    Initializing(Arc<TorrentStateInitializing>),
    Paused(TorrentStatePaused),
    Live(Arc<TorrentStateLive>),
    Error(anyhow::Error),

    // This is used when swapping between states, outside world should never see it.
    None,
}

impl ManagedTorrentState {
    pub fn name(&self) -> &'static str {
        match self {
            ManagedTorrentState::Initializing(_) => "initializing",
            ManagedTorrentState::Paused(_) => "paused",
            ManagedTorrentState::Live(_) => "live",
            ManagedTorrentState::Error(_) => "error",
            ManagedTorrentState::None => "<invalid: none>",
        }
    }

    fn assert_paused(self) -> TorrentStatePaused {
        match self {
            Self::Paused(paused) => paused,
            _ => panic!("Expected paused state"),
        }
    }

    pub(crate) fn take(&mut self) -> Self {
        std::mem::replace(self, Self::None)
    }
}

pub(crate) struct ManagedTorrentLocked {
    // The torrent might not be in "paused" state technically,
    // but the intention might be for it to stay paused.
    //
    // This should change only on "unpause".
    pub(crate) paused: bool,
    pub(crate) state: ManagedTorrentState,
    pub(crate) only_files: Option<Vec<usize>>,
}

#[derive(Default)]
pub(crate) struct ManagedTorrentOptions {
    pub seed_only: bool,
    pub force_tracker_interval: Option<Duration>,
    pub peer_connect_timeout: Option<Duration>,
    pub peer_read_write_timeout: Option<Duration>,
    pub peer_max_request_window: Option<usize>,
    pub allow_overwrite: bool,
    pub output_folder: PathBuf,
    pub initial_peers: Vec<SocketAddr>,
    #[cfg(feature = "disable-upload")]
    pub _disable_upload: bool,
}

impl ManagedTorrentOptions {
    #[cfg(feature = "disable-upload")]
    pub fn disable_upload(&self) -> bool {
        self._disable_upload
    }

    #[cfg(not(feature = "disable-upload"))]
    pub const fn disable_upload(&self) -> bool {
        false
    }
}

// Torrent bencodee "info" + some precomputed fields based on it for frequent access.
pub struct TorrentMetadata {
    pub info: ValidatedTorrentMetaV1Info<ByteBufOwned>,
    pub torrent_bytes: Bytes,
    pub info_bytes: Bytes,
    pub file_infos: FileInfos,
    /// BEP 52: the v2 info hash (SHA-256 of the info dict) of a v2 or hybrid torrent.
    pub info_hash_v2: Option<librqbit_core::Id32>,
}

impl TorrentMetadata {
    pub(crate) fn new(
        info: ValidatedTorrentMetaV1Info<ByteBufOwned>,
        torrent_bytes: Bytes,
        info_bytes: Bytes,
    ) -> anyhow::Result<Self> {
        let file_infos = info
            .iter_file_details_ext()
            .map(|fd| {
                Ok::<_, anyhow::Error>(FileInfo {
                    relative_filename: fd.details.filename.to_pathbuf(),
                    offset_in_torrent: fd.offset,
                    piece_range: fd.pieces,
                    len: fd.details.len,
                    attrs: fd.details.attrs(),
                })
            })
            .collect::<anyhow::Result<Vec<FileInfo>>>()?;

        let info_hash_v2 = info
            .v2()
            .map(|_| librqbit_core::Id32::new(librqbit_core::merkle::sha256(&info_bytes)));
        Ok(Self {
            info,
            torrent_bytes,
            info_bytes,
            file_infos,
            info_hash_v2,
        })
    }

    pub fn lengths(&self) -> &Lengths {
        self.info.lengths()
    }

    /// BEP 52: the second swarm of a hybrid torrent, known by the v2 hash truncated to 20
    /// bytes (its own info hash is the v1 one). None for v1 and pure v2 torrents.
    pub fn alt_info_hash(&self) -> Option<Id20> {
        if self.info.has_v1_hashes() {
            self.info_hash_v2.map(|h| h.truncate_for_dht())
        } else {
            None
        }
    }
}

/// Common information about torrent shared among all possible states.
///
// The reason it's not inlined into ManagedTorrent is to break the Arc cycle:
// ManagedTorrent contains the current torrent state, which in turn needs access to a bunch
// of stuff, but it shouldn't access the state.
pub struct ManagedTorrentShared {
    pub id: TorrentId,
    pub info_hash: Id20,
    pub(crate) spawner: BlockingSpawner,
    /// Changed with `Session::update_trackers`; a live torrent restarts its announces.
    pub(crate) trackers: RwLock<HashSet<url::Url>>,
    /// This torrent's own speed limits, kept across pause and resume. The session's limits
    /// apply on top.
    pub(crate) ratelimits: Limits,
    /// Most peers connected at once; 0 = `DEFAULT_PEER_LIMIT`.
    pub(crate) peer_limit: AtomicUsize,
    /// Wakes the tracker announcers before their interval ends.
    pub(crate) reannounce: Arc<Notify>,
    /// Files whose pieces are fetched before the others (streaming still comes first).
    pub(crate) high_priority_files: RwLock<Vec<usize>>,
    pub peer_id: Id20,
    pub span: tracing::Span,
    pub(crate) options: ManagedTorrentOptions,
    pub(crate) connector: Arc<StreamConnector>,
    pub(crate) storage_factory: BoxStorageFactory,
    pub(crate) session: Weak<Session>,

    // "dn" from magnet link
    pub(crate) magnet_name: Option<String>,

    pub(crate) client_name_and_version: String,

    /// What the trackers said on the last announces, by tracker URL.
    pub(crate) tracker_status:
        parking_lot::Mutex<std::collections::BTreeMap<String, TrackerStatus>>,
    pub(crate) tracker_failures: parking_lot::Mutex<VecDeque<(String, String)>>,
    pub(crate) traffic: TrafficCounters,
    /// BoltTorrent: how much was there when the torrent last stopped, and its size, for the
    /// "stopped" announce of a torrent that is gone from the session by then.
    pub(crate) last_hns: parking_lot::Mutex<Option<(crate::chunk_tracker::HaveNeededSelected, u64)>>,
    /// BEP 16. Kept across pause and resume; takes effect while we have every piece.
    pub(crate) super_seeding: AtomicBool,
    /// BEP 19 web seeds (http and https only), from the .torrent's `url-list` or set with
    /// `Session::update_web_seeds`.
    pub(crate) web_seeds: parking_lot::RwLock<Vec<url::Url>>,
    /// BEP 17 HTTP seeds (http and https only), from the .torrent's `httpseeds` or set with
    /// `Session::update_web_seeds`.
    pub(crate) http_seeds: parking_lot::RwLock<Vec<url::Url>>,
    /// The tier of each tracker, where it is known (see `TrackerOptions`).
    pub(crate) tracker_tiers: RwLock<std::collections::HashMap<url::Url, usize>>,
    /// `PieceOrder` bits: sequential, first and last pieces first. Kept across pause.
    pub(crate) piece_order: std::sync::atomic::AtomicU8,
}

impl ManagedTorrentShared {
    pub(crate) fn piece_order(&self) -> crate::file_info::PieceOrder {
        crate::file_info::PieceOrder::from_bits(self.piece_order.load(Ordering::SeqCst))
    }
}

#[derive(Default)]
pub(crate) struct TrafficCounters {
    pub up: AtomicU64,
    pub down: AtomicU64,
    pub disk: AtomicU64,
}

/// What is known about one tracker of a torrent.
#[derive(Clone, Debug, Default)]
pub struct TrackerStatus {
    /// Tracker URL as listed in the torrent. It may contain a personal key: show the host only.
    pub url: String,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
    pub last_ok: Option<std::time::SystemTime>,
    pub last_attempt: Option<std::time::SystemTime>,
    /// The last error, cleared by the next successful announce.
    pub error: Option<String>,
    pub interval: Option<Duration>,
    pub ok_count: u32,
    /// The "warning message" of the last successful announce, if it had one.
    pub warning: Option<String>,
}

impl ManagedTorrentShared {
    pub(crate) fn record_tracker_event(
        &self,
        tracker: &url::Url,
        event: tracker_comms::TrackerEvent,
    ) {
        let now = std::time::SystemTime::now();
        let mut map = self.tracker_status.lock();
        let st = map
            .entry(tracker.to_string())
            .or_insert_with(|| TrackerStatus {
                url: tracker.to_string(),
                ..Default::default()
            });
        st.last_attempt = Some(now);
        match event {
            tracker_comms::TrackerEvent::Announced {
                seeders,
                leechers,
                interval,
                warning,
                ..
            } => {
                st.last_ok = Some(now);
                st.error = None;
                st.warning = warning;
                st.seeders = seeders.or(st.seeders);
                st.leechers = leechers.or(st.leechers);
                st.interval = Some(interval);
                st.ok_count = st.ok_count.saturating_add(1);
            }
            tracker_comms::TrackerEvent::Failed(e) => {
                if st.error.is_none() {
                    let mut failures = self.tracker_failures.lock();
                    if failures.len() == 300 {
                        failures.pop_front();
                    }
                    failures.push_back((tracker.to_string(), e.clone()));
                }
                st.error = Some(e);
            }
        }
    }
}

impl ManagedTorrentShared {
    pub(crate) fn client_name_and_version(&self) -> &str {
        &self.client_name_and_version
    }

    pub(crate) fn effective_peer_limit(&self) -> usize {
        effective_peer_limit(self.peer_limit.load(Ordering::SeqCst))
    }
}

/// Peers connected at once when no limit is set.
pub(crate) const DEFAULT_PEER_LIMIT: usize = 128;

fn effective_peer_limit(stored: usize) -> usize {
    if stored == 0 {
        DEFAULT_PEER_LIMIT
    } else {
        stored
    }
}

pub struct ManagedTorrent {
    // Static torrent configuration that doesn't change.
    pub shared: Arc<ManagedTorrentShared>,
    // Torrent metadata. Maybe be None when the magnet is resolving (not implemented yet)
    pub metadata: ArcSwapOption<TorrentMetadata>,
    pub(crate) state_change_notify: Notify,
    pub(crate) locked: RwLock<ManagedTorrentLocked>,
}

impl ManagedTorrent {
    pub fn id(&self) -> TorrentId {
        self.shared.id
    }

    pub fn name(&self) -> Option<String> {
        if let Some(m) = &*self.metadata.load() {
            return m
                .info
                .name()
                .map(|n| n.into_owned())
                .or_else(|| self.shared.magnet_name.clone());
        }
        self.shared.magnet_name.clone()
    }

    pub fn shared(&self) -> &ManagedTorrentShared {
        &self.shared
    }

    /// Trackers of this torrent with what they answered so far. Trackers that have not been
    /// contacted yet (the torrent is not live) are listed without data.
    pub fn tracker_statuses(&self) -> Vec<TrackerStatus> {
        let known = self.shared.tracker_status.lock();
        let mut out: Vec<TrackerStatus> = self
            .shared
            .trackers
            .read()
            .iter()
            .map(|u| {
                known
                    .get(u.as_str())
                    .cloned()
                    .unwrap_or_else(|| TrackerStatus {
                        url: u.to_string(),
                        ..Default::default()
                    })
            })
            .collect();
        out.sort_by(|a, b| a.url.cmp(&b.url));
        out
    }

    /// Drain tracker transitions from a healthy state to an error since the last call.
    pub fn take_tracker_failures(&self) -> Vec<(String, String)> {
        self.shared.tracker_failures.lock().drain(..).collect()
    }

    /// The trackers this torrent announces to, sorted.
    pub fn trackers(&self) -> Vec<url::Url> {
        let mut out: Vec<_> = self.shared.trackers.read().iter().cloned().collect();
        out.sort();
        out
    }

    /// Asks every tracker of a live torrent for peers now instead of at the end of its
    /// interval. Does nothing while the torrent is not live.
    pub fn reannounce(&self) {
        self.shared.reannounce.notify_waiters();
    }

    /// This torrent's own speed limits.
    pub fn ratelimits(&self) -> LimitsConfig {
        self.shared.ratelimits.get_config()
    }

    /// Changes this torrent's own speed limits at once, live or not.
    pub fn set_ratelimits(&self, limits: LimitsConfig) {
        self.shared.ratelimits.set_upload_bps(limits.upload_bps);
        self.shared.ratelimits.set_download_bps(limits.download_bps);
    }

    /// The cap on connected peers; None = the default.
    pub fn peer_limit(&self) -> Option<usize> {
        Some(self.shared.peer_limit.load(Ordering::SeqCst)).filter(|&n| n > 0)
    }

    /// Changes the cap on connected peers. A live torrent takes it at once: a higher cap
    /// lets more peers in right away, a lower one is reached as connections close (no new
    /// connection is made until then).
    pub fn set_peer_limit(&self, limit: Option<usize>) {
        // Under the state lock: a torrent going live now reads either the old or the new
        // value, and only an existing live state is resized.
        let g = self.locked.read();
        let old = self
            .shared
            .peer_limit
            .swap(limit.unwrap_or(0), Ordering::SeqCst);
        if let ManagedTorrentState::Live(live) = &g.state {
            live.resize_peer_limit(effective_peer_limit(old), self.shared.effective_peer_limit());
        }
    }

    /// Whether super seeding (BEP 16) is switched on.
    pub fn super_seeding(&self) -> bool {
        self.shared.super_seeding.load(Ordering::SeqCst)
    }

    /// Switches super seeding (BEP 16) on or off at once. While on and while we have every
    /// piece, peers that connect get no bitfield: each is told about one rare piece at a
    /// time and about the next one when that piece has reached it or another peer. Peers
    /// connected before it was switched on keep the full bitfield they got. Switched off,
    /// every peer is told about the pieces it has not heard of.
    pub fn set_super_seeding(&self, on: bool) {
        let g = self.locked.read();
        let was = self.shared.super_seeding.swap(on, Ordering::SeqCst);
        if was != on
            && let ManagedTorrentState::Live(live) = &g.state
        {
            live.on_super_seeding_changed(on);
        }
    }

    /// The web seeds (BEP 19) of the torrent. They are used while downloading, never in a
    /// seed-only torrent or a session bound to a network adapter.
    pub fn web_seeds(&self) -> Vec<url::Url> {
        self.shared.web_seeds.read().clone()
    }

    /// BEP 17 HTTP seeds.
    pub fn http_seeds(&self) -> Vec<url::Url> {
        self.shared.http_seeds.read().clone()
    }

    /// Files whose pieces are fetched first.
    pub fn high_priority_files(&self) -> Vec<usize> {
        self.shared.high_priority_files.read().clone()
    }

    /// Sets the files whose pieces are fetched before the others. Pieces a stream is
    /// waiting for still come first. Applies at once to a live torrent.
    pub fn set_high_priority_files(&self, files: &[usize]) {
        let g = self.locked.read();
        *self.shared.high_priority_files.write() = files.to_vec();
        if let ManagedTorrentState::Live(live) = &g.state {
            live.update_file_priorities();
        }
    }

    /// How the pieces still needed are picked.
    pub fn piece_order(&self) -> crate::file_info::PieceOrder {
        self.shared.piece_order()
    }

    /// Download in order, and/or the first and last pieces of each file first (qBittorrent's
    /// two options). Pieces a stream is waiting for still come first. Applies at once to a
    /// live torrent, to the pieces picked from then on.
    pub fn set_piece_order(&self, order: crate::file_info::PieceOrder) {
        let g = self.locked.read();
        self.shared
            .piece_order
            .store(order.to_bits(), Ordering::SeqCst);
        if let ManagedTorrentState::Live(live) = &g.state {
            live.update_file_priorities();
        }
    }

    /// The resolved on-disk folder this torrent's files are written under.
    pub fn output_folder(&self) -> &Path {
        &self.shared.options.output_folder
    }

    pub fn with_metadata<R>(
        &self,
        mut f: impl FnMut(&Arc<TorrentMetadata>) -> R,
    ) -> anyhow::Result<R> {
        let r = self.metadata.load();
        let r = r.as_ref().context("torrent is not resolved")?;
        Ok(f(r))
    }

    pub fn info_hash(&self) -> Id20 {
        self.shared.info_hash
    }

    /// BEP 52: the hybrid torrent's v2 swarm hash (truncated), see
    /// [`TorrentMetadata::alt_info_hash`].
    pub fn alt_info_hash(&self) -> Option<Id20> {
        self.metadata.load().as_ref().and_then(|m| m.alt_info_hash())
    }

    /// BEP 52: the full v2 info hash of a v2 or hybrid torrent.
    pub fn info_hash_v2(&self) -> Option<librqbit_core::Id32> {
        self.metadata.load().as_ref().and_then(|m| m.info_hash_v2)
    }

    pub fn only_files(&self) -> Option<Vec<usize>> {
        self.locked.read().only_files.clone()
    }

    pub fn with_state<R>(&self, f: impl FnOnce(&ManagedTorrentState) -> R) -> R {
        f(&self.locked.read().state)
    }

    pub(crate) fn with_state_mut<R>(&self, f: impl FnOnce(&mut ManagedTorrentState) -> R) -> R {
        f(&mut self.locked.write().state)
    }

    pub(crate) fn with_chunk_tracker<R>(
        &self,
        f: impl FnOnce(&ChunkTracker) -> R,
    ) -> anyhow::Result<R> {
        let g = self.locked.read();
        match &g.state {
            ManagedTorrentState::Paused(p) => Ok(f(&p.chunk_tracker)),
            ManagedTorrentState::Live(l) => Ok(f(l
                .lock_read("chunk_tracker")
                .get_chunks()
                .context("error getting chunks")?)),
            _ => bail!("no chunk tracker, torrent neither paused nor live"),
        }
    }

    /// Get the live state if the torrent is live.
    pub fn live(&self) -> Option<Arc<TorrentStateLive>> {
        let g = self.locked.read();
        match &g.state {
            ManagedTorrentState::Live(live) => Some(live.clone()),
            _ => None,
        }
    }

    // Get live torrent but wait a bit until it's initialized if it is
    pub(crate) async fn live_wait_initializing(
        &self,
        duration: Duration,
    ) -> Option<Arc<TorrentStateLive>> {
        timeout(duration, self.wait_until_initialized())
            .await
            .ok()?
            .ok()?;
        self.live()
    }

    fn stop_with_error(&self, error: anyhow::Error) {
        let mut g = self.locked.write();

        match g.state.take() {
            ManagedTorrentState::Live(live) => {
                if let Err(err) = live.pause() {
                    warn!(
                        id = self.shared.id,
                        info_hash = ?self.shared.info_hash,
                        "error pausing live torrent during fatal error handling: {err:#}",
                    );
                }
            }
            ManagedTorrentState::Error(e) => {
                warn!(
                    id = self.shared.id,
                    info_hash = ?self.shared.info_hash,
                    "bug: torrent already was in error state when trying to stop it. Previous error was: {e:#}",
                );
            }
            ManagedTorrentState::None => {
                warn!(
                    id = self.shared.id,
                    info_hash = ?self.shared.info_hash,
                    "bug: torrent encountered in None state during fatal error handling"
                )
            }
            _ => {}
        };

        self.state_change_notify.notify_waiters();

        g.state = ManagedTorrentState::Error(error)
    }

    /// peer_rx: the peer stream. If start_paused=false, must be set.
    /// start_paused: if set, the torrent will initialize (check file integrity), but will not start
    pub(crate) fn start(
        self: &Arc<Self>,
        peer_rx: Option<PeerStream>,
        start_paused: bool,
    ) -> anyhow::Result<()> {
        fn _start<'a>(
            t: &'a Arc<ManagedTorrent>,
            peer_rx: Option<PeerStream>,
            start_paused: bool,
            session: Arc<Session>,
            g: Option<parking_lot::RwLockWriteGuard<'a, ManagedTorrentLocked>>,
            token: CancellationToken,
        ) -> anyhow::Result<()> {
            let mut g = g.unwrap_or_else(|| t.locked.write());

            match &g.state {
                ManagedTorrentState::Live(_) => {
                    bail!("torrent is already live");
                }
                ManagedTorrentState::Initializing(init) => {
                    let init = init.clone();
                    if !init.try_start_check() {
                        return Ok(());
                    }
                    init.clear_pause_request();

                    let t = t.clone();
                    let span = t.shared().span.clone();
                    let token = token.clone();

                    spawn_with_cancel(
                        debug_span!(parent: span.clone(), "initialize_and_start"),
                        "initialize_and_start",
                        token.clone(),
                        async move {
                            let concurrent_init_semaphore =
                                session.concurrent_initialize_semaphore.clone();
                            let _permit = concurrent_init_semaphore
                                .acquire()
                                .await
                                .context("bug: concurrent init semaphore was closed")?;

                            let check_result = init.check().await;
                            let mut g = t.locked.write();
                            init.finish_check();
                            if !matches!(&g.state, ManagedTorrentState::Initializing(current) if Arc::ptr_eq(current, &init))
                            {
                                return Ok(());
                            }
                            let paused_now = g.paused;
                            let peer_rx = if start_paused && !paused_now {
                                session.make_peer_rx_managed_torrent(&t, true)
                            } else {
                                peer_rx
                            };

                            match check_result {
                                Ok(mut paused) => {
                                    if g.only_files != init.only_files
                                        && let Some(indices) = &g.only_files
                                        && let chosen = indices.iter().copied().collect()
                                        && let Err(error) = paused.update_only_files(
                                            &chosen,
                                            &newly_chosen(init.only_files.as_deref(), &chosen),
                                        )
                                    {
                                        g.state = ManagedTorrentState::Error(error);
                                        t.state_change_notify.notify_waiters();
                                        return Ok(());
                                    }
                                    g.state = ManagedTorrentState::Paused(paused);
                                    t.state_change_notify.notify_waiters();
                                    _start(&t, peer_rx, paused_now, session, Some(g), token)
                                }
                                Err(err) => {
                                    if init.is_pause_requested() {
                                        debug!("initial check paused");
                                        t.state_change_notify.notify_waiters();
                                        return if paused_now {
                                            Ok(())
                                        } else {
                                            _start(&t, peer_rx, false, session, Some(g), token)
                                        };
                                    }

                                    let result = anyhow::anyhow!("{:?}", err);
                                    g.state = ManagedTorrentState::Error(err);
                                    t.state_change_notify.notify_waiters();
                                    Err(result)
                                }
                            }
                        },
                    );
                    Ok(())
                }
                ManagedTorrentState::Paused(p) => {
                    if start_paused {
                        return Ok(());
                    }
                    if session.seed_only || t.shared.options.seed_only {
                        let hns = p.hns();
                        if hns.progress() < hns.total() {
                            // Seed-only: never go live (no announce, no download) unless every
                            // piece of the files on disk matches the torrent.
                            let pct = if hns.total() > 0 {
                                hns.progress() as f64 / hns.total() as f64 * 100.0
                            } else {
                                0.0
                            };
                            let err = anyhow::anyhow!(
                                "The files do not match the torrent: verified {} of {} bytes ({pct:.1}%). This torrent is set to seed only. Choose the folder with the complete original files and check again",
                                hns.progress(),
                                hns.total()
                            );
                            // Replacing the state drops the storage handles, so files are closed.
                            let _ = g.state.take();
                            g.state = ManagedTorrentState::Error(err);
                            t.state_change_notify.notify_waiters();
                            return Ok(());
                        }
                    }
                    let paused = g.state.take().assert_paused();
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let live = TorrentStateLive::new(paused, tx, token.clone())?;
                    g.state = ManagedTorrentState::Live(live.clone());
                    t.state_change_notify.notify_waiters();

                    spawn_fatal_errors_receiver(t, rx, token);
                    if let Some(peer_rx) = peer_rx {
                        spawn_peer_adder(&live, peer_rx);
                    }
                    Ok(())
                }
                ManagedTorrentState::Error(_) => {
                    let metadata = t.metadata.load_full().expect("TODO");
                    let initializing = Arc::new(TorrentStateInitializing::new(
                        t.shared.clone(),
                        metadata.clone(),
                        g.only_files.clone(),
                        t.shared
                            .storage_factory
                            .create_and_init(t.shared(), &metadata)?,
                        true,
                    ));
                    g.state = ManagedTorrentState::Initializing(initializing.clone());
                    t.state_change_notify.notify_waiters();

                    // Recurse.
                    _start(t, peer_rx, start_paused, session, Some(g), token)
                }
                ManagedTorrentState::None => bail!("bug: torrent is in empty state"),
            }
        }

        let session = self
            .shared
            .session
            .upgrade()
            .context("session is dead, cannot start torrent")?;
        let mut g = self.locked.write();
        g.paused = start_paused;
        let cancellation_token = session.cancellation_token().child_token();

        _start(
            self,
            peer_rx,
            start_paused,
            session,
            Some(g),
            cancellation_token,
        )
    }

    pub fn is_paused(&self) -> bool {
        self.locked.read().paused
    }

    /// Uploaded, fetched and downloaded-and-checked bytes since this handle was added.
    /// These counters survive transitions between live and paused.
    pub fn traffic_totals(&self) -> (u64, u64, u64) {
        let traffic = &self.shared.traffic;
        (
            traffic.up.load(Ordering::Relaxed),
            traffic.down.load(Ordering::Relaxed),
            traffic.disk.load(Ordering::Relaxed),
        )
    }

    /// BoltTorrent: what is here and what is wanted, while the torrent is live or paused.
    pub(crate) fn have_needed_selected(
        &self,
    ) -> Option<crate::chunk_tracker::HaveNeededSelected> {
        match &self.locked.read().state {
            ManagedTorrentState::Live(l) => l.get_hns(),
            ManagedTorrentState::Paused(p) => Some(*p.hns()),
            _ => None,
        }
    }

    /// The checked pieces in wire order (MSB first) and the number of pieces.
    pub fn have_pieces(&self) -> anyhow::Result<(Vec<u8>, u32)> {
        self.with_chunk_tracker(|tracker| {
            (
                tracker.get_have_pieces().as_bytes().to_vec(),
                tracker.get_lengths().total_pieces(),
            )
        })
    }

    /// Of the chosen pieces still missing here, how many nobody has either: `availability` is
    /// the connected peers' copies of each piece (`piece_availability`).
    pub fn pieces_without_a_source(&self, availability: &[u32]) -> anyhow::Result<u32> {
        self.with_chunk_tracker(|tracker| {
            let have = tracker.get_have_pieces().as_slice();
            let wanted = tracker.get_selected_pieces();
            let lone = availability.iter().enumerate().filter(|&(i, &copies)| {
                copies == 0 && wanted.get(i).is_some_and(|w| *w) && have.get(i).is_some_and(|h| !*h)
            });
            u32::try_from(lone.count()).unwrap_or(u32::MAX)
        })
    }

    /// Pause the torrent if it's live.
    pub(crate) fn pause(&self) -> anyhow::Result<()> {
        let mut g = self.locked.write();
        match &g.state {
            ManagedTorrentState::Live(live) => {
                let paused = live.pause()?;
                g.state = ManagedTorrentState::Paused(paused);
                g.paused = true;
                self.state_change_notify.notify_waiters();
                Ok(())
            }
            ManagedTorrentState::Initializing(init) => {
                let init = init.clone();
                g.paused = true;
                init.request_pause();
                self.state_change_notify.notify_waiters();
                Ok(())
            }
            ManagedTorrentState::Paused(_) => {
                bail!("torrent is already paused");
            }
            ManagedTorrentState::Error(_) => {
                bail!("can't pause torrent in error state")
            }
            ManagedTorrentState::None => bail!("bug: torrent is in empty state"),
        }
    }

    /// Get stats.
    pub fn stats(&self) -> TorrentStats {
        use stats::TorrentStatsState as S;
        let mut resp = TorrentStats {
            total_bytes: self
                .metadata
                .load()
                .as_ref()
                .map(|r| r.info.lengths().total_length())
                .unwrap_or_default(),
            file_progress: Vec::new(),
            state: S::Error,
            error: None,
            progress_bytes: 0,
            uploaded_bytes: 0,
            finished: false,
            live: None,
        };

        {
            let g = self.locked.read();
            match &g.state {
                ManagedTorrentState::Initializing(i) => {
                    resp.state = S::Initializing { paused: g.paused };
                    resp.progress_bytes = i.checked_bytes.load(Ordering::Relaxed);
                }
                ManagedTorrentState::Paused(p) => {
                    resp.state = S::Paused;
                    let hns = p.hns();
                    resp.total_bytes = hns.total();
                    resp.progress_bytes = hns.progress();
                    resp.finished = hns.finished();
                    resp.file_progress = p.chunk_tracker.per_file_have_bytes().to_owned();
                }
                ManagedTorrentState::Live(l) => {
                    resp.state = S::Live;
                    let live_stats = LiveStats::from(l.as_ref());
                    let hns = l.get_hns().unwrap_or_default();
                    resp.total_bytes = hns.total();
                    resp.progress_bytes = hns.progress();
                    resp.finished = hns.finished();
                    resp.uploaded_bytes = l.get_uploaded_bytes();
                    resp.file_progress = l
                        .lock_read("file_progress")
                        .get_chunks()
                        .ok()
                        .map(|c| c.per_file_have_bytes().to_owned())
                        .unwrap_or_default();
                    resp.live = Some(live_stats);
                }
                ManagedTorrentState::Error(e) => {
                    resp.state = S::Error;
                    // BoltTorrent: the whole chain in one line. `{e:?}` puts the cause ("(os error
                    // 112)") on later lines, and the engine keeps only the first.
                    resp.error = Some(format!("{e:#}"))
                }
                ManagedTorrentState::None => {
                    resp.state = S::Error;
                    resp.error = Some("bug: torrent in broken \"None\" state".to_string());
                }
            }
        }

        resp
    }

    #[inline(never)]
    pub fn wait_until_initialized(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        async move {
            // TODO: rewrite, this polling is horrible
            loop {
                let done = self.with_state(|s| match s {
                    ManagedTorrentState::Initializing(_) => Ok(false),
                    ManagedTorrentState::Error(e) => bail!("{:?}", e),
                    ManagedTorrentState::None => bail!("bug: torrent state is None"),
                    _ => Ok(true),
                })?;
                if done {
                    return Ok(());
                }
                let _ = timeout(
                    Duration::from_millis(100),
                    self.state_change_notify.notified(),
                )
                .await;
            }
        }
        .boxed()
    }

    #[inline(never)]
    pub fn wait_until_completed(&self) -> BoxFuture<'_, anyhow::Result<()>> {
        async move {
            // TODO: rewrite, this polling is horrible
            let live = loop {
                let live = self.with_state(|s| match s {
                    ManagedTorrentState::Initializing(_) | ManagedTorrentState::Paused(_) => {
                        Ok(None)
                    }
                    ManagedTorrentState::Live(l) => Ok(Some(l.clone())),
                    ManagedTorrentState::Error(e) => bail!("{:?}", e),
                    ManagedTorrentState::None => bail!("bug: torrent state is None"),
                })?;
                if let Some(live) = live {
                    break live;
                }
                let _ = timeout(Duration::from_secs(1), self.state_change_notify.notified()).await;
            };

            live.wait_until_completed().await;
            Ok(())
        }
        .boxed()
    }

    // Returns true if needed to unpause torrent.
    // This is just implementation detail - it's easier to pause/unpause than to tinker with internals.
    pub(crate) fn update_only_files(&self, only_files: &HashSet<usize>) -> anyhow::Result<()> {
        let metadata = self.metadata.load();
        let metadata = metadata.as_ref().context("torrent is not resolved")?;
        let file_count = metadata.file_infos.len();
        for f in only_files.iter().copied() {
            if f >= file_count {
                anyhow::bail!("only_files contains invalid value {f}")
            }
        }

        // if live, need to update chunk tracker
        // - if already finished: need to pause, then unpause (to reopen files etc)
        // if paused, need to update chunk tracker

        let mut g = self.locked.write();
        let added = newly_chosen(g.only_files.as_deref(), only_files);
        match &mut g.state {
            // The initializer applies the current selection before entering Paused or Live.
            ManagedTorrentState::Initializing(_) => {}
            ManagedTorrentState::Error(_) => {}
            ManagedTorrentState::None => {}
            ManagedTorrentState::Paused(p) => {
                p.update_only_files(only_files, &added)?;
            }
            ManagedTorrentState::Live(l) => {
                l.update_only_files(only_files, &added)?;
            }
        };

        g.only_files = Some(only_files.iter().copied().collect());
        Ok(())
    }
}

/// The files of `now` that were not chosen before (None: every file was).
fn newly_chosen(before: Option<&[usize]>, now: &HashSet<usize>) -> Vec<usize> {
    match before {
        None => Vec::new(),
        Some(before) => now.iter().copied().filter(|f| !before.contains(f)).collect(),
    }
}

pub type ManagedTorrentHandle = Arc<ManagedTorrent>;

fn spawn_fatal_errors_receiver(
    state: &Arc<ManagedTorrent>,
    rx: tokio::sync::oneshot::Receiver<anyhow::Error>,
    token: CancellationToken,
) {
    let span = state.shared.span.clone();
    let id = state.shared.id;
    let info_hash = state.shared.info_hash;
    let state = Arc::downgrade(state);
    spawn_with_cancel::<&'static str>(
        debug_span!(parent: span, "fatal_errors_receiver"),
        "fatal_errors_receiver",
        token,
        async move {
            let e = match rx.await {
                Ok(e) => e,
                Err(_) => return Ok(()),
            };
            if let Some(state) = state.upgrade() {
                state.stop_with_error(e);
            } else {
                warn!(
                    ?id,
                    ?info_hash,
                    "tried to stop the torrent with error, but couldn't upgrade the arc"
                );
            }
            Ok(())
        },
    );
}

fn spawn_peer_adder(live: &Arc<TorrentStateLive>, mut peer_rx: PeerStream) {
    live.spawn(
        debug_span!(parent: live.torrent().span.clone(), "external_peer_adder"),
        format!("[{}]external_peer_adder", live.shared.id),
        {
            let live = live.clone();
            async move {
                let live = {
                    let weak = Arc::downgrade(&live);
                    drop(live);
                    weak
                };

                loop {
                    match timeout(Duration::from_secs(5), peer_rx.next()).await {
                        Ok(Some(peer)) => {
                            trace!(?peer, "received peer");
                            let live = match live.upgrade() {
                                Some(live) => live,
                                None => return Ok(()),
                            };
                            live.add_peer_if_not_seen(peer)?;
                        }
                        Ok(None) => {
                            debug!("peer_rx closed, closing peer adder");
                            return Ok(());
                        }
                        // If timeout, check if the torrent is live.
                        Err(_) if live.strong_count() == 0 => {
                            debug!("timed out waiting for peers, torrent isn't live, closing peer adder");
                            return Ok(());
                        }
                        Err(_) => continue,
                    }
                }
            }
        },
    );
}
