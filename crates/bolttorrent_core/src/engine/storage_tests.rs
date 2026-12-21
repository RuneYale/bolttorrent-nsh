//! Engine commands with an isolated store, no sessions, network or real downloads.
use super::*;
use crate::share::{LimitChoice, SeedLimits, ShareAction};
use std::fs;

pub(super) fn offline(root: &Path) -> Engine {
    let config = Config {
        data_dir: Some(root.join("state")),
        ..Config::default()
    };
    let probe = Arc::new(crate::SystemProbe::new(config.interface.clone()));
    Engine::start_offline(config, probe, tokio::runtime::Handle::current()).unwrap()
}

async fn download(engine: &Engine, root: &Path, name: &str, id: u8) -> anyhow::Result<String> {
    let mut bytes = format!(
        "d4:infod6:lengthi4e4:name{}:{}12:piece lengthi16384e6:pieces20:",
        name.len(),
        name
    )
    .into_bytes();
    bytes.extend([id; 20]);
    bytes.extend(b"ee");
    let torrent = root.join(format!("{id}.torrent"));
    fs::write(&torrent, bytes)?;
    let folder = root.join("in");
    fs::create_dir_all(&folder)?;
    engine
        .add_request(AddRequest {
            source: Source::File(torrent),
            kind: Kind::Intake,
            folder,
            only_files: None,
            start_paused: false,
            ratio_limit: None,
            opts: Default::default(),
        })
        .await
}

pub(super) async fn setup() -> (tempfile::TempDir, Engine, String) {
    let dir = tempfile::tempdir().unwrap();
    let engine = offline(dir.path());
    let hash = download(&engine, dir.path(), "file", 1).await.unwrap();
    (dir, engine, hash)
}

#[tokio::test]
async fn move_refuses_an_existing_partial_even_for_a_finished_file() {
    let (dir, engine, hash) = setup().await;
    let root = dir.path();
    let target = root.join("out");
    fs::create_dir(&target).unwrap();
    fs::write(root.join("in/file"), b"done").unwrap();
    fs::write(target.join("file.!qB"), b"other").unwrap();
    assert!(engine.move_storage(&hash, target.clone()).await.is_err());
    assert_eq!(fs::read(root.join("in/file")).unwrap(), b"done");
    assert_eq!(fs::read(target.join("file.!qB")).unwrap(), b"other");
    assert_eq!(engine.shared.seed(&hash).unwrap().folder, root.join("in"));
}

#[tokio::test]
async fn completed_download_with_missing_source_keeps_its_folder() {
    let (dir, engine, hash) = setup().await;
    engine
        .shared
        .store
        .lock()
        .find_mut(&hash)
        .unwrap()
        .finished_unix = Some(2);
    assert!(
        engine
            .move_storage(&hash, dir.path().join("out"))
            .await
            .is_err()
    );
    assert_eq!(
        engine.shared.seed(&hash).unwrap().folder,
        dir.path().join("in")
    );
    assert!(engine.shared.moving.lock().is_empty());
}

#[tokio::test]
async fn move_never_carries_a_directory_in_place_of_a_file() {
    let (dir, engine, hash) = setup().await;
    let root = dir.path();
    fs::create_dir(root.join("in/file")).unwrap();
    fs::write(root.join("in/file/other"), b"keep").unwrap();
    assert!(engine.move_storage(&hash, root.join("out")).await.is_err());
    assert_eq!(fs::read(root.join("in/file/other")).unwrap(), b"keep");
}

#[tokio::test]
async fn downloads_cannot_claim_another_tasks_names_before_files_are_created() {
    let (dir, engine, _) = setup().await;
    let root = dir.path();
    assert!(download(&engine, root, "file", 2).await.is_err());
    assert!(download(&engine, root, "file.!qB", 3).await.is_err());
    let other = download(&engine, root, "other", 4).await.unwrap();
    assert!(
        engine
            .rename_path(&other, vec!["other".into()], "file".into())
            .await
            .is_err()
    );
}

