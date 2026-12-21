// The main logic of rqbit is here - connecting to peers, reading and writing messages
// to them, tracking peer state etc.
//
// ## Architecture
// There are many tasks cooperating to download the torrent. Tasks communicate both with message passing
// and shared memory.
//
// ### Shared locked state
// Shared state is access by almost all actors through RwLocks.
//
// There's one source of truth (TorrentStateLocked) for which chunks we have, need, and what peers are we waiting them from.
//
// Peer states that are important to the outsiders (tasks other than manage_peer) are in a sharded hash-map (DashMap)
//
// ### Tasks (actors)
// Peer adder task:
// - spawns new peers as they become known. It pulls them from a queue. The queue is filled in by DHT and torrent trackers.
//   Also gets updated when peers are reconnecting after errors.
//
// Each peer has one main task "manage_peer". It's composed of 2 futures running as one task through tokio::select:
// - "manage_peer" - this talks to the peer over network and calls callbacks on PeerHandler. The callbacks are not async,
//   and are supposed to finish quickly (apart from writing to disk, which is accounted for as "spawn_blocking").
// - "peer_chunk_requester" - this continuously sends requests for chunks to the peer.
//   it may steal chunks/pieces from other peers.
//
// ## Peer lifecycle
// State transitions:
// - queued (initial state) -> connected
// - connected -> live
// - ANY STATE -> dead (on error)
// - ANY STATE -> not_needed (when we don't need to talk to the peer anymore)
//
// When the peer dies, it's rescheduled with exponential backoff.
//
// > NOTE: deadlock notice:
// > peers and stateLocked are behind 2 different locks.
// > if you lock them in different order, this may deadlock.
// >
// > so don't lock them both at the same time at all, or at the worst lock them in the
// > same order (peers one first, then the global one).

mod bad_senders;
pub mod peer;
pub mod peers;
pub mod stats;
mod superseed;
mod v2_hashes;
mod webseed;
mod i2p_pex;
pub(crate) mod choke;
mod upload_queue;

