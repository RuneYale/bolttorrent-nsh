//! Coordinates piece download state by wrapping ChunkTracker with inflight piece tracking.
//!
//! This module provides the [`PieceTracker`] type which encapsulates the relationship between
//! queued pieces (in ChunkTracker) and in-flight pieces (being downloaded by a peer).
//!
//! The key invariant maintained is: a piece is in exactly one state at any time:
//! - HAVE (completed)
//! - QUEUED (available to download)
//! - IN_FLIGHT (currently being downloaded)
//! - NOT_NEEDED (not selected for download)

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, Instant},
};

use buffers::ByteBuf;
use librqbit_core::lengths::{ChunkInfo, ValidPieceIndex};
use peer_binary_protocol::Piece;

use crate::{
    chunk_tracker::{ChunkMarkingResult, ChunkTracker},
    file_info::{FileInfo, PieceOrder},
    type_aliases::{FileInfos, FilePriorities, PeerHandle},
};

/// The order in which files are looked at when a peer is given a queued piece: the
/// high-priority files first, then the others, each group by file name (many torrents list
/// their files in no particular order). Pieces a stream waits for are picked before either.
#[cfg(test)]
pub(crate) fn file_priority_order(file_infos: &FileInfos, high: &[usize]) -> FilePriorities {
    file_priority_order_for(file_infos, high, PieceOrder::default())
}

/// `file_priority_order`, except that a sequential download takes the files in the torrent's
/// own order (still high-priority files first).
pub(crate) fn file_priority_order_for(
    file_infos: &FileInfos,
    high: &[usize],
    piece_order: PieceOrder,
) -> FilePriorities {
    let mut order: FilePriorities = (0..file_infos.len()).collect();
    if piece_order.sequential {
        order.sort_by_key(|id| !high.contains(id));
        return order;
    }
    order.sort_by_key(|id| {
        (
            !high.contains(id),
            file_infos.get(*id).map(|fi| fi.relative_filename.as_path()),
        )
    });
    order
}

/// Tracks a piece currently being downloaded.
#[derive(Debug, Clone)]
pub struct InflightPiece {
    pub peer: PeerHandle,
    pub started: Instant,
    /// BoltTorrent: some of its blocks came from a peer it was taken from.
    pub mixed: bool,
}

/// Result of attempting to acquire a piece.
#[derive(Debug)]
pub enum AcquireResult {
    /// A new piece was reserved from the queue.
    Reserved(ValidPieceIndex),
    /// A piece was stolen from a slower peer.
    Stolen {
        piece: ValidPieceIndex,
        from_peer: PeerHandle,
    },
    /// No pieces are available for this peer.
    NoneAvailable,
}

/// BoltTorrent: whether a peer should ask for a block of a piece it was given.
#[derive(Debug, PartialEq, Eq)]
pub enum BlockNeed {
    Needed,
    /// The peer the piece was taken from had sent it already.
    Written,
    /// The piece went to another peer, or is complete.
    NotOurs,
}

/// Parameters for acquiring a piece.
pub struct AcquireRequest<'a, I, P, S>
where
    I: Iterator<Item = ValidPieceIndex>,
    P: Fn(ValidPieceIndex) -> bool,
    S: Fn(ValidPieceIndex) -> bool,
{
    /// The peer requesting a piece.
    pub peer: PeerHandle,
    /// The peer's average piece download time (for steal calculations).
    pub peer_avg_time: Option<Duration>,
    /// Priority pieces to check first (e.g., for streaming).
    pub priority_pieces: I,
    /// File download priority ordering.
    pub file_priorities: &'a FilePriorities,
    /// File metadata for iterating pieces.
    pub file_infos: &'a FileInfos,
    /// Returns true if the peer has the given piece.
    pub peer_has_piece: P,
    /// Returns true if the piece can be stolen (e.g., not locked for writing).
    pub can_steal: S,
}

/// Coordinates piece download state.
///
/// Wraps a [`ChunkTracker`] with tracking of which pieces are currently being downloaded
/// (in-flight) and by which peer. This ensures that:
///
/// - A piece is only assigned to one peer at a time (unless stolen)
/// - Pieces are properly requeued when a peer dies
/// - State transitions maintain invariants
pub struct PieceTracker {
    chunks: ChunkTracker,
    inflight: HashMap<ValidPieceIndex, InflightPiece>,
    /// BoltTorrent: the peers that choke us now. They send nothing, so a peer with nothing else
    /// to do may take the pieces they hold at once.
    choking: HashSet<PeerHandle>,
}

impl PieceTracker {
    // === CONSTRUCTION ===

