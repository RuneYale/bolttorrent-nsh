//! End-to-end checks of fixes from the review of the qBittorrent-parity work: a failed move to
//! a download's own folder, adding with "skip hash check" while a folder for incomplete
//! downloads is set, duplicates across Air and Intake. Everything runs on loopback, like
//! `controls.rs`.
#![cfg(any(windows, target_os = "macos"))]

mod common;

use std::{path::Path, time::Duration};

use common::*;
use librqbit::{CreateTorrentOptions, create_torrent, spawn_utils::BlockingSpawner};
use bolttorrent_core::{AddingSettings, Config, Engine, EventKind, Kind, SeedState, Source};
use tokio::runtime::Handle;

fn tracker_urls(engine: &Engine, hash: &str) -> Vec<String> {
    engine
        .trackers(hash)
        .unwrap()
        .into_iter()
        .map(|t| t.url)
        .collect()
}

/// Another .torrent of `file` with another tracker: the same info, so the same hash.
async fn other_torrent(file: &Path, tracker: &str, out: &Path) {
    let created = create_torrent(
        file,
        CreateTorrentOptions {
            name: None,
            trackers: vec![tracker.to_owned()],
            piece_length: Some(64 * 1024),
            ..Default::default()
        },
        &BlockingSpawner::new(2),
    )
    .await
    .unwrap();
    std::fs::write(out, created.as_bytes().unwrap()).unwrap();
}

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

fn move_errors(engine: &Engine, hash: &str) -> usize {
    engine
        .events()
        .iter()
        .filter(|e| e.info_hash.as_deref() == Some(hash) && e.text.contains("Could not move"))
        .count()
}

/// A finished download whose move to its own folder fails keeps seeding where it is, is
/// reported once, and is not taken out of the session to be moved again every tick.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_move_to_the_final_folder_is_not_retried_every_tick() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let torrent = make_single(tmp.path(), 21, &tracker).await;
    let source = serve(&torrent, &tracker).await;
    let cfg = test_config(tmp.path());
    let engine = start(&cfg).await;
    let incomplete = tmp.path().join("incomplete");
    engine
        .set_disk_options(false, Some(incomplete.clone()), false)
        .await
        .unwrap();
    // A file where its folder would be made: the move cannot succeed.
    let blocker = tmp.path().join("blocker");
    std::fs::write(&blocker, b"x").unwrap();
    let hash = engine
        .add_request(intake(
            Source::File(torrent.torrent_file.clone()),
            blocker.join("done"),
        ))
        .await
        .unwrap();
    wait_until("finished", 30, || row(&engine, &hash).finished).await;
    wait_until("the move failed once", 20, || move_errors(&engine, &hash) == 1).await;
    wait_until("seeding where it is", 20, || {
        row(&engine, &hash).state == SeedState::Seeding
    })
    .await;
    // Several ticks later: still seeding, never taken out to be moved again.
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let r = row(&engine, &hash);
        assert_eq!(r.state, SeedState::Seeding, "not moved again");
        assert_eq!(r.folder, incomplete);
    }
    assert_eq!(move_errors(&engine, &hash), 1, "reported once");
    assert!(incomplete.join("payload-21.bin").exists());
    engine.shutdown().await;
    source.stop().await;
}

