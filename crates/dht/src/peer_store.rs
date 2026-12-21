use std::{collections::VecDeque, net::SocketAddr, str::FromStr, sync::atomic::AtomicU32};

use bencode::ByteBufOwned;
use chrono::{DateTime, Utc};
use librqbit_core::{compact_ip::CompactSocketAddr, hash_id::Id20};
use parking_lot::RwLock;
use rand::Rng;
use serde::{
    Deserialize, Serialize,
    ser::{SerializeMap, SerializeStruct},
};
use tracing::trace;

use crate::bprotocol::{AnnouncePeer, Want};

/// BoltTorrent: the answer fits a packet, and a short question with a forged address does not
/// send a long one to somebody else.
const MAX_PEERS_IN_ANSWER: usize = 50;
/// BoltTorrent: of one torrent. One host could fill the store alone, a port at a time.
const MAX_PEERS_PER_IP: usize = 8;

#[derive(Serialize, Deserialize)]
struct StoredToken {
    token: [u8; 4],
    #[serde(serialize_with = "crate::utils::serialize_id20")]
    node_id: Id20,
    addr: SocketAddr,
}

#[derive(Serialize, Deserialize)]
struct StoredPeer {
    addr: SocketAddr,
    time: DateTime<Utc>,
}

impl StoredPeer {
    // Keep an announcement through two 15-minute refresh periods. A timestamp far
    // in the future (clock correction) must not occupy a slot indefinitely either.
    fn current(&self, now: DateTime<Utc>) -> bool {
        (now - self.time).abs() < chrono::Duration::minutes(30)
    }
}

pub struct PeerStore {
    self_id: Id20,
    max_remembered_tokens: u32,
    max_remembered_peers: u32,
    max_distance: Id20,
    tokens: RwLock<VecDeque<StoredToken>>,
    peers: dashmap::DashMap<Id20, Vec<StoredPeer>>,
    peers_len: AtomicU32,
}

impl Serialize for PeerStore {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        struct SerializePeers<'a> {
            peers: &'a dashmap::DashMap<Id20, Vec<StoredPeer>>,
        }

        impl Serialize for SerializePeers<'_> {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                let mut m = serializer.serialize_map(None)?;
                for entry in self.peers.iter() {
                    m.serialize_entry(&entry.key().as_string(), &entry.value())?;
                }
                m.end()
            }
        }

        let mut s = serializer.serialize_struct("PeerStore", 7)?;
        s.serialize_field("self_id", &self.self_id.as_string())?;
        s.serialize_field("max_remembered_tokens", &self.max_remembered_tokens)?;
        s.serialize_field("max_remembered_peers", &self.max_remembered_peers)?;
        s.serialize_field("max_distance", &self.max_distance.as_string())?;
        s.serialize_field("tokens", &*self.tokens.read())?;
        s.serialize_field("peers", &SerializePeers { peers: &self.peers })?;
        s.serialize_field(
            "peers_len",
            &self.peers_len.load(std::sync::atomic::Ordering::SeqCst),
        )?;
        s.end()
    }
}

impl<'de> Deserialize<'de> for PeerStore {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Tmp {
            self_id: Id20,
            max_remembered_tokens: u32,
            max_remembered_peers: u32,
            max_distance: Id20,
            tokens: VecDeque<StoredToken>,
            peers: dashmap::DashMap<Id20, Vec<StoredPeer>>,
        }

        Tmp::deserialize(deserializer).map(|tmp| Self {
            self_id: tmp.self_id,
            max_remembered_tokens: tmp.max_remembered_tokens,
            max_remembered_peers: tmp.max_remembered_peers,
            max_distance: tmp.max_distance,
            tokens: RwLock::new(tmp.tokens),
            peers_len: AtomicU32::new(tmp.peers.iter().map(|e| e.value().len() as u32).sum()),
            peers: tmp.peers,
        })
    }
}

impl PeerStore {
    pub fn new(self_id: Id20) -> Self {
        Self {
            self_id,
            max_remembered_tokens: 1000,
            max_remembered_peers: 1000,
            max_distance: Id20::from_str("00000fffffffffffffffffffffffffffffffffff").unwrap(),
            tokens: RwLock::new(VecDeque::new()),
            peers: dashmap::DashMap::new(),
            peers_len: AtomicU32::new(0),
        }
    }

    pub fn gen_token_for(&self, node_id: Id20, addr: SocketAddr) -> [u8; 4] {
        let mut token = [0u8; 4];
        rand::rng().fill_bytes(&mut token);
        let mut tokens = self.tokens.write();
        tokens.push_back(StoredToken {
            token,
            addr,
            node_id,
        });
        if tokens.len() > self.max_remembered_tokens as usize {
            tokens.pop_front();
        }
        token
    }