/// A download may go into a folder that is a junction, and a torrent's own folder may be one.
/// A link further inside is still refused: the files would end up elsewhere.
#[cfg(windows)]
#[test]
fn the_chosen_folder_may_be_a_junction_but_not_one_inside() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    fs::create_dir_all(&real).unwrap();
    let junction = |at: &Path| {
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(at)
            .arg(&real)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(made.success());
    };
    let chosen = dir.path().join("chosen");
    junction(&chosen);
    let mut bytes = b"d4:infod5:filesld6:lengthi1e4:pathl3:sub1:aeee4:name1:n12:piece lengthi16384e6:pieces20:".to_vec();
    bytes.extend([0; 20]);
    bytes.extend(b"ee");
    let meta = Metainfo::parse(&bytes).unwrap();
    check_output_paths(&chosen, &meta).unwrap();
    assert_eq!(
        path_key(&chosen.join("sub/a")).unwrap(),
        path_key(&real.join("sub/a")).unwrap(),
        "whose files are there is compared by where the link leads"
    );
    let plain = dir.path().join("plain");
    fs::create_dir(&plain).unwrap();
    junction(&plain.join("sub"));
    assert!(check_output_paths(&plain, &meta).is_err());
    fs::write(dir.path().join("file"), b"x").unwrap();
    assert!(check_output_paths(&dir.path().join("file"), &meta).is_err());
}

/// One damaged .torrent of Air's must not stop every download: only its own folder is closed.
#[tokio::test]
async fn a_damaged_torrent_in_air_closes_only_its_folder() {
    let (dir, engine, hash) = setup().await;
    let sh = &engine.shared;
    let meta = sh.metainfo(&hash).unwrap();
    let air = dir.path().join("air");
    let torrent = dir.path().join("air.torrent");
    fs::write(&torrent, [0; 64]).unwrap();
    sh.store.lock().seeds.push(Seed {
        info_hash: "cd".repeat(20),
        name: "Original".into(),
        folder: air.clone(),
        torrent_file: torrent,
        kind: Kind::Air,
        ..Seed::default()
    });
    sh.check_download_paths(&dir.path().join("in"), &meta).unwrap();
    for folder in [air.clone(), air.join("inside")] {
        let error = format!("{:#}", sh.check_download_paths(&folder, &meta).unwrap_err());
        assert!(error.contains("being seeded in Air (Original)"), "{error}");
    }
    // The answer kept while a session starts is the same, and goes with the guard.
    let kept = sh.remember_air_files();
    assert!(sh.check_download_paths(&air, &meta).is_err());
    sh.store.lock().seeds.pop();
    assert!(sh.check_download_paths(&air, &meta).is_err());
    drop(kept);
    sh.check_download_paths(&air, &meta).unwrap();
}

#[tokio::test]
async fn removing_with_files_refuses_ambiguous_names() {
    let (dir, engine, hash) = setup().await;
    let root = dir.path();
    fs::write(root.join("in/file"), b"keep").unwrap();
    fs::write(root.join("in/file.!qB"), b"part").unwrap();
    assert!(engine.remove(&hash, true).await.is_err());
    assert_eq!(fs::read(root.join("in/file")).unwrap(), b"keep");
    assert_eq!(fs::read(root.join("in/file.!qB")).unwrap(), b"part");
    engine.remove(&hash, false).await.unwrap();
}

/// Deleting can take long, and Windows can ask a question: the engine's lock is free by then
/// (the adapter is checked under it), and the files stay reserved.
#[tokio::test]
async fn files_are_deleted_without_holding_the_engine() {
    let (dir, engine, hash) = setup().await;
    let sh = &engine.shared;
    let file = dir.path().join("in/file");
    fs::write(&file, b"data").unwrap();
    let deletion = {
        let _guard = sh.op_lock.lock().await;
        sh.remove_locked(&hash, true, true).await.unwrap()
    };
    assert!(sh.seed(&hash).is_err());
    assert!(file.exists(), "left for after the lock");
    let (folder, meta) = sh.deleting.lock().get(&hash).cloned().unwrap();
    let taken = sh.check_download_paths(&folder, &meta).unwrap_err();
    assert!(format!("{taken:#}").contains("still being deleted"), "{taken:#}");
    sh.delete_content(deletion).await.unwrap();
    assert!(!file.exists());
    assert!(sh.check_download_paths(&folder, &meta).is_ok());
}

/// The torrent is off the list when its files are deleted: what stays is said as it is, also
/// in the journal, and the other files still go.
#[cfg(windows)]
#[tokio::test]
async fn files_that_cannot_be_deleted_are_told() {
    use std::os::windows::fs::OpenOptionsExt;
    let (dir, engine, hash) = setup().await;
    let file = dir.path().join("in").join("file");
    fs::write(&file, b"data").unwrap();
    let held = fs::OpenOptions::new().read(true).share_mode(1).open(&file).unwrap();
    let error = format!("{:#}", engine.remove(&hash, true).await.unwrap_err());
    assert!(
        error.starts_with("Removed from the list, but 1 of 1 files could not be deleted"),
        "{error}"
    );
    assert!(error.contains("os error 32") && error.contains(file.to_str().unwrap()), "{error}");
    assert!(engine.shared.seed(&hash).is_err());
    assert!(engine.events().iter().any(|e| e.text == error));
    drop(held);

    let files = [file.clone(), dir.path().join("in/other")];
    for f in &files {
        fs::write(f, b"data").unwrap();
    }
    let held = fs::OpenOptions::new().read(true).share_mode(1).open(&file).unwrap();
    let kept = crate::adding::delete(&files);
    assert_eq!(kept.len(), 1);
    assert!(!files[1].exists());
    drop(held);
}

