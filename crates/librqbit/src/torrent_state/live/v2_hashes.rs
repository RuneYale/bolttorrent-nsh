//! BEP 52: answering peers' `hash request` messages from the piece layers we have.
//!
//! The tree of a file is built once from its piece layer (roots never change) and kept; a big
//! one is built off the peer's reader task. Requests are checked as libtorrent does (at most
//! 512 hashes, a power of two, aligned, inside the layer, proofs below the root), and the
//! answers queued to one peer and not written yet are bounded: past a few the peer gets
//! `hash reject`, past more its requests are dropped, so a peer that never reads can't make
//! us hold its answers.

use std::{
    collections::HashMap,
    sync::{Arc, atomic::Ordering},
};

use librqbit_core::merkle::PieceTree;
use parking_lot::Mutex;
use peer_binary_protocol::{HashRequest, Hashes, Message};
use tracing::trace;

use crate::peer_connection::WriterRequest;

use super::PeerHandler;

/// The most hashes one request may ask for (libtorrent's limit).
pub(super) const MAX_HASHES_PER_REQUEST: u32 = 512;
/// Uncle hashes an answer may carry on top (what a `hashes` message has room for).
const MAX_PROOF_HASHES: usize = 64;
/// Answers queued to one peer before its requests are rejected.
pub(super) const MAX_QUEUED_ANSWERS: usize = 16;
/// Answers and rejects queued to one peer before its requests are dropped unanswered.
pub(super) const MAX_QUEUED_REPLIES: usize = 64;
/// Layers this long or longer are made into a tree off the reader task.
const BUILD_OFF_TASK_FROM: usize = 4096;

/// A file's tree, built once by whoever asks first.
type TreeCell = Arc<tokio::sync::OnceCell<Arc<PieceTree>>>;

/// The trees of a torrent's files, by `pieces root`, built when first asked for.
#[derive(Default)]
pub(crate) struct PieceTreeCache {
    trees: Mutex<HashMap<[u8; 32], TreeCell>>,
}

/// Why a request is not answered with hashes.
#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    /// `hash reject`.
    Reject,
    /// Too many replies queued: no answer at all.
    Drop,
}

impl PeerHandler {
    /// Answers with the requested hashes and their proof, or with `hash reject` when we
    /// can't (an unknown file, a layer below the piece layer, a bad request, too many answers
    /// waiting for this peer).
    pub(super) async fn on_hash_request(&self, req: HashRequest) -> anyhow::Result<()> {
        if self.state.metadata.info.v2().is_none() {
            // A v1 torrent: BEP 52 messages are not ours to answer (as before v2 support),
            // and nothing is queued for a peer that keeps sending them.
            trace!(?req, "hash request for a v1 torrent, ignored");
            return Ok(());
        }
        let msg = match self.hash_answer(&req).await {
            Ok(hashes) => Message::Hashes(Hashes {
                request: req,
                hashes,
            }),
            Err(Refusal::Reject) => Message::HashReject(req),
            Err(Refusal::Drop) => {
                trace!(?req, "too many BEP 52 replies queued, request dropped");
                return Ok(());
            }
        };
        trace!(?req, served = matches!(msg, Message::Hashes(_)), "hash request");
        self.bep52_queued.fetch_add(1, Ordering::Relaxed);
        if let Err(e) = self.tx.send(WriterRequest::Message(msg)) {
            self.bep52_queued.fetch_sub(1, Ordering::Relaxed);
            return Err(e.into());
        }
        Ok(())
    }

