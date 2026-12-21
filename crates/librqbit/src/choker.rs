//! BoltTorrent: upload slots. With a cap on the peers we upload to (for the session, per torrent or
//! both, see [`crate::peer_rules`]) every ten seconds the interested peers are ranked and only
//! the best ones stay unchoked: for a torrent still downloading, the peers that sent us the most
//! since the last round (tit for tat); for a finished one, those we sent the most (they take
//! the data fastest). Every third round each torrent gives one of its slots to a peer picked at
//! random (the optimistic unchoke), so a newcomer gets a chance to show its speed. Under the
//! session's cap, optimistic unchokes are sure of at most a fifth of the slots (at least one).
//! Between two rounds a peer that turns interested only gets a slot that is free.
//!
//! Without a cap nothing is choked, as in rqbit: every peer is unchoked when it connects.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Arc, Weak},
    time::Duration,
};

use librqbit_core::hash_id::Id20;
use rand::seq::{IndexedRandom as _, SliceRandom as _};

use crate::{
    Session, TorrentStateLive, peer_rules::PeerRules, torrent_state::live::choke::ChokeCandidate,
};

const ROUND: Duration = Duration::from_secs(10);
const OPTIMISTIC_EVERY: u64 = 3;

type PeerKey = (Id20, SocketAddr);

/// One torrent's peers as a round sees them.
pub(crate) struct TorrentPeers {
    pub info_hash: Id20,
    pub finished: bool,
    pub peers: Vec<ChokeCandidate>,
}

/// What a round decided: the peers to unchoke (all others are choked).
#[derive(Default)]
pub(crate) struct Choker {
    round: u64,
    /// (uploaded, fetched) of each peer at the last round.
    seen: HashMap<PeerKey, (u64, u64)>,
    /// Each torrent's optimistic unchoke.
    optimistic: HashMap<Id20, SocketAddr>,
}

impl Choker {
    /// The peers to unchoke, given the caps (0 = none).
    pub(crate) fn decide(
        &mut self,
        torrents: &[TorrentPeers],
        session_slots: usize,
        torrent_slots: usize,
    ) -> Vec<PeerKey> {
        self.round += 1;
        let rotate = self.round % OPTIMISTIC_EVERY == 1;
        let mut seen = HashMap::new();
        // (optimistic, score, tiebreak, key)
        let mut wanted: Vec<(bool, u64, u32, PeerKey)> = Vec::new();
        for t in torrents {
            let mut ranked: Vec<(bool, u64, u32, PeerKey)> = Vec::new();
            for p in &t.peers {
                let key = (t.info_hash, p.addr);
                let (up0, down0) = self.seen.get(&key).copied().unwrap_or((p.uploaded, p.fetched));
                seen.insert(key, (p.uploaded, p.fetched));
                if !p.interested || p.seeder {
                    continue;
                }
                let score = if t.finished {
                    p.uploaded.saturating_sub(up0)
                } else {
                    p.fetched.saturating_sub(down0)
                };
                ranked.push((false, score, rand::random(), key));
            }
            // The optimistic unchoke: kept for three rounds, then given to another choked peer.
            let keep = self
                .optimistic
                .get(&t.info_hash)
                .filter(|addr| !rotate && ranked.iter().any(|r| r.3.1 == **addr))
                .copied();
            let pick = keep.or_else(|| {
                let choked: Vec<SocketAddr> = t
                    .peers
                    .iter()
                    .filter(|p| p.interested && !p.seeder && p.choked)
                    .map(|p| p.addr)
                    .collect();
                choked.choose(&mut rand::rng()).copied()
            });
            match pick {
                Some(addr) => {
                    self.optimistic.insert(t.info_hash, addr);
                    if let Some(r) = ranked.iter_mut().find(|r| r.3.1 == addr) {
                        r.0 = true;
                    }
                }
                None => {
                    self.optimistic.remove(&t.info_hash);
                }
            }
            ranked.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
            if torrent_slots > 0 {
                ranked.truncate(torrent_slots);
            }
            wanted.extend(ranked);
        }
        self.seen = seen;
        self.optimistic
            .retain(|hash, _| torrents.iter().any(|t| t.info_hash == *hash));
        if session_slots > 0 && wanted.len() > session_slots {
            // The best of all torrents. Optimistic unchokes keep a place ahead of the others
            // only in a fifth of the slots (at least one, like libtorrent); with many torrents
            // each one has its own, and the rest compete by score like any peer.
            let optimistic_slots = (session_slots / 5).max(1);
            let mut optimistic: Vec<usize> = (0..wanted.len()).filter(|&i| wanted[i].0).collect();
            // A random choice among them (the tiebreak is random).
            optimistic.sort_by_key(|&i| wanted[i].2);
            for &i in optimistic.iter().skip(optimistic_slots) {
                wanted[i].0 = false;
            }
            wanted.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
            wanted.truncate(session_slots);
        }
        wanted.into_iter().map(|w| w.3).collect()
    }
}

