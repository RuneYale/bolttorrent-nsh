pub mod stats;

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, atomic::Ordering};
use std::time::{Duration, Instant};

use librqbit_core::hash_id::Id20;
use librqbit_core::lengths::{ChunkInfo, ValidPieceIndex};
use peer_binary_protocol::{Message, Request};

use tokio::sync::{
    Notify,
    mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
};
use tracing::debug;

use crate::peer_connection::WriterRequest;
use crate::stream_connect::ConnectionKind;
use crate::type_aliases::BF;

use super::PeerStates;

pub(crate) type InflightRequest = ChunkInfo;
pub(crate) type PeerRx = UnboundedReceiver<WriterRequest>;
pub(crate) type PeerTx = UnboundedSender<WriterRequest>;

#[derive(Debug)]
pub(crate) struct Peer {
    pub addr: SocketAddr,
    state: PeerState,
    pub stats: stats::atomic::PeerStats,
    pub outgoing_address: Option<SocketAddr>,
    /// Where we learned of this peer outside the session's peer stream (PEX); the stream's
    /// sources are kept by the session (`Session::peer_sources`). A mask of `PEER_SOURCE_*`.
    pub sources: u8,
    /// BoltTorrent: since when we neither talk to the peer nor plan to.
    idle_since: Option<Instant>,
    /// BoltTorrent: the peer had everything when we last talked to it.
    was_seed: bool,
    /// BoltTorrent: a broken connection to it is being retried after a pause.
    pub retrying: bool,
    /// BoltTorrent: how many times it was called back with nothing coming of it, and the bytes
    /// moved until the last of them ([`Self::call_back`]).
    call_backs: u32,
    moved_before: u64,
}

/// BoltTorrent: the least time before a peer that is named again is called back; it doubles each
/// time nothing comes of it, up to about an hour.
const CALL_BACK_AFTER: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 120 });

/// Where a peer came from, as a bit mask (qBittorrent's H, X, L flags and the tracker).
pub const PEER_SOURCE_TRACKER: u8 = 1;
pub const PEER_SOURCE_DHT: u8 = 2;
pub const PEER_SOURCE_PEX: u8 = 4;
pub const PEER_SOURCE_LSD: u8 = 8;

impl Peer {
    pub fn new_live_for_incoming_connection(
        addr: SocketAddr,
        peer_id: Id20,
        tx: PeerTx,
        counters: &PeerStates,
        connection_kind: ConnectionKind,
    ) -> Self {
        let live = LivePeerState::new(peer_id, tx, true, connection_kind);
        let state = PeerState::Live(Box::new(live));
        for counter in [&counters.session_stats, &counters.stats] {
            counter.inc(&state);
        }
        Self {
            addr,
            state,
            stats: Default::default(),
            outgoing_address: None,
            sources: 0,
            idle_since: None,
            was_seed: false,
            retrying: false,
            call_backs: 0,
            moved_before: 0,
        }
    }

    pub fn new_with_outgoing_address(addr: SocketAddr) -> Self {
        Self {
            addr,
            outgoing_address: Some(addr),
            stats: Default::default(),
            state: Default::default(),
            sources: 0,
            idle_since: None,
            was_seed: false,
            retrying: false,
            call_backs: 0,
            moved_before: 0,
        }
    }

    /// BoltTorrent: a tracker, the DHT or another peer names this peer again. Queues it, and
    /// returns true, if we let it go a while ago and it may want something from us, or has
    /// something for us. rqbit ignored every address it had seen before, so a finished torrent
    /// never came back to a peer whose connection broke once.
    pub(crate) fn call_back(
        &mut self,
        counters: &PeerStates,
        finished: impl FnOnce() -> bool,
    ) -> bool {
        if !self.is_idle() || self.retrying {
            return false;
        }
        let c = &self.stats.counters;
        let moved = c.uploaded_bytes.load(Ordering::Relaxed) + c.fetched_bytes.load(Ordering::Relaxed);
        if moved > self.moved_before {
            self.call_backs = 0;
        }
        let pause = CALL_BACK_AFTER * 2u32.pow(self.call_backs.min(5));
        if self.idle_since.is_some_and(|t| t.elapsed() < pause) || (self.was_seed && finished()) {
            return false;
        }
        self.call_backs += 1;
        self.moved_before = moved;
        self.outgoing_address = Some(self.addr);
        self.set_state(PeerState::Queued, counters);
        true
    }

