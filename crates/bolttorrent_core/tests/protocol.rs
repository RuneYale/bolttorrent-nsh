//! End-to-end tests of protocol encryption, super seeding and web seeds through the engine.
//! Everything runs on the loopback pseudo-adapter and 127.0.0.1, like `seed.rs`.
#![cfg(any(windows, target_os = "macos"))]

mod common;

use std::{num::NonZeroU32, sync::Arc, time::Duration};

use common::*;
use librqbit::{
    AddTorrent, AddTorrentOptions, CreateTorrentOptions, ManagedTorrent, PeerStatsFilter,
    PeerStatsFilterState, Session, SessionOptions, create_torrent, limits::LimitsConfig,
    spawn_utils::BlockingSpawner,
};
use bolttorrent_core::{EncryptionMode, Engine, Kind, Link, SeedState, Source, store::Store};
use tokio::runtime::Handle;

fn listen_addr(engine: &Engine) -> std::net::SocketAddr {
    match engine.snapshot().link.clone() {
        Link::Up {
            listen: Some(listen),
            ..
        } => listen,
        other => panic!("the engine is not listening: {other:?}"),
    }
}

async fn client(
    dir: std::path::PathBuf,
    encryption: EncryptionMode,
    download_kib: u32,
) -> Arc<Session> {
    Session::new_with_opts(
        dir,
        SessionOptions {
            ratelimits: LimitsConfig {
                download_bps: NonZeroU32::new(download_kib * 1024),
                ..Default::default()
            },
            encryption,
            ..local_peer_options()
        },
    )
    .await
    .unwrap()
}

async fn fetch_from(
    session: &Arc<Session>,
    tor: &SingleTorrent,
    peer: std::net::SocketAddr,
) -> Arc<ManagedTorrent> {
    session
        .add_torrent(
            AddTorrent::from_bytes(std::fs::read(&tor.torrent_file).unwrap()),
            Some(AddTorrentOptions {
                initial_peers: Some(vec![peer]),
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap()
}

/// What share of the pieces the client believes `peer` has; None until it knows.
fn seen_progress(handle: &ManagedTorrent, peer: std::net::SocketAddr) -> Option<f32> {
    handle
        .live()?
        .per_peer_stats_snapshot(PeerStatsFilter {
            state: PeerStatsFilterState::Live,
        })
        .peers
        .get(&peer.to_string())?
        .progress
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn air_encryption_and_super_seeding_are_saved_and_applied() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let tor = make_single(tmp.path(), 1, &tracker).await;
    let cfg = test_config(tmp.path());
    let seeds_json = cfg.data_dir().join("seeds.json");
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, true),
        Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;
    engine.add(&tor.torrent_file, tmp.path()).await.unwrap();
    wait_until("seeding", 20, || {
        row(&engine, &tor.hash).state == SeedState::Seeding
    })
    .await;
    let settings = engine.snapshot().settings.clone();
    assert_eq!(
        (settings.air_encryption, settings.intake_encryption),
        (EncryptionMode::Prefer, EncryptionMode::Prefer)
    );

    // "require" is saved and Air restarts with it.
    engine
        .set_encryption(Kind::Air, EncryptionMode::Require)
        .await
        .unwrap();
    wait_link(&engine).await;
    wait_until("seeding again", 20, || {
        row(&engine, &tor.hash).state == SeedState::Seeding
    })
    .await;
    let saved = Store::load(seeds_json.clone()).unwrap();
    assert_eq!(saved.settings.air_encryption, EncryptionMode::Require);
    assert_eq!(saved.settings.intake_encryption, EncryptionMode::Prefer);
    let air = listen_addr(&engine);

    // A client that never encrypts gets nothing from it.
    let plain = client(tmp.path().join("plain"), EncryptionMode::Off, 1024).await;
    let handle = fetch_from(&plain, &tor, air).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(handle.stats().progress_bytes, 0);
    plain.stop().await;

    // One that prefers encryption downloads; the peer list shows the link encrypted.
    let enc = client(tmp.path().join("enc"), EncryptionMode::Prefer, 96).await;
    let handle = fetch_from(&enc, &tor, air).await;
    wait_until("an encrypted live peer", 20, || {
        engine
            .peers(&tor.hash)
            .unwrap()
            .iter()
            .any(|p| p.state == "live" && p.encrypted)
    })
    .await;
    tokio::time::timeout(Duration::from_secs(30), handle.wait_until_completed())
        .await
        .expect("encrypted download timed out")
        .unwrap();
    enc.stop().await;

    // Super seeding: a new peer learns about one piece, not the full list.
    engine.set_super_seeding(&tor.hash, true).await.unwrap();
    assert!(row(&engine, &tor.hash).super_seeding);
    assert!(
        Store::load(seeds_json.clone())
            .unwrap()
            .find(&tor.hash)
            .unwrap()
            .super_seeding
    );
    let slow = client(tmp.path().join("slow"), EncryptionMode::Prefer, 16).await;
    let handle = fetch_from(&slow, &tor, air).await;
    wait_until("the seed is known to the client", 10, || {
        seen_progress(&handle, air).is_some_and(|p| p > 0.0)
    })
    .await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let seen = seen_progress(&handle, air).unwrap();
    assert!(seen < 0.5, "the client was told about {seen} of the pieces");

    // Switched off, the client hears about every piece.
    engine.set_super_seeding(&tor.hash, false).await.unwrap();
    assert!(!row(&engine, &tor.hash).super_seeding);
    wait_until("the client sees a full seed", 10, || {
        seen_progress(&handle, air) == Some(1.0)
    })
    .await;
    slow.stop().await;
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn intake_downloads_from_a_web_seed_alone() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    std::fs::create_dir_all(&source).unwrap();
    let data = noise(7, 300_001);
    let file = source.join("web.bin");
    std::fs::write(&file, &data).unwrap();
    let http = FakeHttp::start(vec![("/seed/web.bin", HttpReply::File(data.clone()))]).await;
    let created = create_torrent(
        &file,
        CreateTorrentOptions {
            piece_length: Some(32 * 1024),
            web_seeds: vec![format!("http://{}/seed/", http.addr)],
            ..Default::default()
        },
        &BlockingSpawner::new(1),
    )
    .await
    .unwrap();
    let torrent_file = tmp.path().join("web.torrent");
    std::fs::write(&torrent_file, created.as_bytes().unwrap()).unwrap();
    let hash = created.as_info().info_hash.as_string();

    let cfg = test_config(tmp.path());
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, false),
        Handle::current(),
    )
    .unwrap();
    wait_until("Intake up", 10, || engine.snapshot().intake_link.is_up()).await;
    let folder = tmp.path().join("downloads");
    let added = engine
        .add_request(intake(Source::File(torrent_file), folder.clone()))
        .await
        .unwrap();
    assert_eq!(added, hash);
    assert_eq!(row(&engine, &hash).web_seeds, 1);
    wait_until("downloaded from the web seed", 30, || {
        row(&engine, &hash).finished
    })
    .await;
    assert_eq!(std::fs::read(folder.join("web.bin")).unwrap(), data);
    let hits = http.hits.lock().clone();
    assert!(!hits.is_empty());
    assert!(
        hits.iter()
            .all(|(path, from)| path == "/seed/web.bin" && from.ip().is_loopback()),
        "{hits:?}"
    );
    engine.shutdown().await;
}
