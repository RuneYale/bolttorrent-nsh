use super::storage_tests::setup;
use super::*;
use std::fs::{self, File};

#[tokio::test]
async fn restart_uses_the_durable_folder_and_keeps_partial_extensions() {
    for committed in [false, true] {
        let (dir, engine, hash) = setup().await;
        let from = dir.path().join("in");
        let to = dir.path().join("out");
        fs::write(from.join("file.!qB"), b"data").unwrap();
        let journal = Journal::begin(
            engine.data_dir(),
            &hash,
            &from,
            &to,
            &[("file.!qB".into(), 4)],
        )
        .unwrap();
        journal.transfer("file").unwrap();
        if committed {
            engine
                .shared
                .edit_seed(&hash, |s| {
                    s.folder = to.clone();
                    Ok(())
                })
                .unwrap();
        }
        drop(engine);
        let reopened = super::storage_tests::offline(dir.path());
        let expected = if committed { &to } else { &from };
        assert_eq!(reopened.shared.seed(&hash).unwrap().folder, *expected);
        assert_eq!(fs::read(expected.join("file.!qB")).unwrap(), b"data");
        assert!(
            !reopened
                .data_dir()
                .join(format!("moves/{hash}.json"))
                .exists()
        );
        assert_eq!(from.join("file.!qB").exists(), !committed);
        assert_eq!(to.join("file.!qB").exists(), committed);
    }
}

#[tokio::test]
async fn recovery_rejects_replaced_destination_and_unrelated_manifest_entries() {
    let (dir, engine, hash) = setup().await;
    let from = dir.path().join("in");
    let to = dir.path().join("out");
    fs::write(from.join("file"), b"data").unwrap();
    let journal =
        Journal::begin(engine.data_dir(), &hash, &from, &to, &[("file".into(), 4)]).unwrap();
    journal.transfer("file").unwrap();
    fs::rename(to.join("file"), to.join("other")).unwrap();
    fs::write(to.join("file"), b"keep").unwrap();
    let held = |engine: &Engine| engine.shared.held_moves.lock().get(&hash).cloned();
    assert!(journal::recover_all(&engine.shared).is_empty());
    assert!(held(&engine).unwrap().contains("File changed"));
    assert_eq!(fs::read(to.join("file")).unwrap(), b"keep");
    assert!(!from.join("file").exists());
    journal.clear().unwrap();
    engine.shared.held_moves.lock().clear();
    Journal::begin(engine.data_dir(), &hash, &to, &from, &[("other".into(), 4)]).unwrap();
    assert!(journal::recover_all(&engine.shared).is_empty());
    assert!(held(&engine).unwrap().contains("Unknown file"));
    assert_eq!(fs::read(to.join("other")).unwrap(), b"data");
}

/// A move that cannot be undone must not keep the program from starting: the download waits
/// with the reason and both folders, the others go on, and what the user does settles it.
#[tokio::test]
async fn an_undecidable_move_holds_only_its_download_until_the_user_decides() {
    let (dir, engine, hash) = setup().await;
    let from = dir.path().join("in");
    let to = dir.path().join("out");
    let journal_file = engine.data_dir().join(format!("moves/{hash}.json"));
    fs::write(from.join("file"), b"data").unwrap();
    let journal =
        Journal::begin(engine.data_dir(), &hash, &from, &to, &[("file".into(), 4)]).unwrap();
    journal.transfer("file").unwrap();
    // Both folders lost the file.
    fs::rename(to.join("file"), dir.path().join("elsewhere")).unwrap();
    drop(engine);

    let engine = super::storage_tests::offline(dir.path());
    let reason = engine.shared.seed_errors.lock().get(&hash).cloned().unwrap();
    for part in [from.to_str().unwrap(), to.to_str().unwrap(), "missing from both"] {
        assert!(reason.contains(part), "{reason}");
    }
    assert!(journal_file.exists(), "kept until the user decides");
    assert!(
        engine.shared.moving.lock().contains_key(&hash),
        "both folders stay reserved"
    );
    drop(engine);
    let engine = super::storage_tests::offline(dir.path());
    assert!(journal_file.exists(), "kept over another start");
    engine.remove(&hash, false).await.unwrap();
    assert!(!journal_file.exists());
    assert!(engine.shared.moving.lock().is_empty() && engine.shared.held_moves.lock().is_empty());
    assert_eq!(fs::read_dir(engine.data_dir().join("moves")).unwrap().count(), 0);
}

/// Windows changes the time of a file when its Mark-of-the-Web is written. The file is still
/// the one that was to be moved.
#[tokio::test]
async fn a_changed_time_neither_stops_a_move_nor_its_recovery() {
    let (dir, engine, hash) = setup().await;
    let from = dir.path().join("in");
    let to = dir.path().join("out");
    fs::write(from.join("file"), b"data").unwrap();
    let touch = |path: &Path| {
        let time = SystemTime::now() + Duration::from_secs(3600);
        File::options().write(true).open(path).unwrap().set_modified(time).unwrap();
    };
    let begin = || {
        Journal::begin(engine.data_dir(), &hash, &from, &to, &[("file".into(), 4)]).unwrap()
    };
    // Changed before anything moved, and the program stopped there.
    let journal = begin();
    touch(&from.join("file"));
    assert!(journal::recover_all(&engine.shared).is_empty());
    assert!(engine.shared.held_moves.lock().is_empty());
    assert!(from.join("file").exists());
    drop(journal);
    // Changed between the plan and the move, and again in the new folder.
    let journal = begin();
    touch(&from.join("file"));
    journal.transfer("file").unwrap();
    touch(&to.join("file"));
    assert!(journal::recover_all(&engine.shared).is_empty());
    assert!(engine.shared.held_moves.lock().is_empty());
    assert_eq!(fs::read(from.join("file")).unwrap(), b"data");
    assert!(!to.join("file").exists());
}