    /// We neither talk to the peer nor are about to.
    pub(crate) fn is_idle(&self) -> bool {
        matches!(self.state, PeerState::Dead | PeerState::NotNeeded)
    }

    /// Which idle peers to forget first when there are too many: the least worth, then the ones
    /// idle for longest.
    pub(crate) fn worth(&self) -> Option<(u8, Instant)> {
        if !self.is_idle() {
            return None;
        }
        let connected = self.stats.counters.outgoing_connections.load(Ordering::Relaxed) > 0;
        let worth = match (connected, self.was_seed && matches!(self.state, PeerState::NotNeeded)) {
            // It never answered, or it came from a port nobody can connect to.
            (false, _) => 0,
            (true, true) => 1,
            (true, false) => 2,
        };
        Some((worth, self.idle_since?))
    }

    pub(crate) fn reconnect_not_needed_peer(
        &mut self,
        counters: &PeerStates,
    ) -> Option<SocketAddr> {
        if let PeerState::NotNeeded = self.get_state() {
            match self.outgoing_address {
                None => None,
                Some(socket_addr) if self.addr == socket_addr => {
                    self.set_state(PeerState::Queued, counters);
                    Some(socket_addr)
                }
                Some(socket_addr) => {
                    debug!(
                        peer = %self.addr,
                        outgoing_addr = %socket_addr,
                        "peer will by retried on different address",
                    );
                    Some(socket_addr)
                }
            }
        } else {
            None
        }
    }
}

#[derive(Debug, Default)]
pub(crate) enum PeerState {
    #[default]
    // Will be tried to be connected as soon as possible.
    Queued,
    Connecting(PeerTx),
    Live(Box<LivePeerState>),
    // There was an error, and it's waiting for exponential backoff.
    Dead,
    // We don't need to do anything with the peer any longer.
    // The peer has the full torrent, and we have the full torrent, so no need
    // to keep talking to it.
    NotNeeded,
}

impl std::fmt::Display for PeerState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.name())
    }
}