    /// Create a new PieceTracker wrapping the given ChunkTracker.
    pub fn new(chunks: ChunkTracker) -> Self {
        Self {
            chunks,
            inflight: HashMap::new(),
            choking: HashSet::new(),
        }
    }

    /// Read-only access to the underlying ChunkTracker.
    pub fn chunks(&self) -> &ChunkTracker {
        &self.chunks
    }

    /// Consume the PieceTracker, requeuing any in-flight pieces.
    ///
    /// This is used when pausing a torrent - any pieces that were being downloaded
    /// need to be put back in the queue so they can be re-downloaded on resume.
    pub fn into_chunks(mut self) -> ChunkTracker {
        // Requeue all in-flight pieces so they'll be re-downloaded on resume
        for piece in self.inflight.into_keys() {
            self.chunks.mark_piece_broken_if_not_have(piece);
        }
        // BoltTorrent: and those whose hash was being checked at this moment. They are neither
        // in flight nor had, and nobody will mark them any more: without this the torrent
        // stayed unfinished until the next recheck.
        self.chunks.queue_missing_pieces();
        self.chunks
    }

    // === PIECE ACQUISITION ===

    /// Attempt to acquire a piece for the requesting peer.
    ///
    /// The acquisition strategy is:
    /// 1. Try to steal a piece from a peer that's 10x slower
    /// 2. Try to reserve a piece from the queue (priority pieces first)
    /// 3. BoltTorrent: try to take a piece from a peer that chokes us
    /// 4. Try to steal a piece from a peer that's 3x slower
    ///
    /// If `Stolen` is returned, the caller MUST call `peers.on_steal()` to notify
    /// the old peer and update counters.
    pub fn acquire_piece<I, P, S>(&mut self, mut req: AcquireRequest<I, P, S>) -> AcquireResult
    where
        I: Iterator<Item = ValidPieceIndex>,
        P: Fn(ValidPieceIndex) -> bool,
        S: Fn(ValidPieceIndex) -> bool,
    {
        // 1. Try steal with 10x threshold (very slow peer)
        if let Some(result) = self.try_steal(&req, 10.0) {
            return result;
        }

        // 2. Try reserve from priority_pieces then queued pieces
        // First check priority pieces that aren't already downloaded or in-flight
        for piece in &mut req.priority_pieces {
            if self.chunks.is_piece_have(piece) || !(req.peer_has_piece)(piece) {
                continue;
            }
            match self.inflight.get(&piece) {
                None => return self.reserve_piece(piece, req.peer),
                Some(info)
                    if info.peer != req.peer
                        && self.choking.contains(&info.peer)
                        && (req.can_steal)(piece) =>
                {
                    if let Some(result) = self.hand_over(piece, req.peer) {
                        return result;
                    }
                }
                Some(_) => {}
            }
        }

        // Then check naturally ordered queued pieces
        // Note: iter_queued_pieces only returns pieces in queue_pieces (not in-flight)
        // The first one the peer has: the walk stops there (collecting every queued piece
        // first made each pick cost the whole queue).
        let found = self
            .chunks
            .iter_queued_pieces(req.file_priorities, req.file_infos)
            .find(|piece| (req.peer_has_piece)(*piece));
        if let Some(piece) = found {
            return self.reserve_piece(piece, req.peer);
        }

        // 3. Take a piece from a peer that chokes us.
        if !self.choking.is_empty() {
            let held = self
                .inflight
                .iter()
                .filter(|(_, info)| info.peer != req.peer && self.choking.contains(&info.peer))
                .filter(|(p, _)| (req.peer_has_piece)(**p) && (req.can_steal)(**p))
                .max_by_key(|(_, info)| info.started.elapsed())
                .map(|(p, _)| *p);
            if let Some(piece) = held
                && let Some(result) = self.hand_over(piece, req.peer)
            {
                return result;
            }
        }

        // 4. Try steal with 3x threshold (moderately slow peer)
        if let Some(result) = self.try_steal(&req, 3.0) {
            return result;
        }

        AcquireResult::NoneAvailable
    }

    /// Reserve a piece: remove from queue, add to inflight.
    fn reserve_piece(&mut self, piece: ValidPieceIndex, peer: PeerHandle) -> AcquireResult {
        self.chunks.reserve_needed_piece(piece);
        self.inflight.insert(
            piece,
            InflightPiece {
                peer,
                started: Instant::now(),
                mixed: false,
            },
        );
        AcquireResult::Reserved(piece)
    }

