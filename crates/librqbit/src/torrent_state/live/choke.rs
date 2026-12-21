//! BoltTorrent: choking of the peers of one live torrent, for upload slots
//! ([`crate::peer_rules`]). rqbit unchokes every peer as soon as it connects; with upload slots
//! the session's choker ([`crate::choker`]) decides who gets data.

use std::{net::SocketAddr, sync::atomic::Ordering};

use librqbit_core::lengths::ChunkInfo;
use peer_binary_protocol::Message;
use tracing::trace;

use crate::{peer_connection::WriterRequest, type_aliases::PeerHandle};

use super::TorrentStateLive;

/// A live peer as the choker sees it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ChokeCandidate {
    pub addr: SocketAddr,
    /// It sent "interested" (and no "not interested" since).
    pub interested: bool,
    /// It has every piece: it never needs data from us.
    pub seeder: bool,
    /// We choke it.
    pub choked: bool,
    /// Bytes we sent it and it sent us, since it connected.
    pub uploaded: u64,
    pub fetched: u64,
}

impl TorrentStateLive {
    pub(crate) fn choke_candidates(&self) -> Vec<ChokeCandidate> {
        self.peers
            .states
            .iter()
            .filter_map(|e| {
                let live = e.value().get_live()?;
                let counters = &e.value().stats.counters;
                Some(ChokeCandidate {
                    addr: *e.key(),
                    interested: live.interested_msg,
                    seeder: live.seeder,
                    choked: live.am_choking,
                    uploaded: counters.uploaded_bytes.load(Ordering::Relaxed),
                    fetched: counters.fetched_bytes.load(Ordering::Relaxed),
                })
            })
            .collect()
    }

    /// Chokes or unchokes `addr`; sends the message only when that changes.
    pub(crate) fn set_peer_choked(&self, addr: PeerHandle, choked: bool) {
        let tx = self
            .peers
            .with_live_mut(addr, "set_peer_choked", |live| {
                if live.am_choking == choked {
                    return None;
                }
                live.am_choking = choked;
                if choked {
                    // Its outstanding requests are discarded: those still queued are dropped
                    // when their turn comes ([`Self::upload_still_wanted`]).
                    live.choke_epoch = live.choke_epoch.wrapping_add(1);
                }
                Some(live.tx.clone())
            })
            .flatten();
        if let Some(tx) = tx {
            trace!(?addr, choked, "choker");
            let _ = tx.send(WriterRequest::Message(if choked {
                Message::Choke
            } else {
                Message::Unchoke
            }));
        }
    }

    /// We choke `addr`: its requests are not served.
    pub(crate) fn is_peer_choked(&self, addr: PeerHandle) -> bool {
        self.peers
            .with_live(addr, |live| live.am_choking)
            .unwrap_or(false)
    }

    /// A request from `addr` that arrives now: `None` if we choke it (the request is dropped),
    /// else the choke epoch to check when the request's turn comes.
    pub(crate) fn upload_epoch(&self, addr: PeerHandle) -> Option<u32> {
        self.peers
            .with_live(addr, |live| (!live.am_choking).then_some(live.choke_epoch))
            .unwrap_or(Some(0))
    }

    /// A request for `chunk` taken at `epoch` may still be served: no choke and no cancel came
    /// since.
    pub(crate) fn upload_still_wanted(
        &self,
        addr: PeerHandle,
        epoch: u32,
        chunk: &ChunkInfo,
    ) -> bool {
        self.peers
            .with_live(addr, |live| {
                !live.am_choking
                    && live.choke_epoch == epoch
                    && !live.cancelled_uploads.contains(chunk)
            })
            .unwrap_or(true)
    }

    /// Sends every live peer our extended handshake again, so it learns a changed request cap
    /// (`reqq`) without reconnecting.
    pub(crate) fn readvertise_extended_handshake(&self) {
        for e in self.peers.states.iter() {
            if let Some(live) = e.value().get_live() {
                let _ = live.tx.send(WriterRequest::ExtendedHandshakeUpdate);
            }
        }
    }

    /// A peer said "interested" or "not interested".
    pub(crate) fn on_peer_interest(&self, addr: PeerHandle, interested: bool) {
        let changed = self
            .peers
            .with_live_mut(addr, "on_peer_interest", |live| {
                std::mem::replace(&mut live.interested_msg, interested) != interested
            })
            .unwrap_or(false);
        if changed
            && interested
            && let Some(session) = self.shared.session.upgrade()
            && session.peer_rules.slots_limited()
        {
            session.peer_rules.wake_choker.notify_one();
        }
    }
}
