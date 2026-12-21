//! End-to-end tests of how a download fetches and stores its data (qBittorrent parity):
//! sequential download and first-and-last-pieces-first, preallocation, the folder for
//! incomplete downloads with the `.!qB` ending, and renaming files and folders. Everything
//! runs on loopback, like `controls.rs`.
#![cfg(any(windows, target_os = "macos"))]

mod common;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use common::*;
use librqbit::{
    AddTorrent, AddTorrentOptions, CreateTorrentOptions, Session, create_torrent,
    spawn_utils::BlockingSpawner,
};
use bolttorrent_core::{Config, Engine, Kind, SeedState, Source};
use tokio::{io::AsyncReadExt, runtime::Handle};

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

/// One 4 MiB file in 256 pieces of 16 KiB: enough pieces to see their order.
async fn make_many_pieces(root: &Path, tracker: &FakeTracker) -> SingleTorrent {
    make_many_pieces_in(root, 77, tracker).await
}

/// `make_many_pieces` with other bytes (another torrent) in `root/<seed>/pieces.bin`.
async fn make_many_pieces_in(root: &Path, seed: u64, tracker: &FakeTracker) -> SingleTorrent {
    let root = &root.join(format!("src-{seed}"));
    std::fs::create_dir_all(root).unwrap();
    let source_file = root.join("pieces.bin");
    let data = noise(seed, 4 * 1024 * 1024);
    std::fs::write(&source_file, &data).unwrap();
    let created = create_torrent(
        &source_file,
        CreateTorrentOptions {
            name: None,
            trackers: vec![tracker.url()],
            piece_length: Some(16 * 1024),
            ..Default::default()
        },
        &BlockingSpawner::new(2),
    )
    .await
    .unwrap();
    let torrent_file = root.join("pieces.torrent");
    std::fs::write(&torrent_file, created.as_bytes().unwrap()).unwrap();
    SingleTorrent {
        source_file,
        torrent_file,
        hash: created.as_info().info_hash.as_string(),
        len: data.len() as u64,
    }
}