use std::{
    borrow::Cow,
    collections::HashSet,
    net::{IpAddr, SocketAddr},
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use buffers::{ByteBuf, ByteBufOwned};
use clone_to_owned::CloneToOwned;
use librqbit_core::{
    constants::CHUNK_SIZE,
    hash_id::Id20,
    lengths::{ChunkInfo, Lengths, ValidPieceIndex},
    spawn_utils::spawn_with_cancel,
    speed_estimator::SpeedEstimator,
    torrent_metainfo::ValidatedTorrentMetaV1Info,
};
use parking_lot::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use peer_binary_protocol::{
    Handshake, Message, Piece, Request,
    extended::{
        self, ExtendedMessage,
        handshake::ExtendedHandshake,
        ut_metadata::{UtMetadata, UtMetadataData},
        ut_pex::UtPex,
    },
};
use tokio::sync::{
    Notify, OwnedSemaphorePermit, Semaphore,
    mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, debug, debug_span, error, info, trace, warn};

use crate::{
    Error,
    chunk_tracker::{ChunkMarkingResult, ChunkTracker, HaveNeededSelected},
    file_ops::FileOps,
    peer_connection::{
        PeerConnection, PeerConnectionHandler, PeerConnectionOptions, WriterRequest,
    },
    piece_tracker::{
        AcquireRequest, AcquireResult, BlockNeed, PieceTracker, file_priority_order_for,
    },
    session::CheckedIncomingConnection,
    session_stats::SessionStats,
    stream_connect::ConnectionKind,
    torrent_state::{peer::Peer, utils::atomic_inc},
    type_aliases::{BF, FilePriorities, FileStorage, PeerHandle},
};

use self::{
    peer::{
        PeerRx, PeerState, PeerTx, RemoveInflightRequestResult,
        stats::{
            atomic::PeerCountersAtomic as AtomicPeerCounters,
            snapshot::{PeerStats, PeerStatsFilter, PeerStatsSnapshot},
        },
    },
    peers::PeerStates,
    stats::{atomic::AtomicStats, snapshot::StatsSnapshot},
};

use super::{
    ManagedTorrentShared, TorrentMetadata,
    paused::{TorrentStatePaused, size_chosen_files},
    streaming::TorrentStreams,
    utils::{TimedExistence, timeit},
};

fn make_piece_bitfield(lengths: &Lengths) -> BF {
    BF::from_boxed_slice(vec![0; lengths.piece_bitfield_bytes()].into_boxed_slice())
}

pub(crate) struct TorrentStateLocked {
    // Coordinates piece state: what chunks we have, need, and what pieces are in-flight.
    // If this is None, the torrent was paused, and this live state is useless, and needs to be dropped.
    pub(crate) pieces: Option<PieceTracker>,

    // The sorted file list in which order to download them.
    file_priorities: FilePriorities,

    // If this is None, then it was already used
    fatal_errors_tx: Option<tokio::sync::oneshot::Sender<anyhow::Error>>,

    unflushed_bitv_bytes: u64,
}

impl TorrentStateLocked {
    pub(crate) fn get_chunks(&self) -> crate::Result<&ChunkTracker> {
        self.pieces
            .as_ref()
            .map(|p| p.chunks())
            .ok_or(Error::ChunkTrackerEmpty)
    }

    pub(crate) fn get_pieces(&self) -> crate::Result<&PieceTracker> {
        self.pieces.as_ref().ok_or(Error::ChunkTrackerEmpty)
    }

    pub(crate) fn get_pieces_mut(&mut self) -> crate::Result<&mut PieceTracker> {
        self.pieces.as_mut().ok_or(Error::ChunkTrackerEmpty)
    }

    fn try_flush_bitv(&mut self, shared: &ManagedTorrentShared, flush_async: bool) {
        if self.unflushed_bitv_bytes == 0 {
            return;
        }
        trace!("trying to flush bitfield");
        if let Some(Err(e)) = self
            .pieces
            .as_mut()
            .map(|pt| pt.flush_have_pieces(flush_async))
        {
            warn!(id=?shared.id, info_hash = ?shared.info_hash, "error flushing bitfield: {e:#}");
        } else {
            trace!("flushed bitfield");
            self.unflushed_bitv_bytes = 0;
        }
    }
}

const FLUSH_BITV_EVERY_BYTES: u64 = 16 * 1024 * 1024;

pub enum AddIncomingPeerResult {
    Added,
    AlreadyActive,
    ConcurrencyLimitReached,
}

pub struct TorrentStateLive {
    peers: PeerStates,
    pub(crate) shared: Arc<ManagedTorrentShared>,
    metadata: Arc<TorrentMetadata>,
    _locked: RwLock<TorrentStateLocked>,

    pub(crate) files: FileStorage,

    per_piece_locks: Vec<RwLock<()>>,

    stats: AtomicStats,
    lengths: Lengths,

    // Limits how many active (occupying network resources) peers there are at a moment in time.
    peer_semaphore: Arc<Semaphore>,

    // The queue for peer manager to connect to them.
    peer_queue_tx: UnboundedSender<SocketAddr>,

    finished_notify: Notify,
    new_pieces_notify: Notify,

    down_speed_estimator: SpeedEstimator,
    up_speed_estimator: SpeedEstimator,
    cancellation_token: CancellationToken,

    session_stats: Arc<SessionStats>,

    pub(crate) streams: Arc<TorrentStreams>,
    have_broadcast_tx: tokio::sync::broadcast::Sender<ValidPieceIndex>,

    ratelimit_upload_tx: tokio::sync::mpsc::UnboundedSender<(
        tokio::sync::mpsc::UnboundedSender<WriterRequest>,
        upload_queue::QueuedUpload,
    )>,

    /// BoltTorrent: peers not connected to because "seeding outgoing connections" was off, queued
    /// again when it is turned back on.
    held_back_outgoing: Mutex<HashSet<SocketAddr>>,

    /// BoltTorrent: BEP 52 trees of the files, built when a peer first asks for hashes.
    piece_trees: v2_hashes::PieceTreeCache,

    /// BoltTorrent: since when written pieces could not be read back for their hash check, and
    /// how many ([`Self::check_written_piece`]). `None` while the checks work.
    unreadable_since: Mutex<Option<(Instant, u32)>>,

    /// BoltTorrent: who sent pieces that do not match their hashes.
    bad_senders: bad_senders::BadSenders,
}

/// BoltTorrent: pieces that cannot be read back are fetched again for at least this long and at
/// least this many times; then the torrent stops with an error.
const UNREADABLE_FOR: Duration = Duration::from_secs(60);
const UNREADABLE_PIECES: u32 = 5;

/// BoltTorrent: how long a peer that owes us blocks may stay silent (libtorrent's request
/// timeout). A seed that shares a slow line between many peers needs its time.
const SILENCE_OWING: Duration = Duration::from_secs(60);
/// BoltTorrent: how long any other peer may stay silent. Peers send a keep-alive every two
/// minutes at most (BEP 3), so one that missed it is gone.
const SILENCE_IDLE: Duration = Duration::from_secs(150);
/// BoltTorrent: the same when the torrent has no place left for new peers. Libtorrent sends a
/// keep-alive every minute.
const SILENCE_IDLE_FULL: Duration = Duration::from_secs(75);

/// How long a peer may stay silent now that nothing came for `waited`; `owes_since` is the age of
/// its oldest unanswered request.
fn silence_limit(waited: Duration, owes_since: Option<Duration>, full: bool) -> Duration {
    match owes_since {
        // A request made after a long silence gets its whole minute.
        Some(age) => waited.saturating_sub(age) + SILENCE_OWING,
        None if full => SILENCE_IDLE_FULL,
        None => SILENCE_IDLE,
    }
}

/// What a connected peer holds: a place under the torrent's cap and, when the session has
/// one, under the session's.
pub(crate) struct PeerPermit {
    _torrent: OwnedSemaphorePermit,
    _session: Option<OwnedSemaphorePermit>,
}

impl TorrentStateLive {
    fn max_request_window(&self) -> usize {
        self.shared
            .options
            .peer_max_request_window
            .unwrap_or(DEFAULT_PEER_REQUEST_WINDOW)
            .max(1)
    }

    pub(crate) fn new(
        mut paused: TorrentStatePaused,
        fatal_errors_tx: tokio::sync::oneshot::Sender<anyhow::Error>,
        cancellation_token: CancellationToken,
    ) -> anyhow::Result<Arc<Self>> {
        let (peer_queue_tx, peer_queue_rx) = unbounded_channel();
        let session = paused
            .shared
            .session
            .upgrade()
            .context("session is dead, cannot start torrent")?;
        let session_stats = session.stats.clone();
        let down_speed_estimator = SpeedEstimator::default();
        let up_speed_estimator = SpeedEstimator::default();

        let have_bytes = paused.chunk_tracker.get_hns().have_bytes;
        let lengths = *paused.chunk_tracker.get_lengths();

        let piece_order = paused.shared.piece_order();
        let file_priorities = file_priority_order_for(
            &paused.metadata.file_infos,
            &paused.shared.high_priority_files.read(),
            piece_order,
        );
        paused.chunk_tracker.set_piece_order(
            piece_order,
            &file_priorities,
            &paused.metadata.file_infos,
        );

        let (have_broadcast_tx, _) = tokio::sync::broadcast::channel(128);

        let (ratelimit_upload_tx, ratelimit_upload_rx) = tokio::sync::mpsc::unbounded_channel::<(
            tokio::sync::mpsc::UnboundedSender<WriterRequest>,
            upload_queue::QueuedUpload,
        )>();

        let state = Arc::new(TorrentStateLive {
            shared: paused.shared.clone(),
            metadata: paused.metadata.clone(),
            peers: PeerStates {
                session_stats: session_stats.peers.clone(),
                stats: Default::default(),
                states: Default::default(),
                live_outgoing_peers: Default::default(),
                no_room_since: Default::default(),
            },
            _locked: RwLock::new(TorrentStateLocked {
                pieces: Some(PieceTracker::new(paused.chunk_tracker)),
                file_priorities,
                fatal_errors_tx: Some(fatal_errors_tx),
                unflushed_bitv_bytes: 0,
            }),
            files: paused.files,
            stats: AtomicStats {
                have_bytes: AtomicU64::new(have_bytes),
                ..Default::default()
            },
            lengths,
            peer_semaphore: Arc::new(Semaphore::new(paused.shared.effective_peer_limit())),
            new_pieces_notify: Notify::new(),
            peer_queue_tx,
            finished_notify: Notify::new(),
            down_speed_estimator,
            up_speed_estimator,
            cancellation_token,
            have_broadcast_tx,
            session_stats,
            streams: paused.streams,
            per_piece_locks: (0..lengths.total_pieces())
                .map(|_| RwLock::new(()))
                .collect(),
            ratelimit_upload_tx,
            held_back_outgoing: Default::default(),
            piece_trees: Default::default(),
            unreadable_since: Default::default(),
            bad_senders: Default::default(),
        });

        state.spawn(
            debug_span!(parent: state.shared.span.clone(), "speed_estimator_updater"),
            format!("[{}]speed_estimator_updater", state.shared.id),
            {
                let state = Arc::downgrade(&state);
                async move {
                    loop {
                        let state = match state.upgrade() {
                            Some(state) => state,
                            None => return Ok(()),
                        };
                        let now = Instant::now();
                        let stats = state.stats_snapshot();
                        let fetched = stats.fetched_bytes;
                        let remaining = state
                            .lock_read("get_remaining_bytes")
                            .get_chunks()?
                            .get_remaining_bytes();
                        state
                            .down_speed_estimator
                            .add_snapshot(fetched, Some(remaining), now);
                        state
                            .up_speed_estimator
                            .add_snapshot(stats.uploaded_bytes, None, now);
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            },
        );

        state.spawn(
            debug_span!(parent: state.shared.span.clone(), "peer_adder"),
            format!("[{}]peer_adder", state.shared.id),
            state.clone().task_peer_adder(peer_queue_rx),
        );

        state.spawn(
            debug_span!(parent: state.shared.span.clone(), "upload_scheduler"),
            format!("[{}]upload_scheduler", state.shared.id),
            state.clone().task_upload_scheduler(ratelimit_upload_rx),
        );
        state.start_web_seeds();
        Ok(state)
    }

    #[track_caller]
    pub(crate) fn spawn(
        &self,
        span: tracing::Span,
        name: impl Into<Cow<'static, str>>,
        fut: impl std::future::Future<Output = crate::Result<()>> + Send + 'static,
    ) {
        spawn_with_cancel(span, name, self.cancellation_token.clone(), fut);
    }

    pub fn down_speed_estimator(&self) -> &SpeedEstimator {
        &self.down_speed_estimator
    }

    pub fn up_speed_estimator(&self) -> &SpeedEstimator {
        &self.up_speed_estimator
    }

    pub(crate) fn add_incoming_peer(
        self: &Arc<Self>,
        checked_peer: CheckedIncomingConnection,
    ) -> anyhow::Result<AddIncomingPeerResult> {
        use dashmap::mapref::entry::Entry;
        let (tx, rx) = unbounded_channel();
        let session_semaphore = self
            .shared
            .session
            .upgrade()
            .and_then(|s| s.peer_semaphore.clone());
        let permit = match (
            self.peer_semaphore.clone().try_acquire_owned(),
            session_semaphore.map(|s| s.try_acquire_owned()).transpose(),
        ) {
            (Ok(torrent), Ok(session)) => PeerPermit {
                _torrent: torrent,
                _session: session,
            },
            _ => {
                debug!("limit of live peers reached, dropping incoming peer");
                self.peers.with_peer(checked_peer.addr, |p| {
                    atomic_inc(&p.stats.counters.incoming_connections);
                });
                return Ok(AddIncomingPeerResult::ConcurrencyLimitReached);
            }
        };

        // BoltTorrent: the connected peers have their own limit, so this one is taken anyway.
        self.peers.make_room();
        let counters = match self.peers.states.entry(checked_peer.addr) {
            Entry::Occupied(mut occ) => {
                let peer = occ.get_mut();
                if let Err(e) = peer.incoming_connection(
                    checked_peer.handshake.peer_id,
                    tx.clone(),
                    &self.peers,
                    checked_peer.kind,
                ) {
                    match e {
                        peer::IncomingConnectionResult::AlreadyActive => {
                            debug!(
                                addr = %checked_peer.addr,
                                kind = %checked_peer.kind,
                                "peer already active, ignoring incoming connection"
                            );
                            return Ok(AddIncomingPeerResult::AlreadyActive);
                        }
                    }
                }
                peer.stats.counters.clone()
            }
            Entry::Vacant(vac) => {
                atomic_inc(&self.peers.stats.seen);
                let peer = Peer::new_live_for_incoming_connection(
                    *vac.key(),
                    checked_peer.handshake.peer_id,
                    tx.clone(),
                    &self.peers,
                    checked_peer.kind,
                );
                let counters = peer.stats.counters.clone();
                vac.insert(peer);
                counters
            }
        };
        atomic_inc(&counters.incoming_connections);

        self.spawn(
            debug_span!(
                parent: self.shared.span.clone(),
                "manage_incoming_peer",
                addr = %checked_peer.addr
            ),
            format!(
                "[{}][addr={}]manage_incoming_peer",
                self.shared.id, checked_peer.addr
            ),
            aframe!(
                self.clone()
                    .task_manage_incoming_peer(checked_peer, counters, tx, rx, permit)
            ),
        );
        Ok(AddIncomingPeerResult::Added)
    }

    async fn task_upload_scheduler(
        self: Arc<Self>,
        mut rx: tokio::sync::mpsc::UnboundedReceiver<(
            tokio::sync::mpsc::UnboundedSender<WriterRequest>,
            upload_queue::QueuedUpload,
        )>,
    ) -> crate::Result<()> {
        // BoltTorrent: the peers take turns (see upload_queue.rs), not first come first served.
        let mut queue = upload_queue::UploadQueue::default();
        loop {
            while let Ok((tx, ci)) = rx.try_recv() {
                queue.push(tx, ci);
            }
            if queue.is_empty() {
                let Some((tx, ci)) = rx.recv().await else {
                    return Ok(());
                };
                queue.push(tx, ci);
                continue;
            }
            let Some((tx, up)) = queue.pop() else {
                continue;
            };
            let upload_queue::QueuedUpload {
                chunk: ci,
                addr,
                epoch,
            } = up;
            if !self.upload_still_wanted(addr, epoch, &ci) {
                // We choked the peer since it asked, or it does not want the block any more: the
                // request is void. Its writer drops it (and counts it off the peer's waiting
                // requests) without spending the limit.
                let _ = tx.send(WriterRequest::ReadChunkRequest(ci, epoch));
                continue;
            }
            tokio::select! {
                _ = tx.closed() => {
                    continue;
                }
                res = self.shared.ratelimits.prepare_for_upload(NonZeroU32::new(ci.size).unwrap()) => {
                    res?;
                }
            };
            if let Some(session) = self.shared.session.upgrade() {
                tokio::select! {
                    _ = tx.closed() => {
                        continue;
                    }
                    res = session.ratelimits.prepare_for_upload(NonZeroU32::new(ci.size).unwrap()) => {
                        res?;
                    }
                }
                if session.peer_rules.count_overhead() {
                    // BoltTorrent: the piece message's header counts too.
                    crate::peer_rules::charge(
                        &self.shared.ratelimits,
                        Some(&session.ratelimits),
                        crate::peer_rules::PIECE_HEADER_BYTES,
                        true,
                    )
                    .await;
                }
            }
            let _ = tx.send(WriterRequest::ReadChunkRequest(ci, epoch));
        }
    }

    async fn task_manage_incoming_peer(
        self: Arc<Self>,
        checked_peer: CheckedIncomingConnection,
        counters: Arc<AtomicPeerCounters>,
        tx: PeerTx,
        rx: PeerRx,
        permit: PeerPermit,
    ) -> crate::Result<()> {
        let handler = PeerHandler {
            addr: checked_peer.addr,
            incoming: true,
            on_bitfield_notify: Default::default(),
            flow_control: Mutex::new(PeerFlowControl::new(self.max_request_window())),
            state: self.clone(),
            tx,
            counters,
            first_message_received: AtomicBool::new(false),
            cancel_token: self.cancellation_token.child_token(),
            client_name_and_version: self.shared.client_name_and_version().to_owned(),
            utp: AtomicBool::new(false),
            queued_uploads: AtomicUsize::new(0),
            pex_started: AtomicBool::new(false),
            i2p_pex_started: AtomicBool::new(false),
            bep52_queued: AtomicUsize::new(0),
            pex_taken_at: Mutex::new(None),
        };
        let _token_guard = handler.cancel_token.clone().drop_guard();
        let options = PeerConnectionOptions {
            connect_timeout: self.shared.options.peer_connect_timeout,
            read_write_timeout: self.shared.options.peer_read_write_timeout,
            ..Default::default()
        };
        let peer_connection = PeerConnection::new(
            checked_peer.addr,
            self.shared.info_hash,
            self.shared.peer_id,
            &handler,
            Some(options),
            self.shared.spawner.clone(),
            self.shared.connector.clone(),
        )
        .with_alt_info_hash(self.metadata.alt_info_hash());
        let requester = handler.task_peer_chunk_requester();

        let res = tokio::select! {
            r = requester => {r}
            r = peer_connection.manage_peer_incoming(
                rx,
                checked_peer,
                self.have_broadcast_tx.subscribe()
            ) => {r}
        };

        match res {
            // We disconnected the peer ourselves as we don't need it
            Ok(()) => {
                handler.on_peer_died(None)?;
            }
            Err(e) => {
                debug!("error managing peer: {:#}", e);
                handler.on_peer_died(Some(e))?;
            }
        };
        drop(permit);
        Ok(())
    }

    async fn task_manage_outgoing_peer(
        self: Arc<Self>,
        addr: SocketAddr,
        permit: PeerPermit,
    ) -> crate::Result<()> {
        let state = self;
        let (rx, tx) = state.peers.mark_peer_connecting(addr)?;
        let counters = state
            .peers
            .with_peer(addr, |p| p.stats.counters.clone())
            .ok_or(Error::BugPeerNotFound)?;

        let handler = PeerHandler {
            addr,
            incoming: false,
            on_bitfield_notify: Default::default(),
            flow_control: Mutex::new(PeerFlowControl::new(state.max_request_window())),
            state: state.clone(),
            tx,
            counters,
            first_message_received: AtomicBool::new(false),
            cancel_token: state.cancellation_token.child_token(),
            client_name_and_version: state.shared.client_name_and_version().to_owned(),
            utp: AtomicBool::new(false),
            queued_uploads: AtomicUsize::new(0),
            pex_started: AtomicBool::new(false),
            i2p_pex_started: AtomicBool::new(false),
            bep52_queued: AtomicUsize::new(0),
            pex_taken_at: Mutex::new(None),
        };
        let _token_guard = handler.cancel_token.clone().drop_guard();

        let options = PeerConnectionOptions {
            connect_timeout: state.shared.options.peer_connect_timeout,
            read_write_timeout: state.shared.options.peer_read_write_timeout,
            ..Default::default()
        };
        let peer_connection = PeerConnection::new(
            addr,
            state.shared.info_hash,
            state.shared.peer_id,
            &handler,
            Some(options),
            state.shared.spawner.clone(),
            state.shared.connector.clone(),
        );
        let requester = aframe!(
            handler
                .task_peer_chunk_requester()
                .instrument(debug_span!("chunk_requester"))
        );
        let conn_manager = aframe!(
            peer_connection
                .manage_peer_outgoing(rx, state.have_broadcast_tx.subscribe())
                .instrument(debug_span!("peer_connection"))
        );

        handler
            .counters
            .outgoing_connection_attempts
            .fetch_add(1, Ordering::Relaxed);
        let res = tokio::select! {
            r = requester => {r}
            r = conn_manager => {r}
        };

        match res {
            // We disconnected the peer ourselves as we don't need it
            Ok(()) => {
                handler.on_peer_died(None)?;
            }
            Err(e) => {
                debug!("error managing peer: {:#}", e);
                handler.on_peer_died(Some(e))?;
            }
        }
        drop(permit);
        Ok(())
    }

    async fn task_peer_adder(
        self: Arc<Self>,
        mut peer_queue_rx: UnboundedReceiver<SocketAddr>,
    ) -> crate::Result<()> {
        let state = self;
        loop {
            let addr = peer_queue_rx.recv().await.ok_or(Error::TorrentIsNotLive)?;
            if state.shared.options.disable_upload() && state.is_finished_and_no_active_streams() {
                debug!(?addr, "ignoring peer as we are finished");
                state.peers.mark_peer_not_needed(addr);
                continue;
            }

            let session = state
                .shared
                .session
                .upgrade()
                .ok_or(Error::SessionDestroyed)?;

            if session.ipv4_only && addr.is_ipv6() {
                debug!(?addr, "skipping ipv6 peer (ipv4_only=true)");
                state.peers.mark_peer_not_needed(addr);
                continue;
            }

            // BoltTorrent: I2P peers only for torrents that take them, IP peers only for those
            // that take those (`i2p::PeerNet`).
            if !session
                .peer_net_for(state.shared.trackers.read().iter())
                .allows(&addr)
            {
                debug!(
                    ?addr,
                    "skipping a peer of a network this torrent does not use"
                );
                state.peers.mark_peer_not_needed(addr);
                continue;
            }

            // BoltTorrent: "seeding outgoing connections" is off; such peers can still come in.
            if !session.peer_rules.seeding_outgoing() && state.is_finished_and_no_active_streams()
            {
                debug!(?addr, "not connecting out: the torrent is finished");
                state.peers.mark_peer_not_needed(addr);
                let mut held = state.held_back_outgoing.lock();
                if held.len() < peers::MAX_KNOWN_PEERS {
                    held.insert(addr);
                }
                continue;
            }

            if addr.port() == 0 {
                debug!(?addr, "skipping peer with port 0");
                state.peers.mark_peer_not_needed(addr);
                continue;
            }

            if session.is_blocked(addr.ip()) {
                session
                    .stats
                    .counters
                    .blocked_outgoing
                    .fetch_add(1, Ordering::Relaxed);
                debug!(?addr, "blocked outgoing connection (by the blacklist)");
                session.log_ban(addr.ip(), "not connecting to it");
                // Looked at again if it is named after the ban is lifted.
                state.peers.mark_peer_not_needed(addr);
                continue;
            }

            if session
                .allowlist
                .as_ref()
                .is_some_and(|l| !l.has(addr.ip()))
            {
                session
                    .stats
                    .counters
                    .blocked_outgoing
                    .fetch_add(1, Ordering::Relaxed);
                debug!(?addr, "blocked outgoing connection (by the allowlist)");
                state.peers.mark_peer_not_needed(addr);
                continue;
            }

            let session_semaphore = session.peer_semaphore.clone();
            drop(session);
            let torrent_permit = state.peer_semaphore.clone().acquire_owned().await?;
            let session_permit = match session_semaphore {
                Some(semaphore) => Some(semaphore.acquire_owned().await?),
                None => None,
            };
            let permit = PeerPermit {
                _torrent: torrent_permit,
                _session: session_permit,
            };
            state.spawn(
                debug_span!(parent: state.shared.span.clone(), "manage_peer", peer = ?addr),
                format!("[{}][addr={addr}]manage_peer", state.shared.id),
                aframe!(state.clone().task_manage_outgoing_peer(addr, permit)),
            );
        }
    }

    pub fn torrent(&self) -> &ManagedTorrentShared {
        &self.shared
    }

    pub fn info(&self) -> &ValidatedTorrentMetaV1Info<ByteBufOwned> {
        &self.metadata.info
    }
    pub fn info_hash(&self) -> Id20 {
        self.shared.info_hash
    }
    pub fn peer_id(&self) -> Id20 {
        self.shared.peer_id
    }
    pub(crate) fn file_ops(&self) -> FileOps<'_> {
        FileOps::new(&self.metadata.info, &*self.files, &self.metadata.file_infos)
    }

    pub(crate) fn lock_read(
        &self,
        reason: &'static str,
    ) -> TimedExistence<RwLockReadGuard<'_, TorrentStateLocked>> {
        TimedExistence::new(timeit(reason, || self._locked.read()), reason)
    }
    pub(crate) fn lock_write(
        &self,
        reason: &'static str,
    ) -> TimedExistence<RwLockWriteGuard<'_, TorrentStateLocked>> {
        TimedExistence::new(timeit(reason, || self._locked.write()), reason)
    }

    fn set_peer_live(&self, handle: PeerHandle, h: Handshake, connection_kind: ConnectionKind) {
        self.peers.with_peer_mut(handle, "set_peer_live", |p| {
            p.connecting_to_live(h.peer_id, &self.peers, connection_kind);
        });
    }

    pub fn get_uploaded_bytes(&self) -> u64 {
        self.stats.uploaded_bytes.load(Ordering::Relaxed)
    }
    pub fn get_downloaded_bytes(&self) -> u64 {
        self.stats
            .downloaded_and_checked_bytes
            .load(Ordering::Acquire)
    }

    pub fn get_approx_have_bytes(&self) -> u64 {
        self.stats.have_bytes.load(Ordering::Relaxed)
    }

    pub fn get_hns(&self) -> Option<HaveNeededSelected> {
        self.lock_read("get_hns")
            .get_chunks()
            .ok()
            .map(|c| *c.get_hns())
    }

    fn transmit_haves(&self, index: ValidPieceIndex) {
        let _ = self.have_broadcast_tx.send(index);
    }

    /// Queues a connection to `addr` unless the peer is already known and needs no call
    /// ([`peer::Peer::call_back`]). Returns whether it was queued.
    pub fn add_peer_if_not_seen(&self, addr: SocketAddr) -> crate::Result<bool> {
        if self.peers.add_if_not_seen(addr).is_none()
            && !self
                .peers
                .with_peer_mut(addr, "call_back", |p| {
                    p.call_back(&self.peers, || self.is_finished_and_no_active_streams())
                })
                .unwrap_or(false)
        {
            return Ok(false);
        }

        self.peer_queue_tx
            .send(addr)
            .ok()
            .ok_or(Error::TorrentIsNotLive)?;
        Ok(true)
    }

    pub fn stats_snapshot(&self) -> StatsSnapshot {
        use Ordering::*;
        let downloaded_bytes = self.stats.downloaded_and_checked_bytes.load(Relaxed);
        StatsSnapshot {
            downloaded_and_checked_bytes: downloaded_bytes,
            downloaded_and_checked_pieces: self.stats.downloaded_and_checked_pieces.load(Relaxed),
            fetched_bytes: self.stats.fetched_bytes.load(Relaxed),
            uploaded_bytes: self.stats.uploaded_bytes.load(Relaxed),
            total_piece_download_ms: self.stats.total_piece_download_ms.load(Relaxed),
            peer_stats: self.peers.stats(),
        }
    }

    pub fn per_peer_stats_snapshot(&self, filter: PeerStatsFilter) -> PeerStatsSnapshot {
        let total_pieces = self.lengths.total_pieces() as usize;
        // Our pieces, for each peer's relevance; the sources the session saw in its stream.
        let ours: Option<BF> = self
            .lock_read("per_peer_have")
            .get_chunks()
            .ok()
            .map(|c| c.get_have_pieces().as_slice().to_bitvec().into_boxed_bitslice());
        let session = self.shared.session.upgrade();
        let file_infos = &self.metadata.file_infos;
        let files_of = |pieces: &mut dyn Iterator<Item = u32>| -> Vec<usize> {
            crate::file_info::files_of_pieces(file_infos, pieces)
        };
        PeerStatsSnapshot {
            peers: self
                .peers
                .states
                .iter()
                .filter(|e| filter.state.matches(e.value().get_state()))
                .map(|e| {
                    let mut stats = PeerStats::from_peer(e.value(), total_pieces);
                    if let Some(s) = &session {
                        stats.sources |= s.peer_sources_of(self.shared.info_hash, *e.key());
                    }
                    if let Some(live) = e.value().get_live() {
                        if let (Some(ours), true) = (&ours, live.bitfield_known) {
                            stats.relevance = Some(peer::stats::snapshot::relevance(
                                &ours[..total_pieces.min(ours.len())],
                                &live.bitfield,
                            ));
                        }
                        let mut fetching = live.inflight_requests().map(|r| r.piece_index.get());
                        stats.files = files_of(&mut fetching);
                        if stats.files.is_empty() {
                            stats.files = files_of(&mut live.last_requested_piece.into_iter());
                        }
                    }
                    (e.key().to_string(), stats)
                })
                .collect(),
        }
    }

    /// How many connected peers have each piece (the pieces availability bar).
    pub fn piece_availability(&self) -> Vec<u32> {
        let total = self.lengths.total_pieces() as usize;
        let mut counts = vec![0u32; total];
        for entry in self.peers.states.iter() {
            let Some(live) = entry.value().get_live() else {
                continue;
            };
            if let Some(bits) = live.bitfield.get(..total) {
                for i in bits.iter_ones() {
                    counts[i] += 1;
                }
            }
        }
        counts
    }

    /// Adds to the session's statistics, while the session is there.
    pub(crate) fn on_session_counters(
        &self,
        f: impl FnOnce(&crate::session_stats::SessionCountersAtomic),
    ) {
        if let Some(session) = self.shared.session.upgrade() {
            f(&session.stats.counters);
        }
    }

    pub async fn wait_until_completed(&self) {
        if self.is_finished() {
            return;
        }
        self.finished_notify.notified().await;
    }

    pub fn pause(&self) -> anyhow::Result<TorrentStatePaused> {
        self.cancellation_token.cancel();

        let mut g = self.lock_write("pause");

        // It should be impossible to make a fatal error after pausing.
        g.fatal_errors_tx.take();
        g.try_flush_bitv(&self.shared, false);

        let piece_tracker = g
            .pieces
            .take()
            .context("bug: pausing already paused torrent")?;
        // into_chunks() will requeue any in-flight pieces
        let chunk_tracker = piece_tracker.into_chunks();
        *self.shared.last_hns.lock() = Some((*chunk_tracker.get_hns(), self.lengths.total_length()));

        Ok(TorrentStatePaused {
            shared: self.shared.clone(),
            metadata: self.metadata.clone(),
            files: self.files.take()?,
            chunk_tracker,
            streams: self.streams.clone(),
        })
    }

    fn on_fatal_error(&self, e: anyhow::Error) -> anyhow::Result<()> {
        let mut g = self.lock_write("fatal_error");
        let tx = g
            .fatal_errors_tx
            .take()
            .context("fatal_errors_tx already taken")?;
        let res = anyhow::anyhow!("fatal error: {:?}", e);
        if tx.send(e).is_err() {
            warn!(id=self.shared.id, info_hash=?self.shared.info_hash, "there's nowhere to send fatal error, receiver is dead");
        }
        Err(res)
    }

    pub(crate) fn update_only_files(
        &self,
        only_files: &HashSet<usize>,
        added: &[usize],
    ) -> anyhow::Result<()> {
        // Before their pieces are asked for.
        size_chosen_files(
            &self.shared,
            &self.metadata,
            &*self.files,
            added.iter().copied(),
        );
        let hns = self
            .lock_write("update_only_files")
            .get_pieces_mut()?
            .update_only_files(&self.metadata.file_infos, only_files)?;
        // With the state lock released. A dying peer holds its shard of the peer table
        // while it asks whether the torrent is finished (on_peer_died), so touching the
        // table under the state lock is the reverse order, and the two deadlock.
        if !hns.finished() {
            self.reconnect_all_not_needed_peers();
        }
        Ok(())
    }

    /// Rebuilds the file order of piece picking from the torrent's high-priority files.
    pub(crate) fn update_file_priorities(&self) {
        let piece_order = self.shared.piece_order();
        let order = file_priority_order_for(
            &self.metadata.file_infos,
            &self.shared.high_priority_files.read(),
            piece_order,
        );
        let mut g = self.lock_write("update_file_priorities");
        let g: &mut TorrentStateLocked = &mut g;
        g.file_priorities = order;
        if let Some(pieces) = g.pieces.as_mut() {
            pieces.set_piece_order(piece_order, &g.file_priorities, &self.metadata.file_infos);
        }
    }

    /// Moves the cap on connected peers from `old` to `new`. Room above the old cap is
    /// free at once; when the cap goes down, the surplus places are taken as connections
    /// close and kept, so no new connection is made until the peers fit the new cap.
    pub(crate) fn resize_peer_limit(&self, old: usize, new: usize) {
        if new > old {
            self.peer_semaphore.add_permits(new - old);
        } else if new < old {
            let surplus = u32::try_from(old - new).unwrap_or(u32::MAX);
            let semaphore = self.peer_semaphore.clone();
            self.spawn(
                debug_span!(parent: self.shared.span.clone(), "lower_peer_limit"),
                format!("[{}]lower_peer_limit", self.shared.id),
                async move {
                    if let Ok(permits) = semaphore.acquire_many_owned(surplus).await {
                        permits.forget();
                    }
                    Ok(())
                },
            );
        }
    }

    /// Disconnects the peers whose address is now refused. The peer adder and the listener
    /// do not let them back while the session refuses them.
    ///
    /// Only the disconnect is sent: the peer's task ends and `on_peer_died` releases the pieces
    /// it had in flight and sets its state. Marking it NotNeeded here first made
    /// `on_peer_died` skip the release, so those pieces stayed reserved for a gone peer.
    pub(crate) fn disconnect_peers_where(&self, refused: impl Fn(IpAddr) -> bool) {
        for pe in self.peers.states.iter() {
            if !refused(pe.key().ip()) {
                continue;
            }
            let tx = match pe.value().get_state() {
                PeerState::Live(l) => Some(l.tx.clone()),
                PeerState::Connecting(tx) => Some(tx.clone()),
                _ => None,
            };
            if let Some(tx) = tx {
                let _ = tx.send(WriterRequest::Disconnect(Ok(())));
            }
        }
    }

    // If we have all selected pieces but not necessarily all pieces.
    pub(crate) fn is_finished(&self) -> bool {
        self.get_hns().map(|h| h.finished()).unwrap_or_default()
    }

    fn has_active_streams_unfinished_files(&self, state: &TorrentStateLocked) -> bool {
        let chunks = match state.get_chunks() {
            Ok(c) => c,
            Err(_) => return false,
        };
        self.streams
            .streamed_file_ids()
            .any(|file_id| !chunks.is_file_finished(&self.metadata.file_infos[file_id]))
    }

    // We might have the torrent "finished" i.e. no selected files. But if someone is streaming files despite
    // them being selected, we aren't fully "finished".
    fn is_finished_and_no_active_streams(&self) -> bool {
        self.is_finished()
            && !self.has_active_streams_unfinished_files(
                &self.lock_read("is_finished_and_dont_need_peers"),
            )
    }

    fn on_piece_completed(&self, id: ValidPieceIndex) -> anyhow::Result<()> {
        if let Err(e) = self.files.on_piece_completed(id) {
            debug!(?id, "file storage errored in on_piece_completed(): {e:#}");
        }
        let mut g = self.lock_write("on_piece_completed");
        let locked = &mut **g;
        let pieces = locked.get_pieces_mut()?;

        // if we have all the pieces of the file, reopen it read only
        for (idx, file_info) in self
            .metadata
            .file_infos
            .iter()
            .enumerate()
            .skip_while(|(_, fi)| !fi.piece_range.contains(&id.get()))
            .take_while(|(_, fi)| fi.piece_range.contains(&id.get()))
        {
            let _remaining = pieces.update_file_have_on_piece_completed(id, idx, file_info);
        }

        self.streams
            .wake_streams_on_piece_completed(id, self.metadata.lengths());

        locked.unflushed_bitv_bytes += self.metadata.lengths().piece_length(id) as u64;
        if locked.unflushed_bitv_bytes >= FLUSH_BITV_EVERY_BYTES {
            locked.try_flush_bitv(&self.shared, true)
        }

        let chunks = locked.get_chunks()?;
        if chunks.is_finished() {
            if chunks.get_selected_pieces()[id.get_usize()] {
                locked.try_flush_bitv(&self.shared, false);
                info!(id=self.shared.id, info_hash=?self.shared.info_hash, "torrent finished downloading");
                // BoltTorrent: the trackers hear of it now, not at the next interval.
                self.shared.reannounce.notify_waiters();
            }
            self.finished_notify.notify_waiters();

            if !self.has_active_streams_unfinished_files(locked) {
                // prevent deadlocks.
                drop(g);
                // There is not point being connected to peers that have all the torrent, when
                // we don't need anything from them, and they don't need anything from us.
                self.disconnect_all_peers_that_have_full_torrent();
            }
        }
        Ok(())
    }

    /// BoltTorrent: checks the hash of a piece that was just written and is not in flight any
    /// more. If it cannot be read back (an antivirus or a backup holds the file for a moment),
    /// it is queued again: it is in no list by now, so nobody would ever fetch it. A file that
    /// stays unreadable stops the torrent, or it would download the same pieces for ever.
    fn check_written_piece(&self, piece: ValidPieceIndex) -> anyhow::Result<bool> {
        let e = match self.file_ops().check_piece(piece) {
            Ok(matches) => {
                *self.unreadable_since.lock() = None;
                return Ok(matches);
            }
            Err(e) => e.context(format!("error checking piece={piece}")),
        };
        self.lock_write("piece_not_checked")
            .get_pieces_mut()?
            .mark_piece_hash_failed(piece);
        self.new_pieces_notify.notify_waiters();
        let for_good = {
            let mut g = self.unreadable_since.lock();
            let (since, times) = g.get_or_insert((Instant::now(), 0));
            *times += 1;
            *times >= UNREADABLE_PIECES && since.elapsed() >= UNREADABLE_FOR
        };
        if for_good {
            error!(
                id = self.shared.id,
                info_hash = ?self.shared.info_hash,
                "FATAL: downloaded pieces cannot be read back: {e:#}"
            );
            self.on_fatal_error(e)?;
            bail!("downloaded pieces cannot be read back");
        }
        Err(e)
    }

    /// Records a downloaded piece whose hash matched and tells the peers about it.
    fn on_piece_verified(
        &self,
        index: ValidPieceIndex,
        download_time: Duration,
    ) -> anyhow::Result<()> {
        self.lock_write("mark_piece_downloaded")
            .get_pieces_mut()?
            .mark_piece_hash_ok(index);

        let piece_len = self.lengths.piece_length(index) as u64;
        self.stats
            .downloaded_and_checked_bytes
            // This counter is used to compute "is_finished", so using
            // stronger ordering.
            .fetch_add(piece_len, Ordering::Release);
        self.shared
            .traffic
            .disk
            .fetch_add(piece_len, Ordering::Relaxed);
        self.stats
            .downloaded_and_checked_pieces
            // This counter is used to compute "is_finished", so using
            // stronger ordering.
            .fetch_add(1, Ordering::Release);
        self.stats
            .have_bytes
            .fetch_add(piece_len, Ordering::Relaxed);
        #[allow(clippy::cast_possible_truncation)]
        self.stats
            .total_piece_download_ms
            .fetch_add(download_time.as_millis() as u64, Ordering::Relaxed);

        self.on_piece_completed(index)?;
        self.transmit_haves(index);
        Ok(())
    }

    /// Counts bytes received from the network for the speed and traffic totals.
    fn add_fetched_bytes(&self, len: u64) {
        self.stats.fetched_bytes.fetch_add(len, Ordering::Relaxed);
        self.shared.traffic.down.fetch_add(len, Ordering::Relaxed);
        self.session_stats
            .counters
            .fetched_bytes
            .fetch_add(len, Ordering::Relaxed);
    }

    fn disconnect_all_peers_that_have_full_torrent(&self) {
        for mut pe in self.peers.states.iter_mut() {
            if let PeerState::Live(l) = pe.value().get_state()
                && l.has_full_torrent(self.lengths.total_pieces() as usize)
            {
                let prev = pe.value_mut().set_not_needed(&self.peers);
                let _ = prev
                    .take_live_no_counters()
                    .unwrap()
                    .tx
                    .send(WriterRequest::Disconnect(Ok(())));
            }
        }
    }

    pub(crate) fn reconnect_all_not_needed_peers(&self) {
        // BoltTorrent: a peer that came in from another port than it listens on is a new entry
        // of the table, made after the walk (rqbit queued the address without one, and the
        // connection failed).
        let mut other_addresses = Vec::new();
        for mut p in self.peers.states.iter_mut() {
            match p.value_mut().reconnect_not_needed_peer(&self.peers) {
                Some(addr) if addr == *p.key() => {
                    if self.peer_queue_tx.send(addr).is_err() {
                        return;
                    }
                }
                Some(addr) => other_addresses.push(addr),
                None => {}
            }
        }
        for addr in other_addresses {
            if self.add_peer_if_not_seen(addr).is_err() {
                return;
            }
        }
    }

    /// BoltTorrent: "seeding outgoing connections" was turned back on: the peers not connected to
    /// while it was off are queued again (those that are still not needed for that reason).
    pub(crate) fn reconnect_held_back_peers(&self) {
        let held: Vec<SocketAddr> = self.held_back_outgoing.lock().drain().collect();
        for addr in held {
            let again = self.peers.with_peer_mut(addr, "reconnect_held_back", |p| {
                p.reconnect_not_needed_peer(&self.peers)
            });
            if let Some(Some(to)) = again
                && self.peer_queue_tx.send(to).is_err()
            {
                return;
            }
        }
    }

    async fn task_send_pex_to_peer(
        self: Arc<Self>,
        this_peer_addr: SocketAddr,
        tx: PeerTx,
    ) -> anyhow::Result<()> {
        // As per BEP 11 we should not send more than 50 peers at once
        // (here it also applies to fist message, should be OK as we anyhow really have more)
        const MAX_SENT_PEERS: usize = 50;
        // As per BEP 11 recommended interval is min 60 seconds
        const PEX_MESSAGE_INTERVAL: Duration = Duration::from_secs(60);

        let mut connected = Vec::with_capacity(MAX_SENT_PEERS);
        let mut dropped = Vec::with_capacity(MAX_SENT_PEERS);
        let mut peer_view_of_live_peers = HashSet::new();

        let peer_ip_non_local = match this_peer_addr.ip() {
            IpAddr::V4(a) => !a.is_loopback() && !a.is_private(),
            IpAddr::V6(a) => !a.is_loopback() && !a.is_unique_local(),
        };
        let other_ip_is_local = |addr: &IpAddr| match addr {
            IpAddr::V4(a) => a.is_loopback() || a.is_private(),
            IpAddr::V6(a) => a.is_loopback() || a.is_unicast_link_local() || a.is_unique_local(),
        };
        // The addresses of our own network mean nothing outside it.
        let filter = |addr: &SocketAddr| !(peer_ip_non_local && other_ip_is_local(&addr.ip()));

        // Wait 10 seconds before sending the first message to assure that peer will stay with us
        tokio::time::sleep(Duration::from_secs(10)).await;

        let mut interval = tokio::time::interval(PEX_MESSAGE_INTERVAL);

        loop {
            interval.tick().await;

            // This task should die with the cancellation token, but check defensively just in case.
            if tx.is_closed() {
                return Ok(());
            }

            {
                let live_peers = self.peers.live_outgoing_peers.read();
                connected.clear();
                dropped.clear();

                connected.extend(
                    live_peers
                        .difference(&peer_view_of_live_peers)
                        // BoltTorrent: I2P peers go only into I2P PEX.
                        .filter(|a| !crate::i2p::is_i2p_addr(a) && filter(a))
                        .take(MAX_SENT_PEERS)
                        .copied(),
                );
                dropped.extend(
                    peer_view_of_live_peers
                        .difference(&live_peers)
                        .take(MAX_SENT_PEERS)
                        .copied(),
                );
            }

            trace!(connected_len = connected.len(), dropped_len = dropped.len());

            // BEP 11 - Dont send closed if they are now in live
            // it's assured by mutual exclusion of two  above sets  if in sent_peers_live, it cannot be in addrs_live_to_sent,
            // and addrs_closed_to_sent are only filtered addresses from sent_peers_live

            if !connected.is_empty() || !dropped.is_empty() {
                let pex_msg = extended::ut_pex::UtPex::from_addrs(
                    connected.iter().copied(),
                    dropped.iter().copied(),
                );
                if tx.send(WriterRequest::UtPex(pex_msg)).is_err() {
                    return Ok(()); // Peer disconnected
                }

                for addr in &dropped {
                    peer_view_of_live_peers.remove(addr);
                }
                peer_view_of_live_peers.extend(connected.iter().copied());
            }
        }
    }
}

