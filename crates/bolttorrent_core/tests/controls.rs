//! End-to-end tests of the per-torrent controls: speed and peer limits, file priority,
//! trackers, moving a download, seeding limits and queues, names, categories and tags,
//! engine options and banned peers. Everything runs on loopback, like `seed.rs`; Intake's
//! DHT, LSD and UPnP stay off (`test_config`).
#![cfg(any(windows, target_os = "macos"))]

mod common;

use std::{
    num::NonZeroU32,
    path::{Path, PathBuf},
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use common::*;
use librqbit::{
    AddTorrent, AddTorrentOptions, CreateTorrentOptions, Id20, Session, SessionOptions,
    create_torrent, limits::LimitsConfig, spawn_utils::BlockingSpawner,
};
use bolttorrent_core::{
    AddRequest, Category, Config, Engine, EngineOptions, EventKind, FilePriority, Kind, Link,
    PauseReason, SeedState, Source,
};
use tokio::runtime::Handle;

async fn start(cfg: &Config) -> Engine {
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, true),
        Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;
    wait_until("Intake is up", 15, || engine.snapshot().intake_link.is_up()).await;
    engine
}

fn paused(source: Source, folder: PathBuf) -> AddRequest {
    AddRequest {
        start_paused: true,
        ..intake(source, folder)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn disk_guard_never_resumes_a_manual_pause() {
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let torrent = make_single(tmp.path(), 3, &tracker).await;
    let engine = start(&test_config(tmp.path())).await;
    let folder = tmp.path().join("intake");
    let hash = engine
        .add_request(paused(
            Source::File(torrent.torrent_file.clone()),
            folder.clone(),
        ))
        .await
        .unwrap();
    let folder = row(&engine, &hash).folder;
    assert!(
        !engine
            .set_disk_guard_paused(&hash, &folder, true)
            .await
            .unwrap()
    );
    engine.set_paused(&hash, false).await.unwrap();
    wait_until("download is running", 15, || {
        row(&engine, &hash).state == SeedState::Downloading
    })
    .await;

    assert!(
        engine
            .set_disk_guard_paused(&hash, &folder, true)
            .await
            .unwrap()
    );
    assert_eq!(
        row(&engine, &hash).pause_reason,
        Some(PauseReason::DiskGuard)
    );
    assert!(
        engine
            .set_disk_guard_paused(&hash, &folder, false)
            .await
            .unwrap()
    );
    wait_until("download resumed", 15, || {
        row(&engine, &hash).state == SeedState::Downloading
    })
    .await;
    assert!(
        engine
            .set_disk_guard_paused(&hash, &folder, true)
            .await
            .unwrap()
    );

    engine.set_paused(&hash, true).await.unwrap();
    assert!(
        !engine
            .set_disk_guard_paused(&hash, &folder, false)
            .await
            .unwrap()
    );
    assert_eq!(row(&engine, &hash).pause_reason, Some(PauseReason::Manual));
    engine.shutdown().await;
}

fn air_listen(engine: &Engine) -> std::net::SocketAddr {
    match engine.snapshot().link.clone() {
        Link::Up {
            listen: Some(listen),
            ..
        } => listen,
        other => panic!("Air is not listening: {other:?}"),
    }
}

/// A client on 127.0.0.1 that downloads `torrent` slowly from `peer`.
async fn slow_client(
    dir: &Path,
    torrent: &SingleTorrent,
    peer: std::net::SocketAddr,
) -> Arc<Session> {
    let client = Session::new_with_opts(
        dir.to_owned(),
        SessionOptions {
            ratelimits: LimitsConfig {
                download_bps: NonZeroU32::new(32 * 1024),
                ..Default::default()
            },
            ..local_peer_options()
        },
    )
    .await
    .unwrap();
    client
        .add_torrent(
            AddTorrent::from_bytes(std::fs::read(&torrent.torrent_file).unwrap()),
            Some(AddTorrentOptions {
                initial_peers: Some(vec![peer]),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    client
}

/// A torrent's own limits apply at once (no restart), lift at once, and survive a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn torrent_limits_apply_at_once_and_are_kept() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let tor = make_single(tmp.path(), 3, &tracker).await;
    let source = serve(&tor, &tracker).await;
    let cfg = test_config(tmp.path());
    let engine = start(&cfg).await;
    let hash = engine
        .add_request(paused(
            Source::File(tor.torrent_file.clone()),
            tmp.path().join("intake"),
        ))
        .await
        .unwrap();
    let err = engine
        .set_torrent_limits(&hash, None, None, Some(0))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("at least 1"), "{err:#}");
    engine
        .set_torrent_limits(&hash, Some(256), Some(64), Some(5))
        .await
        .unwrap();
    let r = row(&engine, &hash);
    assert_eq!(
        (r.up_limit_kib, r.down_limit_kib, r.peer_limit),
        (Some(256), Some(64), Some(5))
    );
    assert_eq!(engine.snapshot().settings.download_limit_kib, None);

    engine.set_paused(&hash, false).await.unwrap();
    wait_until("the download started", 20, || {
        row(&engine, &hash).progress_bytes > 0
    })
    .await;
    let start_bytes = row(&engine, &hash).progress_bytes;
    let t0 = Instant::now();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let got = row(&engine, &hash).progress_bytes - start_bytes;
    let secs = t0.elapsed().as_secs_f64();
    let ceiling = (64.0 * 1024.0 * (secs + 1.0)) as u64 + 64 * 1024;
    assert!(
        got <= ceiling,
        "{got} bytes in {secs:.1} s with a 64 KiB/s limit on the torrent (ceiling {ceiling})"
    );
    assert!(!row(&engine, &hash).finished);

    engine
        .set_torrent_limits(&hash, None, None, None)
        .await
        .unwrap();
    wait_until("finished once the limit is lifted", 15, || {
        row(&engine, &hash).finished
    })
    .await;

    engine
        .set_torrent_limits(&hash, Some(100), Some(0), Some(7))
        .await
        .unwrap();
    engine.shutdown().await;
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, true),
        Handle::current(),
    )
    .unwrap();
    let r = row(&engine, &hash);
    assert_eq!(
        (r.up_limit_kib, r.down_limit_kib, r.peer_limit),
        (Some(100), None, Some(7)),
        "0 means no limit, and the limits are kept in seeds.json"
    );
    engine.shutdown().await;
    source.stop().await;
}

/// Skip leaves a file out, High marks it, both are kept across a restart; Air has no file
/// priority. (The order of piece picking is tested in librqbit's piece tracker.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn file_priorities_are_kept_and_skip_leaves_a_file_out() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let release = make_release(tmp.path(), &tracker.url()).await;
    let torrent = write_torrent(tmp.path(), &release);
    let cfg = test_config(tmp.path());
    let engine = start(&cfg).await;
    let hash = engine
        .add_request(paused(Source::File(torrent), tmp.path().join("dl")))
        .await
        .unwrap();
    let index_of = |name: &str| {
        engine
            .files(&hash)
            .unwrap()
            .iter()
            .find(|f| f.path.last().map(String::as_str) == Some(name))
            .unwrap()
            .index
    };
    let (a, b, notes) = (index_of("a.bin"), index_of("b.bin"), index_of("notes.txt"));
    assert!(
        engine
            .files(&hash)
            .unwrap()
            .iter()
            .all(|f| f.priority == FilePriority::Normal)
    );

    engine
        .set_file_priority(&hash, vec![b], FilePriority::High)
        .await
        .unwrap();
    engine
        .set_file_priority(&hash, vec![notes], FilePriority::Skip)
        .await
        .unwrap();
    let check = |engine: &Engine| {
        let files = engine.files(&hash).unwrap();
        let of = |i: usize| files.iter().find(|f| f.index == i).unwrap().clone();
        assert_eq!(of(a).priority, FilePriority::Normal);
        assert_eq!(of(b).priority, FilePriority::High);
        assert_eq!(of(notes).priority, FilePriority::Skip);
        assert!(!of(notes).included);
        assert_eq!(row(engine, &hash).selected_bytes, 700_000 + 1_300_000);
    };
    check(&engine);
    let err = engine
        .set_file_priority(&hash, vec![a, b, notes], FilePriority::Skip)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("At least one file"), "{err:#}");
    assert!(
        engine
            .set_file_priority(&hash, vec![99], FilePriority::High)
            .await
            .is_err()
    );
    check(&engine);

    engine.shutdown().await;
    let engine = start(&cfg).await;
    check(&engine);
    engine
        .set_file_priority(&hash, vec![notes], FilePriority::Normal)
        .await
        .unwrap();
    assert!(engine.files(&hash).unwrap().iter().all(|f| f.included));

    let air = make_single(tmp.path(), 4, &tracker).await;
    engine.add(&air.torrent_file, tmp.path()).await.unwrap();
    let err = engine
        .set_file_priority(&air.hash, vec![0], FilePriority::High)
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("only for downloads"), "{err:#}");
    engine.shutdown().await;
}

