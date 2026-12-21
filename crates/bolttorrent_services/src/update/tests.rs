//! Updates against a local server: nothing leaves the computer and no installer is started.

use std::sync::atomic::AtomicUsize;

use super::{manifest::SetupFile, *};
use crate::testserver::{Reply, serve};

const SETUP: &str = "MZ the installer of a newer BoltTorrent";

struct Lab {
    dir: tempfile::TempDir,
    key: Vec<u8>,
    public: String,
}

impl Lab {
    fn new() -> Self {
        let (key, public) = manifest::new_key().unwrap();
        Lab {
            dir: tempfile::tempdir().unwrap(),
            key,
            public,
        }
    }

    /// The update file of `version`, whose installer is `setup`.
    fn release(&self, version: &str, setup: &str) -> String {
        let m = Manifest::new(
            version,
            1,
            SetupFile {
                size: setup.len() as u64,
                sha256: hex::encode(Sha256::digest(setup.as_bytes())),
            },
            manifest::Notes {
                en: vec!["Faster".into()],
                ru: vec!["Быстрее".into()],
            },
        );
        String::from_utf8(m.seal(&self.key).unwrap()).unwrap()
    }

    fn updates(&self, base: &str, current: &str) -> Updates {
        Updates::with(
            Source {
                base: base.to_owned(),
                keys: vec![self.public.clone()],
                current: current.to_owned(),
                local: true,
            },
            Place::Installed { sandbox: None },
            self.dir.path(),
            &self.dir.path().join("config.toml"),
            broadcast::channel(64).0,
        )
    }

    fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.dir.path().join("updates"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|f| f.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

/// Serves one release at the addresses GitHub uses.
async fn github(manifest: String, version: &str, setup: &'static str) -> String {
    let setup_path = format!("/releases/download/v{version}/{SETUP_FILE}");
    serve(move |path| {
        if path == format!("/releases/latest/download/{MANIFEST_FILE}") {
            Reply::ok(&manifest)
        } else if path == setup_path {
            Reply::ok(setup)
        } else {
            Reply::status(404)
        }
    })
    .await
}

#[tokio::test]
async fn a_newer_version_is_found_downloaded_and_waits_over_a_restart() {
    let lab = Lab::new();
    let base = github(lab.release("2.2.0", SETUP), "2.2.0", SETUP).await;
    let u = lab.updates(&base, "2.1.0");
    assert!(u.due(), "never looked");
    assert!(u.check().await);
    let v = u.view();
    assert_eq!(v.phase, UpdatePhase::Found);
    let found = v.found.unwrap();
    assert_eq!((found.version.as_str(), found.size), ("2.2.0", SETUP.len() as u64));
    assert_eq!(found.notes.ru, ["Быстрее"]);
    assert!(!u.due(), "the next look is in half a day");
    assert!(!u.may_install_alone(UpdateMode::Auto), "nothing to install yet");

    assert!(u.download().await);
    assert_eq!(u.phase(), UpdatePhase::Ready);
    assert_eq!(
        lab.files(),
        ["bolttorrent-setup-2.2.0.exe", MANIFEST_FILE, "state.json"]
    );
    assert!(u.may_install_alone(UpdateMode::Auto));
    assert!(!u.may_install_alone(UpdateMode::Ask));
    u.held.store(true, Ordering::SeqCst);
    assert!(!u.may_install_alone(UpdateMode::Auto), "the installer asked to quit");

    // A look that finds the same version leaves the download alone.
    assert!(u.check().await);
    assert_eq!(u.phase(), UpdatePhase::Ready);

    // The next start finds it again, and does not take one that has changed since.
    let again = lab.updates(&base, "2.1.0");
    again.settle().await;
    assert_eq!(again.phase(), UpdatePhase::Ready);
    assert_eq!(again.view().found.unwrap().version, "2.2.0");
    std::fs::write(lab.dir.path().join("updates/bolttorrent-setup-2.2.0.exe"), "MZ evil").unwrap();
    assert!(again.install(None).await.is_err(), "looked at again before it runs");
    let third = lab.updates(&base, "2.1.0");
    third.settle().await;
    assert_eq!(third.phase(), UpdatePhase::Idle);
    assert_eq!(lab.files(), ["state.json"]);
}

#[tokio::test]
async fn a_start_knows_what_the_last_look_found() {
    let lab = Lab::new();
    // Nothing newer: still so after a restart, and no look is due.
    let base = github(lab.release("2.1.0", SETUP), "2.1.0", SETUP).await;
    assert!(lab.updates(&base, "2.1.0").check().await);
    let u = lab.updates(&base, "2.1.0");
    assert!(u.due(), "not before it has looked into its memory");
    u.settle().await;
    assert_eq!(u.phase(), UpdatePhase::Fresh);
    assert!(u.view().checked_unix.is_some() && !u.due());

    // A newer one was seen and left alone («Tell me»): the next start looks again at once.
    let base = github(lab.release("2.2.0", SETUP), "2.2.0", SETUP).await;
    assert!(lab.updates(&base, "2.1.0").check().await);
    let u = lab.updates(&base, "2.1.0");
    u.settle().await;
    assert_eq!(u.phase(), UpdatePhase::Idle);
    assert!(u.due());
}

#[tokio::test]
async fn the_same_or_an_older_version_is_no_news() {
    let lab = Lab::new();
    let base = github(lab.release("2.1.0", SETUP), "2.1.0", SETUP).await;
    for current in ["2.1.0", "2.1.1", "3.0.0"] {
        let u = lab.updates(&base, current);
        assert!(u.check().await);
        let v = u.view();
        assert_eq!((v.phase, v.found), (UpdatePhase::Fresh, None), "{current}");
        assert!(v.checked_unix.is_some());
    }
}

#[tokio::test]
async fn nothing_unsigned_or_changed_gets_in() {
    let lab = Lab::new();
    // Signed by somebody else.
    let theirs = Lab::new().release("9.0.0", SETUP);
    let u = lab.updates(&github(theirs, "9.0.0", SETUP).await, "2.1.0");
    assert!(!u.check().await);
    assert!(matches!(u.view().fault, Some(UpdateFault::Untrusted(_))));
    assert_eq!(u.view().found, None);
    assert!(u.due(), "it looks again");

    // The right file, another installer: the same size, other bytes; then cut short; then longer.
    for setup in [
        "MZ the installer of a newer Seedbinx",
        "MZ the installer",
        "MZ the installer of a newer BoltTorrent, and more",
    ] {
        let u = lab.updates(&github(lab.release("2.2.0", SETUP), "2.2.0", setup).await, "2.1.0");
        assert!(u.check().await);
        assert!(!u.download().await, "{setup}");
        let v = u.view();
        assert_eq!(v.phase, UpdatePhase::Found);
        assert!(matches!(v.fault, Some(UpdateFault::Untrusted(_))), "{:?}", v.fault);
        assert_eq!(lab.files(), ["state.json"], "nothing of it stays");
    }
}

#[tokio::test]
async fn no_answer_keeps_what_was_known() {
    let lab = Lab::new();
    let u = lab.updates(&serve(|_| Reply::status(404)).await, "2.1.0");
    assert!(!u.check().await);
    let v = u.view();
    assert_eq!((v.phase, v.fault), (UpdatePhase::Idle, Some(UpdateFault::NoRelease)));
    let u = lab.updates(&serve(|_| Reply::status(503)).await, "2.1.0");
    assert!(!u.check().await);
    assert!(matches!(u.view().fault, Some(UpdateFault::Offline(_))));
    // Nobody listens there.
    let u = lab.updates("http://127.0.0.1:1", "2.1.0");
    assert!(!u.check().await);
    assert!(matches!(u.view().fault, Some(UpdateFault::Offline(_))));

    // With a version waiting, a broken line takes nothing away.
    let n = Arc::new(AtomicUsize::new(0));
    let (m, calls) = (lab.release("2.2.0", SETUP), n.clone());
    let base = serve(move |path| {
        if path.ends_with(SETUP_FILE) {
            Reply::ok(SETUP)
        } else if calls.fetch_add(1, Ordering::SeqCst) == 0 {
            Reply::ok(&m)
        } else {
            Reply::status(500)
        }
    })
    .await;
    let u = lab.updates(&base, "2.1.0");
    assert!(u.check().await && u.download().await);
    assert!(!u.check().await);
    assert_eq!(u.phase(), UpdatePhase::Ready);
}

#[tokio::test]
async fn a_stopped_download_can_be_started_again() {
    let lab = Lab::new();
    let m = lab.release("2.2.0", SETUP);
    let slow = Arc::new(AtomicBool::new(true));
    let first = slow.clone();
    let base = serve(move |path| {
        if !path.ends_with(SETUP_FILE) {
            Reply::ok(&m)
        } else if first.swap(false, Ordering::SeqCst) {
            Reply::slow(Duration::from_millis(400))
        } else {
            Reply::ok(SETUP)
        }
    })
    .await;
    let u = Arc::new(lab.updates(&base, "2.1.0"));
    assert!(u.check().await);
    let job = tokio::spawn({
        let u = u.clone();
        async move { u.download().await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(matches!(u.phase(), UpdatePhase::Downloading { done: 0, .. }));
    u.cancel();
    assert!(job.await.unwrap(), "stopping is not a failure");
    let v = u.view();
    assert_eq!((v.phase, v.fault), (UpdatePhase::Found, None));
    assert!(u.download().await);
    assert_eq!(u.phase(), UpdatePhase::Ready);
}

#[tokio::test]
async fn the_next_start_knows_what_became_of_the_update() {
    let lab = Lab::new();
    let base = github(lab.release("2.2.0", SETUP), "2.2.0", SETUP).await;
    let pend = |at_unix: u64| {
        let memo = Memo {
            tries: Some(("2.2.0".into(), 1)),
            pending: Some(Pending {
                from: "2.1.0".into(),
                to: "2.2.0".into(),
                at_unix,
                notes: manifest::Notes {
                    en: vec!["Faster".into()],
                    ru: Vec::new(),
                },
            }),
            ..Memo::default()
        };
        write_json(&lab.dir.path().join("updates/state.json"), &memo).unwrap();
    };
    let result = lab.dir.path().join("updates/result");

    // It went through: said once, with what is new; the installer's file goes.
    {
        let u = lab.updates(&base, "2.1.0");
        assert!(u.check().await && u.download().await);
    }
    pend(unix_now());
    std::fs::write(&result, "0").unwrap();
    let u = lab.updates(&base, "2.2.0");
    u.settle().await;
    let v = u.view();
    assert_eq!(v.updated_from.as_deref(), Some("2.1.0"));
    assert_eq!(v.news.unwrap().en, ["Faster"]);
    assert_eq!(v.fault, None);
    assert_eq!(lab.files(), ["state.json"]);
    let u = lab.updates(&base, "2.2.0");
    u.settle().await;
    assert_eq!(u.view().updated_from, None, "only the first start says it");
    assert!(u.view().news.is_some(), "what is new stays to be read");

    // It did not: the reason, and the download is still there to try again.
    {
        let u = lab.updates(&base, "2.1.0");
        assert!(u.check().await && u.download().await);
    }
    pend(unix_now());
    std::fs::write(&result, "8").unwrap();
    let u = lab.updates(&base, "2.1.0");
    u.settle().await;
    let v = u.view();
    assert_eq!(v.fault, Some(UpdateFault::Install(Some(8))));
    assert_eq!(v.phase, UpdatePhase::Ready);
    assert!(v.alone, "once more by itself");
    assert!(!result.exists());

    // Still at work: nothing is said yet. After a while without a word it has failed.
    pend(unix_now());
    let u = lab.updates(&base, "2.1.0");
    u.settle().await;
    assert_eq!(u.view().fault, None);
    pend(unix_now() - PATIENCE - 5);
    let u = lab.updates(&base, "2.1.0");
    u.settle().await;
    assert_eq!(u.view().fault, Some(UpdateFault::Install(None)));

    // Twice without being asked is enough.
    u.remember(|m| m.tries = Some(("2.2.0".into(), ALONE_TRIES)));
    let u = lab.updates(&base, "2.1.0");
    u.settle().await;
    assert!(!u.view().alone && !u.may_install_alone(UpdateMode::Auto));
}

#[tokio::test]
async fn a_portable_copy_only_hears_of_it() {
    let lab = Lab::new();
    let base = github(lab.release("2.2.0", SETUP), "2.2.0", SETUP).await;
    let mut u = lab.updates(&base, "2.1.0");
    u.place = Place::Loose;
    u.view.lock().installed = false;
    assert!(u.check().await);
    assert!(u.download().await);
    assert_eq!(u.phase(), UpdatePhase::Found);
    assert!(u.install(None).await.is_err());
    assert_eq!(lab.files(), ["state.json"]);
}

#[cfg(windows)]
#[test]
fn the_installer_is_told_how_to_start_bolttorrent_again() {
    let usual = bolttorrent_core::Config::default_dir().join("config.toml");
    let tray = Relaunch { minimized: true };
    assert_eq!(launch_args(&Relaunch::default(), &usual), "--shown");
    assert_eq!(launch_args(&tray, &usual), "--minimized");
    assert_eq!(
        launch_args(&tray, Path::new("D:\\my seeds\\config.toml")),
        "--minimized --config \"D:\\my seeds\\config.toml\""
    );
    let args = setup_args(Path::new("D:\\r"), Some("--minimized".into()), None);
    assert_eq!(
        args,
        ["--update", "--result", "D:\\r", "--launch", "--launch-args", "--minimized"]
    );
    let args = setup_args(Path::new("D:\\r"), Some(String::new()), Some(Path::new("D:\\sb")));
    assert_eq!(args, ["--update", "--result", "D:\\r", "--launch", "--root", "D:\\sb"]);
    assert_eq!(setup_args(Path::new("r"), None, None), ["--update", "--result", "r"]);
}

#[test]
fn only_a_local_server_can_stand_in_for_github() {
    let s = Source::github();
    assert_eq!(
        s.manifest_url(),
        "https://github.com/Piwqust/bolttorrent/releases/latest/download/bolttorrent-update.json"
    );
    assert_eq!(
        s.setup_url("2.2.0"),
        "https://github.com/Piwqust/bolttorrent/releases/download/v2.2.0/bolttorrent-setup.exe"
    );
}