/// Many at once: the files go after the list is saved and without the lock, and the report
/// tells a torrent that is gone while a file of it stayed from one that could not be removed.
#[cfg(windows)]
#[tokio::test]
async fn many_removed_with_files_say_which_files_stayed() {
    use std::os::windows::fs::OpenOptionsExt;
    let (dir, engine, hash) = setup().await;
    let root = dir.path();
    let sh = &engine.shared;
    let other = download(&engine, root, "other", 2).await.unwrap();
    let moving = download(&engine, root, "moving", 3).await.unwrap();
    for name in ["file", "other", "moving"] {
        fs::write(root.join("in").join(name), b"data").unwrap();
    }
    sh.moving.lock().insert(moving.clone(), root.join("out"));
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(root.join("in/file"))
        .unwrap();

    let hashes = vec![hash.clone(), other.clone(), moving.clone()];
    let (batch, deletions) = sh.take_off(hashes, true, false).await.unwrap();
    assert!(sh.op_lock.try_lock().is_ok());
    assert_eq!(batch.done.len(), 2);
    assert_eq!(deletions.len(), 2);
    assert_eq!(batch.failed[0].0, moving);
    assert!(root.join("in/other").exists(), "left for after the lock");
    assert_eq!(sh.deleting.lock().len(), 2);
    for deletion in deletions {
        let gone = deletion.seed.info_hash.clone();
        assert_eq!(sh.delete_content(Some(deletion)).await.is_err(), gone == hash);
    }
    assert!(!root.join("in/other").exists() && root.join("in/moving").exists());
    assert!(sh.deleting.lock().is_empty());
    drop(held);

    // The same through the command.
    let again = download(&engine, root, "file", 1).await.unwrap();
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(root.join("in/file"))
        .unwrap();
    let batch = engine.remove_many(vec![again.clone()], true, false).await.unwrap();
    assert_eq!(batch.done, std::slice::from_ref(&again));
    assert!(batch.failed.is_empty());
    assert!(batch.left[0].1.starts_with("Removed from the list, but 1 of 1"));
    drop(held);
}

/// Without a Recycle Bin nothing is deleted, so the torrent stays in the list with its files.
#[cfg(windows)]
#[tokio::test]
async fn a_drive_without_a_recycle_bin_keeps_the_torrent_in_the_list() {
    let (_dir, engine, hash) = setup().await;
    let drive = ('D'..='Z')
        .rev()
        .map(|l| PathBuf::from(format!("{l}:\\")))
        .find(|root| !root.exists())
        .expect("a free drive letter");
    engine.shared.store.lock().settings.adding.remove_mode = crate::adding::RemoveMode::RecycleBin;
    engine
        .shared
        .edit_seed(&hash, |s| {
            s.folder = drive.join("dl");
            Ok(())
        })
        .unwrap();
    let error = format!("{:#}", engine.remove(&hash, true).await.unwrap_err());
    assert!(error.contains("without a Recycle Bin"), "{error}");
    assert!(engine.shared.seed(&hash).is_ok());
}

#[tokio::test]
async fn changing_the_share_action_cancels_an_already_queued_deletion() {
    let (dir, engine, hash) = setup().await;
    let root = dir.path();
    fs::write(root.join("in/file"), b"keep").unwrap();
    engine
        .shared
        .edit_seed(&hash, |s| {
            s.finished_unix = Some(1);
            Ok(())
        })
        .unwrap();
    let limits = |action| SeedLimits {
        seed_time_mins: LimitChoice::Own(0),
        action: Some(action),
        ..SeedLimits::default()
    };
    engine
        .set_share_limits(&hash, limits(ShareAction::RemoveWithFiles))
        .await
        .unwrap();
    assert_eq!(
        engine.shared.share_watch.lock().removals,
        [(hash.clone(), true)]
    );
    engine
        .set_share_limits(&hash, limits(ShareAction::Stop))
        .await
        .unwrap();
    let (queued, files) = engine.shared.share_watch.lock().removals.pop().unwrap();
    engine.shared.remove_at_limit(&queued, files).await.unwrap();
    assert!(engine.shared.seed(&hash).is_ok());
    assert_eq!(fs::read(root.join("in/file")).unwrap(), b"keep");
    engine
        .set_share_limits(&hash, limits(ShareAction::Remove))
        .await
        .unwrap();
    engine.shared.remove_at_limit(&hash, true).await.unwrap();
    assert!(engine.shared.seed(&hash).is_ok());
    engine.shared.remove_at_limit(&hash, false).await.unwrap();
    assert!(engine.shared.seed(&hash).is_err());
    assert_eq!(fs::read(root.join("in/file")).unwrap(), b"keep");
}

