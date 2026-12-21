//! BoltTorrent: peers that send bad data. rqbit only dropped the connection, and the peer came back
//! at once to spoil the next piece. A peer that did it several times is refused until the restart.

use std::{collections::HashMap, net::IpAddr};

use parking_lot::Mutex;

/// What a bad piece costs and a good one gives back.
const BAD: u32 = 2;
const GOOD: u32 = 1;
/// Three bad pieces in a row, or more of them between good ones.
const LIMIT: u32 = 6;
/// Past this many addresses new ones are not noted.
const MAX_NOTED: usize = 1000;

struct Record {
    points: u32,
    /// How many pieces the torrent had verified when the first bad one came.
    verified_before: u64,
}

/// The senders of bad pieces of one torrent.
#[derive(Default)]
pub(crate) struct BadSenders(Mutex<HashMap<IpAddr, Record>>);

impl BadSenders {
    /// A piece that came from `ip` alone does not match its hash; `verified` pieces of the
    /// torrent have matched so far. Returns whether to refuse the peer from now on.
    pub fn bad_piece(&self, ip: IpAddr, verified: u64) -> bool {
        let mut map = self.0.lock();
        if map.len() >= MAX_NOTED && !map.contains_key(&ip) {
            return false;
        }
        let r = map.entry(ip).or_insert(Record {
            points: 0,
            verified_before: verified,
        });
        r.points = (r.points + BAD).min(LIMIT);
        // While no piece at all comes out right, the fault may be ours (a disk or memory that
        // changes the data): then every peer looks bad.
        r.points >= LIMIT && verified > r.verified_before
    }

    /// A piece that came from `ip` alone is right.
    pub fn good_piece(&self, ip: IpAddr) {
        let mut map = self.0.lock();
        if let Some(r) = map.get_mut(&ip) {
            r.points = r.points.saturating_sub(GOOD);
            if r.points == 0 {
                map.remove(&ip);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_bad_pieces_are_enough_when_others_are_right() {
        let s = BadSenders::default();
        let ip = IpAddr::from([1, 2, 3, 4]);
        assert!(!s.bad_piece(ip, 5));
        assert!(!s.bad_piece(ip, 6));
        assert!(!s.bad_piece(IpAddr::from([1, 2, 3, 5]), 7), "another peer");
        assert!(s.bad_piece(ip, 7));

        // Half of its pieces are bad: it only takes longer.
        let s = BadSenders::default();
        let n = (0..20).take_while(|_| {
            let bad = s.bad_piece(ip, 1);
            s.good_piece(ip);
            !bad
        });
        assert_eq!(n.count(), 20, "nothing was verified since: our own fault?");
        assert!(!s.bad_piece(ip, 1));
        let s = BadSenders::default();
        let n = (0..20u64).take_while(|i| {
            let bad = s.bad_piece(ip, *i);
            s.good_piece(ip);
            !bad
        });
        assert_eq!(n.count(), 4);

        // One now and then among many good ones is forgiven.
        let s = BadSenders::default();
        for i in 0..50 {
            assert!(!s.bad_piece(ip, i * 10));
            for _ in 0..9 {
                s.good_piece(ip);
            }
        }
        assert!(s.0.lock().is_empty());
    }
}