    /// Try to steal a piece from a slower peer.
    fn try_steal<I, P, S>(
        &mut self,
        req: &AcquireRequest<I, P, S>,
        threshold: f64,
    ) -> Option<AcquireResult>
    where
        I: Iterator<Item = ValidPieceIndex>,
        P: Fn(ValidPieceIndex) -> bool,
        S: Fn(ValidPieceIndex) -> bool,
    {
        let my_avg = req.peer_avg_time?;
        let min_elapsed = Duration::from_secs_f64(my_avg.as_secs_f64() * threshold);

        // Find the slowest piece from another peer that exceeds threshold
        // and that the stealing peer actually has (can download)
        let (piece, _) = self
            .inflight
            .iter()
            .filter(|(_, info)| info.peer != req.peer)
            .filter(|(p, _)| (req.peer_has_piece)(**p))
            .map(|(p, info)| (*p, info.started.elapsed()))
            .filter(|(_, elapsed)| *elapsed >= min_elapsed)
            .max_by_key(|(_, elapsed)| *elapsed)?;

        // Check can_steal (e.g., per_piece_lock)
        if !(req.can_steal)(piece) {
            return None;
        }

        self.hand_over(piece, req.peer)
    }

    /// Update ownership (piece stays in inflight, just changes owner)
    fn hand_over(&mut self, piece: ValidPieceIndex, to: PeerHandle) -> Option<AcquireResult> {
        let info = self.inflight.get_mut(&piece)?;
        let from_peer = std::mem::replace(&mut info.peer, to);
        info.started = Instant::now();
        info.mixed |= self.chunks.has_written_chunks(piece);
        Some(AcquireResult::Stolen { piece, from_peer })
    }

    /// BoltTorrent: `peer` choked or unchoked us. Returns whether it holds pieces.
    pub fn set_choking(&mut self, peer: PeerHandle, choking: bool) -> bool {
        if choking {
            self.choking.insert(peer);
        } else {
            self.choking.remove(&peer);
        }
        self.inflight.values().any(|info| info.peer == peer)
    }

    /// BoltTorrent: whether `peer` should ask for this block of a piece it was given.
    pub fn block_need(&self, peer: PeerHandle, chunk: &ChunkInfo) -> BlockNeed {
        match self.inflight.get(&chunk.piece_index) {
            Some(info) if info.peer == peer => {
                if self.chunks.is_chunk_written(chunk) {
                    BlockNeed::Written
                } else {
                    BlockNeed::Needed
                }
            }
            _ => BlockNeed::NotOurs,
        }
    }

    // === PIECE COMPLETION ===

    /// BoltTorrent: the peer that holds the piece did not send all of it.
    pub fn is_mixed(&self, piece: ValidPieceIndex) -> bool {
        self.inflight.get(&piece).is_some_and(|info| info.mixed)
    }

    /// Remove piece from inflight tracking (e.g., after all chunks received).
    ///
    /// Returns download duration if piece was in-flight.
    /// Note: Does NOT mark the piece as downloaded - caller should do hash check
    /// and then call `mark_piece_hash_ok` or `mark_piece_hash_failed`.
    pub fn take_inflight(&mut self, piece: ValidPieceIndex) -> Option<Duration> {
        let inflight = self.inflight.remove(&piece)?;
        Some(inflight.started.elapsed())
    }

    /// Mark piece as downloaded after successful hash verification.
    pub fn mark_piece_hash_ok(&mut self, piece: ValidPieceIndex) {
        self.chunks.mark_piece_downloaded(piece);
    }

    /// Mark piece as failed after hash verification failure - requeues the piece.
    pub fn mark_piece_hash_failed(&mut self, piece: ValidPieceIndex) {
        self.chunks.mark_piece_broken_if_not_have(piece);
    }

    /// Release all pieces owned by a peer (on peer death).
    ///
    /// Moves all pieces owned by the peer from IN_FLIGHT back to QUEUED.
    /// Returns the number of pieces released.
    pub fn release_pieces_owned_by(&mut self, peer: PeerHandle) -> usize {
        self.choking.remove(&peer);
        // Collect pieces to release (can't modify while iterating)
        let pieces_to_release: Vec<_> = self
            .inflight
            .iter()
            .filter(|(_, info)| info.peer == peer)
            .map(|(p, _)| *p)
            .collect();

        let count = pieces_to_release.len();
        for piece in pieces_to_release {
            self.inflight.remove(&piece);
            self.chunks.mark_piece_broken_if_not_have(piece);
        }
        count
    }

    // === QUERIES ===

    /// Get the inflight info for a piece, if it's currently being downloaded.
    pub fn get_inflight(&self, piece: ValidPieceIndex) -> Option<&InflightPiece> {
        self.inflight.get(&piece)
    }

    /// Check if a piece is currently in-flight.
    #[allow(dead_code)]
    pub fn is_inflight(&self, piece: ValidPieceIndex) -> bool {
        self.inflight.contains_key(&piece)
    }

