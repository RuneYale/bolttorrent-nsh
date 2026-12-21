//! I2P peers inside an engine that keys peers by `SocketAddr`.
//!
//! Each I2P peer gets a stand-in address in 240.0.0.0/4 (IPv4 "reserved for future use",
//! never routed, so no real peer has one), made from its destination hash: the same peer gets
//! the same address from a tracker, from PEX and when it connects to us. The registry maps it
//! back to the hash and, once known, the whole destination.
//!
//! The registry is shared by the process: a hash names the same peer for every session.

use std::{
    collections::{BTreeMap, HashMap},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::LazyLock,
};

use parking_lot::Mutex;

use crate::codec::{Destination, b32_name, short_b32};

/// Most entries kept; past it the least recently used peer known by its hash alone goes
/// first (then the least recently used one with a destination).
const MAX_ENTRIES: usize = 100_000;
/// Stand-ins tried for one hash when the first is taken by another peer.
const CANDIDATES: usize = 5;

#[derive(Clone, Debug)]
pub struct KnownPeer {
    pub hash: [u8; 32],
    pub destination: Option<Destination>,
}

struct Entry {
    peer: KnownPeer,
    used: u64,
}

/// Stand-ins and the peers behind them. A peer known only by its hash (from a tracker or
/// PEX, which anyone can make up) never takes the place of another peer; a whole
/// destination (a peer that connected, a tracker's full answer) may take the place of a
/// hash-only one.
struct Registry {
    max: usize,
    entries: HashMap<SocketAddr, Entry>,
    by_hash: HashMap<[u8; 32], SocketAddr>,
    /// Use order of the entries known by hash only, and of those with a destination.
    lru_hash_only: BTreeMap<u64, SocketAddr>,
    lru_full: BTreeMap<u64, SocketAddr>,
    tick: u64,
}

impl Registry {
    fn new(max: usize) -> Self {
        Self {
            max,
            entries: HashMap::new(),
            by_hash: HashMap::new(),
            lru_hash_only: BTreeMap::new(),
            lru_full: BTreeMap::new(),
            tick: 0,
        }
    }

    fn lru_of(&mut self, full: bool) -> &mut BTreeMap<u64, SocketAddr> {
        if full {
            &mut self.lru_full
        } else {
            &mut self.lru_hash_only
        }
    }

    fn touch(&mut self, addr: SocketAddr) {
        self.tick += 1;
        let tick = self.tick;
        let Some(e) = self.entries.get_mut(&addr) else {
            return;
        };
        let (old, full) = (e.used, e.peer.destination.is_some());
        e.used = tick;
        let lru = self.lru_of(full);
        lru.remove(&old);
        lru.insert(tick, addr);
    }

    fn remove(&mut self, addr: &SocketAddr) {
        if let Some(e) = self.entries.remove(addr) {
            self.by_hash.remove(&e.peer.hash);
            let full = e.peer.destination.is_some();
            self.lru_of(full).remove(&e.used);
        }
    }

    fn make_room(&mut self) {
        while self.entries.len() >= self.max {
            let oldest = self
                .lru_hash_only
                .first_key_value()
                .or_else(|| self.lru_full.first_key_value())
                .map(|(_, a)| *a);
            match oldest {
                Some(a) => self.remove(&a),
                None => break,
            }
        }
    }

    fn put(&mut self, addr: SocketAddr, peer: KnownPeer) {
        self.make_room();
        self.tick += 1;
        let full = peer.destination.is_some();
        self.by_hash.insert(peer.hash, addr);
        let tick = self.tick;
        self.lru_of(full).insert(tick, addr);
        self.entries.insert(addr, Entry { peer, used: tick });
    }

    fn insert(&mut self, hash: [u8; 32], destination: Option<Destination>) -> Option<SocketAddr> {
        if let Some(&addr) = self.by_hash.get(&hash) {
            if let Some(d) = destination {
                let e = self.entries.get_mut(&addr).expect("registry index");
                if e.peer.destination.is_none() {
                    // Moves from the hash-only order to the other.
                    let used = e.used;
                    e.peer.destination = Some(d);
                    self.lru_hash_only.remove(&used);
                    self.lru_full.insert(used, addr);
                }
            }
            self.touch(addr);
            return Some(addr);
        }
        let candidates = candidates(&hash);
        if let Some(free) = candidates
            .iter()
            .find(|a| !self.entries.contains_key(*a))
            .copied()
        {
            self.put(
                free,
                KnownPeer {
                    hash,
                    destination,
                },
            );
            return Some(free);
        }
        // Every stand-in of this hash is taken by other peers. A whole destination takes the
        // place of a hash-only one, never of another whole destination: those keep theirs and
        // this peer gets none.
        let destination = destination?;
        let taken = candidates.iter().find(|a| {
            self.entries
                .get(*a)
                .is_some_and(|e| e.peer.destination.is_none())
        })?;
        let taken = *taken;
        self.remove(&taken);
        self.put(
            taken,
            KnownPeer {
                hash,
                destination: Some(destination),
            },
        );
        Some(taken)
    }