/// "Delete with files" chosen in Settings used to take every download that was already stopped
/// at its limit, at once and without a word.
#[tokio::test]
async fn downloads_already_at_their_limit_are_counted_and_can_be_kept() {
    let (dir, engine, hash) = setup().await;
    let root = dir.path();
    fs::write(root.join("in/file"), b"keep").unwrap();
    let edit = |f: fn(&mut Seed)| {
        engine
            .shared
            .edit_seed(&hash, |s| {
                f(s);
                Ok(())
            })
            .unwrap();
    };
    edit(|s| {
        s.finished_unix = Some(1);
        s.set_pause_reason(Some(PauseReason::Ratio));
        s.seeding_secs = 3600;
        s.set_share_limits(SeedLimits::default());
    });
    let try_ = |action, mins| crate::share::ShareTry {
        share: crate::share::ShareSettings { action, ..Default::default() },
        ratio: None,
        seed_time_mins: mins,
    };
    let with = ShareAction::RemoveWithFiles;
    assert_eq!(engine.would_remove(&try_(with, Some(60))), [(hash.clone(), true)]);
    assert_eq!(engine.would_remove(&try_(ShareAction::Remove, Some(60))), [(hash.clone(), false)]);
    assert_eq!(engine.would_remove(&try_(with, Some(61))), [], "not there yet");
    assert_eq!(engine.would_remove(&try_(ShareAction::Stop, Some(60))), []);
    edit(|s| s.set_pause_reason(Some(PauseReason::Manual)));
    assert_eq!(engine.would_remove(&try_(with, Some(60))), [], "paused by hand");
    edit(|s| s.set_pause_reason(Some(PauseReason::Ratio)));

    engine.keep_at_limit(vec![hash.clone()]).await.unwrap();
    assert_eq!(engine.would_remove(&try_(with, Some(60))), []);
    engine.set_share_settings(try_(with, None).share).await.unwrap();
    let seed = engine.shared.seed(&hash).unwrap();
    assert_eq!(seed.share.action, Some(ShareAction::Stop));
    engine.shared.remove_at_limit(&hash, true).await.unwrap();
    assert!(engine.shared.seed(&hash).is_ok());
}

#[tokio::test]
async fn session_pause_survives_individual_resume_and_force_start() {
    let (_dir, engine, hash) = setup().await;
    engine
        .pause_session(Some(Kind::Intake), true)
        .await
        .unwrap();
    engine.set_paused(&hash, false).await.unwrap();
    assert_eq!(
        engine.shared.seed(&hash).unwrap().pause_reason,
        Some(PauseReason::Session)
    );
    engine.set_forced(&hash, true).await.unwrap();
    assert_eq!(
        engine.shared.seed(&hash).unwrap().pause_reason,
        Some(PauseReason::Session)
    );
    engine
        .pause_session(Some(Kind::Intake), false)
        .await
        .unwrap();
    assert_eq!(engine.shared.seed(&hash).unwrap().pause_reason, None);
}

#[test]
fn both_move_paths_preserve_a_destination_created_after_preflight() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("source");
    let dst = dir.path().join("existing");
    fs::write(&src, b"data").unwrap();
    fs::write(&dst, b"keep").unwrap();
    let mut progress = MoveProgress {
        name: "file",
        total: 4,
        done: 0,
        logged: Instant::now(),
        share: &Default::default(),
    };
    assert!(move_file(&src, &dst, &mut progress, None).is_err());
    assert!(copy_to_volume(&src, &dst, &mut progress, None).is_err());
    assert_eq!(fs::read(&dst).unwrap(), b"keep");
    assert_eq!(fs::read(&src).unwrap(), b"data");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    let new = dir.path().join("new");
    copy_to_volume(&src, &new, &mut progress, None).unwrap();
    assert_eq!(fs::read(new).unwrap(), b"data");
    assert!(!src.exists());
}

