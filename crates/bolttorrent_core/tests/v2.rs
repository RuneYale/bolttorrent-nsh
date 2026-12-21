//! BitTorrent v2 and hybrid torrents (BEP 52) end to end on loopback: Intake downloads them,
//! seeds them, rechecks them and keeps them across a restart; Air seeds them read-only from
//! the owner's files; the torrent creator makes them.
#![cfg(any(windows, target_os = "macos"))]

mod common;

use std::{path::Path, sync::Arc, time::Duration};

use common::*;
use librqbit::{
    AddTorrent, AddTorrentOptions, CreateTorrentOptions, Session, TorrentFormat, create_torrent,
    spawn_utils::BlockingSpawner,
};
use bolttorrent_core::{Config, CreateRequest, Engine, Kind, SeedState, Source};
use tokio::runtime::Handle;

async fn start(cfg: &Config) -> Engine {
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, true),
        Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;
    engine
}

/// Files whose sizes need pad files between them in the v2 layout.
const FILES: [(&str, usize); 4] = [
    ("a.bin", 3 * 65536 + 123),
    ("notes.txt", 700),
    ("sub/b.bin", 2 * 65536),
    ("sub/c.bin", 150_000),
];

fn make_folder(root: &Path) {
    for (i, (name, len)) in FILES.iter().enumerate() {
        let p = root.join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, noise(40 + i as u64, *len)).unwrap();
    }
}

fn same_files(a: &Path, b: &Path) {
    for (name, _) in FILES {
        assert_eq!(
            std::fs::read(a.join(name)).unwrap(),
            std::fs::read(b.join(name)).unwrap(),
            "{name}"
        );
    }
    assert!(!b.join(".pad").exists(), "pad files are never written");
}

