//! Super seeding (BEP 16).
//!
//! While it is on and we have every piece, a peer that connects gets no bitfield. It is told
//! (with HAVE) about one piece at a time: the rarest one it lacks, counting both the
//! bitfields of the connected peers and the pieces already offered to others. The next
//! piece is offered when the offered one shows up in a HAVE: from this peer (it got it) or
//! from another one (it was passed on). Requests are served as usual.

use std::sync::atomic::Ordering;

use peer_binary_protocol::Message;
use tracing::trace;

use crate::{peer_connection::WriterRequest, type_aliases::PeerHandle};

use super::TorrentStateLive;

impl TorrentStateLive {
    /// Super seeding is on and every piece is here.
    pub(crate) fn super_seeding_active(&self) -> bool {
        self.shared.super_seeding.load(Ordering::SeqCst)
            && self.get_approx_have_bytes() >= self.lengths.total_length()
    }

    /// For each piece, how many live peers have it or were offered it.
    fn superseed_availability(&self) -> Vec<u32> {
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
            if let Some(piece) = live.superseed_offer {
                counts[piece.get_usize()] += 1;
            }
        }
        counts
    }

    /// Tells `addr` about the rarest piece it lacks, unless it is still waiting on one.
    /// Only peers that did not get our bitfield take part.
    pub(crate) fn superseed_offer_next(&self, addr: PeerHandle) {
        if !self.super_seeding_active() {
            return;
        }
        // Looked at first: counting every peer's pieces is much work for a HAVE that needs no
        // answer.
        let total = self.lengths.total_pieces();
        let wants_offer = self.peers.with_live(addr, |live| {
            live.superseed_hidden
                && live.superseed_offer.is_none()
                && live.bitfield_known
                && (0..total).any(|i| {
                    !live.bitfield.get(i as usize).is_some_and(|b| *b)
                        && !live.superseed_announced.contains(&i)
                })
        });
        if wants_offer != Some(true) {
            return;
        }
        let counts = self.superseed_availability();
        let offer = self
            .peers
            .with_live_mut(addr, "superseed_offer_next", |live| {
                if !live.superseed_hidden
                    || live.superseed_offer.is_some()
                    || !live.bitfield_known
                {
                    return None;
                }
                let has = |i: usize| live.bitfield.get(i).is_some_and(|b| *b);
                let index = (0..counts.len())
                    .filter(|&i| !has(i))
                    .filter(|&i| {
                        u32::try_from(i).is_ok_and(|i| !live.superseed_announced.contains(&i))
                    })
                    .min_by_key(|&i| (counts[i], rand::random::<u32>()))?;
                let piece = self
                    .lengths
                    .validate_piece_index(u32::try_from(index).ok()?)?;
                live.superseed_offer = Some(piece);
                live.superseed_announced.insert(piece.get());
                Some((piece, live.tx.clone()))
            })
            .flatten();
        if let Some((piece, tx)) = offer {
            trace!(?addr, %piece, "super seeding: offering piece");
            let _ = tx.send(WriterRequest::Message(Message::Have(piece.get())));
        }
    }

    /// `from` announced `piece`. Every peer that was offered it gets its next piece: the
    /// sender got it, or it reached the sender from the peer we gave it to. The sender gets
    /// one too if it waits for none.
    pub(crate) fn superseed_on_have(&self, from: PeerHandle, piece: u32) {
        if !self.super_seeding_active() {
            return;
        }
        let mut waiting = Vec::new();
        for mut entry in self.peers.states.iter_mut() {
            let addr = *entry.key();
            if let Some(live) = entry.value_mut().get_live_mut()
                && live.superseed_offer.is_some_and(|p| p.get() == piece)
            {
                live.superseed_offer = None;
                waiting.push(addr);
            }
        }
        if !waiting.contains(&from) {
            waiting.push(from);
        }
        for addr in waiting {
            self.superseed_offer_next(addr);
        }
    }

    /// Super seeding was switched on or off for this live torrent.
    pub(crate) fn on_super_seeding_changed(&self, on: bool) {
        let live_peers: Vec<PeerHandle> = self
            .peers
            .states
            .iter()
            .filter(|e| e.value().get_live().is_some())
            .map(|e| *e.key())
            .collect();
        if on {
            // Peers that already have our bitfield know everything; only those without it
            // (connected during an earlier spell of super seeding) get offers.
            for addr in live_peers {
                self.superseed_offer_next(addr);
            }
            return;
        }
        let have: Vec<u32> = {
            let g = self.lock_read("superseed_off");
            let Ok(chunks) = g.get_chunks() else {
                return;
            };
            let total = self.lengths.total_pieces() as usize;
            chunks
                .get_have_pieces()
                .as_slice()
                .iter_ones()
                .filter(|&i| i < total)
                .filter_map(|i| u32::try_from(i).ok())
                .collect()
        };
        for addr in live_peers {
            let msgs = self
                .peers
                .with_live_mut(addr, "superseed_off", |live| {
                    live.superseed_offer = None;
                    if !std::mem::take(&mut live.superseed_hidden) {
                        return None;
                    }
                    let unknown: Vec<u32> = have
                        .iter()
                        .copied()
                        .filter(|p| !live.superseed_announced.contains(p))
                        .filter(|&p| {
                            !live
                                .bitfield
                                .get(p as usize)
                                .is_some_and(|b| *b)
                        })
                        .collect();
                    live.superseed_announced.clear();
                    Some((live.tx.clone(), unknown))
                })
                .flatten();
            if let Some((tx, unknown)) = msgs {
                for piece in unknown {
                    if tx
                        .send(WriterRequest::Message(Message::Have(piece)))
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    }
}
