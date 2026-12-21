//! What a download does to the disk: how much room its files take, when they are open, what
//! happens to files deleted by hand. Everything runs on the loopback.

mod common;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use bolttorrent_core::{AddRequest, Config, Engine, EngineOptions, EventKind, SeedState, Source};
use common::*;
use librqbit::{
    AddTorrent, AddTorrentOptions, CreateTorrentOptions, Session, create_torrent,
    spawn_utils::BlockingSpawner,
};

/// A torrent of several files and the folder that holds its own folder.
struct Multi {
    /// The folder to seed it from.
    parent: PathBuf,
    name: String,
    torrent: PathBuf,
    hash: String,
}

async fn make_multi(
    root: &Path,
    name: &str,
    files: &[(&str, usize)],
    piece: u32,
    tracker: &FakeTracker,
) -> Multi {
    let parent = root.join("originals");
    let dir = parent.join(name);
    for (i, (rel, len)) in files.iter().enumerate() {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, noise(i as u64 + 100, *len)).unwrap();
    }
    let created = create_torrent(
        &dir,
        CreateTorrentOptions {
            trackers: vec![tracker.url()],
            piece_length: Some(piece),
            ..Default::default()
        },
        &BlockingSpawner::new(2),
    )
    .await
    .unwrap();
    let torrent = root.join(format!("{name}.torrent"));
    std::fs::write(&torrent, created.as_bytes().unwrap()).unwrap();
    Multi {
        parent,
        name: name.to_owned(),
        torrent,
        hash: created.as_info().info_hash.as_string(),
    }
}

async fn serve_multi(t: &Multi, tracker: &FakeTracker) -> Arc<Session> {
    let session = Session::new_with_opts(t.parent.clone(), local_peer_options())
        .await
        .unwrap();
    let handle = session
        .add_torrent(
            AddTorrent::from_bytes(std::fs::read(&t.torrent).unwrap()),
            Some(AddTorrentOptions {
                overwrite: true,
                output_folder: Some(t.parent.join(&t.name).to_str().unwrap().to_owned()),
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), handle.wait_until_completed())
        .await
        .unwrap()
        .unwrap();
    tracker.set_peer(&t.hash, session.listen_addr().unwrap().port());
    session
}

fn engine(cfg: &Config) -> Engine {
    Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, false),
        tokio::runtime::Handle::current(),
    )
    .unwrap()
}

async fn started(cfg: &Config) -> Engine {
    let engine = engine(cfg);
    wait_until("Intake is up", 20, || {
        matches!(
            engine.snapshot().intake_link,
            bolttorrent_core::IntakeLink::Up { .. }
        )
    })
    .await;
    engine
}

/// The room a file takes on its drive.
#[cfg(windows)]
fn allocated(path: &Path) -> u64 {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetCompressedFileSizeW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut high = 0;
    // SAFETY: the path ends with a 0 and `high` is writable.
    let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &mut high) };
    assert_ne!(low, u32::MAX, "{}", std::io::Error::last_os_error());
    (u64::from(high) << 32) | u64::from(low)
}

#[cfg(target_os = "macos")]
fn allocated(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).unwrap().blocks() * 512
}

/// Opens the file as a program does that lets others read it meanwhile (`share` 1) or nobody
/// at all (0). Windows refuses while somebody holds it open in a way that does not fit.
#[cfg(windows)]
fn opens_with_share(path: &Path, share: u32) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(share)
        .open(path)
        .is_ok()
}

/// A skipped file that shares a piece with a chosen one takes the room of that piece, not its
/// whole length; chosen later, it has its length on disk and still takes no more room until
/// its pieces come.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_skipped_file_takes_almost_no_room() {
    init_logs();
    const MIB: u64 = 1024 * 1024;
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    // The shared piece is at the end of the skipped file.
    let t = make_multi(
        tmp.path(),
        "Pack",
        &[("a.bin", 64 * MIB as usize - 1000), ("b.bin", 100_000)],
        256 * 1024,
        &tracker,
    )
    .await;
    let source = serve_multi(&t, &tracker).await;
    let cfg = test_config(tmp.path());
    let engine = started(&cfg).await;
    let dl = tmp.path().join("dl");
    let hash = engine
        .add_request(AddRequest {
            only_files: Some(vec![1]),
            ..intake(Source::File(t.torrent.clone()), dl.clone())
        })
        .await
        .unwrap();
    wait_until("downloaded", 30, || row(&engine, &hash).finished).await;
    let skipped = dl.join("Pack").join("a.bin");
    assert_eq!(
        std::fs::read(dl.join("Pack").join("b.bin")).unwrap(),
        std::fs::read(t.parent.join("Pack").join("b.bin")).unwrap()
    );
    let room = allocated(&skipped);
    assert!(room < 4 * MIB, "the skipped file takes {room} bytes");

    source.stop().await;
    engine.set_only_files(&hash, vec![0, 1]).await.unwrap();
    assert_eq!(
        std::fs::metadata(&skipped).unwrap().len(),
        64 * MIB - 1000,
        "a file chosen later has its length"
    );
    let room = allocated(&skipped);
    assert!(room < 4 * MIB, "the chosen file takes {room} bytes already");

    let source = serve_multi(&t, &tracker).await;
    wait_until("running again", 20, || engine.reannounce(&hash).is_ok()).await;
    wait_until("the second file is downloaded", 60, || {
        row(&engine, &hash).finished
    })
    .await;
    assert_eq!(
        std::fs::read(&skipped).unwrap(),
        std::fs::read(t.parent.join("Pack").join("a.bin")).unwrap()
    );
    engine.shutdown().await;
    source.stop().await;
}