/// A plain session seeding `folder` with `torrent`, announced on the fake tracker.
async fn seeder(folder: &Path, torrent: &[u8], hash: &str, tracker: &FakeTracker) -> Arc<Session> {
    let session = Session::new_with_opts(folder.parent().unwrap().to_owned(), local_peer_options())
        .await
        .unwrap();
    let handle = session
        .add_torrent(
            AddTorrent::from_bytes(torrent.to_vec()),
            Some(AddTorrentOptions {
                output_folder: Some(folder.to_string_lossy().into_owned()),
                overwrite: true,
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), handle.wait_until_completed())
        .await
        .unwrap()
        .unwrap();
    tracker.set_peer(hash, session.listen_addr().unwrap().port());
    session
}

async fn intake_downloads(format: TorrentFormat) {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let source = tmp.path().join("src").join("Rel");
    make_folder(&source);
    let created = create_torrent(
        &source,
        CreateTorrentOptions {
            trackers: vec![tracker.url()],
            piece_length: Some(65536),
            format,
            ..Default::default()
        },
        &BlockingSpawner::new(2),
    )
    .await
    .unwrap();
    let bytes = created.as_bytes().unwrap();
    let hash = created.info_hash().as_string();
    let v2_hash = created.info_hash_v2().unwrap().as_string();
    let torrent_file = tmp.path().join("rel.torrent");
    std::fs::write(&torrent_file, &bytes).unwrap();
    let seed = seeder(&source, &bytes, &hash, &tracker).await;

    let cfg = test_config(tmp.path());
    let engine = start(&cfg).await;
    let dl = tmp.path().join("dl");
    let got = engine
        .add_request(intake(Source::File(torrent_file), dl.clone()))
        .await
        .unwrap();
    assert_eq!(got, hash);
    wait_until("downloaded and seeding", 60, || {
        let r = row(&engine, &hash);
        r.finished && r.state == SeedState::Seeding
    })
    .await;
    same_files(&source, &dl.join("Rel"));

    // The v2 hash is known to the window; the magnet link carries it.
    let info = engine.torrent_info(&hash).unwrap();
    assert_eq!(info.info_hash_v2.as_deref(), Some(v2_hash.as_str()));
    let link = engine.magnet_link(&hash).unwrap();
    assert!(
        link.contains(&format!("xt=urn:btmh:1220{v2_hash}")),
        "{link}"
    );
    assert_eq!(
        link.contains(&format!("xt=urn:btih:{hash}")),
        format == TorrentFormat::Hybrid,
        "{link}"
    );

    // A recheck from disk (v2: merkle hashes) finds every piece.
    engine.recheck(&hash).await.unwrap();
    wait_until("checked again", 30, || {
        let r = row(&engine, &hash);
        r.finished && r.state == SeedState::Seeding
    })
    .await;
    seed.stop().await;
    engine.shutdown().await;

    // After a restart it is still complete and seeding.
    let engine = start(&cfg).await;
    wait_until("seeding after the restart", 30, || {
        let r = row(&engine, &hash);
        r.finished && r.state == SeedState::Seeding
    })
    .await;
    assert_eq!(row(&engine, &hash).kind, Kind::Intake);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn intake_downloads_v2_torrents() {
    intake_downloads(TorrentFormat::V2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn intake_downloads_hybrid_torrents() {
    intake_downloads(TorrentFormat::Hybrid).await;
}

/// The creator makes a v2 (and a hybrid) torrent of a folder and Air seeds it read-only:
/// a peer downloads every file from Air, and the originals are untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn air_seeds_created_v2_and_hybrid_torrents() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("Made");
    make_folder(&source);
    let cfg = test_config(tmp.path());
    let engine = start(&cfg).await;
    for (i, format) in [TorrentFormat::V2, TorrentFormat::Hybrid]
        .into_iter()
        .enumerate()
    {
        let output = tmp.path().join(format!("made-{i}.torrent"));
        let created = engine
            .create_torrent(CreateRequest {
                path: source.clone(),
                piece_length: Some(65536),
                output: output.clone(),
                seed: Some(Kind::Air),
                format,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(created.info_hash_v2.is_some());
        assert_eq!(created.pieces, 4 + 1 + 2 + 3);
        wait_until("Air seeds it", 30, || {
            engine
                .snapshot()
                .torrents
                .iter()
                .any(|r| r.info_hash == created.info_hash && r.state == SeedState::Seeding)
        })
        .await;
        assert_eq!(row(&engine, &created.info_hash).kind, Kind::Air);

        let listen = match &engine.snapshot().link {
            bolttorrent_core::Link::Up {
                listen: Some(addr), ..
            } => *addr,
            other => panic!("Air is not listening: {other:?}"),
        };
        let dl = tmp.path().join(format!("leech-{i}"));
        let leecher = Session::new_with_opts(dl.clone(), local_peer_options())
            .await
            .unwrap();
        let handle = leecher
            .add_torrent(
                AddTorrent::from_bytes(std::fs::read(&output).unwrap()),
                Some(AddTorrentOptions {
                    output_folder: Some(dl.join("Made").to_string_lossy().into_owned()),
                    initial_peers: Some(vec![listen]),
                    overwrite: true,
                    ..Default::default()
                }),
            )
            .await
            .unwrap()
            .into_handle()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(60), handle.wait_until_completed())
            .await
            .expect("download from Air timed out")
            .unwrap();
        same_files(&source, &dl.join("Made"));
        leecher.stop().await;
        engine.remove(&created.info_hash, false).await.unwrap();
    }
    for (i, (name, len)) in FILES.iter().enumerate() {
        assert_eq!(
            std::fs::read(source.join(name)).unwrap(),
            noise(40 + i as u64, *len)
        );
    }
    engine.shutdown().await;
}

/// A creation in progress stops on `cancel_create` and leaves no file behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creating_a_torrent_can_be_cancelled() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("Big");
    std::fs::create_dir_all(&source).unwrap();
    for i in 0..4 {
        std::fs::write(source.join(format!("{i}.bin")), noise(i, 48 << 20)).unwrap();
    }
    let cfg = test_config(tmp.path());
    let engine = Arc::new(start(&cfg).await);
    let output = tmp.path().join("big.torrent");
    let job = {
        let engine = engine.clone();
        let output = output.clone();
        let source = source.clone();
        tokio::spawn(async move {
            engine
                .create_torrent(CreateRequest {
                    path: source,
                    output,
                    format: TorrentFormat::Hybrid,
                    ..Default::default()
                })
                .await
        })
    };
    wait_until("hashing started", 30, || {
        engine.create_progress().is_some_and(|(done, _)| done > 0)
    })
    .await;
    engine.cancel_create();
    let err = job.await.unwrap().unwrap_err();
    assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
    assert!(!output.exists());
    assert_eq!(engine.create_progress(), None);
    engine.shutdown().await;
}

/// A saved torrent that declares more pieces than any client takes (here a pure v2 torrent
/// of (2^31 - 1) pieces) is shown as an error when the list loads; nothing is sized by its
/// piece count, and the engine keeps running.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_saved_torrent_with_too_many_pieces_is_an_error_not_a_crash() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let cfg = test_config(tmp.path());
    let mut bytes = format!(
        "d4:infod9:file treed1:ad0:d6:lengthi{}e11:pieces root32:",
        ((1u64 << 31) - 1) * 16384
    )
    .into_bytes();
    bytes.extend_from_slice(&[7u8; 32]);
    bytes.extend_from_slice(b"eee12:meta versioni2e4:name1:a12:piece lengthi16384eee");
    let hash = librqbit::torrent_from_bytes(&bytes).unwrap().info_hash.as_string();
    let file = tmp.path().join("huge.torrent");
    std::fs::write(&file, &bytes).unwrap();
    let folder = tmp.path().join("files");
    std::fs::create_dir_all(&folder).unwrap();
    let mut store = bolttorrent_core::store::Store::load(cfg.data_dir().join("seeds.json")).unwrap();
    store.seeds.push(bolttorrent_core::store::Seed {
        info_hash: hash.clone(),
        name: "a".to_owned(),
        folder,
        torrent_file: file,
        kind: Kind::Air,
        ..Default::default()
    });
    store.save().unwrap();

    let engine = start(&cfg).await;
    wait_until("the torrent is an error", 20, || {
        row(&engine, &hash).state == SeedState::Error
    })
    .await;
    let error = row(&engine, &hash).error.unwrap_or_default();
    assert!(error.contains("too many pieces"), "{error}");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(engine.snapshot().link.is_up(), "the engine keeps running");
    engine.shutdown().await;
}