/// A copy to another drive keeps the Mark-of-the-Web and the time of the file, and the parts of
/// a sparse file that were never written take no room there either.
#[cfg(windows)]
#[test]
fn a_copy_to_another_drive_keeps_the_mark_and_the_holes() {
    const MIB: u64 = 1024 * 1024;
    let dir = tempfile::tempdir().unwrap();
    let (src, dst) = (dir.path().join("source"), dir.path().join("copy"));
    let file = fs::File::create_new(&src).unwrap();
    librqbit::storage::filesystem::mark_file_sparse(&file);
    file.set_len(64 * MIB).unwrap();
    std::os::windows::fs::FileExt::seek_write(&file, b"data", 40 * MIB + 5).unwrap();
    drop(file);
    crate::behaviour::mark_of_the_web(&src, None).unwrap();
    let original = fs::read(&src).unwrap();
    let time = fs::metadata(&src).unwrap().modified().unwrap();
    let mut progress = MoveProgress {
        name: "file",
        total: 64 * MIB,
        done: 0,
        logged: Instant::now(),
        share: &MoveShare::default(),
    };
    copy_to_volume(&src, &dst, &mut progress, None).unwrap();
    assert!(fs::read(&dst).unwrap() == original);
    assert_eq!(fs::metadata(&dst).unwrap().modified().unwrap(), time);
    assert!(crate::behaviour::read_zone_identifier(&dst).unwrap().contains("ZoneId=3"));
    let room = crate::disk::room_taken(&dst, 64 * MIB);
    assert!(room <= 2 * MIB, "{room}");
}

#[test]
fn rollback_only_returns_the_files_actually_transferred() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("in");
    let dst = dir.path().join("out");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("file.!qB"), b"data").unwrap();
    let files = vec![("file".into(), 4), ("file.!qB".into(), 4)];
    let journal = Journal::begin(dir.path(), "move", &src, &dst, &files).unwrap();
    journal.transfer("file").unwrap();
    fs::write(dst.join("file"), b"keep").unwrap();
    journal.undo("file").unwrap();
    assert_eq!(fs::read(src.join("file.!qB")).unwrap(), b"data");
    assert_eq!(fs::read(dst.join("file")).unwrap(), b"keep");
    assert!(!src.join("file").exists());
}

#[tokio::test]
async fn failed_save_returns_data_and_releases_the_move() {
    let (dir, engine, hash) = setup().await;
    let root = dir.path();
    let src = root.join("in/file.!qB");
    fs::write(&src, b"data").unwrap();
    let list = engine.data_dir().join("seeds.json");
    fs::rename(&list, root.join("original.json")).unwrap();
    fs::create_dir(&list).unwrap();
    assert!(engine.move_storage(&hash, root.join("out")).await.is_err());
    assert_eq!(fs::read(&src).unwrap(), b"data");
    assert!(!root.join("out/file.!qB").exists());
    assert_eq!(engine.shared.seed(&hash).unwrap().folder, root.join("in"));
    assert!(engine.shared.moving.lock().is_empty());
}

#[tokio::test]
async fn a_move_while_disconnected_drops_the_old_layout_before_renaming() {
    let (dir, engine, hash) = setup().await;
    let root = dir.path();
    let seed = engine.shared.seed(&hash).unwrap();
    engine
        .shared
        .disk_layout(&seed, &engine.shared.metainfo(&hash).unwrap());
    fs::write(root.join("in/file.!qB"), b"data").unwrap();
    engine.move_storage(&hash, root.join("out")).await.unwrap();
    fs::write(root.join("in/file.!qB"), b"keep").unwrap();
    engine
        .rename_path(&hash, vec!["file".into()], "renamed".into())
        .await
        .unwrap();
    assert_eq!(fs::read(root.join("out/renamed.!qB")).unwrap(), b"data");
    assert_eq!(fs::read(root.join("in/file.!qB")).unwrap(), b"keep");
    let reopened = offline(root);
    assert_eq!(
        reopened.shared.seed(&hash).unwrap().folder,
        root.join("out")
    );
    assert_eq!(
        reopened.shared.metainfo(&hash).unwrap().files[0].path,
        ["renamed"]
    );
}

#[test]
fn shutdown_waits_for_an_in_flight_move_to_save_its_new_folder() {
    for timed in [false, true] {
        shutdown_during_move(timed);
    }
}

