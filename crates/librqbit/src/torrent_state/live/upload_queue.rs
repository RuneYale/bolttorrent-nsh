//! BoltTorrent: the queue of chunk requests waiting for the upload rate limit, served in turns,
//! one chunk per peer. rqbit kept one queue in arrival order: a peer that asked for the whole
//! torrent at once held the limit until all of it was sent, and every other peer waited behind
//! it (with upload slots, a peer let in by the choker waited for the previous one's backlog).

use std::collections::VecDeque;

use librqbit_core::lengths::ChunkInfo;
use tokio::sync::mpsc::UnboundedSender;

use crate::{peer_connection::WriterRequest, type_aliases::PeerHandle};

type Tx = UnboundedSender<WriterRequest>;

/// A chunk request waiting for the upload limit.
#[derive(Clone, Copy, Debug)]
pub(crate) struct QueuedUpload {
    pub chunk: ChunkInfo,
    pub addr: PeerHandle,
    /// The peer's choke epoch when it asked: a choke since voids the request.
    pub epoch: u32,
}

type Waiting<T> = (Tx, VecDeque<T>);

/// Each peer's waiting chunks; the peer at the front is served next.
pub(crate) struct UploadQueue<T = QueuedUpload> {
    peers: VecDeque<Waiting<T>>,
    /// The peer served last, with what it still waits for. It goes to the back of the line at
    /// the next turn, behind the peers that asked while its chunk waited for the limit.
    served: Option<Waiting<T>>,
}

impl<T> Default for UploadQueue<T> {
    fn default() -> Self {
        Self {
            peers: VecDeque::new(),
            served: None,
        }
    }
}

impl<T> UploadQueue<T> {
    pub(crate) fn push(&mut self, tx: Tx, chunk: T) {
        let known = self
            .served
            .iter_mut()
            .chain(self.peers.iter_mut())
            .find(|(t, _)| t.same_channel(&tx));
        match known {
            Some((_, chunks)) => chunks.push_back(chunk),
            None => self.peers.push_back((tx, VecDeque::from([chunk]))),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.peers.is_empty() && self.served.is_none()
    }

    /// The next chunk, from the peer whose turn it is. The requests of a peer that is gone are
    /// dropped.
    pub(crate) fn pop(&mut self) -> Option<(Tx, T)> {
        if let Some(served) = self.served.take() {
            self.peers.push_back(served);
        }
        loop {
            let (tx, mut chunks) = self.peers.pop_front()?;
            if tx.is_closed() {
                continue;
            }
            let Some(chunk) = chunks.pop_front() else {
                continue;
            };
            if !chunks.is_empty() {
                self.served = Some((tx.clone(), chunks));
            }
            return Some((tx, chunk));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use librqbit_core::lengths::Lengths;

    #[test]
    fn peers_take_turns_and_a_late_one_is_not_behind_a_backlog() {
        let lengths = Lengths::new(16384 * 8, 16384).unwrap();
        let chunk = |i: u32| {
            lengths
                .iter_chunk_infos(lengths.validate_piece_index(i).unwrap())
                .next()
                .unwrap()
        };
        let (a, _ra) = tokio::sync::mpsc::unbounded_channel();
        let (b, _rb) = tokio::sync::mpsc::unbounded_channel();
        let mut q = UploadQueue::<ChunkInfo>::default();
        for i in 0..6 {
            q.push(a.clone(), chunk(i));
        }
        let first = q.pop().unwrap();
        assert!(first.0.same_channel(&a));
        // B asks after A queued six chunks: it is served next, not after A's other five.
        q.push(b.clone(), chunk(7));
        let next = q.pop().unwrap();
        assert!(next.0.same_channel(&b));
        assert_eq!(next.1.piece_index.get(), 7);
        let rest: Vec<u32> = std::iter::from_fn(|| q.pop())
            .map(|(_, c)| c.piece_index.get())
            .collect();
        assert_eq!(rest, vec![1, 2, 3, 4, 5]);
        assert!(q.is_empty());
    }

    #[test]
    fn a_closed_peer_is_skipped() {
        let lengths = Lengths::new(16384 * 2, 16384).unwrap();
        let c0 = lengths
            .iter_chunk_infos(lengths.validate_piece_index(0).unwrap())
            .next()
            .unwrap();
        let (a, ra) = tokio::sync::mpsc::unbounded_channel();
        let (b, _rb) = tokio::sync::mpsc::unbounded_channel();
        let mut q = UploadQueue::<ChunkInfo>::default();
        q.push(a, c0);
        q.push(b.clone(), c0);
        drop(ra);
        assert!(q.pop().unwrap().0.same_channel(&b));
        assert!(q.pop().is_none());
    }
}