/// With "merge trackers" on, a torrent Air seeds never gets trackers from an add to Intake,
/// and a download in Intake never from an add to Air: both adds are refused as duplicates.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn duplicates_never_merge_trackers_across_air_and_intake() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let air = make_single(tmp.path(), 31, &tracker).await;
    let engine = start(&test_config(tmp.path())).await;
    let adding = engine.snapshot().settings.adding.clone();
    engine
        .set_adding(AddingSettings {
            merge_trackers: true,
            ..adding
        })
        .await
        .unwrap();
    engine.add(&air.torrent_file, tmp.path()).await.unwrap();
    let before = tracker_urls(&engine, &air.hash);
    let extra = "http://extra.bolttorrent-test.invalid/announce";
    let magnet = format!(
        "magnet:?xt=urn:btih:{}&tr={}",
        air.hash,
        url::form_urlencoded::byte_serialize(extra.as_bytes()).collect::<String>()
    );
    let err = engine
        .add_request(intake(Source::Magnet(magnet), tmp.path().join("dl")))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("already in the list"), "{err:#}");
    assert_eq!(tracker_urls(&engine, &air.hash), before, "Air's trackers stay");
    assert_eq!(row(&engine, &air.hash).kind, Kind::Air);

    // The other way round: a download in Intake, then the same torrent for Air.
    let root = tmp.path().join("other");
    std::fs::create_dir_all(&root).unwrap();
    let dl = make_single(&root, 32, &tracker).await;
    let hash = engine
        .add_request(bolttorrent_core::AddRequest {
            start_paused: true,
            ..intake(Source::File(dl.torrent_file.clone()), tmp.path().join("dl2"))
        })
        .await
        .unwrap();
    let before = tracker_urls(&engine, &hash);
    let again = root.join("again.torrent");
    other_torrent(&dl.source_file, extra, &again).await;
    let err = engine.add(&again, &root).await.unwrap_err();
    assert!(format!("{err:#}").contains("already in the list"), "{err:#}");
    assert_eq!(tracker_urls(&engine, &hash), before, "Intake's trackers stay");
    assert_eq!(row(&engine, &hash).kind, Kind::Intake);
    assert_eq!(engine.snapshot().torrents.len(), 2);
    engine.shutdown().await;
}
/// With a folder for incomplete downloads set, adding existing data (the hash check skipped,
/// or files already in the chosen folder) uses the chosen folder at once: no download into the
/// incomplete folder, no move on completion that would meet the files there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn existing_data_is_not_sent_to_the_incomplete_folder() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let tor = make_single(tmp.path(), 41, &tracker).await;
    let engine = start(&test_config(tmp.path())).await;
    let incomplete = tmp.path().join("incomplete");
    engine
        .set_disk_options(false, Some(incomplete.clone()), true)
        .await
        .unwrap();
    let name = tor.source_file.file_name().unwrap();
    let data = std::fs::read(&tor.source_file).unwrap();

    for (dir, skip_check) in [("skipped", true), ("checked", false)] {
        let target = tmp.path().join(dir);
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join(name), &data).unwrap();
        let hash = engine
            .add_request(bolttorrent_core::AddRequest {
                ratio_limit: None,
                opts: bolttorrent_core::AddOptions {
                    skip_check,
                    ..Default::default()
                },
                ..intake(Source::File(tor.torrent_file.clone()), target.clone())
            })
            .await
            .unwrap();
        let r = row(&engine, &hash);
        assert_eq!(r.folder, target, "{dir}: added where its data is");
        assert_eq!(r.final_folder, None, "{dir}: nothing to move");
        wait_until("seeding where it is", 20, || {
            let r = row(&engine, &hash);
            r.finished && r.state == SeedState::Seeding
        })
        .await;
        assert_eq!(std::fs::read(target.join(name)).unwrap(), data);
        assert!(!incomplete.join(name).exists());
        engine.remove(&hash, false).await.unwrap();
    }

    // Without data there, a new download still starts in the incomplete folder.
    let hash = engine
        .add_request(bolttorrent_core::AddRequest {
            start_paused: true,
            ..intake(Source::File(tor.torrent_file.clone()), tmp.path().join("new"))
        })
        .await
        .unwrap();
    let r = row(&engine, &hash);
    assert_eq!(r.folder, incomplete);
    assert_eq!(r.final_folder.as_deref(), Some(tmp.path().join("new").as_path()));
    engine.shutdown().await;
}
/// A magnet link's `so=` with excluded file names: the names skip files the link chose; when
/// they leave none, the add is refused instead of fetching excluded files.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn magnet_selection_keeps_the_excluded_names() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let release = make_release(tmp.path(), &tracker.url()).await;
    let torrent = write_torrent(tmp.path(), &release);
    let seeder = librqbit::Session::new_with_opts(release.parent.clone(), local_peer_options())
        .await
        .unwrap();
    let handle = seeder
        .add_torrent(
            librqbit::AddTorrent::from_bytes(release.torrent.clone()),
            Some(librqbit::AddTorrentOptions {
                overwrite: true,
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), handle.wait_until_completed())
        .await
        .unwrap()
        .unwrap();
    tracker.set_peer(&release.info_hash, seeder.listen_addr().unwrap().port());

    let engine = start(&test_config(tmp.path())).await;
    let adding = engine.snapshot().settings.adding.clone();
    engine
        .set_adding(AddingSettings {
            excluded_names: vec!["*.txt".to_owned()],
            ..adding
        })
        .await
        .unwrap();
    let preview = engine.preview(Source::File(torrent), None).await.unwrap();
    let index = |name: &str| {
        preview
            .files
            .iter()
            .find(|f| f.path.last().map(String::as_str) == Some(name))
            .unwrap()
            .index
    };
    let (a, notes) = (index("a.bin"), index("notes.txt"));
    let magnet = |so: String| {
        let link = librqbit::Magnet::from_id20(
            release.info_hash.parse().unwrap(),
            vec![tracker.url()],
            None,
        );
        Source::Magnet(format!("{link}&so={so}"))
    };

    let err = engine
        .add_request(intake(magnet(notes.to_string()), tmp.path().join("dl")))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("excluded name"), "{err:#}");
    assert!(engine.snapshot().torrents.is_empty());

    let hash = engine
        .add_request(bolttorrent_core::AddRequest {
            start_paused: true,
            ..intake(magnet(format!("{a},{notes}")), tmp.path().join("dl"))
        })
        .await
        .unwrap();
    let chosen: Vec<usize> = engine
        .files(&hash)
        .unwrap()
        .into_iter()
        .filter(|f| f.included)
        .map(|f| f.index)
        .collect();
    assert_eq!(chosen, [a], "the link's choice without the excluded notes.txt");
    engine.shutdown().await;
    seeder.stop().await;
}
/// A download stopped at its share limits whose action now removes it (the removal failed,
/// its files were being moved, the program stopped first, or the action changed) is removed
/// on a later tick instead of staying stopped for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_held_at_its_limits_is_removed_later() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let tor = make_single(tmp.path(), 51, &tracker).await;
    let engine = start(&test_config(tmp.path())).await;
    let target = tmp.path().join("done");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::copy(&tor.source_file, target.join(tor.source_file.file_name().unwrap())).unwrap();
    let hash = engine
        .add_request(bolttorrent_core::AddRequest {
            ratio_limit: None,
            opts: bolttorrent_core::AddOptions {
                skip_check: true,
                ..Default::default()
            },
            ..intake(Source::File(tor.torrent_file.clone()), target.clone())
        })
        .await
        .unwrap();
    wait_until("seeding", 20, || row(&engine, &hash).state == SeedState::Seeding).await;
    let limits = |action| bolttorrent_core::SeedLimits {
        seed_time_mins: bolttorrent_core::LimitChoice::Own(0),
        action: Some(action),
        ..Default::default()
    };
    engine
        .set_share_limits(&hash, limits(bolttorrent_core::ShareAction::Stop))
        .await
        .unwrap();
    wait_until("stopped at its limits", 20, || {
        row(&engine, &hash).pause_reason == Some(bolttorrent_core::PauseReason::Ratio)
    })
    .await;
    engine
        .set_share_limits(&hash, limits(bolttorrent_core::ShareAction::Remove))
        .await
        .unwrap();
    wait_until("removed by its action", 20, || {
        !engine.snapshot().torrents.iter().any(|r| r.info_hash == hash)
    })
    .await;
    assert!(target.join(tor.source_file.file_name().unwrap()).exists(), "files kept");
    engine.shutdown().await;
}
/// The app's own downloads (the country database) go over Intake's network: straight while
/// Intake has no proxy, through its proxy when it has one (a dead proxy: nothing arrives).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn app_downloads_go_over_intakes_network() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let http = FakeHttp::start(vec![("/geo.mmdb.gz", HttpReply::Body(b"data".to_vec()))]).await;
    let engine = start(&test_config(tmp.path())).await;
    let url = format!("http://{}/geo.mmdb.gz", http.addr);
    let body = engine.fetch_over_intake(&url, 1024).await.unwrap();
    assert_eq!(&body[..], b"data");
    let missing = format!("http://{}/missing", http.addr);
    assert!(engine.fetch_over_intake(&missing, 1024).await.is_err());
    assert!(engine.fetch_over_intake(&url, 2).await.is_err(), "size limit");

    let dead = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    engine
        .set_engine_options(bolttorrent_core::EngineOptions {
            intake_proxy: Some(format!("socks5://{dead}")),
            ..Default::default()
        })
        .await
        .unwrap();
    wait_until("Intake is up behind the proxy", 15, || {
        engine.snapshot().intake_link.is_up()
    })
    .await;
    let before = http.hits.lock().len();
    assert!(engine.fetch_over_intake(&url, 1024).await.is_err());
    assert_eq!(http.hits.lock().len(), before, "not around the proxy");
    engine.shutdown().await;
}