/// Files nobody chose and that share no piece are not created at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_skipped_file_with_no_piece_is_not_created() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let t = make_multi(
        tmp.path(),
        "Pack",
        &[("a.bin", 128 * 1024), ("b.bin", 300_000), ("sub/empty.txt", 0)],
        64 * 1024,
        &tracker,
    )
    .await;
    let source = serve_multi(&t, &tracker).await;
    let cfg = test_config(tmp.path());
    let engine = started(&cfg).await;
    let dl = tmp.path().join("dl");
    let hash = engine
        .add_request(AddRequest {
            only_files: Some(vec![1, 2]),
            ..intake(Source::File(t.torrent.clone()), dl.clone())
        })
        .await
        .unwrap();
    wait_until("downloaded", 30, || row(&engine, &hash).finished).await;
    let dir = dl.join("Pack");
    assert!(dir.join("b.bin").is_file());
    assert!(dir.join("sub/empty.txt").is_file(), "an empty chosen file");
    assert!(!dir.join("a.bin").exists());
    engine.shutdown().await;
    source.stop().await;
}

/// A finished file is not held open for writing, so other programs can run or mount it, and a
/// paused one is not open at all. A recheck that finds a damaged piece still repairs it.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finished_files_are_free_for_other_programs() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let tor = make_single(tmp.path(), 1, &tracker).await;
    let source = serve(&tor, &tracker).await;
    let cfg = test_config(tmp.path());
    let engine = started(&cfg).await;
    let dl = tmp.path().join("dl");
    let hash = engine
        .add_request(intake(Source::File(tor.torrent_file.clone()), dl.clone()))
        .await
        .unwrap();
    wait_until("downloaded", 30, || row(&engine, &hash).finished).await;
    let file = dl.join(tor.source_file.file_name().unwrap());
    wait_until("a finished file opens for another program", 10, || {
        opens_with_share(&file, 1)
    })
    .await;
    // Read by a peer, it stays free.
    fetch(&engine, &tor, tmp.path().join("peer")).await;
    assert!(opens_with_share(&file, 1));

    engine.set_paused(&hash, true).await.unwrap();
    wait_until("a paused download holds no file", 10, || {
        opens_with_share(&file, 0)
    })
    .await;

    let mut bytes = std::fs::read(&file).unwrap();
    bytes[100_000] ^= 0xff;
    std::fs::write(&file, &bytes).unwrap();
    engine.set_paused(&hash, false).await.unwrap();
    engine.recheck(&hash).await.unwrap();
    let good = std::fs::read(&tor.source_file).unwrap();
    wait_until("the damaged piece is downloaded again", 30, || {
        row(&engine, &hash).state == SeedState::Seeding && std::fs::read(&file).unwrap() == good
    })
    .await;
    engine.shutdown().await;
    source.stop().await;
}

/// A finished download whose files were deleted or moved by hand while BoltTorrent was closed
/// says so and leaves the disk alone. Only a check the user asks for downloads them again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn finished_files_deleted_by_hand_are_not_downloaded_again() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let (a, b) = (
        make_single(tmp.path(), 1, &tracker).await,
        make_single(tmp.path(), 2, &tracker).await,
    );
    let sources = [serve(&a, &tracker).await, serve(&b, &tracker).await];
    let cfg = test_config(tmp.path());
    let engine = started(&cfg).await;
    let dl = tmp.path().join("dl");
    for t in [&a, &b] {
        engine
            .add_request(intake(Source::File(t.torrent_file.clone()), dl.clone()))
            .await
            .unwrap();
        wait_until("downloaded", 30, || row(&engine, &t.hash).finished).await;
    }
    engine.set_paused(&b.hash, true).await.unwrap();
    engine.shutdown().await;
    drop(engine);
    let files = [&a, &b].map(|t| dl.join(t.source_file.file_name().unwrap()));
    for f in &files {
        std::fs::remove_file(f).unwrap();
    }

    let engine = started(&cfg).await;
    let before = row(&engine, &a.hash).downloaded_bytes;
    for t in [&a, &b] {
        wait_until("the missing files are reported", 20, || {
            row(&engine, &t.hash).state == SeedState::Error
        })
        .await;
        let error = row(&engine, &t.hash).error.unwrap();
        assert!(error.contains("The files are not in"), "{error}");
    }
    engine.set_paused(&b.hash, false).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    for f in &files {
        assert!(!f.exists(), "{} came back by itself", f.display());
    }
    assert_eq!(row(&engine, &a.hash).downloaded_bytes, before);
    assert!(row(&engine, &a.hash).finished_unix.is_some());

    engine.recheck(&a.hash).await.unwrap();
    wait_until("downloaded once more after a check", 30, || {
        files[0].exists() && row(&engine, &a.hash).state == SeedState::Seeding
    })
    .await;
    assert_eq!(
        std::fs::read(&files[0]).unwrap(),
        std::fs::read(&a.source_file).unwrap()
    );

    // Deleted while it runs: found when the download is resumed.
    engine.set_paused(&a.hash, true).await.unwrap();
    std::fs::remove_file(&files[0]).unwrap();
    engine.set_paused(&a.hash, false).await.unwrap();
    wait_until("found on resume", 10, || {
        row(&engine, &a.hash).state == SeedState::Error
    })
    .await;
    assert!(!files[0].exists());
    engine.shutdown().await;
    for s in sources {
        s.stop().await;
    }
}