/// Seeds `release` from its own folder on 127.0.0.1 and tells the tracker about it.
async fn serve_release(release: &Release, tracker: &FakeTracker) -> Arc<Session> {
    let session = Session::new_with_opts(release.parent.clone(), local_peer_options())
        .await
        .unwrap();
    let handle = session
        .add_torrent(
            AddTorrent::from_bytes(release.torrent.clone()),
            Some(AddTorrentOptions {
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
    tracker.set_peer(&release.info_hash, session.listen_addr().unwrap().port());
    session
}

fn have(engine: &Engine, hash: &str) -> Vec<bool> {
    // Nothing to show while the torrent is still being opened.
    let Ok((bits, pieces)) = engine.haves(hash) else {
        return Vec::new();
    };
    (0..pieces as usize)
        .map(|i| bits[i / 8] & (0x80 >> (i % 8)) != 0)
        .collect()
}

/// Waits until about a third of the pieces are here and returns which ones.
async fn sample_third(engine: &Engine, hash: &str) -> Vec<bool> {
    let mut got = Vec::new();
    wait_until("a third of the pieces", 40, || {
        got = have(engine, hash);
        !got.is_empty() && got.iter().filter(|h| **h).count() >= got.len() / 3
    })
    .await;
    got
}

/// Sequential: pieces come in the torrent's order (the last piece last); without it rqbit
/// fetches each file's first and last piece first; the options are kept across a restart and
/// refused for Air.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sequential_download_fetches_pieces_in_order() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    // One torrent for each order, each with its own seeder.
    let mut torrents = Vec::new();
    let mut sources = Vec::new();
    for seed in [11, 12, 13] {
        let torrent = make_many_pieces_in(tmp.path(), seed, &tracker).await;
        sources.push(serve(&torrent, &tracker).await);
        torrents.push(torrent);
    }
    let cfg = test_config(tmp.path());
    let engine = start(&cfg).await;

    let add = |n: usize, dir: &str, sequential: bool, first_last: bool| {
        let engine = &engine;
        let torrent = &torrents[n];
        let folder = tmp.path().join(dir);
        async move {
            let hash = engine
                .add_request(bolttorrent_core::AddRequest {
                    start_paused: true,
                    ..intake(Source::File(torrent.torrent_file.clone()), folder)
                })
                .await
                .unwrap();
            engine
                .set_torrent_limits(&hash, None, Some(256), None)
                .await
                .unwrap();
            engine.set_sequential(&hash, sequential).await.unwrap();
            engine
                .set_first_last_pieces(&hash, first_last)
                .await
                .unwrap();
            engine.set_paused(&hash, false).await.unwrap();
            hash
        }
    };

    let hash = add(0, "seq", true, false).await;
    let r = row(&engine, &hash);
    assert!(r.sequential && !r.first_last_pieces);
    let got = sample_third(&engine, &hash).await;
    let count = got.iter().filter(|h| **h).count();
    let last = got.len() - 1;
    assert!(!got[last], "sequential: the last piece is not fetched early");
    let window = 24;
    assert!(
        got[..count.saturating_sub(window)].iter().all(|h| *h),
        "sequential: everything well before the front is here ({count} of {})",
        got.len()
    );
    assert!(
        got[(count + window).min(last)..].iter().all(|h| !*h),
        "sequential: nothing far ahead of the front ({count} of {})",
        got.len()
    );

    // Another torrent of the same shape with the defaults.
    engine.set_paused(&hash, true).await.unwrap();
    let hash = add(1, "default", false, false).await;
    let got = sample_third(&engine, &hash).await;
    assert!(got[0] && got[last], "rqbit's own order takes both ends early");

    engine.set_paused(&hash, true).await.unwrap();
    let hash = add(2, "first-last", true, true).await;
    let r = row(&engine, &hash);
    assert!(r.sequential && r.first_last_pieces);
    let got = sample_third(&engine, &hash).await;
    assert!(
        got[last] && got[last - 1] && got[last - 2],
        "first and last pieces first: 1 % of the pieces at each end, at least one"
    );

    // Kept across a restart, and only for downloads.
    engine.shutdown().await;
    let engine = start(&cfg).await;
    let r = row(&engine, &hash);
    assert!(r.sequential && r.first_last_pieces);
    let air = make_single(tmp.path(), 5, &tracker).await;
    engine.add(&air.torrent_file, tmp.path()).await.unwrap();
    let err = engine.set_sequential(&air.hash, true).await.unwrap_err();
    assert!(format!("{err:#}").contains("Air"), "{err:#}");
    assert!(!row(&engine, &air.hash).sequential);
    engine.shutdown().await;
    for source in sources {
        source.stop().await;
    }
}

#[cfg(target_os = "macos")]
fn is_sparse(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).unwrap();
    meta.blocks() * 512 < meta.len()
}

#[cfg(windows)]
fn is_sparse(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    std::fs::metadata(path).unwrap().file_attributes() & 0x200 != 0
}

/// With preallocation a wanted file has its full size, not sparse, as soon as the download is
/// checked; a skipped file stays empty. Without it the files are sparse.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn preallocation_reserves_wanted_files_only() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let release = make_release(tmp.path(), &tracker.url()).await;
    let torrent = write_torrent(tmp.path(), &release);
    let cfg = test_config(tmp.path());
    let engine = start(&cfg).await;
    engine
        .set_disk_options(true, None, false)
        .await
        .unwrap();
    assert!(engine.snapshot().settings.preallocate);

    // Nobody seeds it: the files only get what the engine gives them.
    let preview = engine
        .preview(Source::File(torrent.clone()), None)
        .await
        .unwrap();
    let index = |name: &str| {
        preview
            .files
            .iter()
            .find(|f| f.path.last().map(String::as_str) == Some(name))
            .unwrap()
            .index
    };
    let (a, b) = (index("a.bin"), index("b.bin"));
    let hash = engine
        .add_request(bolttorrent_core::AddRequest {
            only_files: Some(vec![a, b]),
            ..intake(Source::File(torrent.clone()), tmp.path().join("pre"))
        })
        .await
        .unwrap();
    wait_until("checked", 20, || {
        row(&engine, &hash).state == SeedState::Downloading
    })
    .await;
    let dir = tmp.path().join("pre").join("Release.2026");
    wait_until("the wanted files have their size", 10, || {
        std::fs::metadata(dir.join("a.bin")).is_ok_and(|m| m.len() == 700_000)
            && std::fs::metadata(dir.join("sub").join("b.bin")).is_ok_and(|m| m.len() == 1_300_000)
    })
    .await;
    assert!(!is_sparse(&dir.join("a.bin")), "preallocated, not sparse");
    assert!(!is_sparse(&dir.join("sub").join("b.bin")));
    assert_eq!(
        std::fs::metadata(dir.join("notes.txt")).map_or(0, |m| m.len()),
        0,
        "a skipped file is not preallocated"
    );

    engine
        .set_disk_options(false, None, false)
        .await
        .unwrap();
    let hash2 = engine
        .add_request(intake(Source::File(torrent), tmp.path().join("sparse")))
        .await;
    // The same torrent is in the list already: use a copy of the release under another name.
    assert!(hash2.is_err());
    let other = make_single(tmp.path(), 9, &tracker).await;
    let hash2 = engine
        .add_request(intake(
            Source::File(other.torrent_file.clone()),
            tmp.path().join("sparse"),
        ))
        .await
        .unwrap();
    wait_until("checked", 20, || {
        row(&engine, &hash2).state == SeedState::Downloading
    })
    .await;
    let file = tmp.path().join("sparse").join("payload-9.bin");
    wait_until("the file has its size", 10, || {
        std::fs::metadata(&file).is_ok_and(|m| m.len() == other.len)
    })
    .await;
    assert!(is_sparse(&file), "without preallocation the file is sparse");
    engine.shutdown().await;
}