const DEFAULT_PEER_REQUEST_WINDOW: usize = 128;

struct PeerFlowControl {
    i_am_choked: bool,
    request_window: usize,
}

impl PeerFlowControl {
    fn new(max_request_window: usize) -> Self {
        Self {
            i_am_choked: true,
            request_window: max_request_window,
        }
    }
}

// All peer state that would never be used by other actors should pe put here.
// This state tracks a live peer.
struct PeerHandler {
    state: Arc<TorrentStateLive>,
    counters: Arc<AtomicPeerCounters>,
    // Semantically, we don't need a lock here, as this is only requested from
    // one future (requester + manage_peer).
    //
    // However as PeerConnectionHandler takes &self everywhere, we need shared mutability.
    // RefCell would do, but tokio is unhappy when we use it.
    flow_control: Mutex<PeerFlowControl>,

    // This is used to unpause chunk requester once the bitfield
    // is received.
    on_bitfield_notify: Notify,

    addr: SocketAddr,
    incoming: bool,
    tx: PeerTx,

    first_message_received: AtomicBool,

    cancel_token: CancellationToken,

    client_name_and_version: String,

    /// BoltTorrent: the connection is uTP (for "apply rate limit to µTP").
    utp: AtomicBool,
    /// BoltTorrent: blocks this peer requested that are not sent yet (for the request cap).
    queued_uploads: AtomicUsize,
    /// BoltTorrent: PEX to this peer is running (an extended handshake sent again by the peer
    /// does not start it twice).
    pex_started: AtomicBool,
    /// BoltTorrent: I2P PEX to this peer is running (same reason as `pex_started`).
    i2p_pex_started: AtomicBool,
    /// BoltTorrent: BEP 52 replies queued to this peer and not written yet (`v2_hashes`).
    bep52_queued: AtomicUsize,
    /// BoltTorrent: when a PEX message from this peer was last taken ([`Self::take_pex_message`]).
    pex_taken_at: Mutex<Option<Instant>>,
}