/// Trackers are listed with keys masked, added and removed live; "announce now" reaches
/// the trackers before their interval; a private Air torrent keeps its only tracker.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trackers_are_added_removed_and_announced_now() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let first = FakeTracker::start().await;
    let second = FakeTracker::start().await;
    for t in [&first, &second] {
        t.interval_secs.store(600, Ordering::SeqCst);
    }
    let tor = make_single(tmp.path(), 1, &first).await;
    let cfg = test_config(tmp.path());
    let engine = start(&cfg).await;
    engine.add(&tor.torrent_file, tmp.path()).await.unwrap();
    let hash = tor.hash.clone();
    wait_until("seeding", 20, || {
        row(&engine, &hash).state == SeedState::Seeding
    })
    .await;
    wait_until("first announce", 10, || {
        !first.announces_for(&hash).is_empty()
    })
    .await;
    let list = engine.trackers(&hash).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(
        (list[0].index, list[0].url.as_str(), list[0].tier),
        (0, first.url().as_str(), 0)
    );

    let keyed = format!("{}?uk=SECRET123", second.url());
    engine
        .add_trackers(&hash, vec![keyed.clone(), keyed.clone(), "  ".into()])
        .await
        .unwrap();
    let list = engine.trackers(&hash).unwrap();
    assert_eq!(list.len(), 2, "{list:?}");
    assert_eq!(list[1].tier, 1);
    assert!(
        list[1].url.ends_with("?…") && !list[1].url.contains("SECRET123"),
        "the personal key is masked: {list:?}"
    );
    wait_until("the added tracker is announced to", 10, || {
        !second.announces_for(&hash).is_empty()
    })
    .await;
    let err = engine
        .add_trackers(&hash, vec!["ftp://tracker.invalid/announce".into()])
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("not a tracker address"),
        "{err:#}"
    );

    // The interval is ten minutes: only "announce now" makes another announce this soon.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let before = first.announces_for(&hash).len();
    engine.reannounce(&hash).unwrap();
    wait_until("announced again at once", 5, || {
        first.announces_for(&hash).len() > before
    })
    .await;

    // Removed by its address: asked twice from one list (a double click), it never takes the
    // tracker that moved up into its place. What it gives back puts it where it stood.
    let first_id = list[0].id;
    assert_ne!(first_id, list[1].id);
    let gone = engine.remove_tracker(&hash, first_id).await.unwrap();
    let list = engine.trackers(&hash).unwrap();
    assert_eq!(list.len(), 1);
    assert!(list[0].url.starts_with(&second.url()));
    assert!(engine.remove_tracker(&hash, first_id).await.is_err());
    assert_eq!(engine.trackers(&hash).unwrap().len(), 1);
    engine.restore_tracker(&hash, gone.clone()).await.unwrap();
    engine.restore_tracker(&hash, gone).await.unwrap();
    let list = engine.trackers(&hash).unwrap();
    assert_eq!(list.len(), 2, "{list:?}");
    assert_eq!((list[0].id, list[0].tier), (first_id, 0));
    assert_eq!(list[1].tier, 1);
    engine.remove_tracker(&hash, first_id).await.unwrap();
    let list = engine.trackers(&hash).unwrap();
    assert_eq!(list.len(), 1);
    assert!(list[0].url.starts_with(&second.url()));
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (first_count, second_count) = (
        first.announces_for(&hash).len(),
        second.announces_for(&hash).len(),
    );
    engine.reannounce(&hash).unwrap();
    wait_until("the remaining tracker is announced to", 5, || {
        second.announces_for(&hash).len() > second_count
    })
    .await;
    assert_eq!(first.announces_for(&hash).len(), first_count, "removed");

    let magnet = engine.magnet_link(&hash).unwrap();
    assert!(
        magnet.starts_with(&format!("magnet:?xt=urn:btih:{hash}")),
        "{magnet}"
    );
    let parsed = librqbit::Magnet::parse(&magnet).unwrap();
    assert_eq!(parsed.trackers, vec![keyed.clone()]);

    // Kept across a restart.
    engine.shutdown().await;
    let engine = start(&cfg).await;
    let list = engine.trackers(&hash).unwrap();
    assert_eq!(list.len(), 1);
    assert!(list[0].url.starts_with(&second.url()));

    // A private Air torrent keeps its only tracker.
    let private_file = tmp.path().join("private.bin");
    std::fs::write(&private_file, noise(9, 100_000)).unwrap();
    let created = create_torrent(
        &private_file,
        CreateTorrentOptions {
            trackers: vec![first.url()],
            private: true,
            ..Default::default()
        },
        &BlockingSpawner::new(1),
    )
    .await
    .unwrap();
    let private_torrent = tmp.path().join("private.torrent");
    std::fs::write(&private_torrent, created.as_bytes().unwrap()).unwrap();
    engine.add(&private_torrent, tmp.path()).await.unwrap();
    let private_hash = created.info_hash().as_string();
    let only = engine.trackers(&private_hash).unwrap()[0].id;
    let err = engine.remove_tracker(&private_hash, only).await.err().unwrap();
    assert!(format!("{err:#}").contains("private"), "{err:#}");
    assert!(engine.torrent_info(&private_hash).unwrap().private);
    assert_eq!(engine.trackers(&private_hash).unwrap().len(), 1);
    engine.shutdown().await;
}