impl PeerState {
    pub fn name(&self) -> &'static str {
        match self {
            PeerState::Queued => "queued",
            PeerState::Connecting(_) => "connecting",
            PeerState::Live(_) => "live",
            PeerState::Dead => "dead",
            PeerState::NotNeeded => "not needed",
        }
    }

    pub fn take_live_no_counters(self) -> Option<LivePeerState> {
        match self {
            PeerState::Live(l) => Some(*l),
            _ => None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum IncomingConnectionResult {
    #[error("peer already active")]
    AlreadyActive,
}

impl Peer {
    pub fn get_state(&self) -> &PeerState {
        &self.state
    }

    pub fn take_state(&mut self, counters: &PeerStates) -> PeerState {
        self.set_state(Default::default(), counters)
    }

    pub fn destroy(self, counters: &PeerStates) {
        for counter in [&counters.session_stats, &counters.stats] {
            counter.dec(&self.state);
        }
        if let (Some(addr), PeerState::Live(..)) = (self.outgoing_address, &self.state) {
            counters.live_outgoing_peers.write().remove(&addr);
        }
    }

    pub fn set_state(&mut self, new: PeerState, counters: &PeerStates) -> PeerState {
        for counter in [&counters.session_stats, &counters.stats] {
            counter.incdec(&self.state, &new);
        }
        if let PeerState::Live(l) = &self.state {
            self.was_seed = l.seeder;
        }
        match &new {
            PeerState::Dead | PeerState::NotNeeded => self.idle_since = Some(Instant::now()),
            _ => self.retrying = false,
        }
        if let Some(addr) = self.outgoing_address {
            if matches!(&self.state, PeerState::Live(..)) {
                counters.live_outgoing_peers.write().remove(&addr);
            }
            if matches!(&new, PeerState::Live(..))
                && self
                    .stats
                    .counters
                    .outgoing_connections
                    .load(Ordering::Relaxed)
                    > 0
            {
                counters.live_outgoing_peers.write().insert(addr);
            }
        }

        std::mem::replace(&mut self.state, new)
    }

    pub fn get_live(&self) -> Option<&LivePeerState> {
        match &self.state {
            PeerState::Live(l) => Some(l),
            _ => None,
        }
    }

    pub fn get_live_mut(&mut self) -> Option<&mut LivePeerState> {
        match &mut self.state {
            PeerState::Live(l) => Some(l),
            _ => None,
        }
    }

    pub fn idle_to_connecting(&mut self, counters: &PeerStates) -> Option<(PeerRx, PeerTx)> {
        match &self.state {
            PeerState::Queued | PeerState::NotNeeded => {
                let (tx, rx) = unbounded_channel();
                let tx_2 = tx.clone();
                self.set_state(PeerState::Connecting(tx), counters);
                Some((rx, tx_2))
            }
            _ => None,
        }
    }

    pub fn incoming_connection(
        &mut self,
        peer_id: Id20,
        tx: PeerTx,
        counters: &PeerStates,
        connection_kind: ConnectionKind,
    ) -> Result<(), IncomingConnectionResult> {
        if matches!(&self.state, PeerState::Connecting(..) | PeerState::Live(..)) {
            return Err(IncomingConnectionResult::AlreadyActive);
        }
        match self.take_state(counters) {
            PeerState::Queued | PeerState::Dead | PeerState::NotNeeded => {
                self.set_state(
                    PeerState::Live(Box::new(LivePeerState::new(
                        peer_id,
                        tx,
                        true,
                        connection_kind,
                    ))),
                    counters,
                );
            }
            PeerState::Connecting(..) | PeerState::Live(..) => unreachable!(),
        }
        Ok(())
    }

    pub fn connecting_to_live(
        &mut self,
        peer_id: Id20,
        counters: &PeerStates,
        conn_kind: ConnectionKind,
    ) -> Option<&mut LivePeerState> {
        if let PeerState::Connecting(_) = &self.state {
            let tx = match self.take_state(counters) {
                PeerState::Connecting(tx) => tx,
                _ => unreachable!(),
            };
            self.set_state(
                PeerState::Live(Box::new(LivePeerState::new(peer_id, tx, false, conn_kind))),
                counters,
            );
            self.get_live_mut()
        } else {
            None
        }
    }

    pub fn set_not_needed(&mut self, counters: &PeerStates) -> PeerState {
        self.set_state(PeerState::NotNeeded, counters)
    }
}

#[derive(Debug)]
pub(crate) struct LivePeerState {
    #[allow(dead_code)]
    peer_id: Id20,

    pub client_name: Option<String>,

    pub peer_interested: bool,

    // This is used to track the pieces the peer has.
    pub bitfield: BF,
    pub bitfield_known: bool,

    // Whether the bitfield above covers the whole torrent, i.e. the peer is a seeder.
    // Cached so that the aggregate seeder counter can be maintained on transitions
    // instead of scanning every peer's bitfield on each stats call. Kept in sync
    // with the bitfield by PeerStates::update_seeder_flag.
    pub seeder: bool,

    // When the peer sends us data this is used to track if we asked for it; with the time the
    // request went out (the request latency of the statistics).
    inflight_requests: HashMap<InflightRequest, Instant>,

    // BoltTorrent: requests the peer dropped when it choked us (BEP 3). They take no place in the
    // request window and are sent again when it unchokes us.
    lost_requests: HashMap<InflightRequest, Instant>,

    // Bounded tolerance for chunks that arrive after we cancel requests.
    // This is intentionally approximate: we track a count instead of storing every
    // canceled chunk, so a peer is not disconnected for racing our cancel messages.
    late_cancelled_request_tolerance: u32,

    request_slots_changed: Arc<Notify>,

    // The main channel to send requests to peer.
    pub tx: PeerTx,

    pub connection_kind: ConnectionKind,

    /// The connection's payload is RC4-encrypted (MSE).
    pub encrypted: bool,

    /// Super seeding (BEP 16): this peer got no bitfield from us.
    pub superseed_hidden: bool,
    /// Super seeding: the piece we told this peer about and wait to see spread.
    pub superseed_offer: Option<ValidPieceIndex>,
    /// Super seeding: every piece we announced to this peer with HAVE.
    pub superseed_announced: HashSet<u32>,

    /// The peer connected to us.
    pub incoming: bool,
    /// We told the peer we are interested (we want pieces it has).
    pub am_interested: bool,
    /// The peer chokes us: it does not answer our requests now.
    pub peer_choking: bool,
    /// The piece the peer last asked us for.
    pub last_requested_piece: Option<u32>,
    /// BoltTorrent upload slots: we choke this peer (its requests are not served).
    pub am_choking: bool,
    /// BoltTorrent upload slots: the peer said "interested" and not "not interested" since.
    pub interested_msg: bool,
    /// BoltTorrent upload slots: how many times we choked this peer. A request is served only if
    /// no choke came between it and its turn (a choke discards outstanding requests, BEP 3).
    pub choke_epoch: u32,
    /// BoltTorrent: blocks the peer asked for and cancelled while they waited for their turn.
    pub cancelled_uploads: HashSet<ChunkInfo>,
}

impl LivePeerState {
    pub fn new(
        peer_id: Id20,
        tx: PeerTx,
        initial_interested: bool,
        connection_kind: ConnectionKind,
    ) -> Self {
        LivePeerState {
            peer_id,
            client_name: None,
            peer_interested: initial_interested,
            bitfield: BF::default(),
            bitfield_known: false,
            seeder: false,
            inflight_requests: Default::default(),
            lost_requests: Default::default(),
            late_cancelled_request_tolerance: 0,
            request_slots_changed: Default::default(),
            tx,
            connection_kind,
            encrypted: false,
            superseed_hidden: false,
            superseed_offer: None,
            superseed_announced: HashSet::new(),
            // An incoming peer is the one that starts as interested (see the callers).
            incoming: initial_interested,
            am_interested: false,
            peer_choking: true,
            last_requested_piece: None,
            am_choking: false,
            interested_msg: false,
            choke_epoch: 0,
            cancelled_uploads: HashSet::new(),
        }
    }

    pub fn has_full_torrent(&self, total_pieces: usize) -> bool {
        self.bitfield.get(0..total_pieces).is_some_and(|s| s.all())
    }

    pub fn pieces_have(&self, total_pieces: usize) -> Option<usize> {
        if !self.bitfield_known {
            return None;
        }
        if self.bitfield.is_empty() {
            return Some(0);
        }
        Some(self.bitfield.get(..total_pieces)?.count_ones())
    }

    pub fn request_slots_changed(&self) -> Arc<Notify> {
        self.request_slots_changed.clone()
    }

    pub fn requested_inflight_count(&self) -> usize {
        self.inflight_requests.len()
    }

    /// BoltTorrent: since when the oldest unanswered request waits.
    pub fn oldest_request_age(&self) -> Option<Duration> {
        self.inflight_requests.values().min().map(|t| t.elapsed())
    }

    /// Asks the peer for a block. If it choked us a moment ago, the request waits for the
    /// unchoke (BoltTorrent). Returns false if the block was requested already.
    pub fn request_block(&mut self, chunk: ChunkInfo) -> bool {
        if self.inflight_requests.contains_key(&chunk) || self.lost_requests.contains_key(&chunk) {
            return false;
        }
        if self.peer_choking {
            self.lost_requests.insert(chunk, Instant::now());
        } else {
            self.send_request(chunk);
        }
        true
    }

    fn send_request(&mut self, chunk: ChunkInfo) {
        self.inflight_requests.insert(chunk, Instant::now());
        let _ = self.tx.send(WriterRequest::Message(Message::Request(Request {
            index: chunk.piece_index.get(),
            begin: chunk.offset,
            length: chunk.size,
        })));
    }

    /// BoltTorrent: the peer choked or unchoked us. A choke drops the requests it has not
    /// answered; rqbit kept waiting for them, with the window full of requests nobody would
    /// answer and their pieces never finished.
    pub fn set_peer_choking(&mut self, choking: bool) {
        self.peer_choking = choking;
        if choking {
            self.lost_requests.extend(self.inflight_requests.drain());
        } else if !self.lost_requests.is_empty() {
            let mut again: Vec<ChunkInfo> = self.lost_requests.drain().map(|(c, _)| c).collect();
            again.sort_unstable_by_key(|c| c.absolute_index);
            // A peer that kept them after all answers twice.
            self.late_cancelled_request_tolerance += u32::try_from(again.len()).unwrap_or(0);
            for chunk in again {
                self.send_request(chunk);
            }
        }
        self.request_slots_changed.notify_waiters();
    }

    pub fn remove_inflight_request(&mut self, chunk: &ChunkInfo) -> RemoveInflightRequestResult {
        if let Some(sent) = self
            .inflight_requests
            .remove(chunk)
            .or_else(|| self.lost_requests.remove(chunk))
        {
            self.request_slots_changed.notify_waiters();
            return RemoveInflightRequestResult::Expected(sent.elapsed());
        }

        if self.late_cancelled_request_tolerance > 0 {
            // This may be any unexpected chunk, not necessarily the exact canceled
            // one, but the tolerance is bounded by cancels we sent.
            self.late_cancelled_request_tolerance -= 1;
            RemoveInflightRequestResult::LateCanceled
        } else {
            RemoveInflightRequestResult::Unexpected
        }
    }

    pub fn cancel_inflight_requests_for_piece(&mut self, piece: ValidPieceIndex) {
        let tx = &self.tx;
        let late_cancelled_request_tolerance = &mut self.late_cancelled_request_tolerance;
        let before = self.inflight_requests.len();
        self.inflight_requests.retain(|req, _| {
            if req.piece_index == piece {
                let _ = tx.send(WriterRequest::Message(Message::Cancel(Request {
                    index: piece.get(),
                    begin: req.offset,
                    length: req.size,
                })));
                *late_cancelled_request_tolerance += 1;
                false
            } else {
                true
            }
        });

        if self.inflight_requests.len() != before {
            self.request_slots_changed.notify_waiters();
        }

        let lost = self.lost_requests.len();
        self.lost_requests.retain(|req, _| req.piece_index != piece);
        // Their blocks may still be on the way.
        self.late_cancelled_request_tolerance +=
            u32::try_from(lost - self.lost_requests.len()).unwrap_or(0);
    }

    pub fn inflight_requests(&self) -> impl Iterator<Item = &InflightRequest> {
        self.inflight_requests.keys()
    }

    pub fn inflight_requests_debug(&self) -> Vec<&InflightRequest> {
        self.inflight_requests.keys().collect()
    }
}

pub(crate) enum RemoveInflightRequestResult {
    /// With how long the request waited for its answer.
    Expected(Duration),
    LateCanceled,
    Unexpected,
}

#[cfg(test)]
mod tests {
    use super::*;
    use librqbit_core::lengths::Lengths;

    /// The blocks the peer is asked for, from what was queued to it.
    fn requested(rx: &mut PeerRx) -> Vec<u32> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|m| match m {
                WriterRequest::Message(Message::Request(r)) => Some(r.index),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn requests_lost_to_a_choke_are_sent_again() {
        let lengths = Lengths::new(16384 * 8, 16384).unwrap();
        let chunk = |i: u32| {
            let p = lengths.validate_piece_index(i).unwrap();
            lengths.iter_chunk_infos(p).next().unwrap()
        };
        let (tx, mut rx) = unbounded_channel();
        let mut live = LivePeerState::new(Id20::new([0; 20]), tx, false, ConnectionKind::Tcp);
        live.set_peer_choking(false);
        for i in 0..5 {
            assert!(live.request_block(chunk(i)));
        }
        assert_eq!(requested(&mut rx), vec![0, 1, 2, 3, 4]);

        live.set_peer_choking(true);
        assert_eq!(live.requested_inflight_count(), 0, "the window is free");
        assert!(live.oldest_request_age().is_none());
        // A block that was on the way is taken.
        assert!(matches!(
            live.remove_inflight_request(&chunk(0)),
            RemoveInflightRequestResult::Expected(_)
        ));
        // Another peer took piece 1; its block may still come.
        live.cancel_inflight_requests_for_piece(chunk(1).piece_index);
        assert!(matches!(
            live.remove_inflight_request(&chunk(1)),
            RemoveInflightRequestResult::LateCanceled
        ));
        // A request made while the choke was on its way waits too.
        assert!(live.request_block(chunk(5)));
        assert!(!live.request_block(chunk(2)));
        assert!(requested(&mut rx).is_empty());

        live.set_peer_choking(false);
        assert_eq!(requested(&mut rx), vec![2, 3, 4, 5]);
        assert_eq!(live.requested_inflight_count(), 4);
        // Answered twice: once for the old request, once for the new one.
        assert!(matches!(
            live.remove_inflight_request(&chunk(2)),
            RemoveInflightRequestResult::Expected(_)
        ));
        assert!(matches!(
            live.remove_inflight_request(&chunk(2)),
            RemoveInflightRequestResult::LateCanceled
        ));
    }

    #[test]
    fn peer_piece_count_requires_a_bitfield_and_ignores_padding() {
        let (tx, _) = unbounded_channel();
        let mut live = LivePeerState::new(Id20::new([0; 20]), tx, false, ConnectionKind::Tcp);
        assert_eq!(live.pieces_have(10), None);

        live.bitfield = BF::from_boxed_slice(Box::new([0, 0]));
        assert_eq!(live.pieces_have(10), None);
        live.bitfield_known = true;
        assert_eq!(live.pieces_have(10), Some(0));
        live.bitfield = BF::from_boxed_slice(Box::new([0xff, 0xff]));
        assert_eq!(live.pieces_have(10), Some(10));
    }
}