/// Names that Windows refuses are changed as qBittorrent does, for a download; Air refuses
/// such a torrent, because it seeds files under the names the torrent has.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_with_names_windows_refuses_downloads() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let t = make_multi(
        tmp.path(),
        "Show_ S01",
        &[("What_.bin", 200_000), ("Who_.bin", 100_000)],
        64 * 1024,
        &tracker,
    )
    .await;
    // The same lengths, so only the names in the .torrent change (and its hash).
    let text = std::fs::read(&t.torrent).unwrap();
    let swap = |bytes: Vec<u8>, from: &[u8], to: &[u8]| {
        let at = bytes.windows(from.len()).position(|w| w == from).unwrap();
        let mut out = bytes;
        out[at..at + to.len()].copy_from_slice(to);
        out
    };
    let text = swap(text, b"What_.bin", b"What?.bin");
    let text = swap(text, b"Show_ S01", b"Show: S01");
    let torrent = tmp.path().join("odd.torrent");
    std::fs::write(&torrent, &text).unwrap();
    let cfg = test_config(tmp.path());
    let engine = started(&cfg).await;
    let hash = engine
        .add_request(intake(Source::File(torrent.clone()), t.parent.clone()))
        .await
        .unwrap();
    // The files are there already, under the names qBittorrent gives them.
    wait_until("found and checked", 30, || row(&engine, &hash).finished).await;
    let files = engine.files(&hash).unwrap();
    assert_eq!(files[0].path, ["What_.bin"]);
    engine
        .rename_path(&hash, vec!["What_.bin".into()], "Why.bin".into())
        .await
        .unwrap();
    assert!(t.parent.join("Show_ S01").join("Why.bin").is_file());
    engine.remove(&hash, false).await.unwrap();
    let refused = engine.add(&torrent, &t.parent).await.unwrap_err();
    assert!(format!("{refused:#}").contains("Unsafe Windows name"), "{refused:#}");
    engine.shutdown().await;
}

/// A finished download that could not go to the folder for finished ones goes there after a
/// restart, when nothing is in the way any more. "Download complete" is said once, also for a
/// download that finished between two looks of the engine.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_move_of_a_finished_download_is_made_after_a_restart() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let t = make_single(tmp.path(), 1, &tracker).await;
    let source = serve(&t, &tracker).await;
    let name = t.source_file.file_name().unwrap();
    let done = tmp.path().join("done");
    std::fs::create_dir_all(&done).unwrap();
    std::fs::write(done.join(name), b"in the way").unwrap();
    let cfg = test_config(tmp.path());
    let engine = started(&cfg).await;
    engine
        .set_engine_options(EngineOptions {
            move_completed_to: Some(done.clone()),
            ..Default::default()
        })
        .await
        .unwrap();
    let dl = tmp.path().join("dl");
    let hash = engine
        .add_request(intake(Source::File(t.torrent_file.clone()), dl.clone()))
        .await
        .unwrap();
    let said = |engine: &Engine, kind: EventKind| {
        engine.events().iter().filter(|e| e.kind == kind).count()
    };
    wait_until("finished, not moved, and told", 30, || {
        said(&engine, EventKind::DownloadDone) == 1 && said(&engine, EventKind::TorrentError) == 1
    })
    .await;
    assert_eq!(row(&engine, &hash).folder, dl);
    engine.shutdown().await;
    drop(engine);
    // The session keeps which pieces are there and nothing else: a list of its own, written
    // again at each torrent, made the start of a long list slow.
    let mut dirs = vec![cfg.data_dir()];
    let mut pieces = 0;
    while let Some(dir) = dirs.pop() {
        for path in std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()) {
            pieces += usize::from(path.extension().is_some_and(|e| e == "bitv"));
            assert_ne!(path.file_name().unwrap(), "session.json");
            if path.is_dir() {
                dirs.push(path);
            }
        }
    }
    assert_eq!(pieces, 1);

    std::fs::remove_file(done.join(name)).unwrap();
    let engine = started(&cfg).await;
    wait_until("moved after the restart", 30, || {
        let r = row(&engine, &hash);
        r.folder == done && r.state == SeedState::Seeding
    })
    .await;
    assert!(done.join(name).is_file() && !dl.join(name).exists());
    assert_eq!(said(&engine, EventKind::DownloadDone), 1);
    engine.shutdown().await;
    source.stop().await;
}
