//! The demo's I2P: turned on, connected to a made-up SAM bridge, and an I2P peer or two on
//! the running downloads, so that screenshots show the settings and the peer rows.

use std::sync::LazyLock;

use parking_lot::Mutex;

use crate::api::types::{I2pSettings, I2pState, I2pView, PeerDetail};

/// Our made-up address.
const OUR_B32: &str = "ukeu3k5oycgaauneqgtnvselmt4yemvoilkln7jpvamvfx7dnkdq.b32.i2p";
/// Peers' made-up addresses.
const PEERS: [&str; 3] = [
    "7tbay5p4kzeekxvyvbf6v7eauazemsnnl2aoyqhg5jzpr5eke7tq.b32.i2p",
    "cpfrxck5c4stxqrrjsp5syqvhfbtmc2jebyiyuv4hwjnhyxnqrkq.b32.i2p",
    "nfbie2ktlvmvzf7v4sohxt7gqd2k6pvbhgxkhv2dbd5wyp6dkdla.b32.i2p",
];

static VIEW: LazyLock<Mutex<I2pView>> = LazyLock::new(|| {
    Mutex::new(I2pView {
        settings: I2pSettings {
            enabled: true,
            ..Default::default()
        },
        state: connected(),
    })
});

fn connected() -> I2pState {
    I2pState {
        active: true,
        connected: true,
        b32: Some(OUR_B32.to_owned()),
        version: Some("3.3".to_owned()),
        error: None,
    }
}

pub(super) fn view() -> I2pView {
    VIEW.lock().clone()
}

pub(super) fn set(settings: I2pSettings) -> anyhow::Result<()> {
    let mut settings = settings;
    settings.sam_host = settings.sam_host.trim().to_owned();
    settings.validate()?;
    let mut v = VIEW.lock();
    v.state = if !settings.enabled {
        I2pState::default()
    } else if settings.sam_port == 7656 {
        connected()
    } else {
        // Any other port: nothing answers there in the demo.
        I2pState {
            active: true,
            error: Some(format!(
                "cannot connect to the SAM bridge at {}:{}",
                settings.sam_host, settings.sam_port
            )),
            ..Default::default()
        }
    };
    v.settings = settings;
    Ok(())
}

/// A running download's I2P peers while I2P is on (`seed` picks which and how many).
pub(super) fn add_peers(out: &mut Vec<PeerDetail>, seed: u32, running: bool, total_bytes: u64) {
    let v = VIEW.lock();
    if !v.state.connected || !running {
        return;
    }
    let n = 1 + (seed % 2) as usize;
    for (i, addr) in PEERS
        .iter()
        .cycle()
        .skip(seed as usize % PEERS.len())
        .take(n)
        .enumerate()
    {
        let live = i == 0;
        out.push(PeerDetail {
            addr: (*addr).to_owned(),
            client: live.then(|| "qBittorrent 5.1.2".to_owned()),
            conn_kind: live.then(|| "i2p".to_owned()),
            encrypted: false,
            state: if live { "live" } else { "connecting" }.to_owned(),
            progress: live.then_some(0.41),
            downloaded_bytes: if live { total_bytes / 50 } else { 0 },
            uploaded_bytes: if live { total_bytes / 90 } else { 0 },
            down_bps: if live { 38_000 } else { 0 },
            up_bps: if live { 12_000 } else { 0 },
            flags: if live {
                "D U H".to_owned()
            } else {
                String::new()
            },
            relevance: live.then_some(0.37),
            files: Vec::new(),
            contribution: if live { 0.02 } else { 0. },
            country: None,
            host: bolttorrent_core::i2p::short_b32(addr),
        });
    }
}