/// A torrent that failed (its drive came up late) starts again once the cause is gone, from the
/// pieces it is known to have; while the cause is there, the error comes back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn starting_a_failed_torrent_tries_again() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let torrent = make_single(tmp.path(), 20, &tracker).await;
    let cfg = test_config(tmp.path());
    let start = || {
        Engine::start(
            cfg.clone(),
            FakeProbe::new(&cfg.interface, true),
            Handle::current(),
        )
        .unwrap()
    };
    let engine = start();
    wait_link(&engine).await;
    engine
        .add(torrent.torrent_file.clone(), tmp.path())
        .await
        .unwrap();
    let hash = torrent.hash.clone();
    let is = |engine: &Engine, state: SeedState| row(engine, &torrent.hash).state == state;
    wait_until("it seeds", 15, || is(&engine, SeedState::Seeding)).await;
    engine.shutdown().await;

    let away = tmp.path().join("away.bin");
    std::fs::rename(&torrent.source_file, &away).unwrap();
    let engine = start();
    wait_until("it fails without its file", 15, || is(&engine, SeedState::Error)).await;
    let errors = || {
        let events = engine.events();
        events.iter().filter(|e| e.kind == EventKind::TorrentError).count()
    };
    let before = errors();
    engine.set_paused(&hash, false).await.unwrap();
    wait_until("it fails again and says so", 15, || {
        is(&engine, SeedState::Error) && errors() > before
    })
    .await;
    // It was not paused by hand: "Resume all" is not about it.
    assert!(engine.pause_all(None, false).await.unwrap().done.is_empty());
    assert!(is(&engine, SeedState::Error));

    std::fs::rename(&away, &torrent.source_file).unwrap();
    let batch = engine.set_paused_many(vec![hash.clone()], false).await.unwrap();
    assert_eq!(batch.done, std::slice::from_ref(&hash));
    wait_until("it seeds again", 15, || is(&engine, SeedState::Seeding)).await;
    assert_eq!(row(&engine, &hash).error, None);
    engine.shutdown().await;
}

/// An antivirus or a backup that holds the journal fails no command that worked.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_journal_that_cannot_be_written_fails_no_command() {
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let torrent = make_single(tmp.path(), 19, &tracker).await;
    let cfg = test_config(tmp.path());
    // A folder stands where the journal goes.
    let journal = cfg.data_dir().join("events.json");
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, true),
        Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;
    let _ = std::fs::remove_file(&journal);
    std::fs::create_dir_all(journal.join("held")).unwrap();
    let folder = tmp.path().join("downloads");
    let hash = engine
        .add_request(intake(Source::File(torrent.torrent_file.clone()), folder))
        .await
        .unwrap();
    engine.set_paused(&hash, true).await.unwrap();
    assert_eq!(row(&engine, &hash).state, SeedState::Paused);
    engine.shutdown().await;
}
