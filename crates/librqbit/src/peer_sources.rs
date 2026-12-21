//! Where the session learned of each peer of a torrent: the trackers, DHT or local discovery
//! (qBittorrent's H and L flags; PEX is kept on the peer itself). The session's peer stream
//! mixes these sources, so each one is noted as it goes by.

use std::{collections::HashMap, net::SocketAddr};

use librqbit_core::hash_id::Id20;
use parking_lot::RwLock;

/// Past this many addresses new ones are not noted: a busy DHT can name very many peers.
const MAX_NOTED: usize = 200_000;

#[derive(Default)]
pub(crate) struct PeerSources {
    map: RwLock<HashMap<(Id20, SocketAddr), u8>>,
}

impl PeerSources {
    pub fn note(&self, info_hash: Id20, addr: SocketAddr, source: u8) {
        let mut map = self.map.write();
        if let Some(mask) = map.get_mut(&(info_hash, addr)) {
            *mask |= source;
        } else if map.len() < MAX_NOTED {
            map.insert((info_hash, addr), source);
        }
    }

    pub fn of(&self, info_hash: Id20, addr: SocketAddr) -> u8 {
        self.map
            .read()
            .get(&(info_hash, addr))
            .copied()
            .unwrap_or(0)
    }

    pub fn forget(&self, info_hash: Id20) {
        self.map.write().retain(|(h, _), _| *h != info_hash);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::torrent_state::live::peer::{PEER_SOURCE_DHT, PEER_SOURCE_TRACKER};

    #[test]
    fn sources_add_up_and_go_with_the_torrent() {
        let s = PeerSources::default();
        let h = Id20::new([1; 20]);
        let a: SocketAddr = "1.2.3.4:5".parse().unwrap();
        s.note(h, a, PEER_SOURCE_DHT);
        s.note(h, a, PEER_SOURCE_TRACKER);
        assert_eq!(s.of(h, a), PEER_SOURCE_DHT | PEER_SOURCE_TRACKER);
        assert_eq!(s.of(Id20::new([2; 20]), a), 0);
        s.forget(h);
        assert_eq!(s.of(h, a), 0);
    }
}