    async fn hash_answer(&self, req: &HashRequest) -> Result<Vec<[u8; 32]>, Refusal> {
        let queued = self.bep52_queued.load(Ordering::Relaxed);
        if queued >= MAX_QUEUED_REPLIES {
            return Err(Refusal::Drop);
        }
        if queued >= MAX_QUEUED_ANSWERS
            || req.length == 0
            || req.length > MAX_HASHES_PER_REQUEST
            || !req.length.is_power_of_two()
            || !req.index.is_multiple_of(req.length)
            || req.index.checked_add(req.length).is_none()
        {
            return Err(Refusal::Reject);
        }
        let v2 = self.state.metadata.info.v2().ok_or(Refusal::Reject)?;
        let f = v2
            .files
            .iter()
            .find(|f| f.root == req.pieces_root.0)
            .ok_or(Refusal::Reject)?;
        let layer = f.layer.as_ref().ok_or(Refusal::Reject)?;
        // The layer must be inside the tree (the piece layer up to the root).
        let piece_level = librqbit_core::merkle::piece_layer_level(v2.piece_length);
        let height = layer.len().max(1).next_power_of_two().trailing_zeros();
        if req.base_layer < piece_level || req.base_layer - piece_level > height {
            return Err(Refusal::Reject);
        }
        let tree = self.piece_tree(f.root, layer.clone(), v2.piece_length).await;
        let hashes = tree
            .get_hashes(req.base_layer, req.index, req.length, req.proof_layers)
            .ok_or(Refusal::Reject)?;
        if hashes.len() > MAX_HASHES_PER_REQUEST as usize + MAX_PROOF_HASHES {
            return Err(Refusal::Reject);
        }
        Ok(hashes)
    }

    /// The tree of the file with this root, built once.
    async fn piece_tree(
        &self,
        root: [u8; 32],
        layer: Arc<[[u8; 32]]>,
        piece_length: u32,
    ) -> Arc<PieceTree> {
        let cell = self
            .state
            .piece_trees
            .trees
            .lock()
            .entry(root)
            .or_default()
            .clone();
        cell.get_or_init(|| async {
            if layer.len() < BUILD_OFF_TASK_FROM {
                return Arc::new(PieceTree::new(&layer, piece_length));
            }
            let spawner = self.state.shared.spawner.clone();
            spawner
                .block_in_place_with_semaphore(|| Arc::new(PieceTree::new(&layer, piece_length)))
                .await
        })
        .await
        .clone()
    }

