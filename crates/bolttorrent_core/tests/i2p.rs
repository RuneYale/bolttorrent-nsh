//! End-to-end: a download over I2P between two engines' Intake sessions, through the
//! in-process SAM bridge (`i2p_sam::fake`) and an I2P tracker reached over it. Air's adapter is
//! down in these tests; Air never gets I2P anyway.
#![cfg(any(windows, target_os = "macos"))]

mod common;

use common::*;
use i2p_sam::fake::{FakeI2pTracker, FakeSamBridge};
use librqbit::{CreateTorrentOptions, create_torrent, spawn_utils::BlockingSpawner};
use bolttorrent_core::{Engine, I2pSettings, SeedState, Source, store::Store};
use tokio::runtime::Handle;

async fn engine_with(dir: &std::path::Path, i2p: I2pSettings) -> Engine {
    let cfg = test_config(dir);
    let mut store = Store::load(cfg.data_dir().join("seeds.json")).unwrap();
    store.settings.i2p = i2p;
    store.save().unwrap();
    let probe = FakeProbe::new(&cfg.interface, false);
    let engine = Engine::start(cfg, probe, Handle::current()).unwrap();
    wait_until("Intake starts", 15, || {
        matches!(
            engine.snapshot().intake_link,
            bolttorrent_core::IntakeLink::Up { .. }
        )
    })
    .await;
    wait_until("the SAM session is up", 15, || engine.i2p().state.connected).await;
    engine
}

fn settings(bridge: &FakeSamBridge) -> I2pSettings {
    I2pSettings {
        enabled: true,
        sam_port: bridge.addr().port(),
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn intake_downloads_over_i2p() {
    init_logs();
    let bridge = FakeSamBridge::start().await.unwrap();
    let tracker = FakeI2pTracker::start().await.unwrap();
    bridge.add_server("tracker.i2p", tracker.addr());

    let tmp = tempfile::tempdir().unwrap();
    let seed_dir = tmp.path().join("seed-data");
    std::fs::create_dir_all(&seed_dir).unwrap();
    let data = noise(91, 700_000);
    let file = seed_dir.join("i2p.bin");
    std::fs::write(&file, &data).unwrap();
    let created = create_torrent(
        &file,
        CreateTorrentOptions {
            trackers: vec!["http://tracker.i2p/announce".into()],
            piece_length: Some(64 * 1024),
            ..Default::default()
        },
        &BlockingSpawner::new(2),
    )
    .await
    .unwrap();
    let torrent_file = tmp.path().join("i2p.torrent");
    std::fs::write(&torrent_file, created.as_bytes().unwrap()).unwrap();

    let seeder = engine_with(&tmp.path().join("a"), settings(&bridge)).await;
    let leecher = engine_with(&tmp.path().join("b"), settings(&bridge)).await;
    let seeder_b32 = seeder.i2p().state.b32.unwrap();
    assert!(seeder_b32.ends_with(".b32.i2p"));
    assert_ne!(Some(seeder_b32.clone()), leecher.i2p().state.b32);

    let hash = seeder
        .add_request(intake(Source::File(torrent_file.clone()), seed_dir.clone()))
        .await
        .unwrap();
    wait_until("the seeder has the whole file", 30, || {
        let r = row(&seeder, &hash);
        r.finished && r.state == SeedState::Seeding
    })
    .await;

    let out = tmp.path().join("download");
    leecher
        .add_request(intake(Source::File(torrent_file), out.clone()))
        .await
        .unwrap();
    wait_until("downloaded over I2P", 60, || row(&leecher, &hash).finished).await;
    assert_eq!(std::fs::read(out.join("i2p.bin")).unwrap(), data);

    // The peer is shown by its b32 address, connected over I2P.
    let peers = seeder.peers(&hash).unwrap();
    assert!(!peers.is_empty());
    for p in &peers {
        assert!(p.addr.ends_with(".b32.i2p"), "{}", p.addr);
        assert!(
            matches!(p.conn_kind.as_deref(), None | Some("i2p")),
            "{:?}",
            p.conn_kind
        );
        assert!(!p.encrypted);
    }
    assert_eq!(Some(peers[0].addr.clone()), leecher.i2p().state.b32);

    // The tracker got our destination, never an IP or our real port.
    for a in tracker.seen() {
        assert!(a.ip.unwrap().ends_with(".i2p"));
        assert_eq!(a.port.as_deref(), Some("6881"));
    }

    // A change of the settings builds Intake again: same address (the key is kept), the new
    // tunnel options reach the bridge.
    seeder
        .set_i2p(I2pSettings {
            inbound_quantity: 5,
            outbound_length_variance: -2,
            ..settings(&bridge)
        })
        .await
        .unwrap();
    wait_until("the SAM session is back", 20, || {
        let st = seeder.i2p().state;
        st.connected && st.b32.as_deref() == Some(seeder_b32.as_str())
    })
    .await;
    assert!(
        bridge
            .session_options()
            .iter()
            .any(|o| o.contains("inbound.quantity=5") && o.contains("outbound.lengthVariance=-2"))
    );
    assert!(
        test_config(&tmp.path().join("a"))
            .data_dir()
            .join("i2p.key")
            .is_file()
    );

    // Off: no SAM session at all.
    seeder.set_i2p(I2pSettings::default()).await.unwrap();
    wait_until("I2P is off", 20, || !seeder.i2p().state.active).await;
    wait_until("the seeder's SAM session is gone", 20, || {
        bridge.session_destinations().len() == 1
    })
    .await;

    leecher.shutdown().await;
    seeder.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn i2p_settings_are_checked() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let engine = engine_with_off(tmp.path()).await;
    assert!(!engine.i2p().state.active);
    assert!(
        engine
            .set_i2p(I2pSettings {
                enabled: true,
                inbound_length: 9,
                ..Default::default()
            })
            .await
            .is_err()
    );
    assert_eq!(engine.i2p().settings, I2pSettings::default());
    engine.shutdown().await;
}

async fn engine_with_off(dir: &std::path::Path) -> Engine {
    let cfg = test_config(dir);
    let probe = FakeProbe::new(&cfg.interface, false);
    let engine = Engine::start(cfg, probe, Handle::current()).unwrap();
    wait_until("Intake starts", 15, || {
        matches!(
            engine.snapshot().intake_link,
            bolttorrent_core::IntakeLink::Up { .. }
        )
    })
    .await;
    engine
}