    /// Get the number of pieces currently in-flight.
    #[allow(dead_code)]
    pub fn inflight_count(&self) -> usize {
        self.inflight.len()
    }

    // === PASS-THROUGH METHODS ===

    /// Mark a chunk as downloaded. Returns the result indicating if the piece is complete.
    pub fn mark_chunk_downloaded(
        &mut self,
        piece: &Piece<ByteBuf<'_>>,
    ) -> Option<ChunkMarkingResult> {
        self.chunks.mark_chunk_downloaded(piece)
    }

    /// Update which files are selected for download.
    pub fn update_only_files(
        &mut self,
        file_infos: &FileInfos,
        new_only_files: &HashSet<usize>,
    ) -> anyhow::Result<crate::chunk_tracker::HaveNeededSelected> {
        self.chunks.update_only_files(file_infos, new_only_files)
    }

    /// Update per-file have bytes when a piece completes. Returns remaining bytes for the file.
    pub fn update_file_have_on_piece_completed(
        &mut self,
        piece_id: ValidPieceIndex,
        file_id: usize,
        file_info: &FileInfo,
    ) -> u64 {
        self.chunks
            .update_file_have_on_piece_completed(piece_id, file_id, file_info)
    }

    /// Flush the have pieces bitfield to disk.
    pub fn flush_have_pieces(&mut self, flush_async: bool) -> anyhow::Result<()> {
        self.chunks.get_have_pieces_mut().flush(flush_async)
    }