/// A crash between copying a file to another drive and deleting the original leaves both.
#[tokio::test]
async fn the_copies_of_an_undone_move_are_deleted() {
    let (dir, engine, hash) = setup().await;
    let from = dir.path().join("in");
    let to = dir.path().join("out");
    fs::write(from.join("file"), b"data").unwrap();
    fs::create_dir(&to).unwrap();
    let journal =
        Journal::begin(engine.data_dir(), &hash, &from, &to, &[("file".into(), 4)]).unwrap();
    fs::copy(from.join("file"), to.join("file")).unwrap();
    let copy = Stamp::at(&to.join("file")).unwrap().unwrap();
    crate::store::save_json(&journal.receipt(0, true), &copy).unwrap();
    // What a power cut in the middle of the next copy leaves.
    fs::write(to.join(".bolttorrent-a1B2c3"), b"da").unwrap();
    fs::write(to.join(".bolttorrent-notes.txt"), b"keep").unwrap();
    assert!(journal::recover_all(&engine.shared).is_empty());
    assert!(engine.shared.held_moves.lock().is_empty());
    assert_eq!(fs::read(from.join("file")).unwrap(), b"data");
    assert!(!to.join("file").exists());
    assert!(!to.join(".bolttorrent-a1B2c3").exists());
    assert!(to.join(".bolttorrent-notes.txt").exists());
}

/// An older list (restored from its backup) may not have the download of a manifest.
#[tokio::test]
async fn a_manifest_of_an_unknown_download_does_not_stop_the_start() {
    let (dir, engine, _hash) = setup().await;
    let from = dir.path().join("in");
    let to = dir.path().join("out");
    let other = "ab".repeat(20);
    fs::write(from.join("file"), b"data").unwrap();
    Journal::begin(engine.data_dir(), &other, &from, &to, &[("file".into(), 4)]).unwrap();
    fs::write(engine.data_dir().join("moves/broken.json"), b"\0\0").unwrap();
    drop(engine);
    let engine = super::storage_tests::offline(dir.path());
    assert_eq!(fs::read(from.join("file")).unwrap(), b"data");
    assert!(!journal::path_of(engine.data_dir(), &other).exists());
    assert!(engine.data_dir().join(format!("moves/{other}.json.old")).exists());
}

#[test]
fn a_different_volume_at_the_same_path_never_receives_the_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let from = dir.path().join("in");
    let to = dir.path().join("out");
    fs::create_dir(&from).unwrap();
    fs::write(from.join("one"), b"1234").unwrap();
    let plan = Journal::begin(dir.path(), "move", &from, &to, &[("one".into(), 4)]).unwrap();
    plan.transfer("file").unwrap();
    let mut json = serde_json::to_value(&plan).unwrap();
    let id = json["volumes"][0].as_u64().unwrap();
    json["volumes"][0] = serde_json::json!(id ^ 1);
    let different: Journal = serde_json::from_value(json).unwrap();
    assert!(different.undo("file").is_err());
    assert_eq!(fs::read(to.join("one")).unwrap(), b"1234");
    assert!(!from.join("one").exists());
}

#[test]
fn interrupted_batch_can_retry_when_the_destination_returns() {
    interrupted_batch(None);
}

#[test]
#[ignore = "requires BOLTTORRENT_TEST_VOLUME on a different drive"]
fn real_two_volume_recovery() {
    let base = PathBuf::from(std::env::var_os("BOLTTORRENT_TEST_VOLUME").unwrap());
    interrupted_batch(Some(&base));
}

fn interrupted_batch(volume: Option<&Path>) {
    let root = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir_in(volume.unwrap_or(root.path())).unwrap();
    let from = root.path().join("in");
    let to = second.path().join("out");
    let away = second.path().join("detached");
    fs::create_dir(&from).unwrap();
    fs::create_dir(&to).unwrap();
    let files = vec![(PathBuf::from("one"), 4), (PathBuf::from("two"), 4)];
    fs::write(from.join("one"), b"1234").unwrap();
    fs::write(from.join("two"), b"5678").unwrap();
    let plan = Journal::begin(root.path(), "move", &from, &to, &files).unwrap();
    let mut progress = MoveProgress {
        name: "batch",
        total: 8,
        done: 0,
        logged: Instant::now(),
        share: &plan.share,
    };
    move_file(
        &from.join("one"),
        &to.join("one"),
        &mut progress,
        Some(&plan.receipt(0, true)),
    )
    .unwrap();
    assert_eq!(plan.receipt(0, true).exists(), volume.is_some());
    fs::rename(&to, &away).unwrap();
    assert!(plan.undo("batch").is_err());
    assert_eq!(fs::read(from.join("two")).unwrap(), b"5678");
    fs::rename(&away, &to).unwrap();
    plan.undo("batch").unwrap();
    plan.undo("batch").unwrap();
    plan.clear().unwrap();
    assert_eq!(fs::read(from.join("one")).unwrap(), b"1234");
    assert_eq!(fs::read(from.join("two")).unwrap(), b"5678");
    assert_eq!(fs::read_dir(root.path().join("moves")).unwrap().count(), 0);
}