    fn lookup(&mut self, addr: &SocketAddr) -> Option<KnownPeer> {
        let peer = self.entries.get(addr)?.peer.clone();
        self.touch(*addr);
        Some(peer)
    }
}

static REGISTRY: LazyLock<Mutex<Registry>> =
    LazyLock::new(|| Mutex::new(Registry::new(MAX_ENTRIES)));

/// Whether the address is an I2P peer's stand-in.
pub fn is_i2p(addr: &SocketAddr) -> bool {
    is_i2p_ip(&addr.ip())
}

/// Whether the IP is in the stand-ins' range.
pub fn is_i2p_ip(ip: &std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(a) => a.octets()[0] & 0xF0 == 0xF0,
        std::net::IpAddr::V6(_) => false,
    }
}

/// The stand-in address of a destination hash: 28 bits of the hash after 240.0.0.0/4 and 16
/// bits for the port (never 0). Another peer may hold it already (44 bits); the registry
/// then gives the hash one of its other stand-ins ([`candidates`]).
pub fn stand_in(hash: &[u8; 32]) -> SocketAddr {
    let ip = 0xF000_0000 | (u32::from_be_bytes([hash[0], hash[1], hash[2], hash[3]]) >> 4);
    let port = u16::from_be_bytes([hash[4], hash[5]]).max(1);
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::from(ip), port))
}

/// The stand-ins a hash may get, in order: from bytes 0..6 of the hash, then 6..12, ...
fn candidates(hash: &[u8; 32]) -> [SocketAddr; CANDIDATES] {
    std::array::from_fn(|i| {
        let mut h = *hash;
        h.rotate_left(6 * i);
        stand_in(&h)
    })
}

/// Notes a peer known by its hash only (a compact tracker answer, I2P PEX). None when every
/// stand-in the hash may have belongs to another peer.
pub fn remember_hash(hash: [u8; 32]) -> Option<SocketAddr> {
    REGISTRY.lock().insert(hash, None)
}

/// Notes a peer whose whole destination is known. None when every stand-in its hash may have
/// belongs to another peer whose whole destination is known (those are never pushed out).
pub fn remember(destination: &Destination) -> Option<SocketAddr> {
    REGISTRY
        .lock()
        .insert(destination.hash(), Some(destination.clone()))
}

pub fn lookup(addr: &SocketAddr) -> Option<KnownPeer> {
    if !is_i2p(addr) {
        return None;
    }
    REGISTRY.lock().lookup(addr)
}
/// The `.b32.i2p` name of an I2P peer's stand-in address.
pub fn b32_of(addr: &SocketAddr) -> Option<String> {
    lookup(addr).map(|p| b32_name(&p.hash))
}