/// A finished download moves to another folder and seeds from there with its saved pieces;
/// Air is never moved, and a target holding Air's file is refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn move_storage_moves_a_download_and_refuses_air() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let tor = make_single(tmp.path(), 2, &tracker).await;
    let source = serve(&tor, &tracker).await;
    let cfg = test_config(tmp.path());
    let engine = start(&cfg).await;
    let hash = engine
        .add_request(intake(
            Source::File(tor.torrent_file.clone()),
            tmp.path().join("dl"),
        ))
        .await
        .unwrap();
    wait_until("downloaded", 30, || row(&engine, &hash).finished).await;
    let name = tor.source_file.file_name().unwrap();
    let old = tmp.path().join("dl").join(name);
    assert!(old.is_file());

    let moved_dir = tmp.path().join("moved");
    engine.move_storage(&hash, moved_dir.clone()).await.unwrap();
    let new = moved_dir.join(name);
    assert!(!old.exists(), "the old file is gone");
    assert_eq!(
        std::fs::read(&new).unwrap(),
        std::fs::read(&tor.source_file).unwrap()
    );
    assert_eq!(row(&engine, &hash).folder, moved_dir);
    let bitv = cfg
        .data_dir()
        .join("session-intake")
        .join(format!("{:?}.bitv", Id20::from_str(&hash).unwrap()));
    assert!(
        bitv.is_file(),
        "the saved pieces are kept for the new folder"
    );
    wait_until("seeding from the new folder", 20, || {
        let r = row(&engine, &hash);
        r.state == SeedState::Seeding && r.finished
    })
    .await;
    let err = engine
        .move_storage(&hash, moved_dir.clone())
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("already in"), "{err:#}");

    // Air is never moved.
    let air_root = tmp.path().join("air");
    std::fs::create_dir_all(&air_root).unwrap();
    let air = make_single(&air_root, 5, &tracker).await;
    let air_bytes = std::fs::read(&air.source_file).unwrap();
    engine.add(&air.torrent_file, &air_root).await.unwrap();
    let err = engine
        .move_storage(&air.hash, tmp.path().join("elsewhere"))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("Air"), "{err:#}");

    // A download whose file has the name of Air's file cannot be moved onto it.
    let other_dir = tmp.path().join("other");
    std::fs::create_dir_all(&other_dir).unwrap();
    let other_file = other_dir.join(air.source_file.file_name().unwrap());
    std::fs::write(&other_file, noise(77, 300_000)).unwrap();
    let created = create_torrent(
        &other_file,
        CreateTorrentOptions {
            trackers: vec![tracker.url()],
            ..Default::default()
        },
        &BlockingSpawner::new(1),
    )
    .await
    .unwrap();
    let other_torrent = tmp.path().join("other.torrent");
    std::fs::write(&other_torrent, created.as_bytes().unwrap()).unwrap();
    let other = engine
        .add_request(paused(Source::File(other_torrent), tmp.path().join("dl2")))
        .await
        .unwrap();
    let err = engine
        .move_storage(&other, air_root.clone())
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("being seeded in Air"),
        "{err:#}"
    );
    assert_eq!(std::fs::read(&air.source_file).unwrap(), air_bytes);
    assert_eq!(row(&engine, &other).folder, tmp.path().join("dl2"));

    // With a folder for finished downloads, a download goes there when it completes.
    let done = tmp.path().join("done");
    engine
        .set_engine_options(EngineOptions {
            move_completed_to: Some(done.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    let third = make_single(tmp.path(), 3, &tracker).await;
    let third_source = serve(&third, &tracker).await;
    let third_hash = engine
        .add_request(intake(
            Source::File(third.torrent_file.clone()),
            tmp.path().join("dl3"),
        ))
        .await
        .unwrap();
    wait_until("moved when finished", 30, || {
        let r = row(&engine, &third_hash);
        r.folder == done && r.state == SeedState::Seeding
    })
    .await;
    let name = third.source_file.file_name().unwrap();
    assert_eq!(
        std::fs::read(done.join(name)).unwrap(),
        std::fs::read(&third.source_file).unwrap()
    );
    assert!(!tmp.path().join("dl3").join(name).exists());
    engine.shutdown().await;
    source.stop().await;
    third_source.stop().await;
}

/// The owner moved Air's files himself: `relocate` seeds them from the new folder, keeps the
/// upload counter, and refuses a folder without the files, the same folder and a download.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relocate_points_air_at_files_moved_by_hand() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let air_root = tmp.path().join("air");
    std::fs::create_dir_all(&air_root).unwrap();
    let air = make_single(&air_root, 9, &tracker).await;
    let engine = start(&test_config(tmp.path())).await;
    engine.add(&air.torrent_file, &air_root).await.unwrap();
    wait_until("Air seeds", 30, || {
        row(&engine, &air.hash).state == SeedState::Seeding
    })
    .await;
    fetch(&engine, &air, tmp.path().join("peer-1")).await;
    wait_until("the upload is counted", 20, || {
        row(&engine, &air.hash).uploaded_bytes >= air.len
    })
    .await;
    let uploaded = row(&engine, &air.hash).uploaded_bytes;
    let added = row(&engine, &air.hash).added_unix;

    // A folder without the file is refused and nothing changes.
    let empty = tmp.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let err = engine.relocate(&air.hash, empty).await.unwrap_err();
    assert!(format!("{err:#}").contains("missing files"), "{err:#}");
    assert_eq!(row(&engine, &air.hash).folder, air_root);

    // The file goes to another folder by hand; Air follows it there.
    let moved = tmp.path().join("moved");
    std::fs::create_dir_all(&moved).unwrap();
    let name = air.source_file.file_name().unwrap();
    std::fs::rename(&air.source_file, moved.join(name)).unwrap();
    engine.relocate(&air.hash, moved.clone()).await.unwrap();
    let r = row(&engine, &air.hash);
    assert_eq!(r.folder, moved);
    assert_eq!(r.added_unix, added);
    assert!(r.uploaded_bytes >= uploaded, "the counter is kept");
    wait_until("Air seeds from the new folder", 30, || {
        row(&engine, &air.hash).state == SeedState::Seeding
    })
    .await;
    // The old folder is empty now, so a peer can only get the file from the new one.
    fetch(&engine, &air, tmp.path().join("peer-2")).await;
    assert_eq!(
        std::fs::read(tmp.path().join("peer-2").join(name)).unwrap(),
        std::fs::read(moved.join(name)).unwrap()
    );

    let err = engine.relocate(&air.hash, moved.clone()).await.unwrap_err();
    assert!(format!("{err:#}").contains("already seeds"), "{err:#}");

    // A download's files are carried over by move_storage instead.
    let dl = make_single(tmp.path(), 10, &tracker).await;
    let hash = engine
        .add_request(paused(
            Source::File(dl.torrent_file.clone()),
            tmp.path().join("dl"),
        ))
        .await
        .unwrap();
    let err = engine
        .relocate(&hash, tmp.path().to_owned())
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("Move files"), "{err:#}");
    engine.shutdown().await;
}