impl PeerConnectionHandler for &'_ PeerHandler {
    fn on_connected(&self, connection_time: Duration) {
        self.counters
            .outgoing_connections
            .fetch_add(1, Ordering::Relaxed);
        #[allow(clippy::cast_possible_truncation)]
        self.counters
            .total_time_connecting_ms
            .fetch_add(connection_time.as_millis() as u64, Ordering::Relaxed);
    }

    async fn on_received_message(&self, message: Message<'_>) -> anyhow::Result<()> {
        self.on_first_message(matches!(&message, Message::Bitfield(..)));

        match message {
            Message::Request(request) => {
                self.on_download_request(request)
                    .context("on_download_request")?;
            }
            Message::Bitfield(b) => self
                .on_bitfield(b.clone_to_owned(None))
                .context("on_bitfield")?,
            Message::Choke => self.on_i_am_choked(),
            Message::Unchoke => self.on_i_am_unchoked(),
            Message::Interested => self.on_peer_interested(),
            Message::Piece(piece) => self
                .on_received_piece(piece)
                .await
                .context("on_received_piece")?,
            Message::KeepAlive => {
                trace!("keepalive received");
            }
            Message::Have(h) => self.on_have(h),
            Message::NotInterested => {
                trace!("peer is not interested");
                self.state.peers.mark_peer_interested(self.addr, false);
                // Only the upload slots use it (see choke.rs).
                self.state.on_peer_interest(self.addr, false);
            }
            Message::Cancel(request) => self.on_cancel(&request),
            Message::Extended(ExtendedMessage::UtMetadata(UtMetadata::Request(
                metadata_piece_id,
            ))) => {
                if self.state.metadata.info.info().private {
                    warn!(
                        id = self.state.shared.id,
                        info_hash = ?self.state.shared.info_hash,
                        "received noncompliant ut_metadata message from {}, ignoring",
                        self.addr
                    );
                } else {
                    self.send_metadata_piece(metadata_piece_id)
                        .with_context(|| {
                            format!("error sending metadata piece {metadata_piece_id}")
                        })?;
                }
            }
            Message::HashRequest(req) => self.on_hash_request(req).await.context("on_hash_request")?,
            Message::Hashes(_) | Message::HashReject(_) => {
                trace!("BEP 52 hashes we did not ask for, ignoring")
            }
            Message::Extended(ExtendedMessage::UtPex(pex)) => {
                if self.state.metadata.info.info().private {
                    warn!(
                        id = self.state.shared.id,
                        info_hash = ?self.state.shared.info_hash,
                        "received noncompliant PEX message from {}, ignoring",
                        self.addr
                    );
                } else {
                    self.on_pex_message(pex);
                }
            }
            Message::Extended(ExtendedMessage::Dyn(crate::i2p::MY_EXTENDED_I2P_PEX, msg))
                if self.i2p_pex_on() =>
            {
                self.on_i2p_pex(&msg);
            }
            message => {
                warn!(
                    id = self.state.shared.id,
                    info_hash = ?self.state.shared.info_hash,
                    "received unsupported message {:?}, ignoring", message
                );
            }
        };
        Ok(())
    }

    fn serialize_bitfield_message_to_buf(&self, buf: &mut [u8]) -> anyhow::Result<usize> {
        let g = self.state.lock_read("serialize_bitfield_message_to_buf");
        let msg = Message::Bitfield(ByteBuf(g.get_chunks()?.get_have_pieces().as_bytes()));
        let len = msg.serialize(buf, &Default::default)?;
        trace!("sending: {:?}, length={}", &msg, len);
        Ok(len)
    }

    fn bitfield_len(&self) -> usize {
        self.state.lengths.piece_bitfield_bytes()
    }

    fn on_handshake(
        &self,
        handshake: Handshake,
        ckind: ConnectionKind,
        encrypted: bool,
    ) -> anyhow::Result<()> {
        self.state.set_peer_live(self.addr, handshake, ckind);
        self.utp
            .store(matches!(ckind, ConnectionKind::Utp), Ordering::Relaxed);
        // With upload slots a new peer starts choked; the choker lets it in.
        let choked = self
            .state
            .shared
            .session
            .upgrade()
            .is_some_and(|s| s.peer_rules.slots_limited());
        if choked {
            self.state
                .peers
                .with_live_mut(self.addr, "start choked", |live| live.am_choking = true);
        }
        if encrypted {
            self.counters
                .encrypted_connections
                .fetch_add(1, Ordering::Relaxed);
        }
        // An incoming peer is live before its handshake is answered, so set these here for
        // both directions. Before any message is read: the first one may already bring an
        // offer of super seeding.
        let superseed = self.state.super_seeding_active();
        self.state
            .peers
            .with_live_mut(self.addr, "on_handshake", |live| {
                live.encrypted = encrypted;
                live.superseed_hidden = superseed;
            });
        Ok(())
    }

    fn on_uploaded_bytes(&self, bytes: u32) {
        // Only this (the writer) takes from the count, so it cannot go below zero.
        if self.queued_uploads.load(Ordering::Relaxed) > 0 {
            self.queued_uploads.fetch_sub(1, Ordering::Relaxed);
        }
        self.counters
            .uploaded_bytes
            .fetch_add(bytes as u64, Ordering::Relaxed);
        self.state
            .stats
            .uploaded_bytes
            .fetch_add(bytes as u64, Ordering::Relaxed);
        self.state
            .shared
            .traffic
            .up
            .fetch_add(bytes as u64, Ordering::Relaxed);
        self.state
            .session_stats
            .counters
            .uploaded_bytes
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    fn read_chunk(&self, chunk: &ChunkInfo, buf: &mut [u8]) -> anyhow::Result<()> {
        self.state.file_ops().read_chunk(self.addr, chunk, buf)
    }

    fn on_extended_handshake(&self, hs: &ExtendedHandshake<ByteBuf>) -> anyhow::Result<()> {
        self.on_first_message(false);

        if let Some(client_name) = hs.v.as_ref().and_then(format_peer_client_name) {
            self.state
                .peers
                .with_live_mut(self.addr, "update peer client name", |live| {
                    live.client_name = Some(client_name);
                });
        }

        if let Some(reqq) = hs.reqq.and_then(|reqq| usize::try_from(reqq).ok())
            && reqq > 0
        {
            let request_window = reqq.min(self.state.max_request_window());
            let mut flow = self.lock_flow_control("update request window");
            if flow.request_window != request_window {
                debug!(
                    reqq,
                    request_window, "updated peer request window from extended handshake"
                );
                flow.request_window = request_window;
                self.notify_request_slots_changed();
            }
        }

        if let Some(id) = hs.m.i2p_pex.filter(|id| *id != 0)
            && self.i2p_pex_on()
            && !self.i2p_pex_started.swap(true, Ordering::Relaxed)
        {
            spawn_with_cancel(
                debug_span!(
                    parent: self.state.shared.span.clone(),
                    "sending_i2p_pex_to_peer",
                    peer = ?self.addr,
                ),
                format!(
                    "[{}][addr={}]sending_i2p_pex_to_peer",
                    self.state.shared.id, self.addr
                ),
                self.cancel_token.clone(),
                self.state
                    .clone()
                    .task_send_i2p_pex_to_peer(self.addr, self.tx.clone(), id),
            );
        }
        if !self.state.metadata.info.info().private
            && hs.m.ut_pex.is_some_and(|id| id != 0)
            && self.ut_pex_on()
            && !self.pex_started.swap(true, Ordering::Relaxed)
        {
            spawn_with_cancel(
                debug_span!(
                    parent: self.state.shared.span.clone(),
                    "sending_pex_to_peer",
                    peer = ?self.addr,
                ),
                format!(
                    "[{}][addr={}]sending_pex_to_peer",
                    self.state.shared.id, self.addr
                ),
                self.cancel_token.clone(),
                self.state
                    .clone()
                    .task_send_pex_to_peer(self.addr, self.tx.clone()),
            );
        }
        // Lets update outgoing Socket address for incoming connection
        // (BoltTorrent: not for an I2P peer, which is reached by its destination only).
        if self.incoming
            && !crate::i2p::is_i2p_addr(&self.addr)
            && let Some(port) = hs.port()
        {
            let peer_ip = hs.ip_addr().unwrap_or(self.addr.ip());
            let outgoing_addr = SocketAddr::new(peer_ip, port);
            self.state
                .peers
                .with_peer_mut(self.addr, "update outgoing addr", |peer| {
                    peer.outgoing_address = Some(outgoing_addr)
                });
        }

        Ok(())
    }

    fn should_send_bitfield(&self) -> bool {
        if self.state.torrent().options.disable_upload() {
            return false;
        }

        if self
            .state
            .peers
            .with_live(self.addr, |live| live.superseed_hidden)
            .unwrap_or(false)
        {
            // Super seeding: pieces are offered one by one instead.
            return false;
        }

        self.state.get_approx_have_bytes() > 0
    }

    fn should_transmit_have(&self, _id: ValidPieceIndex) -> bool {
        if self.state.shared.options.disable_upload() {
            return false;
        }
        // Every peer but a full seed hears about the piece, also one that seems to have it
        // (as libtorrent's default "redundant HAVE"): a peer that has sent no bitfield has
        // nothing yet, and a super seed (BEP 16) learns from it that its piece arrived. A
        // peer we super seed to hears only about the pieces offered to it.
        let (seed, superseeded) = self
            .state
            .peers
            .with_live(self.addr, |l| (l.seeder, l.superseed_hidden))
            .unwrap_or((true, true));
        !seed && !superseeded
    }

    fn update_my_extended_handshake(
        &self,
        handshake: &mut ExtendedHandshake<ByteBuf>,
    ) -> anyhow::Result<()> {
        if self.state.metadata.info.info().private || !self.ut_pex_on() {
            handshake.m.ut_pex = Some(0);
        }
        if self.i2p_pex_on() {
            handshake.m.i2p_pex = Some(crate::i2p::MY_EXTENDED_I2P_PEX);
        }
        let info_bytes = &self.state.metadata.info_bytes;
        if !info_bytes.is_empty()
            && let Ok(len) = info_bytes.len().try_into()
        {
            handshake.metadata_size = Some(len);
        }
        // The request cap, told to the peer (libtorrent's max_allowed_in_request_queue).
        if let Some(cap) = self.max_peer_requests() {
            handshake.reqq = Some(u32::try_from(cap).unwrap_or(u32::MAX));
        }

        Ok(())
    }

    fn client_name_and_version(&self) -> &str {
        &self.client_name_and_version
    }

    fn unchoke_at_start(&self) -> bool {
        !self.state.is_peer_choked(self.addr)
    }

    fn choked_by_us(&self) -> bool {
        self.state.is_peer_choked(self.addr)
    }

    fn silence_limit(&self, waited: Duration) -> Option<Duration> {
        let owes_since = self
            .state
            .peers
            .with_live(self.addr, |live| live.oldest_request_age())
            .flatten();
        let full = self.state.peer_semaphore.available_permits() == 0;
        Some(silence_limit(waited, owes_since, full))
    }

    fn upload_still_wanted(&self, epoch: u32, chunk: &ChunkInfo) -> bool {
        self.state.upload_still_wanted(self.addr, epoch, chunk)
    }

    fn on_bep52_reply_sent(&self) {
        PeerHandler::on_bep52_reply_sent(self)
    }

    fn on_upload_dropped(&self, chunk: &ChunkInfo) {
        self.state
            .peers
            .with_live_mut(self.addr, "cancelled_uploads", |live| {
                live.cancelled_uploads.remove(chunk)
            });
        // Only the writer takes from the count, so it cannot go below zero.
        if self.queued_uploads.load(Ordering::Relaxed) > 0 {
            self.queued_uploads.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl PeerHandler {
    fn on_peer_died(self, error: Option<crate::Error>) -> crate::Result<()> {
        let peers = &self.state.peers;
        let handle = self.addr;
        let mut pe = match peers.states.get_mut(&handle) {
            Some(peer) => TimedExistence::new(peer, "on_peer_died"),
            None => {
                warn!(
                    id = self.state.shared.id,
                    info_hash = ?self.state.shared.info_hash,
                    addr=?handle,
                    "bug: peer not found in table. Forgetting it forever"
                );
                return Ok(());
            }
        };
        let prev = pe.value_mut().take_state(peers);

        match prev {
            PeerState::Connecting(_) => {}
            PeerState::Live(live) => {
                let mut g = self.state.lock_write("mark_chunk_requests_canceled");

                // Release all pieces owned by this peer (fixes the bug where pieces
                // could be in both queue_pieces AND inflight_pieces after peer death)
                let released = g.get_pieces_mut()?.release_pieces_owned_by(self.addr);
                if released > 0 {
                    trace!(
                        "peer dead, released {} in-flight pieces back to queue",
                        released
                    );
                }

                // Also handle any active chunk-level inflight requests.
                let mut had_inflight = false;
                for req in live.inflight_requests() {
                    had_inflight = true;
                    trace!(
                        "peer dead, marking chunk request cancelled, index={}, chunk={}",
                        req.piece_index.get(),
                        req.chunk_index
                    );
                }

                if released > 0 || had_inflight {
                    self.state.new_pieces_notify.notify_waiters();
                }
            }
            PeerState::NotNeeded => {
                // Restore it as std::mem::take() replaced it above.
                pe.value_mut().set_state(PeerState::NotNeeded, peers);
                return Ok(());
            }
            s @ PeerState::Queued | s @ PeerState::Dead => {
                warn!(
                    id = self.state.shared.id,
                    info_hash = ?self.state.shared.info_hash,
                    addr = ?handle,
                    "bug: peer was in a wrong state {s:?}, ignoring it forever"
                );
                // Prevent deadlocks.
                drop(pe);
                self.state.peers.drop_peer(handle);
                return Ok(());
            }
        };

        let _error = match error {
            Some(e) => e,
            None => {
                trace!("peer died without errors, not re-queueing");
                pe.value_mut().set_state(PeerState::NotNeeded, peers);
                return Ok(());
            }
        };

        self.counters.errors.fetch_add(1, Ordering::Relaxed);

        if self.state.is_finished_and_no_active_streams() {
            debug!("torrent finished, not re-queueing");
            pe.value_mut().set_state(PeerState::NotNeeded, peers);
            return Ok(());
        }

        pe.value_mut().set_state(PeerState::Dead, peers);

        if self.incoming {
            // do not retry incoming peers
            debug!(
                peer = handle.to_string(),
                "incoming peer died, not re-queueing"
            );
            return Ok(());
        }

        let backoff = pe.value_mut().stats.backoff.next();

        // Prevent deadlocks.
        drop(pe);

        if let Some(dur) = backoff {
            if cfg!(feature = "_disable_reconnect_test") {
                return Ok(());
            }
            self.state
                .peers
                .with_peer_mut(handle, "retrying", |p| p.retrying = p.is_idle());
            self.state.clone().spawn(
                debug_span!(
                    parent: self.state.shared.span.clone(),
                    "wait_for_peer",
                    peer = ?handle,
                    duration = format!("{dur:?}")
                ),
                format!("[{}][addr={}]wait_for_peer", self.state.shared.id, handle),
                async move {
                    trace!("waiting to reconnect again");
                    tokio::time::sleep(dur).await;
                    trace!("finished waiting");
                    let should_requeue = self
                        .state
                        .peers
                        .with_peer_mut(handle, "dead_to_queued", |peer| {
                            match peer.get_state() {
                                PeerState::Dead => {
                                    peer.set_state(PeerState::Queued, &self.state.peers);
                                    true
                                }
                                // Peer reconnected (e.g. via incoming connection) while we were
                                // waiting. No need to queue - it's already connected or queued.
                                PeerState::Live(_)
                                | PeerState::Connecting(_)
                                | PeerState::Queued => {
                                    trace!(
                                        state = peer.get_state().name(),
                                        "peer is no longer dead, skipping requeue"
                                    );
                                    false
                                }
                                // Don't need this peer anymore.
                                PeerState::NotNeeded => false,
                            }
                        })
                        .unwrap_or(false);
                    if should_requeue {
                        self.state
                            .peer_queue_tx
                            .send(handle)
                            .ok()
                            .ok_or(Error::TorrentIsNotLive)?;
                    }
                    Ok::<_, Error>(())
                },
            );
        } else {
            debug!("dropping peer, backoff exhausted");
            self.state.peers.drop_peer(handle);
        };
        Ok(())
    }

    /// BoltTorrent: whether this peer should still ask for `chunk` of the piece it was given.
    fn block_need(&self, chunk: &ChunkInfo) -> crate::Result<BlockNeed> {
        let g = self.state.lock_read("block_need");
        Ok(g.get_pieces()?.block_need(self.addr, chunk))
    }

    /// Acquire a piece for this peer: try steal (10x) → reserve → steal (3x).
    ///
    /// Returns the piece index to download, or None if no pieces are available.
    fn acquire_next_piece(&self) -> crate::Result<Option<ValidPieceIndex>> {
        if self.is_choked() {
            debug!("we are choked, can't acquire piece");
            return Ok(None);
        }

        // Steal info to process after releasing the peer lock
        let mut steal_info: Option<(SocketAddr, ValidPieceIndex)> = None;

        let result = self
            .state
            .peers
            .with_live_mut(self.addr, "acquire_next_piece", |live| {
                let mut g = self.state.lock_write("acquire_next_piece");

                let bf = &live.bitfield;
                // Extract references to disjoint fields
                let TorrentStateLocked {
                    pieces,
                    file_priorities,
                    ..
                } = &mut **g;
                let pieces = pieces.as_mut().ok_or(Error::ChunkTrackerEmpty)?;
                let result = pieces.acquire_piece(AcquireRequest {
                    peer: self.addr,
                    peer_avg_time: self.counters.average_piece_download_time(),
                    priority_pieces: self.state.streams.iter_next_pieces(&self.state.lengths),
                    file_priorities,
                    file_infos: &self.state.metadata.file_infos,
                    peer_has_piece: |p| bf.get(p.get() as usize).map(|v| *v) == Some(true),
                    can_steal: |p| {
                        self.state.per_piece_locks[p.get_usize()]
                            .try_write()
                            .is_some()
                    },
                });

                match result {
                    AcquireResult::Reserved(piece) => {
                        trace!("reserved piece {}", piece);
                        Ok(Some(piece))
                    }
                    AcquireResult::Stolen { piece, from_peer } => {
                        debug!("stole piece {} from {}", piece, from_peer);
                        // Store steal info to process after releasing peer lock to avoid deadlock
                        steal_info = Some((from_peer, piece));
                        Ok(Some(piece))
                    }
                    AcquireResult::NoneAvailable => Ok(None),
                }
            })
            .transpose()
            .map(|r| r.flatten());

        // Process steal notification outside the peer lock to avoid deadlock
        if let Some((from_peer, piece)) = steal_info {
            self.state.peers.on_steal(from_peer, self.addr, piece);
        }

        result
    }

    fn on_download_request(&self, request: Request) -> anyhow::Result<()> {
        if self.state.torrent().options.disable_upload() {
            anyhow::bail!("upload disabled, but peer requested a piece")
        }

        let piece_index = match self.state.lengths.validate_piece_index(request.index) {
            Some(p) => p,
            None => {
                anyhow::bail!(
                    "received {:?}, but it is not a valid chunk request (piece index is invalid). Ignoring.",
                    request
                );
            }
        };

        let chunk_info = match self.state.lengths.chunk_info_from_received_data(
            piece_index,
            request.begin,
            request.length,
        ) {
            Some(d) => d,
            None => {
                anyhow::bail!(
                    "received {:?}, but it is not a valid chunk request (chunk data is invalid). Ignoring.",
                    request
                );
            }
        };

        if !self
            .state
            .lock_read("is_chunk_ready_to_upload")
            .get_chunks()?
            .is_chunk_ready_to_upload(&chunk_info)
        {
            anyhow::bail!(
                "got request for a chunk that is not ready to upload. chunk {:?}",
                chunk_info
            );
        }

        // BoltTorrent upload slots: a choked peer's requests are dropped (BEP 3). Without the
        // fast extension (BEP 6, not negotiated by this client) there is no reject message.
        let Some(epoch) = self.state.upload_epoch(self.addr) else {
            trace!("request from a choked peer, dropped");
            return Ok(());
        };
        // BoltTorrent: the cap on the requests one peer may have waiting with us.
        if let Some(cap) = self.max_peer_requests()
            && self.queued_uploads.load(Ordering::Relaxed) >= cap
        {
            trace!(cap, "too many requests waiting from this peer, dropped");
            return Ok(());
        }
        self.queued_uploads.fetch_add(1, Ordering::Relaxed);
        // Asked for again after a cancel.
        self.state
            .peers
            .with_live_mut(self.addr, "cancelled_uploads", |live| {
                live.cancelled_uploads.remove(&chunk_info)
            });

        if self.rate_unlimited() {
            // BoltTorrent: "apply rate limit to µTP / to peers on LAN" is off for this peer.
            self.tx
                .send(WriterRequest::ReadChunkRequest(chunk_info, epoch))
                .ok()
                .context("peer writer closed")?;
            return Ok(());
        }
        self.state
            .peers
            .with_live_mut(self.addr, "last_requested_piece", |l| {
                l.last_requested_piece = Some(request.index)
            });
        self.state.ratelimit_upload_tx.send((
            self.tx.clone(),
            upload_queue::QueuedUpload {
                chunk: chunk_info,
                addr: self.addr,
                epoch,
            },
        ))?;
        Ok(())
    }

    /// BoltTorrent: the peer does not want a block any more (it came from another peer). rqbit sent
    /// it all the same, which costs most under an upload limit.
    fn on_cancel(&self, request: &Request) {
        let chunk = self
            .state
            .lengths
            .validate_piece_index(request.index)
            .and_then(|piece| {
                self.state.lengths.chunk_info_from_received_data(
                    piece,
                    request.begin,
                    request.length,
                )
            });
        let waiting = self.queued_uploads.load(Ordering::Relaxed);
        self.state
            .peers
            .with_live_mut(self.addr, "cancelled_uploads", |live| {
                if waiting == 0 {
                    // All that it asked for is sent: nothing to cancel.
                    live.cancelled_uploads.clear();
                } else if let Some(chunk) = chunk
                    && live.cancelled_uploads.len() < waiting
                {
                    live.cancelled_uploads.insert(chunk);
                }
            });
    }

    /// BoltTorrent: the session's peer rules exempt this peer from the rate limits.
    fn rate_unlimited(&self) -> bool {
        self.state.shared.session.upgrade().is_some_and(|s| {
            s.peer_rules
                .unlimited(self.addr.ip(), self.utp.load(Ordering::Relaxed))
        })
    }

    /// BoltTorrent: the cap on the requests one peer may have waiting with us.
    fn max_peer_requests(&self) -> Option<usize> {
        self.state
            .shared
            .session
            .upgrade()
            .map(|s| s.peer_rules.max_peer_requests())
            .filter(|&n| n > 0)
    }

    fn on_first_message(&self, is_bitfield: bool) {
        if !self.first_message_received.swap(true, Ordering::Relaxed) && !is_bitfield {
            // A peer with no pieces can omit the bitfield. Keep it unallocated until HAVE.
            self.state
                .peers
                .with_live_mut(self.addr, "on_first_message", |live| {
                    live.bitfield_known = true;
                });
            self.on_bitfield_notify.notify_waiters();
            self.state.superseed_offer_next(self.addr);
        }
    }

    fn on_have(&self, have: u32) {
        self.state
            .peers
            .with_live_mut(self.addr, "on_have", |live| {
                // If bitfield wasn't allocated yet, let's do it. Some clients start empty so they never
                // send bitfields.
                if live.bitfield.is_empty() {
                    live.bitfield = make_piece_bitfield(&self.state.lengths);
                }
                match live.bitfield.get_mut(have as usize) {
                    Some(mut v) => *v = true,
                    None => {
                        warn!(
                            id = self.state.shared.id,
                            info_hash = ?self.state.shared.info_hash,
                            addr = ?self.addr,
                            "received have {} out of range",
                            have
                        );
                        return;
                    }
                };
                let total_pieces = self.state.lengths.total_pieces() as usize;
                trace!("updated bitfield with have={}", have);
                self.state.peers.update_seeder_flag(live, total_pieces);
                if live.seeder {
                    debug!("peer has full torrent");
                }
            });
        self.on_bitfield_notify.notify_waiters();
        self.state.superseed_on_have(self.addr, have);
    }

    fn on_bitfield(&self, bitfield: ByteBufOwned) -> anyhow::Result<()> {
        if bitfield.as_ref().len() != self.state.lengths.piece_bitfield_bytes() {
            anyhow::bail!(
                "dropping peer as its bitfield has unexpected size. Got {}, expected {}",
                bitfield.as_ref().len(),
                self.state.lengths.piece_bitfield_bytes(),
            );
        }
        let bf = BF::from_boxed_slice(bitfield.0.to_vec().into_boxed_slice());
        if let Some(true) = bf
            .get(..self.state.lengths.total_pieces() as usize)
            .map(|s| s.all())
        {
            debug!("peer has full torrent");
        }
        self.state
            .peers
            .update_bitfield(self.addr, bf, self.state.lengths.total_pieces() as usize);
        self.on_bitfield_notify.notify_waiters();
        self.state.superseed_offer_next(self.addr);
        Ok(())
    }

    async fn wait_for_any_notify(&self, notify: &Notify, check: impl Fn() -> bool) {
        loop {
            // To remove possibility of races, we first grab a token, then check
            // if we need it, and only if so, await.
            let notified = notify.notified();
            if check() {
                return;
            }
            notified.await;
        }
    }

    async fn wait_for_bitfield(&self) {
        self.wait_for_any_notify(&self.on_bitfield_notify, || {
            self.state
                .peers
                .with_live(self.addr, |live| !live.bitfield.is_empty())
                .unwrap_or_default()
        })
        .await;
    }

    async fn wait_for_request_slot(&self) {
        loop {
            let Some(notify) = self.request_slots_changed() else {
                return;
            };
            let notified = notify.notified();
            if self.can_send_request() {
                return;
            }
            notified.await;
        }
    }

    // The job of this is to request chunks and also to keep peer alive.
    // The moment this ends, the peer is disconnected.
    async fn task_peer_chunk_requester(&self) -> crate::Result<()> {
        let handle = self.addr;
        self.wait_for_bitfield().await;

        let mut update_interest = {
            let mut current = false;
            move |h: &PeerHandler, new_value: bool| -> crate::Result<()> {
                if new_value != current {
                    h.tx.send(if new_value {
                        WriterRequest::Message(Message::Interested)
                    } else {
                        WriterRequest::Message(Message::NotInterested)
                    })
                    .ok()
                    .ok_or(Error::PeerTaskDead)?;
                    current = new_value;
                    h.state
                        .peers
                        .with_live_mut(h.addr, "am_interested", |l| l.am_interested = new_value);
                }
                Ok(())
            }
        };

        loop {
            // If we have full torrent, we don't need to request more pieces.
            // However we might still need to seed them to the peer.
            if self.state.is_finished_and_no_active_streams() {
                update_interest(self, false)?;
                if self
                    .state
                    .peers
                    .is_peer_not_interested_and_has_full_torrent(
                        self.addr,
                        self.state.lengths.total_pieces() as usize,
                    )
                {
                    debug!("nothing left to do, neither of us is interested, disconnecting peer");
                    self.tx
                        .send(WriterRequest::Disconnect(Ok(())))
                        .ok()
                        .ok_or(Error::PeerTaskDead)?;
                    // wait until the receiver gets the message so that it doesn't finish with an error.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    return Ok(());
                } else {
                    // TODO: wait for a notification of interest, e.g. update of selected files or new streams or change
                    // in peer interest.
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            }

            update_interest(self, true)?;
            aframe!(self.wait_for_request_slot()).await;

            // Acquire a piece using the strategy: try steal (10x) → reserve → steal (3x).
            let new_piece_notify = self.state.new_pieces_notify.notified();
            // A HAVE from this peer can make a piece available too (a super seed tells
            // about its pieces only that way).
            let peer_has_more = self.on_bitfield_notify.notified();
            let next = match self.acquire_next_piece()? {
                Some(next) => next,
                None => {
                    debug!("no pieces to request");
                    tokio::select! {
                        _ = new_piece_notify => debug!("woken up, new pieces might be available"),
                        _ = peer_has_more => debug!("woken up, the peer has more pieces"),
                        // Half of default rw timeout not to race with it.
                        _ = tokio::time::sleep(Duration::from_secs(5)) => debug!("woken up by sleep timer"),
                    }
                    continue;
                }
            };

            for chunk in self.state.lengths.iter_chunk_infos(next) {
                aframe!(self.wait_for_request_slot()).await;

                // BoltTorrent: the piece may have gone to another peer while this one waited,
                // and a piece taken from a peer has some of its blocks already.
                match self.block_need(&chunk)? {
                    BlockNeed::Needed => {}
                    BlockNeed::Written => continue,
                    BlockNeed::NotOurs => break,
                }

                // BoltTorrent: a peer the rules exempt is not rate limited.
                let limited = !self.rate_unlimited();
                if limited {
                    self.state
                        .shared
                        .ratelimits
                        .prepare_for_download(NonZeroU32::new(chunk.size).unwrap())
                        .await?;
                }

                if limited && let Some(session) = self.state.torrent().session.upgrade() {
                    session
                        .ratelimits
                        .prepare_for_download(NonZeroU32::new(chunk.size).unwrap())
                        .await?;
                    if session.peer_rules.count_overhead() {
                        // The block's piece header comes in, our request goes out.
                        let torrent = &self.state.shared.ratelimits;
                        let s = Some(&session.ratelimits);
                        crate::peer_rules::charge(
                            torrent,
                            s,
                            crate::peer_rules::PIECE_HEADER_BYTES,
                            false,
                        )
                        .await;
                        crate::peer_rules::charge(
                            torrent,
                            s,
                            crate::peer_rules::REQUEST_BYTES,
                            true,
                        )
                        .await;
                    }
                }

                aframe!(self.wait_for_request_slot()).await;
                if self.block_need(&chunk)? == BlockNeed::NotOurs {
                    break;
                }

                match self
                    .state
                    .peers
                    .with_live_mut(handle, "add chunk request", |live| {
                        live.request_block(chunk)
                    }) {
                    Some(true) => {}
                    Some(false) => {
                        // This request was already in-flight for this peer for this chunk.
                        // This might happen in theory, but not very likely.
                        //
                        // Example:
                        // someone stole a piece from us, and then died, the piece became "needed" again, and we reserved it
                        // all before the piece request was processed by us.
                        warn!(
                            id = self.state.shared.id,
                            info_hash = ?self.state.shared.info_hash,
                            addr = ?self.addr,
                            "we already requested {:?} previously",
                            chunk
                        );
                        continue;
                    }
                    // peer died
                    None => return Ok(()),
                };
            }
        }
    }

    fn on_i_am_choked(&self) {
        self.lock_flow_control("i_am_choked = true").i_am_choked = true;
        self.set_peer_choking(true);
    }

    /// BoltTorrent: moves the requests the choke dropped, and opens the pieces of this peer to
    /// the others or closes them again.
    fn set_peer_choking(&self, choking: bool) {
        let holds_pieces = self
            .state
            .lock_write("peer_choking")
            .get_pieces_mut()
            .is_ok_and(|p| p.set_choking(self.addr, choking));
        self.state
            .peers
            .with_live_mut(self.addr, "peer_choking", |l| l.set_peer_choking(choking));
        if choking && holds_pieces {
            self.state.new_pieces_notify.notify_waiters();
        }
    }

    fn on_peer_interested(&self) {
        trace!("peer is interested");
        self.state.peers.mark_peer_interested(self.addr, true);
        self.state.on_peer_interest(self.addr, true);
        self.state.superseed_offer_next(self.addr);
    }

    fn on_i_am_unchoked(&self) {
        trace!("we are unchoked");
        self.lock_flow_control("i_am_choked = false").i_am_choked = false;
        self.set_peer_choking(false);
    }

    async fn on_received_piece(&self, piece: Piece<ByteBuf<'_>>) -> anyhow::Result<()> {
        let piece_index = self
            .state
            .lengths
            .validate_piece_index(piece.index)
            .with_context(|| format!("peer sent an invalid piece {}", piece.index))?;
        let chunk_info = match self.state.lengths.chunk_info_from_received_data(
            piece_index,
            piece.begin,
            piece.len().try_into().context("bug")?,
        ) {
            Some(i) => i,
            None => {
                anyhow::bail!("peer sent us an invalid piece {:?}", piece,);
            }
        };

        // Peer chunk/byte counters.
        self.counters
            .fetched_bytes
            .fetch_add(piece.len() as u64, Ordering::Relaxed);
        self.counters.fetched_chunks.fetch_add(1, Ordering::Relaxed);

        let should_process = self
            .state
            .peers
            .with_live_mut(self.addr, "inflight_requests.remove", |h| {
                match h.remove_inflight_request(&chunk_info) {
                    RemoveInflightRequestResult::Expected(waited) => {
                        self.state.on_session_counters(|c| {
                            c.request_latency_ms(u64::try_from(waited.as_millis()).unwrap_or(u64::MAX));
                            c.requests_answered(1);
                        });
                        Ok(true)
                    }
                    RemoveInflightRequestResult::LateCanceled => {
                        trace!(?piece, "peer sent us a chunk we did not ask for");
                        self.state
                            .on_session_counters(|c| c.wasted_bytes(piece.len() as u64));
                        Ok(false)
                    }
                    RemoveInflightRequestResult::Unexpected => anyhow::bail!(
                        "peer sent us a piece we did not ask. Inflight requests: {:?}. Got: {:?}",
                        h.inflight_requests_debug(),
                        piece,
                    ),
                }
            })
            .context("peer not found")??;

        if !should_process {
            return Ok(());
        }

        // This one is used to calculate download speed.
        self.state.add_fetched_bytes(piece.len() as u64);

        fn write_to_disk(
            state: &TorrentStateLive,
            addr: PeerHandle,
            counters: &AtomicPeerCounters,
            piece: &Piece<ByteBuf<'_>>,
            chunk_info: &ChunkInfo,
        ) -> anyhow::Result<()> {
            let index = piece.index;

            // If someone stole the piece by now, ignore it.
            // However if they didn't, don't let them steal it while we are writing.
            // So that by the time we are done writing AND if it was the last piece,
            // we can actually checksum etc.
            // Otherwise it might get into some weird state.
            let ppl_guard = {
                let g = state.lock_read("check_steal");

                let ppl = state
                    .per_piece_locks
                    .get(piece.index as usize)
                    .map(|l| l.read());

                match g.get_pieces()?.get_inflight(chunk_info.piece_index) {
                    Some(inflight) if inflight.peer == addr => {}
                    Some(inflight) => {
                        debug!(
                            "in-flight piece {} was stolen by {}, ignoring",
                            chunk_info.piece_index, inflight.peer
                        );
                        state.on_session_counters(|c| c.wasted_bytes(piece.len() as u64));
                        return Ok(());
                    }
                    None => {
                        debug!(
                            "in-flight piece {} not found. it was probably completed by someone else",
                            chunk_info.piece_index
                        );
                        state.on_session_counters(|c| c.wasted_bytes(piece.len() as u64));
                        return Ok(());
                    }
                };

                ppl
            };

            // While we hold per piece lock, noone can steal it.
            // So we can proceed writing knowing that the piece is ours now and will still be by the time
            // the write is finished.
            //

            if !cfg!(feature = "_disable_disk_write_net_benchmark") {
                match state.file_ops().write_chunk(addr, piece, chunk_info) {
                    Ok(()) => {}
                    Err(e) => {
                        error!(
                            id = state.shared.id,
                            info_hash = ?state.shared.info_hash,
                            "FATAL: error writing chunk to disk: {e:#}"
                        );
                        return state.on_fatal_error(e);
                    }
                };
            }

            let full_piece_download_time = {
                let mut g = state.lock_write("mark_chunk_downloaded");
                let chunk_marking_result = g.get_pieces_mut()?.mark_chunk_downloaded(piece);
                trace!(?piece, chunk_marking_result=?chunk_marking_result);

                match chunk_marking_result {
                    Some(ChunkMarkingResult::Completed) => {
                        trace!("piece={} done, will write and checksum", piece.index);
                        // Remove from inflight to prevent others from stealing it during hash check.
                        let pieces = g.get_pieces_mut()?;
                        let mixed = pieces.is_mixed(chunk_info.piece_index);
                        pieces
                            .take_inflight(chunk_info.piece_index)
                            .map(|time| (time, mixed))
                    }
                    Some(ChunkMarkingResult::PreviouslyCompleted) => {
                        // TODO: we might need to send cancellations here.
                        debug!("piece={} was done by someone else, ignoring", piece.index);
                        state.on_session_counters(|c| c.wasted_bytes(piece.len() as u64));
                        return Ok(());
                    }
                    Some(ChunkMarkingResult::NotCompleted) => None,
                    None => {
                        anyhow::bail!(
                            "bogus data received: {:?}, cannot map this to a chunk, dropping peer",
                            piece
                        );
                    }
                }
            };

            // We don't care about per piece lock anymore, as it's removed from inflight pieces.
            // It shouldn't impact perf anyway, but dropping just in case.
            drop(ppl_guard);

            let (full_piece_download_time, mixed) = match full_piece_download_time {
                Some(t) => t,
                None => return Ok(()),
            };

            match state.check_written_piece(chunk_info.piece_index)? {
                true => {
                    // Per-peer piece counters.
                    let piece_len = state.lengths.piece_length(chunk_info.piece_index) as u64;
                    counters.on_piece_completed(piece_len, full_piece_download_time);
                    state.peers.reset_peer_backoff(addr);
                    if !mixed {
                        state.bad_senders.good_piece(addr.ip());
                    }

                    trace!(piece = index, "successfully downloaded and verified");

                    state.on_piece_verified(chunk_info.piece_index, full_piece_download_time)?;
                }
                false => {
                    warn!(
                        id = state.shared.id,
                        info_hash = ?state.shared.info_hash,
                        ?addr,
                        mixed,
                        "checksum for piece={} did not validate", index
                    );
                    let piece_len = state.lengths.piece_length(chunk_info.piece_index) as u64;
                    state.on_session_counters(|c| c.wasted_bytes(piece_len));
                    state
                        .lock_write("mark_piece_broken")
                        .get_pieces_mut()?
                        .mark_piece_hash_failed(chunk_info.piece_index);
                    state.new_pieces_notify.notify_waiters();
                    if mixed {
                        // BoltTorrent: the bad block may be from the peer the piece was taken
                        // from. Whoever sent it will send a whole bad piece some day.
                        return Ok(());
                    }
                    let verified = state
                        .stats
                        .downloaded_and_checked_pieces
                        .load(Ordering::Relaxed);
                    if state.bad_senders.bad_piece(addr.ip(), verified)
                        && let Some(session) = state.shared.session.upgrade()
                    {
                        session.refuse_bad_sender(addr.ip());
                    }
                    anyhow::bail!("i am probably a bogus peer. dying.")
                }
            };
            Ok(())
        }

        self.state
            .shared
            .spawner
            .block_in_place_with_semaphore_sized(piece.len() as u64, || {
                write_to_disk(&self.state, self.addr, &self.counters, &piece, &chunk_info)
            })
            .await
            .with_context(|| format!("error processing received chunk {chunk_info:?}"))?;

        Ok(())
    }

    fn send_metadata_piece(&self, piece_id: u32) -> anyhow::Result<()> {
        let data = &self.state.metadata.info_bytes;
        let metadata_size = data.len();
        if metadata_size == 0 {
            anyhow::bail!("peer requested for info metadata but we don't have it")
        }
        let total_pieces: usize = (metadata_size as u64)
            .div_ceil(CHUNK_SIZE as u64)
            .try_into()?;

        if piece_id as usize >= total_pieces {
            bail!("piece out of bounds")
        }

        let offset = piece_id * CHUNK_SIZE;
        let end = (offset + CHUNK_SIZE).min(data.len().try_into()?);
        let total_size: u32 = data
            .len()
            .try_into()
            .context("can't send metadata: len doesn't fit into u32")?;
        let data = data.slice(offset as usize..end as usize);

        self.tx
            .send(WriterRequest::UtMetadata(UtMetadata::Data(
                UtMetadataData::from_bytes(piece_id, total_size, data.into()),
            )))
            .context("error sending UtMetadata: channel closed")?;
        Ok(())
    }

    /// BoltTorrent: whether a PEX message (of either kind: a peer uses one) may be taken from
    /// this peer now. They come once a minute (BEP 11); more than that is a flood.
    fn take_pex_message(&self) -> bool {
        let mut last = self.pex_taken_at.lock();
        let now = Instant::now();
        if last.is_some_and(|t| now.duration_since(t) < i2p_pex::MIN_INTERVAL) {
            debug!("PEX: a message too soon after the last one, ignored");
            return false;
        }
        *last = Some(now);
        true
    }

    fn on_pex_message(&self, msg: UtPex<ByteBuf<'_>>) {
        /// BEP 11: at most 50 in a message, here for each of IPv4 and IPv6.
        const MAX_TAKEN: usize = 100;
        if !self.take_pex_message() {
            return;
        }
        // The "dropped" ones are those the peer lost: no news for us.
        msg.added_peers()
            .take(MAX_TAKEN)
            .for_each(|peer| {
                self.state
                    .add_peer_if_not_seen(peer.addr)
                    .map_err(|error| {
                        warn!(
                            id = self.state.shared.id,
                            info_hash = ?self.state.shared.info_hash,
                            ?peer,
                            "failed to add peer: {error:#}"
                        );
                        error
                    })
                    .ok();
                self.state.peers.with_peer_mut(peer.addr, "pex_source", |p| {
                    p.sources |= peer::PEER_SOURCE_PEX;
                });
            });
    }

    fn is_choked(&self) -> bool {
        self.lock_flow_control("is_choked").i_am_choked
    }

    fn requested_inflight_count(&self) -> Option<usize> {
        self.state
            .peers
            .with_live(self.addr, |live| live.requested_inflight_count())
    }

    fn can_send_request(&self) -> bool {
        let (i_am_choked, request_window) = {
            let flow = self.lock_flow_control("can_send_request");
            (flow.i_am_choked, flow.request_window)
        };

        if i_am_choked {
            return false;
        }

        self.requested_inflight_count()
            .is_some_and(|requested| requested < request_window)
    }

    fn lock_flow_control(
        &self,
        reason: &'static str,
    ) -> TimedExistence<MutexGuard<'_, PeerFlowControl>> {
        TimedExistence::new(timeit(reason, || self.flow_control.lock()), reason)
    }

    fn request_slots_changed(&self) -> Option<Arc<Notify>> {
        self.state
            .peers
            .with_live(self.addr, |live| live.request_slots_changed())
    }

    fn notify_request_slots_changed(&self) {
        if let Some(notify) = self.request_slots_changed() {
            notify.notify_waiters();
        }
    }
}

fn format_peer_client_name(value: &ByteBuf<'_>) -> Option<String> {
    let client_name = String::from_utf8_lossy(value.as_ref()).trim().to_string();
    if client_name.is_empty() {
        return None;
    }

    Some(client_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Session, SessionOptions};

    #[tokio::test]
    async fn first_message_without_bitfield_makes_peer_progress_known() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("piece");
        std::fs::write(&file, b"piece").unwrap();
        let session = Session::new_with_opts(
            dir.path().to_owned(),
            SessionOptions {
                dht: None,
                disable_trackers: true,
                disable_local_service_discovery: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let (_, handle) = session
            .create_and_serve_torrent(&file, Default::default())
            .await
            .unwrap();
        let state = handle
            .live_wait_initializing(Duration::from_secs(5))
            .await
            .unwrap();
        let addr = "127.0.0.1:1234".parse().unwrap();
        let (tx, _rx) = unbounded_channel();
        state.peers.add_if_not_seen(addr).unwrap();
        let counters = state
            .peers
            .with_peer_mut(addr, "test", |peer| {
                assert!(
                    peer.incoming_connection(
                        Id20::default(),
                        tx.clone(),
                        &state.peers,
                        ConnectionKind::Tcp
                    )
                    .is_ok()
                );
                peer.stats.counters.clone()
            })
            .unwrap();
        let handler = &PeerHandler {
            addr,
            incoming: true,
            on_bitfield_notify: Default::default(),
            flow_control: Mutex::new(PeerFlowControl::new(state.max_request_window())),
            state: state.clone(),
            tx,
            counters,
            first_message_received: AtomicBool::new(false),
            cancel_token: state.cancellation_token.child_token(),
            client_name_and_version: String::new(),
            utp: AtomicBool::new(false),
            queued_uploads: AtomicUsize::new(0),
            pex_started: AtomicBool::new(false),
            i2p_pex_started: AtomicBool::new(false),
            bep52_queued: AtomicUsize::new(0),
            pex_taken_at: Mutex::new(None),
        };
        let addr = addr.to_string();
        let progress = || state.per_peer_stats_snapshot(Default::default()).peers[&addr].progress;

        assert_eq!(progress(), None);
        handler.on_received_message(Message::Choke).await.unwrap();
        assert_eq!(progress(), Some(0.0));
        handler.on_received_message(Message::Have(0)).await.unwrap();
        assert_eq!(progress(), Some(1.0));

        session.stop().await;
    }

    #[test]
    fn how_long_a_peer_may_stay_silent() {
        let s = Duration::from_secs;
        // Nothing to say: until a keep-alive is overdue, less when places are short.
        assert_eq!(silence_limit(s(0), None, false), s(150));
        assert_eq!(silence_limit(s(70), None, true), s(75));
        // It owes us blocks since the silence began.
        assert_eq!(silence_limit(s(5), Some(s(5)), false), s(60));
        assert_eq!(silence_limit(s(5), Some(s(30)), false), s(60));
        // Asked after 100 s of rightful silence: a minute from the request.
        assert_eq!(silence_limit(s(101), Some(s(1)), false), s(160));
        assert_eq!(silence_limit(s(130), Some(s(30)), true), s(160));
    }

    /// A peer refused by a new ban or blocklist is disconnected, and the piece it was
    /// downloading goes back to the queue for the other peers.
    #[tokio::test]
    async fn a_refused_peer_gives_back_the_pieces_it_had_in_flight() {
        let src = tempfile::tempdir().unwrap();
        let file = src.path().join("data.bin");
        std::fs::write(&file, vec![7u8; 256 * 1024]).unwrap();
        let created = crate::create_torrent(
            &file,
            crate::CreateTorrentOptions {
                piece_length: Some(16 * 1024),
                ..Default::default()
            },
            &crate::spawn_utils::BlockingSpawner::new(1),
        )
        .await
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let session = Session::new_with_opts(
            dir.path().to_owned(),
            SessionOptions {
                dht: None,
                disable_trackers: true,
                disable_local_service_discovery: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let handle = session
            .add_torrent(
                crate::AddTorrent::from_bytes(created.as_bytes().unwrap()),
                Some(crate::AddTorrentOptions {
                    overwrite: true,
                    ..Default::default()
                }),
            )
            .await
            .unwrap()
            .into_handle()
            .unwrap();
        let state = handle
            .live_wait_initializing(Duration::from_secs(5))
            .await
            .unwrap();
        assert!(!state.is_finished());

        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        let (tx, mut rx) = unbounded_channel();
        state.peers.add_if_not_seen(addr).unwrap();
        let counters = state
            .peers
            .with_peer_mut(addr, "test", |peer| {
                assert!(
                    peer.incoming_connection(
                        Id20::default(),
                        tx.clone(),
                        &state.peers,
                        ConnectionKind::Tcp
                    )
                    .is_ok()
                );
                peer.stats.counters.clone()
            })
            .unwrap();
        let handler = PeerHandler {
            addr,
            incoming: true,
            on_bitfield_notify: Default::default(),
            flow_control: Mutex::new(PeerFlowControl::new(state.max_request_window())),
            state: state.clone(),
            tx,
            counters,
            first_message_received: AtomicBool::new(false),
            cancel_token: state.cancellation_token.child_token(),
            client_name_and_version: String::new(),
            utp: AtomicBool::new(false),
            queued_uploads: AtomicUsize::new(0),
            pex_started: AtomicBool::new(false),
            i2p_pex_started: AtomicBool::new(false),
            bep52_queued: AtomicUsize::new(0),
            pex_taken_at: Mutex::new(None),
        };
        let piece = {
            let mut g = state.lock_write("test");
            let TorrentStateLocked {
                pieces,
                file_priorities,
                ..
            } = &mut **g;
            let result = pieces.as_mut().unwrap().acquire_piece(AcquireRequest {
                peer: addr,
                peer_avg_time: None,
                priority_pieces: std::iter::empty(),
                file_priorities,
                file_infos: &state.metadata.file_infos,
                peer_has_piece: |_| true,
                can_steal: |_| true,
            });
            match result {
                AcquireResult::Reserved(piece) => piece,
                _ => panic!("no piece was reserved for the peer"),
            }
        };

        state.disconnect_peers_where(|ip| ip.is_loopback());
        assert!(matches!(
            rx.try_recv(),
            Ok(WriterRequest::Disconnect(Ok(())))
        ));
        // What the peer's task does once its writer stops on that disconnect.
        handler.on_peer_died(Some(Error::Disconnect)).unwrap();
        assert!(
            !state
                .lock_read("test")
                .get_pieces()
                .unwrap()
                .is_inflight(piece),
            "the piece went back to the queue"
        );
        assert_eq!(
            state.peers.with_peer(addr, |p| p.get_state().name()),
            Some("dead"),
            "an incoming peer is not called back"
        );

        session.stop().await;
    }
}