    pub fn store_peer(&self, announce: &AnnouncePeer<ByteBufOwned>, mut addr: SocketAddr) -> bool {
        // If the info_hash in announce is too far away from us, don't store it.
        // If the token doesn't match, don't store it.
        // If we are out of capacity, don't store it.
        // Otherwise, store it.
        if announce.info_hash.distance(&self.self_id) > self.max_distance {
            trace!("peer store: info_hash too far to store");
            return false;
        }
        if !self.tokens.read().iter().any(|t| {
            t.token[..] == announce.token.as_ref()[..] && t.addr == addr && t.node_id == announce.id
        }) {
            trace!("peer store: can't find this token / addr combination");
            return false;
        }

        if announce.implied_port == 0 {
            addr.set_port(announce.port);
        }

        use dashmap::mapref::entry::Entry;
        use std::sync::atomic::Ordering;
        let mut entry = self.peers.entry(announce.info_hash);
        if let Entry::Occupied(occ) = &mut entry {
            if let Some(s) = occ.get_mut().iter_mut().find(|s| s.addr == addr) {
                s.time = Utc::now();
                return true;
            }
            let same_ip = occ.get().iter().filter(|s| s.addr.ip() == addr.ip());
            if same_ip.count() >= MAX_PEERS_PER_IP {
                trace!("peer store: enough peers of this address");
                return false;
            }
        }
        if self
            .peers_len
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                (n < self.max_remembered_peers).then(|| n + 1)
            })
            .is_err()
        {
            trace!("peer store: out of capacity");
            return false;
        }
        entry.or_default().push(StoredPeer {
            addr,
            time: Utc::now(),
        });
        true
    }

    pub fn get_for_info_hash(&self, info_hash: Id20, want: Want) -> Vec<CompactSocketAddr> {
        if let Some(stored_peers) = self.peers.get(&info_hash) {
            let now = Utc::now();
            return stored_peers
                .iter()
                .rev()
                .filter(|p| {
                    p.current(now) && matches!(
                        (p.addr, want),
                        (SocketAddr::V6(..), Want::V6 | Want::Both)
                            | (SocketAddr::V4(..), Want::V4 | Want::Both)
                    )
                })
                .map(|p| p.addr.into())
                .take(MAX_PEERS_IN_ANSWER)
                .collect();
        }
        Vec::new()
    }

    pub fn garbage_collect_peers(&self) {
        let now = Utc::now();
        self.peers.retain(|_, peers| {
            let before = peers.len();
            peers.retain(|peer| peer.current(now));
            self.peers_len.fetch_sub(
                (before - peers.len()) as u32,
                std::sync::atomic::Ordering::SeqCst,
            );
            !peers.is_empty()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_host_cannot_fill_the_store_and_an_answer_is_short() {
        let id = Id20::default();
        let store = PeerStore::new(id);
        for ip in 1..=100u8 {
            let addr = SocketAddr::from(([10, 0, 0, ip], 6100));
            for port in 1..=20 {
                let announce = AnnouncePeer {
                    id,
                    info_hash: id,
                    port,
                    implied_port: 0,
                    token: store.gen_token_for(id, addr).to_vec().into(),
                };
                let stored = store.store_peer(&announce, addr);
                assert_eq!(stored, usize::from(port) <= MAX_PEERS_PER_IP, "{port}");
            }
        }
        assert_eq!(store.get_for_info_hash(id, Want::V4).len(), MAX_PEERS_IN_ANSWER);
    }

    #[test]
    fn expired_peers_disappear_on_read_and_release_capacity_after_restart() {
        let id = Id20::default();
        let mut store = PeerStore::new(id);
        store.max_remembered_peers = 2;
        let addr = "127.0.0.1:6100".parse().unwrap();
        let mut announce = AnnouncePeer {
            id,
            info_hash: id,
            port: 6101,
            implied_port: 0,
            token: store.gen_token_for(id, addr).to_vec().into(),
        };
        assert!(store.store_peer(&announce, addr));
        store.peers.get_mut(&id).unwrap()[0].time -= chrono::Duration::hours(1);
        announce.port = 6102;
        assert!(store.store_peer(&announce, addr));
        let stored = serde_json::to_vec(&store).unwrap();
        let restored: PeerStore = serde_json::from_slice(&stored).unwrap();
        assert_eq!(restored.get_for_info_hash(id, Want::V4).len(), 1);
        announce.port = 6103;
        assert!(!restored.store_peer(&announce, addr));
        restored.garbage_collect_peers();
        restored.garbage_collect_peers();
        assert!(restored.store_peer(&announce, addr));
        assert!(restored.store_peer(&announce, addr));
        assert_eq!(restored.get_for_info_hash(id, Want::V4).len(), 2);
        assert_eq!(
            restored.peers_len.load(std::sync::atomic::Ordering::SeqCst),
            2
        );
    }
}