/// Two single-file downloads that finish together both go to the folder for finished
/// downloads (they share that folder, not a file), and each is reported done only once its
/// file is there, so the program run on completion gets the new folder.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn downloads_finishing_together_all_move_and_are_reported_after_the_move() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let one = make_single(tmp.path(), 1, &tracker).await;
    let two = make_single(tmp.path(), 2, &tracker).await;
    let cfg = test_config(tmp.path());
    let engine = start(&cfg).await;
    let done = tmp.path().join("done");
    engine
        .set_engine_options(EngineOptions {
            move_completed_to: Some(done.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut hashes = Vec::new();
    for tor in [&one, &two] {
        hashes.push(
            engine
                .add_request(intake(
                    Source::File(tor.torrent_file.clone()),
                    tmp.path().join("dl"),
                ))
                .await
                .unwrap(),
        );
    }
    // No seeder yet: both are seen downloading (the engine looks once a second; "complete"
    // needs a look while unfinished), then get their peers at the same moment.
    wait_until("both downloading", 15, || {
        hashes
            .iter()
            .all(|h| row(&engine, h).state == SeedState::Downloading)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let source_one = serve(&one, &tracker).await;
    let source_two = serve(&two, &tracker).await;
    let (p1, p2) = (
        source_one.listen_addr().unwrap(),
        source_two.listen_addr().unwrap(),
    );
    let (a, b) = tokio::join!(
        engine.add_peers(&hashes[0], vec![p1]),
        engine.add_peers(&hashes[1], vec![p2])
    );
    a.unwrap();
    b.unwrap();

    let reported = |hash: &str| {
        engine
            .events()
            .iter()
            .any(|e| e.kind == EventKind::DownloadDone && e.info_hash.as_deref() == Some(hash))
    };
    wait_until("both moved and reported done", 40, || {
        hashes.iter().all(|h| {
            let was_reported = reported(h);
            let r = row(&engine, h);
            assert!(
                !was_reported || r.folder == done,
                "reported done while still in {}",
                r.folder.display()
            );
            was_reported && r.state == SeedState::Seeding
        })
    })
    .await;
    for tor in [&one, &two] {
        let name = tor.source_file.file_name().unwrap();
        assert_eq!(
            std::fs::read(done.join(name)).unwrap(),
            std::fs::read(&tor.source_file).unwrap()
        );
        assert!(!tmp.path().join("dl").join(name).exists());
    }
    engine.shutdown().await;
    source_one.stop().await;
    source_two.stop().await;
}

/// A saved blocklist address that stopped working does not block saving the other options;
/// a new address that does not work is still refused.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dead_saved_blocklist_does_not_block_other_options() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let cfg = test_config(tmp.path());
    let engine = start(&cfg).await;
    let list = tmp.path().join("blocklist.txt");
    std::fs::write(&list, "some:10.1.1.0-10.1.1.255\n").unwrap();
    let source = list.display().to_string();
    let with = |peer_limit_default: Option<u32>, blocklist: &str| EngineOptions {
        peer_limit_default,
        blocklist: Some(blocklist.to_owned()),
        ..Default::default()
    };
    engine
        .set_engine_options(with(None, &source))
        .await
        .unwrap();
    assert_eq!(engine.snapshot().blocklist_count, 1);
    engine.shutdown().await;

    // The list is gone: loading it at start fails, and it stays saved.
    std::fs::remove_file(&list).unwrap();
    let engine = start(&cfg).await;
    engine
        .set_engine_options(with(Some(9), &source))
        .await
        .unwrap();
    let settings = engine.snapshot().settings.clone();
    assert_eq!(
        (settings.peer_limit_default, settings.blocklist.as_deref()),
        (Some(9), Some(source.as_str()))
    );
    let missing = tmp.path().join("missing.txt").display().to_string();
    let err = engine
        .set_engine_options(with(Some(10), &missing))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("blocklist"), "{err:#}");
    let settings = engine.snapshot().settings.clone();
    assert_eq!(
        (settings.peer_limit_default, settings.blocklist.as_deref()),
        (Some(9), Some(source.as_str())),
        "a refused save changes nothing"
    );
    engine.shutdown().await;
}

/// Behind a proxy, Intake still reaches a local indexer's .torrent link directly: the proxy
/// here answers nobody, so anything sent through it would fail.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn intake_behind_a_proxy_fetches_local_links_directly() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let tor = make_single(tmp.path(), 1, &tracker).await;
    let http = FakeHttp::start(vec![(
        "/dl/1.torrent",
        HttpReply::Body(std::fs::read(&tor.torrent_file).unwrap()),
    )])
    .await;
    let cfg = test_config(tmp.path());
    let engine = start(&cfg).await;
    let dead = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    engine
        .set_engine_options(EngineOptions {
            intake_proxy: Some(format!("socks5://{dead}")),
            ..Default::default()
        })
        .await
        .unwrap();
    wait_until("Intake is up behind the proxy", 15, || {
        engine.snapshot().intake_link.is_up()
    })
    .await;
    let hash = engine
        .add_request(paused(
            Source::Url(format!("http://{}/dl/1.torrent", http.addr)),
            tmp.path().join("dl"),
        ))
        .await
        .unwrap();
    assert_eq!(hash, tor.hash);
    assert!(
        http.hits
            .lock()
            .iter()
            .any(|(path, _)| path == "/dl/1.torrent")
    );
    engine.shutdown().await;
}

/// With one seeding place the second finished download waits; force start ignores the
/// queue; seeding time is counted and a time limit stops seeding; a pause ends force start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seeding_limits_take_turns_and_stop_on_time() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let one = make_single(tmp.path(), 1, &tracker).await;
    let two = make_single(tmp.path(), 2, &tracker).await;
    let source_one = serve(&one, &tracker).await;
    let source_two = serve(&two, &tracker).await;
    let cfg = test_config(tmp.path());
    let engine = start(&cfg).await;
    engine
        .set_engine_options(EngineOptions {
            max_active_seeds: Some(1),
            default_seed_time_mins: Some(30),
            ..Default::default()
        })
        .await
        .unwrap();
    let mut hashes = Vec::new();
    for tor in [&one, &two] {
        hashes.push(
            engine
                .add_request(intake(
                    Source::File(tor.torrent_file.clone()),
                    tmp.path().join("dl"),
                ))
                .await
                .unwrap(),
        );
    }
    let (h1, h2) = (hashes[0].clone(), hashes[1].clone());
    assert_eq!(row(&engine, &h1).seed_time_limit_mins, Some(30));
    wait_until("both downloaded", 30, || {
        row(&engine, &h1).finished_unix.is_some() && row(&engine, &h2).finished_unix.is_some()
    })
    .await;
    wait_until("the first seeds and the second waits its turn", 15, || {
        row(&engine, &h1).state == SeedState::Seeding
            && row(&engine, &h2).state == SeedState::Queued
    })
    .await;
    assert_eq!(row(&engine, &h2).pause_reason, Some(PauseReason::Queue));

    engine.set_forced(&h2, true).await.unwrap();
    wait_until("force start ignores the seed queue", 15, || {
        row(&engine, &h2).state == SeedState::Seeding && row(&engine, &h2).forced
    })
    .await;
    assert_eq!(
        row(&engine, &h1).state,
        SeedState::Seeding,
        "a forced one takes no place"
    );

    wait_until("seeding time is counted", 10, || {
        row(&engine, &h1).seeding_secs >= 2
    })
    .await;
    engine
        .set_seed_limits(&h1, Some(2.0), Some(0))
        .await
        .unwrap();
    wait_until("the time limit stops seeding", 10, || {
        let r = row(&engine, &h1);
        r.state == SeedState::Done && r.pause_reason == Some(PauseReason::Ratio)
    })
    .await;
    assert_eq!(row(&engine, &h1).seed_time_limit_mins, Some(0));

    engine.set_paused(&h2, true).await.unwrap();
    assert!(!row(&engine, &h2).forced, "a pause ends force start");
    let air = make_single(tmp.path(), 3, &tracker).await;
    engine.add(&air.torrent_file, tmp.path()).await.unwrap();
    assert!(engine.set_forced(&air.hash, true).await.is_err());
    assert!(
        engine
            .set_seed_limits(&air.hash, None, Some(5))
            .await
            .is_err()
    );
    engine.shutdown().await;
    source_one.stop().await;
    source_two.stop().await;
}

