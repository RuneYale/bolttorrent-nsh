//! The demo's made-up numbers for the qBittorrent parity of peers, HTTP sources, availability
//! and statistics: flags, relevance, files, contribution, country and host of each peer, the
//! pieces' availability, the web seeds a torrent lists.

use std::collections::HashMap;

use parking_lot::Mutex;
use bolttorrent_core::peer_facts::{FlagInput, contribution, flags};

use super::{AppSettings, HttpSource, Kind, Rng, Torrent};

pub(super) struct Extra {
    pub flags: String,
    pub relevance: Option<f32>,
    pub files: Vec<String>,
    pub contribution: f32,
    pub country: Option<String>,
    pub host: Option<String>,
}

/// The country of a demo address by its first number (the demo's six networks).
fn country_of(first: &str) -> &'static str {
    match first {
        "185" => "NL",
        "94" => "DE",
        "46" => "RU",
        "79" => "FR",
        "213" => "GB",
        "2" => "SE",
        _ => "US",
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn demo_peer_extra(
    r: &mut Rng,
    t: &Torrent,
    files: &[String],
    live: bool,
    utp: bool,
    encrypted: bool,
    progress: Option<f32>,
    uploaded: u64,
    ip: &str,
    app: &AppSettings,
) -> Extra {
    let downloading = t.kind == Kind::Intake && !t.finished;
    let first = ip.split('.').next().unwrap_or_default();
    let sources = [1u8, 2, 3, 4, 6, 8][(r.below(6.0)) as usize];
    let f = FlagInput {
        am_interested: downloading,
        peer_choking: downloading && r.next() < 0.3,
        peer_interested: !downloading || r.next() < 0.5,
        am_choking: false,
        incoming: r.next() < 0.4,
        encrypted,
        utp,
        sources,
    };
    let relevance = if live && downloading {
        Some(((r.next() * 100.0).round() / 100.0) as f32)
    } else if live {
        Some(0.)
    } else {
        None
    };
    let moving = live && !files.is_empty() && r.next() < 0.8;
    let file = moving
        .then(|| files[r.below(files.len() as f64) as usize].clone())
        .into_iter()
        .collect();
    Extra {
        flags: if live { flags(&f) } else { String::new() },
        relevance,
        files: file,
        contribution: contribution(uploaded, progress, t.total_bytes),
        country: app
            .resolve_peer_countries
            .then(|| country_of(first).to_owned()),
        host: (app.resolve_peer_hosts && t.kind == Kind::Intake && r.next() < 0.7)
            .then(|| format!("{}.pool.example.net", ip.replace('.', "-"))),
    }
}

/// How many connected peers have each piece: more of the first pieces, a few rare ones.
pub(super) fn demo_piece_availability(t: &Torrent, pieces: u32) -> Vec<u32> {
    let peers = t.peers_connected;
    if peers == 0 {
        return Vec::new();
    }
    let mut r = Rng::new(pieces ^ 0xa7a1);
    (0..pieces)
        .map(|i| {
            let bias = 1.0 - f64::from(i) / f64::from(pieces.max(1));
            let share = (0.35 + bias * 0.5).min(1.0);
            (0..peers).filter(|_| r.next() < share).count() as u32
        })
        .collect()
}

/// HTTP sources edited in the demo, by torrent.
static WEB_SEEDS: Mutex<Option<HashMap<String, Vec<HttpSource>>>> = Mutex::new(None);

/// The demo torrent's HTTP sources: the edited list, else a mirror for the Linux images (the
/// torrents the demo says have web seeds) and, for those with two, a BEP 17 HTTP seed.
pub(super) fn demo_web_seeds(t: &Torrent) -> Vec<HttpSource> {
    if let Some(list) = WEB_SEEDS.lock().as_ref().and_then(|m| m.get(&t.info_hash)) {
        return list.clone();
    }
    let mirror = HttpSource::web("https://mirror.example.org/pub/images/");
    match t.web_seeds {
        0 => Vec::new(),
        1 => vec![mirror],
        _ => vec![
            mirror,
            HttpSource {
                url: "http://seed.example.net/seed.php".to_owned(),
                bep17: true,
            },
        ],
    }
}

pub(super) fn demo_set_web_seeds(hash: &str, urls: Vec<HttpSource>) {
    WEB_SEEDS
        .lock()
        .get_or_insert_with(HashMap::new)
        .insert(hash.to_owned(), urls);
}