fn shutdown_during_move(timed: bool) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let (dir, engine, hash) = setup().await;
        let root = dir.path();
        fs::write(root.join("in/file"), b"data").unwrap();
        // Occupy the only blocking thread until the move has detached the download.
        let (release, wait) = tokio::sync::oneshot::channel();
        let blocked = tokio::task::spawn_blocking(move || wait.blocking_recv());
        let moved = engine.move_storage(&hash, root.join("out"));
        tokio::task::yield_now().await;
        assert!(engine.shared.moving.lock().contains_key(&hash));
        let state = || engine.snapshot().torrents[0].state.clone();
        assert_eq!(state(), SeedState::Moving { fraction: 0.0 });
        engine.shared.move_shares.lock()[&hash].set(1, 4);
        engine.shared.publish();
        assert_eq!(state(), SeedState::Moving { fraction: 0.25 });
        assert!(engine.moves_running());
        let shutdown = async {
            if timed {
                engine.shutdown_with_timeout(Duration::ZERO).await;
            } else {
                engine.shutdown().await;
            }
        };
        tokio::pin!(shutdown);
        assert!(futures::poll!(&mut shutdown).is_pending());
        release.send(()).unwrap();
        blocked.await.unwrap().unwrap();
        shutdown.await;
        assert!(!engine.moves_running());
        let store = Store::load(engine.data_dir().join("seeds.json")).unwrap();
        assert_eq!(store.find(&hash).unwrap().folder, root.join("out"));
        assert_eq!(fs::read(root.join("out/file")).unwrap(), b"data");
        moved.await.unwrap();
        assert!(engine.shared.move_shares.lock().is_empty());
        engine.shared.publish();
        assert!(!matches!(engine.snapshot().torrents[0].state, SeedState::Moving { .. }));
    });
}

#[tokio::test]
async fn unfinished_download_neither_moves_nor_reports_a_stale_completion() {
    let (dir, engine, hash) = setup().await;
    let root = dir.path();
    fs::write(root.join("in/file"), b"data").unwrap();
    let sh = &engine.shared;
    sh.store.lock().settings.move_completed_to = Some(root.join("out"));
    sh.pending_moves.lock().push_back(PendingMove {
        hash: hash.clone(),
        from: root.join("in"),
        finished_unix: 1,
        done_event: true,
    });
    sh.run_pending_moves().await;
    assert_eq!(sh.seed(&hash).unwrap().folder, root.join("in"));
    assert!(
        engine
            .events()
            .iter()
            .all(|e| e.kind != EventKind::DownloadDone)
    );
}

/// Quitting waits for the move that runs, not for all those behind it: they are made after the
/// next start.
#[tokio::test]
async fn quitting_starts_no_more_moves() {
    let (dir, engine, hash) = setup().await;
    let root = dir.path();
    let sh = &engine.shared;
    fs::write(root.join("in/file"), b"data").unwrap();
    sh.store.lock().settings.move_completed_to = Some(root.join("out"));
    {
        let mut store = sh.store.lock();
        let seed = store.find_mut(&hash).unwrap();
        (seed.finished_unix, seed.move_due, seed.done_due) = (Some(2), true, true);
    }
    sh.pending_moves.lock().push_back(PendingMove {
        hash: hash.clone(),
        from: root.join("in"),
        finished_unix: 2,
        done_event: true,
    });
    assert!(!engine.moves_running());
    engine.hold_new_moves();
    sh.run_pending_moves().await;
    let seed = sh.seed(&hash).unwrap();
    assert_eq!(seed.folder, root.join("in"));
    assert!(seed.move_due && seed.done_due);
}