/// The shown name, category and tags are kept; categories come from the engine; the
/// torrent's own facts and magnet link; engine options and the blocklist are kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn names_categories_tags_and_engine_options_are_kept() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let tor = make_single(tmp.path(), 1, &tracker).await;
    let cfg = test_config(tmp.path());
    let engine = start(&cfg).await;
    let hash = engine
        .add_request(paused(
            Source::File(tor.torrent_file.clone()),
            tmp.path().join("dl"),
        ))
        .await
        .unwrap();
    let films = tmp.path().join("Films");
    engine
        .set_categories(vec![
            Category {
                name: " Films ".into(),
                folder: Some(films.clone()),
            },
            Category {
                name: "Music".into(),
                folder: None,
            },
        ])
        .await
        .unwrap();
    for bad in [
        vec![
            Category {
                name: "A".into(),
                folder: None,
            },
            Category {
                name: "a".into(),
                folder: None,
            },
        ],
        vec![Category {
            name: "Rel".into(),
            folder: Some("relative\\folder".into()),
        }],
        vec![Category {
            name: " ".into(),
            folder: None,
        }],
    ] {
        assert!(engine.set_categories(bad).await.is_err());
    }
    engine
        .set_torrent_meta(
            &hash,
            Some("  My copy ".into()),
            Some("Films".into()),
            vec!["b".into(), " a ".into(), "b".into(), "".into()],
        )
        .await
        .unwrap();
    let err = engine
        .set_torrent_meta(&hash, None, Some("Nope".into()), Vec::new())
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("no category"), "{err:#}");
    let check = |engine: &Engine| {
        let r = row(engine, &hash);
        assert_eq!(r.name, "My copy");
        assert_eq!(r.display_name.as_deref(), Some("My copy"));
        assert_eq!(r.original_name, "payload-1.bin");
        assert_eq!(r.category.as_deref(), Some("Films"));
        assert_eq!(r.tags, ["b", "a"]);
        let categories = &engine.snapshot().settings.categories;
        assert_eq!(categories.len(), 2);
        assert_eq!(categories[0].name, "Films");
        assert_eq!(categories[0].folder.as_deref(), Some(films.as_path()));
    };
    check(&engine);
    let on_disk: Vec<String> = std::fs::read_dir(tmp.path().join("dl"))
        .map(|d| {
            d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    assert!(
        on_disk.iter().all(|n| n == "payload-1.bin"),
        "renaming touches no file: {on_disk:?}"
    );

    let info = engine.torrent_info(&hash).unwrap();
    assert_eq!((info.piece_length, info.pieces), (64 * 1024, 13));
    assert!(!info.private && info.comment.is_none() && info.created_by.is_none());
    assert!(info.creation_unix.is_some_and(|t| t > 1_700_000_000));
    let magnet = engine.magnet_link(&hash).unwrap();
    let parsed = librqbit::Magnet::parse(&magnet).unwrap();
    assert_eq!(parsed.as_id20().unwrap().as_string(), hash);
    assert_eq!(parsed.trackers, vec![tracker.url()]);
    assert!(magnet.contains("&dn=payload-1.bin"), "{magnet}");

    // Engine options, the blocklist file included.
    let blocklist = tmp.path().join("blocklist.txt");
    std::fs::write(
        &blocklist,
        "# test\nsome:10.1.1.0-10.1.1.255\nother:192.0.2.1-192.0.2.9\n",
    )
    .unwrap();
    for bad in [
        EngineOptions {
            intake_proxy: Some("http://127.0.0.1:1080".into()),
            ..Default::default()
        },
        EngineOptions {
            peer_limit_global: Some(0),
            ..Default::default()
        },
        EngineOptions {
            blocklist: Some(tmp.path().join("missing.txt").display().to_string()),
            ..Default::default()
        },
        EngineOptions {
            move_completed_to: Some("relative".into()),
            ..Default::default()
        },
    ] {
        assert!(engine.set_engine_options(bad).await.is_err());
    }
    assert_eq!(
        engine.snapshot().settings.blocklist,
        None,
        "a failed load is not kept"
    );
    let options = EngineOptions {
        peer_limit_global: Some(50),
        peer_limit_default: Some(40),
        max_active_seeds: Some(2),
        default_seed_time_mins: Some(10),
        move_completed_to: Some(tmp.path().join("done")),
        blocklist: Some(blocklist.display().to_string()),
        intake_proxy: None,
    };
    engine.set_engine_options(options.clone()).await.unwrap();
    let snap = engine.snapshot();
    assert_eq!(snap.blocklist_count, 2);
    assert_eq!(snap.settings.peer_limit_global, Some(50));
    assert_eq!(snap.settings.move_completed_to, options.move_completed_to);
    // The new session-wide peer cap restarted both sessions.
    wait_link(&engine).await;
    wait_until("Intake is up again", 15, || {
        engine.snapshot().intake_link.is_up()
    })
    .await;
    let second = make_single(tmp.path(), 2, &tracker).await;
    let second_hash = engine
        .add_request(paused(
            Source::File(second.torrent_file.clone()),
            tmp.path().join("dl"),
        ))
        .await
        .unwrap();
    let r = row(&engine, &second_hash);
    assert_eq!((r.peer_limit, r.seed_time_limit_mins), (Some(40), Some(10)));

    engine.shutdown().await;
    let engine = start(&cfg).await;
    check(&engine);
    let settings = engine.snapshot().settings.clone();
    assert_eq!(
        (
            settings.peer_limit_global,
            settings.peer_limit_default,
            settings.max_active_seeds,
            settings.default_seed_time_mins
        ),
        (Some(50), Some(40), Some(2), Some(10))
    );
    wait_until("the blocklist is loaded at start", 10, || {
        engine.snapshot().blocklist_count == 2
    })
    .await;

    // A category that is gone is taken off its torrents.
    engine
        .set_categories(vec![Category {
            name: "Music".into(),
            folder: None,
        }])
        .await
        .unwrap();
    assert_eq!(row(&engine, &hash).category, None);
    engine
        .set_torrent_meta(&hash, Some("payload-1.bin".into()), None, Vec::new())
        .await
        .unwrap();
    let r = row(&engine, &hash);
    assert_eq!(
        (r.name.as_str(), r.display_name.as_deref()),
        ("payload-1.bin", None)
    );
    assert_eq!(r.kind, Kind::Intake);
    engine.shutdown().await;
}

/// A banned address is disconnected and refused on the next attempt; unbanned, it comes in.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_banned_peer_is_refused_and_unbanning_lets_it_in() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let tor = make_single(tmp.path(), 1, &tracker).await;
    let cfg = test_config(tmp.path());
    let engine = start(&cfg).await;
    engine.add(&tor.torrent_file, tmp.path()).await.unwrap();
    wait_until("seeding", 20, || {
        row(&engine, &tor.hash).state == SeedState::Seeding
    })
    .await;
    let listen = air_listen(&engine);
    let live = |engine: &Engine| {
        engine
            .peers(&tor.hash)
            .unwrap()
            .iter()
            .any(|p| p.state == "live")
    };

    let first = slow_client(&tmp.path().join("c1"), &tor, listen).await;
    wait_until("the client is connected", 20, || live(&engine)).await;

    let err = engine.ban_peer("not an address").await.unwrap_err();
    assert!(format!("{err:#}").contains("not an IP address"), "{err:#}");
    engine.ban_peer("127.0.0.1:51413").await.unwrap();
    assert_eq!(engine.snapshot().settings.banned, ["127.0.0.1"]);
    wait_until("the banned peer is disconnected", 10, || !live(&engine)).await;

    let blocked = engine.session_stats().blocked_incoming;
    let second = slow_client(&tmp.path().join("c2"), &tor, listen).await;
    wait_until("the next connection is refused", 15, || {
        engine.session_stats().blocked_incoming > blocked
    })
    .await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(!live(&engine), "no banned peer gets in");

    // Kept across a restart, then lifted.
    engine.shutdown().await;
    let engine = start(&cfg).await;
    assert_eq!(engine.snapshot().settings.banned, ["127.0.0.1"]);
    engine.unban_peer("127.0.0.1").await.unwrap();
    assert!(engine.snapshot().settings.banned.is_empty());
    wait_until("seeding again", 20, || {
        row(&engine, &tor.hash).state == SeedState::Seeding
    })
    .await;
    let listen = air_listen(&engine);
    let third = slow_client(&tmp.path().join("c3"), &tor, listen).await;
    wait_until("an unbanned peer connects", 20, || live(&engine)).await;
    for client in [first, second, third] {
        client.stop().await;
    }
    engine.shutdown().await;
}