    /// Sequential and first-and-last-pieces-first, for the pieces picked from now on, with the
    /// file order the picks will be given.
    pub fn set_piece_order(
        &mut self,
        order: PieceOrder,
        file_priorities: &FilePriorities,
        file_infos: &FileInfos,
    ) {
        self.chunks.set_piece_order(order, file_priorities, file_infos);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{bitv::BitV as BitVTrait, type_aliases::BF};
    use librqbit_core::lengths::Lengths;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    fn peer(id: u8) -> PeerHandle {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, id)), 6881)
    }

    /// Create a simple ChunkTracker for testing.
    /// Creates a torrent with the specified number of pieces, all selected.
    fn make_test_chunk_tracker(num_pieces: u32) -> ChunkTracker {
        // Create a simple single-file torrent
        let piece_length = 16384u32; // 16KB pieces
        let total_length = piece_length as u64 * num_pieces as u64;

        let lengths = Lengths::new(total_length, piece_length).unwrap();

        let bf_len = lengths.piece_bitfield_bytes();

        // No pieces downloaded yet (empty have)
        let have = BF::from_boxed_slice(vec![0u8; bf_len].into_boxed_slice());

        // All pieces selected
        let mut selected = BF::from_boxed_slice(vec![0u8; bf_len].into_boxed_slice());
        for i in 0..num_pieces as usize {
            selected.set(i, true);
        }

        // Single file spanning all pieces
        let file_infos = vec![crate::file_info::FileInfo {
            relative_filename: "test.dat".into(),
            offset_in_torrent: 0,
            len: total_length,
            piece_range: 0..num_pieces,
            attrs: Default::default(),
        }];

        ChunkTracker::new(have.into_dyn(), selected, lengths, &file_infos).unwrap()
    }

    fn make_test_file_infos(num_pieces: u32) -> FileInfos {
        let piece_length = 16384u64;
        vec![crate::file_info::FileInfo {
            relative_filename: "test.dat".into(),
            offset_in_torrent: 0,
            len: piece_length * num_pieces as u64,
            piece_range: 0..num_pieces,
            attrs: Default::default(),
        }]
    }

    fn make_default_file_priorities(file_infos: &FileInfos) -> FilePriorities {
        (0..file_infos.len()).collect()
    }

    #[test]
    fn test_new_piece_tracker() {
        let chunks = make_test_chunk_tracker(10);
        let tracker = PieceTracker::new(chunks);
        assert_eq!(tracker.inflight_count(), 0);
    }

    #[test]
    fn test_reserve_piece_from_queue() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        let result = tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true, // Peer has all pieces
            can_steal: |_| true,
        });

        // Should reserve piece 0 (first in queue)
        match result {
            AcquireResult::Reserved(piece) => {
                assert_eq!(piece.get(), 0);
                assert!(tracker.is_inflight(piece));
                assert_eq!(tracker.inflight_count(), 1);
            }
            _ => panic!("Expected Reserved, got {:?}", result),
        }
    }

    #[test]
    fn test_reserve_filters_by_peer_has_piece() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        // Peer only has piece 2 and later
        // Note: iter_queued_pieces iterates in order: first, last, middle
        // So for 0..5: 0, 4, 1, 2, 3
        // With filter >= 2, we get 4 first (skips 0, takes 4)
        let result = tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |p| p.get() >= 2,
            can_steal: |_| true,
        });

        match result {
            AcquireResult::Reserved(piece) => {
                // Got piece 4 (first one peer has in iteration order)
                assert!(piece.get() >= 2, "Should have gotten a piece >= 2");
            }
            _ => panic!("Expected Reserved, got {:?}", result),
        }
    }

    #[test]
    fn test_complete_piece() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        // Reserve a piece first
        let result = tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });

        let piece = match result {
            AcquireResult::Reserved(p) => p,
            _ => panic!("Expected Reserved"),
        };

        // Complete the piece (take_inflight + hash check + mark_piece_hash_ok)
        let duration = tracker.take_inflight(piece);
        assert!(duration.is_some());
        assert!(!tracker.is_inflight(piece));
        // Simulate successful hash check
        tracker.mark_piece_hash_ok(piece);
        assert!(tracker.chunks().is_piece_have(piece));
    }

    #[test]
    fn test_fail_piece_requeues() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        // Reserve piece 0
        let result = tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });

        let piece = match result {
            AcquireResult::Reserved(p) => p,
            _ => panic!("Expected Reserved"),
        };

        assert!(tracker.is_inflight(piece));

        // Fail the piece (take_inflight + hash check fails + mark_piece_hash_failed)
        let duration = tracker.take_inflight(piece);
        assert!(duration.is_some());
        // Simulate failed hash check
        tracker.mark_piece_hash_failed(piece);

        // Should no longer be in-flight
        assert!(!tracker.is_inflight(piece));
        // Should not be in have
        assert!(!tracker.chunks().is_piece_have(piece));
        // Should be back in queue - verify by trying to reserve it again
        let result2 = tracker.acquire_piece(AcquireRequest {
            peer: peer(2),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |p| p == piece, // Only has the failed piece
            can_steal: |_| true,
        });

        match result2 {
            AcquireResult::Reserved(p) => assert_eq!(p, piece),
            _ => panic!("Expected piece to be re-reservable after fail"),
        }
    }

    #[test]
    fn test_release_pieces_owned_by_peer() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        let peer_a = peer(1);
        let peer_b = peer(2);

        // Peer A reserves first two pieces (order: 0, 4, 1, 2, 3)
        // So peer A gets pieces 0 and 4
        let piece_a1 = match tracker.acquire_piece(AcquireRequest {
            peer: peer_a,
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        }) {
            AcquireResult::Reserved(p) => p,
            _ => panic!("Expected Reserved"),
        };
        let piece_a2 = match tracker.acquire_piece(AcquireRequest {
            peer: peer_a,
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        }) {
            AcquireResult::Reserved(p) => p,
            _ => panic!("Expected Reserved"),
        };

        // Peer B reserves next piece
        let piece_b = match tracker.acquire_piece(AcquireRequest {
            peer: peer_b,
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        }) {
            AcquireResult::Reserved(p) => p,
            _ => panic!("Expected Reserved"),
        };

        assert_eq!(tracker.inflight_count(), 3);
        assert!(tracker.is_inflight(piece_a1));
        assert!(tracker.is_inflight(piece_a2));
        assert!(tracker.is_inflight(piece_b));

        // Peer A dies
        let released = tracker.release_pieces_owned_by(peer_a);
        assert_eq!(released, 2);
        assert_eq!(tracker.inflight_count(), 1); // Only peer B's piece remains

        // Verify peer B's piece is still in-flight
        assert!(tracker.is_inflight(piece_b));
        // Verify peer A's pieces are no longer in-flight
        assert!(!tracker.is_inflight(piece_a1));
        assert!(!tracker.is_inflight(piece_a2));
    }

    #[test]
    fn test_into_chunks_requeues_inflight() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        // Reserve pieces 0 and 1
        tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });
        tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });

        assert_eq!(tracker.inflight_count(), 2);

        // Convert back to chunks (simulates pause)
        let chunks = tracker.into_chunks();

        // Create a new tracker and verify pieces are back in queue
        let mut new_tracker = PieceTracker::new(chunks);
        let result = new_tracker.acquire_piece(AcquireRequest {
            peer: peer(2),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });

        // Should get piece 0 again (was requeued)
        match result {
            AcquireResult::Reserved(p) => assert_eq!(p.get(), 0),
            _ => panic!("Expected to reserve piece 0 after into_chunks"),
        }
    }

    /// The pieces of a peer that chokes us go to a peer with nothing else to do, at once, and
    /// it asks only for the blocks that are missing.
    #[test]
    fn pieces_of_a_choking_peer_are_taken_over() {
        let lengths = Lengths::new(16384 * 8, 16384 * 4).unwrap();
        let file_infos = vec![crate::file_info::FileInfo {
            relative_filename: "test.dat".into(),
            offset_in_torrent: 0,
            len: 16384 * 8,
            piece_range: 0..2,
            attrs: Default::default(),
        }];
        let order = make_default_file_priorities(&file_infos);
        let bits = |b: u8| BF::from_boxed_slice(vec![b].into_boxed_slice());
        let chunks =
            ChunkTracker::new(bits(0).into_dyn(), bits(0b1100_0000), lengths, &file_infos).unwrap();
        let mut tracker = PieceTracker::new(chunks);
        let acquire = |t: &mut PieceTracker, id: u8, streamed: Option<ValidPieceIndex>| {
            t.acquire_piece(AcquireRequest {
                peer: peer(id),
                peer_avg_time: None,
                priority_pieces: streamed.into_iter(),
                file_priorities: &order,
                file_infos: &file_infos,
                peer_has_piece: |_| true,
                can_steal: |_| true,
            })
        };
        let AcquireResult::Reserved(a) = acquire(&mut tracker, 1, None) else {
            panic!()
        };
        let AcquireResult::Reserved(b) = acquire(&mut tracker, 1, None) else {
            panic!()
        };
        let block = [0u8; 16384];
        tracker.mark_chunk_downloaded(&Piece::from_data(a.get(), 0, &block));
        let chunks_of = |p| lengths.iter_chunk_infos(p).collect::<Vec<_>>();
        assert_eq!(tracker.block_need(peer(1), &chunks_of(a)[1]), BlockNeed::Needed);

        assert!(matches!(
            acquire(&mut tracker, 2, None),
            AcquireResult::NoneAvailable
        ));
        assert!(tracker.set_choking(peer(1), true));
        // A stream's piece first.
        assert!(matches!(
            acquire(&mut tracker, 2, Some(a)),
            AcquireResult::Stolen { piece, from_peer } if piece == a && from_peer == peer(1)
        ));
        assert!(tracker.is_mixed(a) && !tracker.is_mixed(b));
        assert_eq!(tracker.block_need(peer(1), &chunks_of(a)[1]), BlockNeed::NotOurs);
        assert_eq!(tracker.block_need(peer(2), &chunks_of(a)[0]), BlockNeed::Written);
        assert_eq!(tracker.block_need(peer(2), &chunks_of(a)[1]), BlockNeed::Needed);
        assert!(matches!(
            acquire(&mut tracker, 2, None),
            AcquireResult::Stolen { piece, .. } if piece == b
        ));
        assert!(!tracker.is_mixed(b), "nothing of it had come");
        // Nothing is taken from the peer itself, or from one that does not choke us.
        assert!(!tracker.set_choking(peer(1), true));
        assert!(matches!(
            acquire(&mut tracker, 2, None),
            AcquireResult::NoneAvailable
        ));
        assert!(matches!(
            acquire(&mut tracker, 1, None),
            AcquireResult::NoneAvailable
        ));
    }

    /// A pause between a piece's last block and the end of its hash check.
    #[test]
    fn into_chunks_queues_a_piece_that_was_being_checked() {
        let mut tracker = PieceTracker::new(make_test_chunk_tracker(3));
        let file_infos = make_test_file_infos(3);
        let order = make_default_file_priorities(&file_infos);
        let taken = take_all(&mut tracker, &file_infos, &order, None);
        assert_eq!(taken.len(), 3);
        let piece = |i: u32| {
            let p = tracker.chunks().get_lengths().validate_piece_index(i);
            p.unwrap()
        };
        let (p0, p1, p2) = (piece(0), piece(1), piece(2));
        // 0 is had, 1 is complete and being checked, 2 is in flight.
        let block = [0u8; 16384];
        for p in [p0, p1] {
            assert!(matches!(
                tracker.mark_chunk_downloaded(&Piece::from_data(p.get(), 0, &block)),
                Some(ChunkMarkingResult::Completed)
            ));
            tracker.take_inflight(p);
        }
        tracker.mark_piece_hash_ok(p0);

        let mut tracker = PieceTracker::new(tracker.into_chunks());
        let mut taken = take_all(&mut tracker, &file_infos, &order, None);
        taken.sort_unstable();
        assert_eq!(taken, vec![1, 2]);
        // And its block is wanted again, not "done by someone else".
        for p in [p1, p2] {
            assert!(matches!(
                tracker.mark_chunk_downloaded(&Piece::from_data(p.get(), 0, &block)),
                Some(ChunkMarkingResult::Completed)
            ));
        }
    }

    #[test]
    fn test_priority_pieces_checked_first() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        // Priority pieces: piece 3, then piece 2
        let piece3 = tracker
            .chunks()
            .get_lengths()
            .validate_piece_index(3)
            .unwrap();
        let piece2 = tracker
            .chunks()
            .get_lengths()
            .validate_piece_index(2)
            .unwrap();
        let priority = vec![piece3, piece2];

        let result = tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: priority.into_iter(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });

        // Should get piece 3 (first priority piece)
        match result {
            AcquireResult::Reserved(p) => assert_eq!(p.get(), 3),
            _ => panic!("Expected Reserved(3), got {:?}", result),
        }
    }

    #[test]
    fn test_none_available_when_no_pieces() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        // Peer has no pieces
        let result = tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| false, // Peer has nothing
            can_steal: |_| true,
        });

        match result {
            AcquireResult::NoneAvailable => {}
            _ => panic!("Expected NoneAvailable, got {:?}", result),
        }
    }

    #[test]
    fn test_take_inflight_nonexistent_piece_returns_none() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);
        let piece = tracker
            .chunks()
            .get_lengths()
            .validate_piece_index(0)
            .unwrap();

        // Try to take a piece that's not in-flight
        let result = tracker.take_inflight(piece);
        assert!(result.is_none());
    }

    #[test]
    fn test_steal_only_pieces_peer_has() {
        // This test verifies the fix for a bug where try_steal didn't check
        // if the stealing peer actually has the piece in their bitfield.
        // Without this check, a peer could "steal" a piece they can't download,
        // leaving it stuck in inflight forever.

        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        let peer_a = peer(1);
        let peer_b = peer(2);

        // Peer A reserves pieces 0 and 4 (first two in iteration order)
        let piece_0 = match tracker.acquire_piece(AcquireRequest {
            peer: peer_a,
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        }) {
            AcquireResult::Reserved(p) => {
                assert_eq!(p.get(), 0);
                p
            }
            _ => panic!("Expected Reserved"),
        };

        let piece_4 = match tracker.acquire_piece(AcquireRequest {
            peer: peer_a,
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        }) {
            AcquireResult::Reserved(p) => {
                assert_eq!(p.get(), 4);
                p
            }
            _ => panic!("Expected Reserved"),
        };

        // Sleep briefly so pieces become stealable
        std::thread::sleep(Duration::from_millis(5));

        // Peer B tries to acquire with:
        // - Very short avg_time (1ms) so 3x threshold = 3ms < 5ms elapsed
        // - peer_has_piece returns true ONLY for piece 4, NOT piece 0
        let result = tracker.acquire_piece(AcquireRequest {
            peer: peer_b,
            peer_avg_time: Some(Duration::from_millis(1)),
            priority_pieces: std::iter::empty(),
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |p| p.get() == 4, // Peer B only has piece 4
            can_steal: |_| true,
        });

        // Should steal piece 4 (which peer B has), NOT piece 0 (which peer B doesn't have)
        match result {
            AcquireResult::Stolen { piece, from_peer } => {
                assert_eq!(piece, piece_4, "Should steal piece 4 (the one peer B has)");
                assert_eq!(from_peer, peer_a);
                // Verify piece 0 is still owned by peer A (wasn't stolen)
                assert_eq!(tracker.get_inflight(piece_0).unwrap().peer, peer_a);
            }
            _ => panic!("Expected Stolen, got {:?}", result),
        }
    }

    /// Two files of four pieces each: "a.bin" (pieces 0..4) and "b.bin" (pieces 4..8).
    fn two_files() -> (ChunkTracker, FileInfos) {
        let piece_length = 16384u32;
        let lengths = Lengths::new(u64::from(piece_length) * 8, piece_length).unwrap();
        let file_infos: FileInfos = [(0u32, "a.bin"), (1, "b.bin")]
            .into_iter()
            .map(|(i, name)| crate::file_info::FileInfo {
                relative_filename: name.into(),
                offset_in_torrent: u64::from(piece_length) * 4 * u64::from(i),
                len: u64::from(piece_length) * 4,
                piece_range: (4 * i)..(4 * i + 4),
                attrs: Default::default(),
            })
            .collect();
        let bf_len = lengths.piece_bitfield_bytes();
        let have = BF::from_boxed_slice(vec![0u8; bf_len].into_boxed_slice());
        let mut selected = BF::from_boxed_slice(vec![0u8; bf_len].into_boxed_slice());
        selected.get_mut(0..8).unwrap().fill(true);
        let chunks = ChunkTracker::new(have.into_dyn(), selected, lengths, &file_infos).unwrap();
        (chunks, file_infos)
    }

    fn take_all(
        tracker: &mut PieceTracker,
        file_infos: &FileInfos,
        order: &FilePriorities,
        streamed: Option<ValidPieceIndex>,
    ) -> Vec<u32> {
        let mut taken = Vec::new();
        loop {
            match tracker.acquire_piece(AcquireRequest {
                peer: peer(1),
                peer_avg_time: None,
                priority_pieces: streamed.into_iter(),
                file_priorities: order,
                file_infos,
                peer_has_piece: |_| true,
                can_steal: |_| true,
            }) {
                AcquireResult::Reserved(p) => taken.push(p.get()),
                AcquireResult::NoneAvailable => return taken,
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    #[test]
    fn high_priority_files_are_fetched_before_normal_ones() {
        let (chunks, file_infos) = two_files();
        assert_eq!(file_priority_order(&file_infos, &[]), vec![0, 1]);
        let order = file_priority_order(&file_infos, &[1]);
        assert_eq!(order, vec![1, 0]);

        let mut tracker = PieceTracker::new(chunks);
        let taken = take_all(&mut tracker, &file_infos, &order, None);
        assert_eq!(taken.len(), 8);
        assert!(
            taken[..4].iter().all(|p| (4..8).contains(p)),
            "the high-priority file's pieces come first: {taken:?}"
        );
        assert!(taken[4..].iter().all(|p| (0..4).contains(p)), "{taken:?}");
    }

    #[test]
    fn a_streamed_piece_still_comes_before_high_priority_files() {
        let (chunks, file_infos) = two_files();
        let lengths = *chunks.get_lengths();
        let order = file_priority_order(&file_infos, &[1]);
        let mut tracker = PieceTracker::new(chunks);
        let streamed = lengths.validate_piece_index(2).unwrap();
        let taken = take_all(&mut tracker, &file_infos, &order, Some(streamed));
        assert_eq!(taken[0], 2, "a piece a player waits for is first: {taken:?}");
        assert!(taken[1..5].iter().all(|p| (4..8).contains(p)), "{taken:?}");
    }

    /// Two files listed in the torrent as "b.bin" (pieces 0..4), then "a.bin" (4..8): the
    /// name order and the torrent order differ.
    fn two_files_named_backwards() -> (ChunkTracker, FileInfos) {
        let (chunks, mut file_infos) = two_files();
        file_infos[0].relative_filename = "b.bin".into();
        file_infos[1].relative_filename = "a.bin".into();
        (chunks, file_infos)
    }

    fn take_in_order(order: PieceOrder, high: &[usize], streamed: Option<u32>) -> Vec<u32> {
        let (chunks, file_infos) = two_files_named_backwards();
        let lengths = *chunks.get_lengths();
        let files = file_priority_order_for(&file_infos, high, order);
        let mut tracker = PieceTracker::new(chunks);
        tracker.set_piece_order(order, &files, &file_infos);
        let streamed = streamed.map(|p| lengths.validate_piece_index(p).unwrap());
        take_all(&mut tracker, &file_infos, &files, streamed)
    }

    #[test]
    fn piece_order_default_sequential_and_first_last() {
        let default = PieceOrder::default();
        // By file name ("a.bin" = 4..8 first), each file's first and last piece first.
        assert_eq!(
            take_in_order(default, &[], None),
            vec![4, 7, 5, 6, 0, 3, 1, 2]
        );
        let sequential = PieceOrder {
            sequential: true,
            first_last: false,
        };
        assert_eq!(
            take_in_order(sequential, &[], None),
            (0..8).collect::<Vec<_>>(),
            "sequential: the torrent's order, piece after piece"
        );
        assert_eq!(
            take_in_order(sequential, &[1], None),
            vec![4, 5, 6, 7, 0, 1, 2, 3],
            "a high-priority file still comes first"
        );
        let both = PieceOrder {
            sequential: true,
            first_last: true,
        };
        assert_eq!(
            take_in_order(both, &[], None),
            vec![0, 3, 4, 7, 1, 2, 5, 6],
            "the ends of every file, then the rest in order"
        );
        let first_last = PieceOrder {
            sequential: false,
            first_last: true,
        };
        let taken = take_in_order(first_last, &[], None);
        assert_eq!(&taken[..4], &[4, 7, 0, 3], "{taken:?}");
        assert_eq!(
            take_in_order(both, &[], Some(5)),
            vec![5, 0, 3, 4, 7, 1, 2, 6],
            "a piece a player waits for still comes first"
        );
    }
}