    /// The writer sent one of this peer's BEP 52 replies.
    pub(super) fn on_bep52_reply_sent(&self) {
        let _ = self
            .bep52_queued
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::{
        net::SocketAddr,
        sync::atomic::{AtomicBool, AtomicUsize},
        time::Duration,
    };

    use librqbit_core::hash_id::{Id20, Id32};
    use parking_lot::Mutex;
    use peer_binary_protocol::{HashRequest, Message};
    use tokio::sync::mpsc::unbounded_channel;

    use super::super::{PeerFlowControl, PeerHandler};
    use super::*;
    use crate::{
        AddTorrentOptions, Session, SessionOptions, TorrentFormat, stream_connect::ConnectionKind,
    };

    pub(in super::super) type Rx = tokio::sync::mpsc::UnboundedReceiver<WriterRequest>;

    /// A session serving one file of 64 pieces of 16 KiB in `format`, and a peer handler for
    /// a peer of it whose writer is `Rx`.
    pub(in super::super) async fn serving(
        format: TorrentFormat,
    ) -> (tempfile::TempDir, Arc<Session>, Arc<super::super::TorrentStateLive>, PeerHandler, Rx) {
        let src = tempfile::tempdir().unwrap();
        let file = src.path().join("data.bin");
        std::fs::write(&file, vec![3u8; 64 * 16384]).unwrap();
        let created = crate::create_torrent(
            &file,
            crate::CreateTorrentOptions {
                piece_length: Some(16 * 1024),
                format,
                ..Default::default()
            },
            &crate::spawn_utils::BlockingSpawner::new(1),
        )
        .await
        .unwrap();
        let session = Session::new_with_opts(
            src.path().to_owned(),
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
                Some(AddTorrentOptions {
                    overwrite: true,
                    output_folder: Some(src.path().to_str().unwrap().to_owned()),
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
        let addr: SocketAddr = "127.0.0.1:1234".parse().unwrap();
        let (tx, rx) = unbounded_channel();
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
        (src, session, state, handler, rx)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hash_requests_are_checked_and_answers_bounded() {
        let (_src, session, state, handler, mut rx) = serving(TorrentFormat::V2).await;
        let root = state.metadata.info.v2().unwrap().files[0].root;        let req = |index, length, proof_layers| HashRequest {
            pieces_root: Id32::new(root),
            base_layer: 0,
            index,
            length,
            proof_layers,
        };
        async fn answer_of(
            handler: &PeerHandler,
            rx: &mut Rx,
            r: HashRequest,
        ) -> Option<WriterRequest> {
            handler.on_hash_request(r).await.unwrap();
            let got = rx.try_recv().ok();
            if got.is_some() {
                handler.on_bep52_reply_sent();
            }
            got
        }
        macro_rules! answer {
            ($r:expr) => {
                answer_of(&handler, &mut rx, $r).await
            };
        }
        let served = |m: Option<WriterRequest>| matches!(m, Some(WriterRequest::Message(Message::Hashes(_))));
        let rejected =
            |m: Option<WriterRequest>| matches!(m, Some(WriterRequest::Message(Message::HashReject(_))));

        // The whole layer, and a part of it with its proof.
        assert!(served(answer!(req(0, 64, 5))));
        assert!(served(answer!(req(8, 8, 5))));
        // More than 512, not a power of two, misaligned, past the layer, past the root,
        // a layer above the root, an unknown file.
        assert!(rejected(answer!(req(0, 1024, 0))));
        assert!(rejected(answer!(req(0, 3, 0))));
        assert!(rejected(answer!(req(4, 8, 0))));
        assert!(rejected(answer!(req(64, 64, 0))));
        assert!(rejected(answer!(req(0, 8, 6))));
        assert!(rejected(answer!(req(u32::MAX - 511, 512, 0))));
        let mut high = req(0, 1, 0);
        high.base_layer = 7;
        assert!(rejected(answer!(high)));
        let mut other = req(0, 8, 0);
        other.pieces_root = Id32::new([9; 32]);
        assert!(rejected(answer!(other)));

        // A peer that never reads: 16 answers, then rejects, then nothing more is queued.
        for i in 0..MAX_QUEUED_REPLIES + 20 {
            handler.on_hash_request(req(0, 8, 0)).await.unwrap();
            assert_eq!(
                handler.bep52_queued.load(Ordering::Relaxed),
                (i + 1).min(MAX_QUEUED_REPLIES)
            );
        }
        let mut kinds = (0, 0);
        while let Ok(m) = rx.try_recv() {
            match m {
                WriterRequest::Message(Message::Hashes(_)) => kinds.0 += 1,
                WriterRequest::Message(Message::HashReject(_)) => kinds.1 += 1,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(kinds, (MAX_QUEUED_ANSWERS, MAX_QUEUED_REPLIES - MAX_QUEUED_ANSWERS));
        // Once written, it is answered again; the tree was built once.
        for _ in 0..MAX_QUEUED_REPLIES {
            handler.on_bep52_reply_sent();
        }
        assert!(served(answer!(req(0, 8, 0))));
        assert_eq!(state.piece_trees.trees.lock().len(), 1);
        session.stop().await;
    }

    /// A v1 torrent has no hashes to give: its peers' hash requests get no answer at all, so
    /// nothing is queued for them (as before BEP 52 support).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v1_torrents_leave_hash_requests_unanswered() {
        let (_src, session, _state, handler, mut rx) = serving(TorrentFormat::V1).await;
        for _ in 0..1000 {
            handler
                .on_hash_request(HashRequest {
                    pieces_root: Id32::new([1; 32]),
                    base_layer: 0,
                    index: 0,
                    length: 8,
                    proof_layers: 0,
                })
                .await
                .unwrap();
        }
        assert!(rx.try_recv().is_err());
        assert_eq!(handler.bep52_queued.load(Ordering::Relaxed), 0);
        session.stop().await;
    }
}