/// A list server that fails twice, or a computer that is started before its network: the list
/// is asked for again until it loads, and a copy of it blocks from the first second next time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_blocklist_is_asked_for_until_it_loads_and_kept_on_disk() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = format!("http://{}/list.dat", server.local_addr().unwrap());
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    let serving = tokio::spawn(async move {
        loop {
            let (mut s, _) = server.accept().await.unwrap();
            let _ = s.read(&mut [0; 4096]).await;
            let body = match count.fetch_add(1, Ordering::SeqCst) {
                0 => "<html>Come back later</html>",
                1 => {
                    let no = "HTTP/1.1 503 Busy\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = s.write_all(no.as_bytes()).await;
                    continue;
                }
                _ => "010.001.001.000 - 010.001.001.255 , 000 , Some\n010.2.0.0/16\n",
            };
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n", body.len());
            let _ = s
                .write_all(format!("{head}Connection: close\r\n\r\n{body}").as_bytes())
                .await;
        }
    });
    let cfg = test_config(tmp.path());
    let mut store =
        bolttorrent_core::store::Store::load(cfg.data_dir().join("seeds.json")).unwrap();
    store.settings.blocklist = Some(source.clone());
    store.save().unwrap();

    let engine = start(&cfg).await;
    wait_until("the third try works", 40, || {
        engine.snapshot().blocklist_count == 2
    })
    .await;
    assert_eq!(asked.load(Ordering::SeqCst), 3);
    let copy = tmp.path().join("bolttorrent-data/blocklist.txt");
    wait_until("the copy is kept", 10, || copy.exists()).await;
    engine.shutdown().await;

    // The server is gone: the copy is used.
    serving.abort();
    let _ = serving.await;
    let engine = start(&cfg).await;
    assert_eq!(engine.snapshot().blocklist_count, 2);
    // No list: no copy either.
    engine.set_engine_options(Default::default()).await.unwrap();
    assert_eq!(engine.snapshot().blocklist_count, 0);
    assert!(!copy.exists());
    engine.shutdown().await;
}
/// A .torrent of 120 bytes that declares billions of pieces, or pieces of no size, saved by a
/// version that took it: the program starts, says what is wrong with it, and the rest works.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crafted_torrent_in_the_saved_list_is_a_fault_of_its_own() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let cfg = test_config(tmp.path());
    let tracker = FakeTracker::start().await;
    let good = make_single(tmp.path(), 1, &tracker).await;
    let engine = start(&cfg).await;
    engine.add(&good.torrent_file, tmp.path()).await.unwrap();
    engine.shutdown().await;

    let mut store = bolttorrent_core::store::Store::load(cfg.data_dir().join("seeds.json")).unwrap();
    let mut bad = Vec::new();
    for (length, piece_length) in [(4_000_000_000u64, 1), (40_000, 0)] {
        for kind in [Kind::Air, Kind::Intake] {
            let bytes = format!(
                "d4:infod6:lengthi{length}e4:name4:evil12:piece lengthi{piece_length}e6:pieces20:\
                 aaaaaaaaaaaaaaaaaaaa{}ee",
                if kind == Kind::Air { "6:source1:x" } else { "" }
            );
            let meta = librqbit::torrent_from_bytes(bytes.as_bytes()).unwrap();
            let hash = meta.info_hash.as_string();
            let file = tmp.path().join(format!("{hash}.torrent"));
            std::fs::write(&file, &bytes).unwrap();
            let mut seed = store.seeds[0].clone();
            seed.info_hash = hash.clone();
            seed.torrent_file = file;
            seed.kind = kind;
            seed.total_bytes = length;
            store.seeds.push(seed);
            bad.push(hash);
        }
    }
    store.save().unwrap();

    let engine = start(&cfg).await;
    wait_until("the good one seeds", 20, || {
        row(&engine, &good.hash).state == SeedState::Seeding
    })
    .await;
    wait_until("each bad one says why", 10, || {
        bad.iter().all(|hash| row(&engine, hash).error.is_some())
    })
    .await;
    for hash in &bad {
        let r = row(&engine, hash);
        assert_eq!(r.state, SeedState::Error);
        assert!(r.error.unwrap().contains("Corrupt .torrent file"));
        // Whatever is done to it, the program stays.
        let _ = engine.set_paused(hash, true).await;
        let _ = engine.set_paused(hash, false).await;
        let _ = engine.recheck(hash).await;
        engine.remove(hash, false).await.unwrap();
    }
    assert_eq!(row(&engine, &good.hash).state, SeedState::Seeding);
    engine.shutdown().await;
}