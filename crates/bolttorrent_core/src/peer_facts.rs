//! What qBittorrent's peer list and Statistics show, worked out from the engine's numbers:
//! the flags of a connection, a peer's contribution, a torrent's availability (distributed
//! copies) and the all-time totals.

use librqbit::{PEER_SOURCE_DHT, PEER_SOURCE_LSD, PEER_SOURCE_PEX};

/// The state of one connection, as the flags read it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlagInput {
    /// We want pieces from the peer.
    pub am_interested: bool,
    /// The peer does not answer our requests now.
    pub peer_choking: bool,
    /// The peer wants pieces from us.
    pub peer_interested: bool,
    /// We do not answer the peer's requests now (the upload slots' choker).
    pub am_choking: bool,
    pub incoming: bool,
    pub encrypted: bool,
    pub utp: bool,
    /// A mask of librqbit's `PEER_SOURCE_*`.
    pub sources: u8,
}

/// qBittorrent's flags, in its order, separated by spaces: D d U u K ? I E H X L P.
pub fn flags(f: &FlagInput) -> String {
    let mut out: Vec<char> = Vec::new();
    if f.am_interested && !f.peer_choking {
        out.push('D');
    }
    if f.am_interested && f.peer_choking {
        out.push('d');
    }
    if f.peer_interested && !f.am_choking {
        out.push('U');
    }
    if f.peer_interested && f.am_choking {
        out.push('u');
    }
    if !f.am_interested && !f.peer_choking {
        out.push('K');
    }
    if !f.peer_interested && !f.am_choking {
        out.push('?');
    }
    if f.incoming {
        out.push('I');
    }
    if f.encrypted {
        out.push('E');
    }
    if f.sources & PEER_SOURCE_DHT != 0 {
        out.push('H');
    }
    if f.sources & PEER_SOURCE_PEX != 0 {
        out.push('X');
    }
    if f.sources & PEER_SOURCE_LSD != 0 {
        out.push('L');
    }
    if f.utp {
        out.push('P');
    }
    let mut s = String::with_capacity(out.len() * 2);
    for (i, c) in out.into_iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        s.push(c);
    }
    s
}

/// How much of what the peer has came from us (qBittorrent 5.3's Contribution): sent to it
/// over the bytes it holds (the whole torrent while its share is unknown or zero).
pub fn contribution(uploaded_to_peer: u64, peer_progress: Option<f32>, total_bytes: u64) -> f32 {
    if uploaded_to_peer == 0 {
        return 0.;
    }
    let total = if total_bytes == 0 {
        uploaded_to_peer
    } else {
        total_bytes
    } as f64;
    let held = f64::from(peer_progress.unwrap_or(0.).clamp(0., 1.)) * total;
    let base = if held <= 0. { total } else { held };
    (uploaded_to_peer as f64 / base) as f32
}

/// Distributed copies (qBittorrent's Availability): the copies of the rarest piece among the
/// connected peers, plus the share of the pieces that have more than that. None without
/// pieces.
pub fn distributed_copies(counts: &[u32]) -> Option<f32> {
    let min = *counts.iter().min()?;
    let above = counts.iter().filter(|&&c| c > min).count();
    Some(min as f32 + above as f32 / counts.len() as f32)
}

/// Sent and received over all the days kept, the rolled-out archive included (the
/// statistics' all-time totals).
pub fn all_time(
    daily: &std::collections::BTreeMap<String, crate::DayTotals>,
    archive: &crate::DailyArchive,
) -> (u64, u64) {
    daily
        .values()
        .fold((archive.up, archive.down), |(u, d), day| {
            (u.saturating_add(day.up), d.saturating_add(day.down))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use librqbit::PEER_SOURCE_TRACKER;

    #[test]
    fn all_time_adds_the_archive_and_the_days() {
        let mut daily = std::collections::BTreeMap::new();
        daily.insert(
            "2026-12-10".to_owned(),
            crate::DayTotals {
                up: 5,
                down: 7,
                ..Default::default()
            },
        );
        let archive = crate::DailyArchive {
            up: 100,
            down: 200,
            ..Default::default()
        };
        assert_eq!(all_time(&daily, &archive), (105, 207));
    }

    #[test]
    fn flags_read_like_qbittorrent() {
        // Downloading from a peer that unchoked us, which also wants our pieces; it came in,
        // encrypted, over uTP, known from DHT and PEX.
        let f = FlagInput {
            am_interested: true,
            peer_choking: false,
            peer_interested: true,
            am_choking: false,
            incoming: true,
            encrypted: true,
            utp: true,
            sources: PEER_SOURCE_DHT | PEER_SOURCE_PEX | PEER_SOURCE_TRACKER,
        };
        assert_eq!(flags(&f), "D U I E H X P");
        // Choked by the peer while we want its pieces; it wants nothing from us.
        let f = FlagInput {
            am_interested: true,
            peer_choking: true,
            sources: PEER_SOURCE_LSD,
            ..FlagInput::default()
        };
        assert_eq!(flags(&f), "d ? L");
        // Unchoked by a peer we do not need, and we choke its requests.
        let f = FlagInput {
            peer_choking: false,
            peer_interested: true,
            am_choking: true,
            ..FlagInput::default()
        };
        assert_eq!(flags(&f), "u K");
        // A tracker is no flag.
        let f = FlagInput {
            peer_choking: true,
            sources: PEER_SOURCE_TRACKER,
            ..FlagInput::default()
        };
        assert_eq!(flags(&f), "?");
    }

    #[test]
    fn contribution_is_our_part_of_what_the_peer_holds() {
        assert_eq!(contribution(0, Some(0.5), 1000), 0.);
        assert!((contribution(250, Some(0.5), 1000) - 0.5).abs() < 1e-6);
        // Unknown progress: against the whole torrent.
        assert!((contribution(250, None, 1000) - 0.25).abs() < 1e-6);
        // A size of zero counts what was sent as the whole.
        assert!((contribution(250, None, 0) - 1.).abs() < 1e-6);
    }

    #[test]
    fn distributed_copies_count_the_rarest_piece() {
        assert_eq!(distributed_copies(&[]), None);
        assert_eq!(distributed_copies(&[0, 0, 0, 0]), Some(0.));
        // Every piece twice, a quarter of them three times.
        assert_eq!(distributed_copies(&[2, 3, 2, 2]), Some(2.25));
        // One piece missing among the peers.
        assert_eq!(distributed_copies(&[0, 1, 1, 1]), Some(0.75));
    }
}