/// A download kept in the folder for incomplete downloads, its file named `.!qB`, survives a
/// restart in that state, then moves to its own folder under its real name when finished, and
/// is found there after another restart. The incomplete folder never writes over Air's files.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incomplete_folder_and_qb_ending_across_restarts() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let torrent = make_many_pieces(tmp.path(), &tracker).await;
    let source = serve(&torrent, &tracker).await;
    let cfg = test_config(tmp.path());
    let engine = start(&cfg).await;
    let incomplete = tmp.path().join("incomplete");
    engine
        .set_disk_options(false, Some(incomplete.clone()), true)
        .await
        .unwrap();
    let done = tmp.path().join("done");
    let hash = engine
        .add_request(bolttorrent_core::AddRequest {
            start_paused: true,
            ..intake(Source::File(torrent.torrent_file.clone()), done.clone())
        })
        .await
        .unwrap();
    let r = row(&engine, &hash);
    assert_eq!(r.folder, incomplete);
    assert_eq!(r.final_folder.as_deref(), Some(done.as_path()));
    engine
        .set_torrent_limits(&hash, None, Some(256), None)
        .await
        .unwrap();
    engine.set_paused(&hash, false).await.unwrap();
    let marked = incomplete.join("pieces.bin.!qB");
    wait_until("some pieces", 20, || row(&engine, &hash).progress_bytes > 0).await;
    assert!(marked.exists(), "an unfinished file is named .!qB");
    assert!(!incomplete.join("pieces.bin").exists());
    assert!(!done.join("pieces.bin").exists());

    engine.shutdown().await;
    assert!(marked.exists(), "still .!qB after the engine stopped");
    let engine = start(&cfg).await;
    engine.set_paused(&hash, false).await.ok();
    wait_until("resumed with its pieces", 20, || {
        let r = row(&engine, &hash);
        r.state == SeedState::Downloading && r.progress_bytes > 0
    })
    .await;
    assert!(marked.exists(), "found again under its .!qB name");

    engine
        .set_torrent_limits(&hash, None, None, None)
        .await
        .unwrap();
    let real = done.join("pieces.bin");
    wait_until("finished and moved to its own folder", 40, || {
        let r = row(&engine, &hash);
        r.finished && r.folder == done && real.exists()
    })
    .await;
    assert!(!marked.exists() && !incomplete.join("pieces.bin").exists());
    assert!(!done.join("pieces.bin.!qB").exists());
    assert_eq!(
        std::fs::read(&real).unwrap(),
        std::fs::read(&torrent.source_file).unwrap()
    );
    assert_eq!(row(&engine, &hash).final_folder, None);

    engine.shutdown().await;
    let engine = start(&cfg).await;
    wait_until("seeding from its own folder after a restart", 20, || {
        row(&engine, &hash).state == SeedState::Seeding
    })
    .await;
    assert!(real.exists() && !marked.exists());

    // Air seeds files in `tmp`: as the folder for incomplete downloads it is refused per file.
    let air = make_single(tmp.path(), 6, &tracker).await;
    engine.add(&air.torrent_file, tmp.path()).await.unwrap();
    engine
        .set_disk_options(false, Some(tmp.path().to_owned()), true)
        .await
        .unwrap();
    let err = engine
        .add_request(intake(
            Source::File(air.torrent_file.clone()),
            tmp.path().join("elsewhere"),
        ))
        .await
        .unwrap_err();
    assert!(format!("{err:#}").contains("seeded in Air"), "{err:#}");
    engine.shutdown().await;
    source.stop().await;
}

fn file_path(engine: &Engine, hash: &str, index: usize) -> Vec<String> {
    engine
        .files(hash)
        .unwrap()
        .into_iter()
        .find(|f| f.index == index)
        .unwrap()
        .path
}

