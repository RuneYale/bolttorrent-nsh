//! BoltTorrent: I2P peer exchange (`i2p_pex`, libtorrent 2.1, the I2P BitTorrent spec): ut_pex
//! with 32-byte destination hashes in `added` / `dropped`, sent only over I2P connections and
//! listing only I2P peers. Like libtorrent: a full list 10 s after the handshake, then a
//! difference every minute, at most 50 peers per message; `dropped` and the flags of incoming
//! messages are ignored.

use super::*;
use crate::i2p::{I2P_PEX_MAX_PEERS, PeerNet, i2p_pex_added, i2p_pex_message, is_i2p_addr};

/// Most peers taken from one incoming message.
const MAX_TAKEN: usize = 200;
/// Least time between two incoming messages taken from one peer (libtorrent sends one a
/// minute); messages that come sooner are ignored.
pub(super) const MIN_INTERVAL: Duration = Duration::from_secs(45);

impl TorrentStateLive {
    /// Live I2P peers of the torrent but `except`.
    fn live_i2p_peers(&self, except: SocketAddr) -> HashSet<SocketAddr> {
        self.peers
            .states
            .iter()
            .filter(|e| {
                *e.key() != except
                    && is_i2p_addr(e.key())
                    && matches!(e.value().get_state(), PeerState::Live(_))
            })
            .map(|e| *e.key())
            .collect()
    }

    pub(super) async fn task_send_i2p_pex_to_peer(
        self: Arc<Self>,
        this_peer: SocketAddr,
        tx: PeerTx,
        msg_id: u8,
    ) -> anyhow::Result<()> {
        tokio::time::sleep(Duration::from_secs(10)).await;
        let mut told: HashSet<SocketAddr> = HashSet::new();
        // Right after the first look; then once a minute. While this peer has been told of
        // nobody, look every 10 s instead: a peer that came when it was alone hears of the
        // next ones 10 s after they come, not a minute later. Two messages are still a minute
        // apart at least (a check that sends nothing sends nothing).
        let mut wait = Duration::ZERO;
        loop {
            tokio::time::sleep(wait).await;
            if tx.is_closed() {
                return Ok(());
            }
            let live = self.live_i2p_peers(this_peer);
            let hash_of = |a: &SocketAddr| i2p_sam::addr::lookup(a).map(|k| (*a, k.hash));
            let added: Vec<(SocketAddr, [u8; 32])> = live
                .difference(&told)
                .filter_map(hash_of)
                .take(I2P_PEX_MAX_PEERS)
                .collect();
            let dropped: Vec<(SocketAddr, [u8; 32])> = told
                .difference(&live)
                .filter_map(hash_of)
                .take(I2P_PEX_MAX_PEERS)
                .collect();
            if added.is_empty() && dropped.is_empty() {
                wait = Duration::from_secs(if told.is_empty() { 10 } else { 60 });
                continue;
            }
            wait = Duration::from_secs(60);
            let body = i2p_pex_message(
                &added.iter().map(|(_, h)| *h).collect::<Vec<_>>(),
                &dropped.iter().map(|(_, h)| *h).collect::<Vec<_>>(),
            );
            if tx.send(WriterRequest::ExtendedRaw(msg_id, body)).is_err() {
                return Ok(());
            }
            for (a, _) in &dropped {
                told.remove(a);
            }
            told.extend(added.iter().map(|(a, _)| *a));
        }
    }
}

impl PeerHandler {
    /// Which peers the torrent takes, and whether I2P PEX is on in the session.
    fn torrent_net(&self) -> (PeerNet, bool) {
        match self.state.shared.session.upgrade() {
            Some(s) => (
                s.peer_net_for(self.state.shared.trackers.read().iter()),
                s.i2p_pex(),
            ),
            None => (PeerNet::Ip, false),
        }
    }

    /// I2P PEX with this peer: an I2P connection of a public torrent that takes I2P peers.
    pub(super) fn i2p_pex_on(&self) -> bool {
        if !is_i2p_addr(&self.addr) || self.state.metadata.info.info().private {
            return false;
        }
        let (net, pex) = self.torrent_net();
        pex && net.i2p()
    }

    /// ut_pex (IP peers): not for an I2P torrent without mixed mode.
    pub(super) fn ut_pex_on(&self) -> bool {
        self.torrent_net().0.ip()
    }

    pub(super) fn on_i2p_pex(&self, msg: &bencode::BencodeValue<ByteBuf<'_>>) {
        if !self.take_pex_message() {
            return;
        }
        for hash in i2p_pex_added(msg).into_iter().take(MAX_TAKEN) {
            let Some(addr) = i2p_sam::addr::remember_hash(hash) else {
                continue;
            };
            if addr == self.addr {
                continue;
            }
            if let Err(e) = self.state.add_peer_if_not_seen(addr) {
                debug!("I2P PEX: cannot add a peer: {e:#}");
                return;
            }
            self.state.peers.with_peer_mut(addr, "pex_source", |p| {
                p.sources |= peer::PEER_SOURCE_PEX;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::TorrentFormat;

    use super::super::v2_hashes::tests::serving;

    fn pex_of(hashes: &[[u8; 32]]) -> Vec<u8> {
        crate::i2p::i2p_pex_message(hashes, &[])
    }

    /// One I2P PEX message is taken from a peer per interval; a flood in between is ignored.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn i2p_pex_from_one_peer_is_rate_limited() {
        let (_src, session, state, handler, _rx) = serving(TorrentFormat::V1).await;
        let first: Vec<[u8; 32]> = (0..3u8).map(|i| [0x40 + i; 32]).collect();
        let second: Vec<[u8; 32]> = (0..3u8).map(|i| [0x60 + i; 32]).collect();
        let known = |h: &[u8; 32]| {
            state
                .peers
                .states
                .iter()
                .any(|e| i2p_sam::addr::lookup(e.key()).is_some_and(|k| &k.hash == h))
        };
        let body = pex_of(&first);
        handler.on_i2p_pex(&bencode::dyn_from_bytes(&body).unwrap());
        assert!(first.iter().all(known));
        let body = pex_of(&second);
        handler.on_i2p_pex(&bencode::dyn_from_bytes(&body).unwrap());
        assert!(!second.iter().any(known), "too soon: ignored");
        // After the interval it is taken again.
        *handler.pex_taken_at.lock() =
            Some(std::time::Instant::now() - super::MIN_INTERVAL - std::time::Duration::from_secs(1));
        handler.on_i2p_pex(&bencode::dyn_from_bytes(&body).unwrap());
        assert!(second.iter().all(known));
        session.stop().await;
    }
}