/// A short `.b32.i2p` name for tables.
pub fn short_b32_of(addr: &SocketAddr) -> Option<String> {
    lookup(addr).map(|p| short_b32(&p.hash))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stand_in_addresses() {
        let mut hash = [0xAB; 32];
        let a = stand_in(&hash);
        assert!(is_i2p(&a));
        assert_eq!(a, stand_in(&hash));
        hash[0] = 0;
        hash[4] = 0;
        hash[5] = 0;
        let b = stand_in(&hash);
        assert!(is_i2p(&b));
        assert_ne!(a, b);
        assert_eq!(b.port(), 1);
        for real in ["1.2.3.4:5", "239.255.255.255:1", "[::1]:3", "[f000::1]:3"] {
            assert!(!is_i2p(&real.parse().unwrap()), "{real}");
        }
    }

    #[test]
    fn registry_keeps_the_whole_destination() {
        let mut raw: Vec<u8> = (0..384u32).map(|i| (i * 7 + 1) as u8).collect();
        raw.extend_from_slice(&[5, 0, 4, 0, 7, 0, 0]);
        let dest = Destination::from_bytes(raw).unwrap();
        let by_hash = remember_hash(dest.hash()).unwrap();
        let known = lookup(&by_hash).unwrap();
        assert_eq!(known.hash, dest.hash());
        assert!(known.destination.is_none());
        // The same peer from a full destination: same address, now with the destination.
        assert_eq!(remember(&dest), Some(by_hash));
        assert_eq!(lookup(&by_hash).unwrap().destination, Some(dest.clone()));
        // A hash alone again keeps it.
        remember_hash(dest.hash());
        assert_eq!(lookup(&by_hash).unwrap().destination, Some(dest.clone()));
        assert_eq!(b32_of(&by_hash), Some(dest.b32()));
        assert!(lookup(&"1.2.3.4:5".parse().unwrap()).is_none());
    }

    fn dest(seed: u8) -> Destination {
        let mut raw: Vec<u8> = (0..384u32).map(|i| (i as u8).wrapping_mul(31) ^ seed).collect();
        raw.extend_from_slice(&[5, 0, 4, 0, 7, 0, 0]);
        Destination::from_bytes(raw).unwrap()
    }

    /// A hash whose first stand-in is `like`'s (the same 44 bits), the rest different.
    fn colliding(like: &[u8; 32], tag: u8) -> [u8; 32] {
        let mut h = [tag; 32];
        h[..6].copy_from_slice(&like[..6]);
        h
    }

    #[test]
    fn a_hash_alone_never_takes_another_peers_place() {
        let mut reg = Registry::new(100);
        let d = dest(1);
        let real = reg.insert(d.hash(), Some(d.clone())).unwrap();
        assert_eq!(real, stand_in(&d.hash()));
        // The same 44 bits from PEX: another stand-in, the real peer keeps its own.
        let fake = colliding(&d.hash(), 9);
        let other = reg.insert(fake, None).unwrap();
        assert_ne!(other, real);
        assert_eq!(reg.lookup(&real).unwrap().destination, Some(d.clone()));
        assert_eq!(reg.lookup(&other).unwrap().hash, fake);
        // Asked again, each hash keeps its stand-in.
        assert_eq!(reg.insert(fake, None), Some(other));
        assert_eq!(reg.insert(d.hash(), None), Some(real));
    }

    #[test]
    fn a_destination_takes_back_stand_ins_filled_by_made_up_hashes() {
        let mut reg = Registry::new(100);
        let d = dest(2);
        // Every stand-in of the peer's hash taken by made-up hashes first.
        for (i, slot) in candidates(&d.hash()).iter().enumerate() {
            let mut h = [0xEE - i as u8; 32];
            // A hash whose first stand-in is this slot.
            let mut rot = d.hash();
            rot.rotate_left(6 * i);
            h[..6].copy_from_slice(&rot[..6]);
            assert_eq!(reg.insert(h, None), Some(*slot));
        }
        // The peer known by its hash alone has no place; with its destination it gets one.
        assert_eq!(reg.insert(d.hash(), None), None);
        let addr = reg.insert(d.hash(), Some(d.clone())).unwrap();
        assert_eq!(reg.lookup(&addr).unwrap().destination, Some(d));
    }

    #[test]
    fn a_destination_never_pushes_out_another_destination() {
        let mut reg = Registry::new(100);
        let d = dest(4);
        // Every stand-in of d's hash held by other peers with whole destinations.
        let mut holders = Vec::new();
        for (i, &slot) in candidates(&d.hash()).iter().enumerate() {
            // (made-up destinations rarely land on a given stand-in: the entry is put there
            // directly, as a connected peer that got it would have it)
            let holder = dest(100 + i as u8);
            reg.put(
                slot,
                KnownPeer {
                    hash: holder.hash(),
                    destination: Some(holder.clone()),
                },
            );
            holders.push((slot, holder));
        }
        assert_eq!(reg.insert(d.hash(), Some(d.clone())), None);
        // The old peers keep their places and destinations.
        for (slot, holder) in holders {
            assert_eq!(reg.lookup(&slot).unwrap().destination, Some(holder));
        }
        assert!(!reg.by_hash.contains_key(&d.hash()));
    }

    #[test]
    fn a_flood_of_hashes_evicts_the_oldest_hash_only_peers() {
        let mut reg = Registry::new(10);
        let d = dest(3);
        let real = reg.insert(d.hash(), Some(d.clone())).unwrap();
        let first = reg.insert([1; 32], None).unwrap();
        for i in 0..1000u32 {
            let mut h = [0u8; 32];
            h[..4].copy_from_slice(&i.to_be_bytes());
            h[31] = 0x5A;
            reg.insert(h, None);
            assert!(reg.entries.len() <= 10);
        }
        // The peer with a destination is still there; the old hash-only one is gone.
        assert_eq!(reg.lookup(&real).unwrap().destination, Some(d));
        assert!(reg.lookup(&first).is_none());
        assert_eq!(reg.by_hash.len(), reg.entries.len());
        assert_eq!(
            reg.lru_hash_only.len() + reg.lru_full.len(),
            reg.entries.len()
        );
    }
}