/// A file and a folder renamed inside a finished download: on disk, in the file list, for
/// the player's stream, across a recheck, a restart and a move. Bad names and clashes are
/// refused; Air's files are never renamed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn renamed_files_and_folders_survive_recheck_restart_and_move() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let release = make_release(tmp.path(), &tracker.url()).await;
    let torrent = write_torrent(tmp.path(), &release);
    let source = serve_release(&release, &tracker).await;
    let cfg = test_config(tmp.path());
    let engine = start(&cfg).await;
    let hash = engine
        .add_request(intake(Source::File(torrent), tmp.path().join("dl")))
        .await
        .unwrap();
    wait_until("downloaded", 30, || row(&engine, &hash).finished).await;
    let dir = tmp.path().join("dl").join("Release.2026");
    let index = |name: &str| {
        engine
            .files(&hash)
            .unwrap()
            .iter()
            .find(|f| f.path.last().map(String::as_str) == Some(name))
            .unwrap()
            .index
    };
    let (a, b) = (index("a.bin"), index("b.bin"));
    let data_of = |rel: &str| {
        release
            .files
            .iter()
            .find(|(p, _)| p == Path::new(rel))
            .unwrap()
            .1
            .clone()
    };

    let err = |e: anyhow::Error| format!("{e:#}");
    for bad in ["bad|name", if cfg!(windows) { "CON" } else { ".." }, "trailing.", ""] {
        let e = engine
            .rename_path(&hash, vec!["a.bin".into()], bad.into())
            .await
            .unwrap_err();
        assert!(!err(e).is_empty());
    }
    let e = engine
        .rename_path(&hash, vec!["a.bin".into()], "NOTES.TXT".into())
        .await
        .unwrap_err();
    assert!(err(e).contains("already has"));

    engine
        .rename_path(&hash, vec!["a.bin".into()], "Alpha.bin".into())
        .await
        .unwrap();
    engine
        .rename_path(&hash, vec!["sub".into()], "Extras".into())
        .await
        .unwrap();
    let check = |engine: &Engine, root: &Path| {
        assert_eq!(file_path(engine, &hash, a), vec!["Alpha.bin".to_owned()]);
        assert_eq!(
            file_path(engine, &hash, b),
            vec!["Extras".to_owned(), "b.bin".to_owned()]
        );
        assert_eq!(std::fs::read(root.join("Alpha.bin")).unwrap(), data_of("a.bin"));
        assert_eq!(
            std::fs::read(root.join("Extras").join("b.bin")).unwrap(),
            data_of("sub/b.bin")
        );
        assert!(!root.join("a.bin").exists());
        assert!(!root.join("sub").exists(), "the old folder is gone");
    };
    check(&engine, &dir);

    // The player reads the renamed file.
    let (mut stream, len) = engine.stream(&hash, a).unwrap();
    assert_eq!(len, 700_000);
    let mut got = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut got))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got, data_of("a.bin"));
    drop(stream);

    // A recheck finds every piece under the new names: nothing is fetched again.
    wait_until("the download counted", 10, || {
        row(&engine, &hash).downloaded_bytes >= 2_004_000
    })
    .await;
    let downloaded = row(&engine, &hash).downloaded_bytes;
    engine.recheck(&hash).await.unwrap();
    wait_until("checked again and complete", 30, || {
        let r = row(&engine, &hash);
        r.finished && r.state == SeedState::Seeding
    })
    .await;
    assert_eq!(row(&engine, &hash).downloaded_bytes, downloaded);
    check(&engine, &dir);

    // After a restart too.
    engine.shutdown().await;
    let engine = start(&cfg).await;
    wait_until("seeding after the restart", 30, || {
        row(&engine, &hash).state == SeedState::Seeding
    })
    .await;
    check(&engine, &dir);

    // Renamed back to its own name: nothing left to remember for it.
    engine
        .rename_path(&hash, vec!["Alpha.bin".into()], "a.bin".into())
        .await
        .unwrap();
    assert!(dir.join("a.bin").exists());
    engine
        .rename_path(&hash, vec!["a.bin".into()], "Alpha.bin".into())
        .await
        .unwrap();

    // A move carries the renamed files.
    let moved: PathBuf = tmp.path().join("moved");
    engine.move_storage(&hash, moved.clone()).await.unwrap();
    let moved_dir = moved.join("Release.2026");
    check(&engine, &moved_dir);
    wait_until("seeding after the move", 30, || {
        row(&engine, &hash).state == SeedState::Seeding
    })
    .await;

    // Air's files are never renamed.
    let air = make_single(tmp.path(), 7, &tracker).await;
    engine.add(&air.torrent_file, tmp.path()).await.unwrap();
    let e = engine
        .rename_path(&air.hash, vec!["payload-7.bin".into()], "x.bin".into())
        .await
        .unwrap_err();
    assert!(err(e).contains("Air"));
    assert!(air.source_file.exists());
    assert_eq!(row(&engine, &air.hash).kind, Kind::Air);
    engine.shutdown().await;
    source.stop().await;
}
