//! `--scenario miles`: torrents all along the road of copies (`crate::miles`), from one nobody
//! has taken yet to one past ten thousand copies, to look at the strip, the details and the note
//! about a new rank.

use super::{ContentHint, GB, Kind, MB, Seed, State, StateName};

pub(super) fn seeds() -> Vec<Seed> {
    use ContentHint::*;
    // The name, its size, the copies given, the speed now with the peers, the days here.
    let air = |name, size, content, copies, up: f64, peers, ago_days| Seed {
        up: Some(up),
        peers: Some(peers),
        folder: "E:\\Shared".to_owned(),
        ago_days,
        ..Seed::new(name, Kind::Air, size, content, copies)
    };
    vec![
        air("Blender Open Movies 4K", 1.7 * GB, Video, 41.2, 0.21 * MB, 5, 9),
        air("Debian 12.8 DVD 1–3", 11.9 * GB, Disk, 21.06, 0.9 * MB, 3, 120),
        // A rank is seconds away: its note comes while the window is open.
        air("Kubuntu 24.04.1 Desktop", 1.5 * GB, Disk, 99.994, 2.8 * MB, 7, 300),
        air("Field recordings, spring 2026", 3.1 * GB, Audio, 0.0, 0.0, 0, 1),
        air("Photo archive 2019–2023 (RAW)", 182.0 * GB, Image, 0.3, 0.6 * MB, 2, 40),
        air("OpenStreetMap — Europe extract", 31.0 * GB, Archive, 0.974, 0.4 * MB, 2, 12),
        air("MIT 18.01 Calculus lectures, 2024", 23.4 * GB, Video, 1.4, 0.9 * MB, 3, 95),
        air("Ubuntu 24.04.1 Desktop amd64", 5.8 * GB, Disk, 12.2, 0.31 * MB, 4, 300),
        air("Moby-Dick, audiobook (LibriVox)", 1.1 * GB, Audio, 35.4, 0.0, 0, 12),
        air("LibreOffice 25.8, installers", 0.35 * GB, App, 49.93, 0.01 * MB, 1, 64),
        air("Arch Linux 2026.12.01", 1.3 * GB, Disk, 51.3, 0.5 * MB, 6, 30),
        air("Tears of Steel, 4K", 6.5 * GB, Video, 730.0, 3.1 * MB, 18, 700),
        air("Sintel 4K", 4.4 * GB, Video, 1400.0, 4.8 * MB, 26, 1100),
        air("Alice in Wonderland, illustrated (EPUB)", 12.0 * MB, Book, 34_000.0, 0.1 * MB, 4, 1400),
        Seed {
            finished_ago: Some(3600 * 20),
            state: Some(StateName::Seeding),
            ratio: Some(2.0),
            up: Some(0.7 * MB),
            peers: Some(3),
            ago_days: 2,
            ..Seed::new("Godot 4.5 — demo projects", Kind::Intake, 1.7 * GB, App, 1.0)
        },
    ]
}

/// One of them has been quiet since the night; the events that name no torrent go, they tell of
/// the usual demo's.
pub(super) fn set(st: &mut State) {
    for t in &mut st.torrents {
        if t.t.name.starts_with("Moby") && t.t.up_hours.len() == 24 {
            t.t.up_hours[..14].fill((0.04 * GB) as u64);
            t.t.up_hours[14..].fill(0);
        }
    }
    st.log.retain(|e| e.info_hash.is_some());
}