/// Between two rounds: the peers to leave unchoked (the interested ones that are) and those that
/// get the free slots, picked at random. `None` when more are unchoked than the caps allow, as
/// after the caps went down: that takes a whole round.
fn fill_free_slots(
    torrents: &[TorrentPeers],
    session_slots: usize,
    torrent_slots: usize,
) -> Option<Vec<PeerKey>> {
    let mut open: Vec<PeerKey> = Vec::new();
    let mut waiting: Vec<PeerKey> = Vec::new();
    for t in torrents {
        let of = |choked: bool| -> Vec<PeerKey> {
            t.peers
                .iter()
                .filter(|p| p.interested && !p.seeder && p.choked == choked)
                .map(|p| (t.info_hash, p.addr))
                .collect()
        };
        let (has, mut wants) = (of(false), of(true));
        if torrent_slots > 0 {
            let free = torrent_slots.checked_sub(has.len())?;
            wants.shuffle(&mut rand::rng());
            wants.truncate(free);
        }
        open.extend(has);
        waiting.extend(wants);
    }
    if session_slots > 0 {
        let free = session_slots.checked_sub(open.len())?;
        waiting.shuffle(&mut rand::rng());
        waiting.truncate(free);
    }
    open.extend(waiting);
    Some(open)
}

/// When the next round is due. A round that has come is over at once, whatever is done in it:
/// left standing in the past, it would make `run` go round without a pause.
struct Rounds(tokio::time::Instant);

impl Rounds {
    /// Whether a round is due at `now`; the one after it is `ROUND` later.
    fn due(&mut self, now: tokio::time::Instant) -> bool {
        let due = now >= self.0;
        if due {
            self.0 = now + ROUND;
        }
        due
    }
}