/// The Mark-of-the-Web changes a file, so it waits until the finished download has moved.
#[cfg(windows)]
#[tokio::test]
async fn the_mark_of_the_web_waits_for_the_move() {
    let (dir, engine, hash) = setup().await;
    let root = dir.path();
    let sh = &engine.shared;
    fs::write(root.join("in/file"), b"data").unwrap();
    sh.store.lock().settings.move_completed_to = Some(root.join("out"));
    sh.store.lock().find_mut(&hash).unwrap().finished_unix = Some(2);
    sh.pending_moves.lock().push_back(PendingMove {
        hash: hash.clone(),
        from: root.join("in"),
        finished_unix: 2,
        done_event: true,
    });
    sh.motw.lock().push(hash.clone());
    sh.run_motw();
    assert_eq!(*sh.motw.lock(), std::slice::from_ref(&hash), "still due");
    sh.run_pending_moves().await;
    assert!(sh.moving_soon.lock().is_empty());
    sh.run_motw();
    assert!(sh.motw.lock().is_empty());
    let moved = root.join("out/file");
    for _ in 0..200 {
        if crate::behaviour::read_zone_identifier(&moved).is_some() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no mark on {}", moved.display());
}

/// A download in the folder for incomplete ones stays there when its category (so its own
/// folder) changes: only where it goes when it is finished is another place now.
#[tokio::test]
async fn an_unfinished_download_goes_to_its_new_folder_when_it_is_finished() {
    let (dir, engine, hash) = setup().await;
    let root = dir.path();
    let sh = &engine.shared;
    fs::write(root.join("in/file.!qB"), b"da").unwrap();
    sh.edit_seed(&hash, |s| {
        s.final_folder = Some(root.join("old"));
        Ok(())
    })
    .unwrap();
    sh.store.lock().settings.adding.save_path = Some(root.join("new"));
    engine.set_auto_tmm(&hash, true).await.unwrap();
    let seed = sh.seed(&hash).unwrap();
    assert_eq!(seed.folder, root.join("in"));
    assert_eq!(seed.final_folder, Some(root.join("new")));
    assert!(root.join("in/file.!qB").exists());
}

#[tokio::test]
async fn failed_session_resume_keeps_the_session_and_each_pause_intact() {
    let (dir, engine, hash) = setup().await;
    engine.pause_session(None, true).await.unwrap();
    let list = engine.data_dir().join("seeds.json");
    fs::rename(&list, dir.path().join("original.json")).unwrap();
    fs::create_dir(&list).unwrap();
    assert!(engine.pause_session(None, false).await.is_err());
    assert!(engine.session_paused(Some(Kind::Intake)));
    assert!(engine.session_paused(Some(Kind::Air)));
    assert_eq!(
        engine.shared.seed(&hash).unwrap().pause_reason,
        Some(PauseReason::Session)
    );
}

#[tokio::test]
async fn completion_respects_a_manual_move_and_reports_only_after_the_move() {
    let (dir, engine, hash) = setup().await;
    let root = dir.path();
    let sh = &engine.shared;
    let other = download(&engine, root, "other", 2).await.unwrap();
    fs::write(root.join("in/file"), b"data").unwrap();
    fs::write(root.join("in/other"), b"also").unwrap();
    sh.store.lock().settings.move_completed_to = Some(root.join("out"));
    for h in [&hash, &other] {
        sh.store.lock().find_mut(h).unwrap().finished_unix = Some(2);
        sh.waits_to_move(h);
        sh.pending_moves.lock().push_back(PendingMove {
            hash: h.clone(),
            from: root.join("in"),
            finished_unix: 2,
            done_event: true,
        });
    }
    sh.publish();
    assert!(engine.snapshot().torrents.iter().all(|t| t.move_waits));
    engine
        .move_storage(&hash, root.join("manual"))
        .await
        .unwrap();
    sh.run_pending_moves().await;
    sh.publish();
    assert!(!engine.snapshot().torrents.iter().any(|t| t.move_waits));
    assert_eq!(fs::read(root.join("manual/file")).unwrap(), b"data");
    assert_eq!(fs::read(root.join("out/other")).unwrap(), b"also");
    assert_eq!(
        engine
            .events()
            .iter()
            .filter(|e| e.kind == EventKind::DownloadDone)
            .count(),
        2
    );
}

#[tokio::test]
async fn older_overlapping_records_block_both_owners_and_keep_shared_data() {
    let (dir, engine, hash) = setup().await;
    let root = dir.path();
    let other = download(&engine, root, "other", 2).await.unwrap();
    engine
        .shared
        .edit_seed(&other, |s| {
            s.renames.insert(0, vec!["file".into()]);
            Ok(())
        })
        .unwrap();
    fs::write(root.join("in/file"), b"keep").unwrap();
    let reopened = offline(root);
    let sh = &reopened.shared;
    let conflicts = sh.saved_download_conflicts(&sh.store.lock().seeds);
    assert!(conflicts.contains_key(&hash) && conflicts.contains_key(&other));
    assert!(reopened.remove(&hash, true).await.is_err());
    assert_eq!(fs::read(root.join("in/file")).unwrap(), b"keep");
    reopened.remove(&other, false).await.unwrap();
    reopened.remove(&hash, true).await.unwrap();
    assert!(!root.join("in/file").exists());
}

fn saved(dir: &tempfile::TempDir, name: &str) -> crate::store::Store {
    // A copy: `Store::load` of the backup must not look for a backup of its own.
    let copy = tempfile::tempdir().unwrap();
    let path = copy.path().join("seeds.json");
    fs::copy(dir.path().join("state").join(name), &path).unwrap();
    crate::store::Store::load(path).unwrap()
}

/// A command on the whole list is one change of it: the copy kept beside the list is the list
/// as it was before the command, not one of many steps on the way.
#[tokio::test]
async fn a_command_on_many_torrents_saves_the_list_once() {
    let (dir, engine, first) = setup().await;
    let mut hashes = vec![first];
    for id in 2..=12 {
        let name = format!("file{id}");
        hashes.push(download(&engine, dir.path(), &name, id).await.unwrap());
    }
    let paused = |name: &str| {
        let seeds = saved(&dir, name).seeds;
        seeds.iter().filter(|s| s.pause_reason == Some(PauseReason::Manual)).count()
    };
    let in_list = |name: &str| saved(&dir, name).seeds.len();
    engine.save_now();

    let mut wanted = hashes.clone();
    wanted.push("ffff".into());
    let batch = engine.set_paused_many(wanted, true).await.unwrap();
    assert_eq!(batch.done.len(), hashes.len());
    assert_eq!(batch.failed.len(), 1, "{batch:?}");
    assert_eq!(batch.failed[0].0, "ffff");
    assert!(batch.failed[0].1.contains("not found"), "{batch:?}");
    assert_eq!((paused("seeds.json"), paused("seeds.json.bak")), (hashes.len(), 0));
    let again = engine.pause_all(None, true).await.unwrap();
    assert_eq!(again, Batch::default(), "nothing is left to pause");

    let edits = hashes.iter().map(|hash| TorrentMeta {
        hash: hash.clone(),
        name: None,
        category: None,
        tags: vec![" new ".into(), "new".into()],
    });
    let batch = engine.set_torrents_meta(edits.collect()).await.unwrap();
    assert_eq!((batch.done.len(), batch.failed.len()), (hashes.len(), 0));
    assert!(saved(&dir, "seeds.json").seeds.iter().all(|s| s.tags == ["new"]));
    assert!(saved(&dir, "seeds.json.bak").seeds.iter().all(|s| s.tags.is_empty()));

    let gone = hashes.split_off(2);
    let batch = engine.remove_many(gone.clone(), false, true).await.unwrap();
    assert_eq!((batch.done.len(), batch.failed.len()), (gone.len(), 0));
    assert_eq!((in_list("seeds.json"), in_list("seeds.json.bak")), (2, 12));
    assert_eq!(engine.snapshot().torrents.len(), 2);
}

/// "Pause all" and "Resume all" are about what runs and what was paused by hand. A download
/// done at its limit keeps its state and its limits; resumed on purpose it seeds without them.
#[tokio::test]
async fn resume_all_leaves_the_finished_ones_and_their_limits_alone() {
    let (dir, engine, done) = setup().await;
    let other = download(&engine, dir.path(), "other", 2).await.unwrap();
    {
        let mut store = engine.shared.store.lock();
        store.settings.default_ratio_limit = Some(2.0);
        let seed = store.find_mut(&done).unwrap();
        seed.finished_unix = Some(5);
        seed.uploaded_total = 1_000;
        seed.share.ratio_global = true;
        seed.set_pause_reason(Some(PauseReason::Ratio));
    }
    let reason = |hash: &str| engine.shared.seed(hash).unwrap().pause_reason;
    let follows = |hash: &str| engine.shared.seed(hash).unwrap().share.ratio_global;
    let only = std::slice::from_ref::<String>;

    assert_eq!(engine.pause_all(None, true).await.unwrap().done, only(&other));
    assert_eq!(reason(&done), Some(PauseReason::Ratio));
    assert_eq!(engine.pause_all(None, false).await.unwrap().done, only(&other));
    assert_eq!(reason(&done), Some(PauseReason::Ratio));
    assert!(follows(&done));

    // Both picked: the paused one is what "resume" was for.
    engine.set_paused(&other, true).await.unwrap();
    let both = vec![done.clone(), other.clone()];
    let batch = engine.set_paused_many(both.clone(), false).await.unwrap();
    assert_eq!(batch.done, only(&other));
    assert!(batch.unlimited.is_empty() && follows(&done));
    // Nothing else to resume among them: the finished one it is, and its limit goes.
    let batch = engine.set_paused_many(both, false).await.unwrap();
    assert_eq!(batch.unlimited, only(&done));
    assert_eq!(reason(&done), None);
    assert!(!follows(&done));
}