/// The session's choker: a round every ten seconds; when the rules change or a peer becomes
/// interested, the free slots are given out sooner.
pub(crate) async fn run(session: Weak<Session>, rules: Arc<PeerRules>) -> anyhow::Result<()> {
    let mut choker = Choker::default();
    let mut rounds = Rounds(tokio::time::Instant::now() + ROUND);
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(rounds.0) => {}
            _ = rules.wake_choker.notified() => {
                // Several peers often turn interested together: one look at all of them.
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        }
        let due = rounds.due(tokio::time::Instant::now());
        let Some(session) = session.upgrade() else {
            return Ok(());
        };
        let lives: Vec<Arc<TorrentStateLive>> =
            session.with_torrents(|it| it.filter_map(|(_, h)| h.live()).collect());
        drop(session);
        let (session_slots, torrent_slots) = rules.upload_slots();
        if session_slots == 0 && torrent_slots == 0 {
            // No cap (any more): whoever was choked is let go.
            for live in &lives {
                for p in live.choke_candidates().iter().filter(|p| p.choked) {
                    live.set_peer_choked(p.addr, false);
                }
            }
            choker = Choker::default();
            continue;
        }
        let torrents: Vec<TorrentPeers> = lives
            .iter()
            .map(|live| TorrentPeers {
                info_hash: live.info_hash(),
                finished: live.is_finished(),
                peers: live.choke_candidates(),
            })
            .collect();
        let filled = (!due)
            .then(|| fill_free_slots(&torrents, session_slots, torrent_slots))
            .flatten();
        let unchoke = filled.unwrap_or_else(|| {
            rounds = Rounds(tokio::time::Instant::now() + ROUND);
            choker.decide(&torrents, session_slots, torrent_slots)
        });
        for (live, t) in lives.iter().zip(&torrents) {
            for p in &t.peers {
                let open = unchoke.contains(&(t.info_hash, p.addr));
                live.set_peer_choked(p.addr, !open);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(port: u16, interested: bool, uploaded: u64, fetched: u64) -> ChokeCandidate {
        ChokeCandidate {
            addr: SocketAddr::from(([10, 0, 0, 1], port)),
            interested,
            seeder: false,
            choked: true,
            uploaded,
            fetched,
        }
    }

    fn ports(keys: &[PeerKey]) -> Vec<u16> {
        let mut p: Vec<u16> = keys.iter().map(|k| k.1.port()).collect();
        p.sort_unstable();
        p
    }

    /// Without a cap nothing is decided in a round, and the next one still waits its ten seconds
    /// (2.2.0 went round without a pause there and kept two processors busy).
    #[test]
    fn a_round_that_has_come_is_over_whatever_is_done_in_it() {
        let start = tokio::time::Instant::now();
        let mut rounds = Rounds(start + ROUND);
        assert!(!rounds.due(start + ROUND / 2));
        assert!(rounds.due(start + ROUND));
        assert!(!rounds.due(start + ROUND));
        assert_eq!(rounds.0, start + ROUND * 2);
        // A computer that slept through many rounds has one, not all of them.
        assert!(rounds.due(start + ROUND * 50));
        assert_eq!(rounds.0, start + ROUND * 51);
    }

    #[test]
    fn slots_go_to_the_fastest_interested_peers_and_one_optimistic() {
        let hash = Id20::new([1; 20]);
        let mut choker = Choker::default();
        let mut t = TorrentPeers {
            info_hash: hash,
            finished: true,
            peers: vec![
                peer(1, true, 0, 0),
                peer(2, true, 0, 0),
                peer(3, true, 0, 0),
                peer(4, false, 0, 0),
            ],
        };
        // The first round: one optimistic peer and one more, never the uninterested one.
        let first = choker.decide(std::slice::from_ref(&t), 0, 2);
        assert_eq!(first.len(), 2);
        assert!(!ports(&first).contains(&4));
        let optimistic = choker.optimistic[&hash];

        // Peer 3 took the most data from us since: it keeps a slot next to the optimistic one.
        t.peers = vec![
            peer(1, true, 100, 0),
            peer(2, true, 50, 0),
            peer(3, true, 9_000, 0),
            peer(4, false, 0, 0),
        ];
        for p in &mut t.peers {
            p.choked = p.addr != optimistic;
        }
        let second = choker.decide(std::slice::from_ref(&t), 0, 2);
        assert_eq!(second.len(), 2);
        assert!(ports(&second).contains(&3));
        assert!(second.iter().any(|k| k.1 == optimistic));
    }

    #[test]
    fn a_downloading_torrent_rewards_the_peers_that_send_and_the_session_cap_holds() {
        let a = Id20::new([1; 20]);
        let b = Id20::new([2; 20]);
        let mut choker = Choker::default();
        let base = |hash, finished| TorrentPeers {
            info_hash: hash,
            finished,
            peers: (1..=3).map(|p| peer(p, true, 0, 0)).collect(),
        };
        choker.decide(&[base(a, false), base(b, true)], 0, 0);
        let mut ta = base(a, false);
        ta.peers[1].fetched = 1_000_000;
        ta.peers[0].uploaded = 5_000_000;
        let tb = base(b, true);
        // Session cap 3 over 6 interested peers.
        let picked = choker.decide(&[ta, tb], 3, 0);
        assert_eq!(picked.len(), 3);
        assert!(
            picked.contains(&(a, SocketAddr::from(([10, 0, 0, 1], 2)))),
            "the peer that sent us data"
        );
    }

    /// With more torrents than session slots, the optimistic unchokes (one per torrent) do not
    /// take every slot: a fifth of them at most (at least one), the rest go by score.
    #[test]
    fn optimistic_unchokes_take_only_a_fifth_of_the_session_slots() {
        let mut choker = Choker::default();
        let torrents = |uploaded: u64| -> Vec<TorrentPeers> {
            (1..=10u8)
                .map(|i| TorrentPeers {
                    info_hash: Id20::new([i; 20]),
                    finished: true,
                    peers: vec![
                        // Port 1 is unchoked and takes data; 2 and 3 wait (optimistic picks).
                        ChokeCandidate {
                            choked: false,
                            ..peer(1, true, uploaded * u64::from(i), 0)
                        },
                        peer(2, true, 0, 0),
                        peer(3, true, 0, 0),
                    ],
                })
                .collect()
        };
        choker.decide(&torrents(0), 5, 0);
        let picked = choker.decide(&torrents(1_000_000), 5, 0);
        assert_eq!(picked.len(), 5);
        let optimistic = picked.iter().filter(|k| k.1.port() != 1).count();
        assert!(optimistic <= 1, "{optimistic} optimistic of 5: {picked:?}");
        // The regular slots go to the peers that took the most.
        for i in 7..=10u8 {
            assert!(
                picked.contains(&(Id20::new([i; 20]), SocketAddr::from(([10, 0, 0, 1], 1)))),
                "torrent {i}'s fast peer: {picked:?}"
            );
        }
    }

    #[test]
    fn between_rounds_only_free_slots_are_given() {
        let hash = Id20::new([1; 20]);
        let open = |port| ChokeCandidate {
            choked: false,
            ..peer(port, true, 0, 0)
        };
        let torrent = |peers| {
            [TorrentPeers {
                info_hash: hash,
                finished: true,
                peers,
            }]
        };
        // Both slots taken: however many peers ask, nothing changes.
        let full = torrent(vec![open(1), open(2), peer(3, true, 0, 0), peer(4, true, 0, 0)]);
        for _ in 0..20 {
            assert_eq!(ports(&fill_free_slots(&full, 0, 2).unwrap()), vec![1, 2]);
            assert_eq!(ports(&fill_free_slots(&full, 2, 0).unwrap()), vec![1, 2]);
        }
        // One lost interest: its slot goes to one of the waiting.
        let mut gone = open(2);
        gone.interested = false;
        let one_free = torrent(vec![open(1), gone, peer(3, true, 0, 0), peer(4, true, 0, 0)]);
        let got = ports(&fill_free_slots(&one_free, 0, 2).unwrap());
        assert!(got == vec![1, 3] || got == vec![1, 4], "{got:?}");
        // The cap went down: a whole round.
        assert!(fill_free_slots(&full, 0, 1).is_none());
        assert!(fill_free_slots(&full, 1, 0).is_none());
    }

    #[test]
    fn without_interested_peers_nothing_is_unchoked() {
        let mut choker = Choker::default();
        let t = TorrentPeers {
            info_hash: Id20::new([3; 20]),
            finished: false,
            peers: vec![peer(1, false, 0, 0)],
        };
        assert!(choker.decide(&[t], 4, 4).is_empty());
    }
}
