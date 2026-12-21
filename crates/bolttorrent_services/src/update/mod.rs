//! BoltTorrent updates itself from its releases on GitHub.
//!
//! 1. Twice a day (and when asked) it reads `bolttorrent-update.json` of the latest release over the
//!    regular network, never Air's. The file is signed (`manifest`); anything else is refused.
//! 2. A newer version's `bolttorrent-setup.exe` is downloaded into `<data>\updates` and kept only when
//!    its size and SHA-256 are the signed ones.
//! 3. The installer does the rest (`bolttorrent-setup --update`): it waits for BoltTorrent to quit, puts
//!    the new files in place, rolls everything back if a step fails, and starts BoltTorrent again.
//!    It runs when the user presses the button; with [`UpdateMode::Auto`] also by itself, when
//!    nobody is looking: on quitting, at a start into the tray, or after a while in the tray with
//!    nothing downloading (the window decides that, `AppModel::update_alone`).
//! 4. The next start sees what became of it (`Memo::pending`) and says so.
//!
//! A copy that was not installed (the portable zip, a build from source) is never changed: it only
//! hears of new versions.

pub mod manifest;
mod place;

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::sync::{Notify, broadcast};

use crate::{ServiceEvent, state::AppState, sys};
use manifest::{MANIFEST_FILE, MANIFEST_MAX, Manifest, PUBLIC_KEYS, SETUP_FILE, Version};
use place::Place;

/// This build's version.
/// (`tools\update-test.ps1` builds the app once more as a higher version without touching the
/// crates: BOLTTORRENT_BUILD_VERSION.)
pub const VERSION: &str = match option_env!("BOLTTORRENT_BUILD_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};
/// Where BoltTorrent lives.
pub const REPOSITORY: &str = "https://github.com/Piwqust/bolttorrent";
/// Reads releases from another address, for checks against a local server. What it serves must
/// still be signed with BoltTorrent's key.
const BASE_VAR: &str = "BOLTTORRENT_UPDATE_BASE";

/// Between two checks.
const EVERY: Duration = Duration::from_secs(12 * 3600);
/// After one that failed.
const RETRY: Duration = Duration::from_secs(3600);
/// The first look after a start: the sessions come up first.
const FIRST: Duration = Duration::from_secs(40);
const TICK: Duration = Duration::from_secs(60);
/// An installer that has not reported for this long is not going to.
const PATIENCE: u64 = 10 * 60;
/// How many times one version is installed without being asked: a version that cannot be installed
/// here must not restart BoltTorrent for ever.
const ALONE_TRIES: u32 = 2;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum UpdateMode {
    /// Downloads new versions and installs them when nobody is looking.
    #[default]
    Auto,
    /// Says that there is one; downloading and installing wait for the user.
    Ask,
    /// Never looks by itself.
    Off,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum UpdatePhase {
    /// Not looked yet.
    #[default]
    Idle,
    Checking,
    /// This is the latest version.
    Fresh,
    /// There is a newer one (`UpdateView::found`).
    Found,
    Downloading {
        done: u64,
        total: u64,
    },
    /// Downloaded and checked.
    Ready,
    /// The installer is running and waits for BoltTorrent to quit.
    Installing,
}

/// What went wrong the last time, in words the window knows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateFault {
    /// No answer from GitHub (the reason, in English).
    Offline(String),
    /// The page has no release with an update file.
    NoRelease,
    /// The update file or the installer is not what was signed.
    Untrusted(String),
    NoSpace,
    Disk(String),
    /// Files are on their way to another folder: BoltTorrent could not close before that is over.
    Moving,
    /// The installer ended with this exit code (None: it never reported).
    Install(Option<i32>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FoundUpdate {
    pub version: String,
    pub size: u64,
    pub notes: manifest::Notes,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateView {
    pub current: String,
    /// The copy was installed, so it can be updated. False for a portable one.
    pub installed: bool,
    pub phase: UpdatePhase,
    pub fault: Option<UpdateFault>,
    pub found: Option<FoundUpdate>,
    pub checked_unix: Option<u64>,
    /// This is the first run of a new version; the one before it.
    pub updated_from: Option<String>,
    /// What this version brought, when an update installed it.
    pub news: Option<manifest::Notes>,
    /// It may still be installed without asking (`ALONE_TRIES`).
    pub alone: bool,
}

impl Default for UpdateView {
    fn default() -> Self {
        UpdateView {
            current: VERSION.to_owned(),
            installed: false,
            phase: UpdatePhase::Idle,
            fault: None,
            found: None,
            checked_unix: None,
            updated_from: None,
            news: None,
            alone: true,
        }
    }
}

/// The release page of `version`.
pub fn release_page(version: &str) -> String {
    format!("{REPOSITORY}/releases/tag/v{version}")
}

/// `updates\state.json`.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
struct Memo {
    checked_unix: Option<u64>,
    /// The version that was out then.
    newest: Option<String>,
    /// The version Windows' notification has told of.
    told: Option<String>,
    /// How many times a version's installer was started.
    tries: Option<(String, u32)>,
    pending: Option<Pending>,
    /// What the version installed last brought.
    news: Option<(String, manifest::Notes)>,
}

/// An installer was started; the next start looks what became of it.
#[derive(Serialize, Deserialize, Clone, Debug)]
struct Pending {
    from: String,
    to: String,
    at_unix: u64,
    #[serde(default)]
    notes: manifest::Notes,
}

/// How BoltTorrent is started again after an update.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Relaunch {
    pub minimized: bool,
}

/// Where updates come from, and what they are measured against.
struct Source {
    base: String,
    keys: Vec<String>,
    current: String,
    /// A local server stands in for GitHub.
    local: bool,
}

impl Source {
    fn github() -> Self {
        let local = std::env::var(BASE_VAR)
            .ok()
            .map(|b| b.trim().trim_end_matches('/').to_owned())
            .filter(|b| b.starts_with("http://127.0.0.1:"));
        Source {
            local: local.is_some(),
            base: local.unwrap_or_else(|| REPOSITORY.to_owned()),
            keys: PUBLIC_KEYS.iter().map(|k| (*k).to_owned()).collect(),
            current: VERSION.to_owned(),
        }
    }

    fn manifest_url(&self) -> String {
        format!("{}/releases/latest/download/{MANIFEST_FILE}", self.base)
    }

    fn setup_url(&self, version: &str) -> String {
        format!("{}/releases/download/v{version}/{SETUP_FILE}", self.base)
    }
}

pub struct Updates {
    src: Source,
    /// `<data>\updates`.
    dir: PathBuf,
    config: PathBuf,
    place: Place,
    http: reqwest::Client,
    events: broadcast::Sender<ServiceEvent>,
    view: Mutex<UpdateView>,
    /// The newer version, with the signed file as it came.
    found: Mutex<Option<(Manifest, Vec<u8>)>>,
    memo: Mutex<Memo>,
    /// One check, download or install at a time.
    job: tokio::sync::Mutex<()>,
    stop: AtomicBool,
    stopped: Notify,
    /// Quitting must not start the installer (`Services::hold_update`).
    held: AtomicBool,
}

impl Updates {
    pub fn load(
        data_dir: &Path,
        config: &Path,
        events: broadcast::Sender<ServiceEvent>,
    ) -> Self {
        let place = std::env::current_exe()
            .map(|exe| place::of(&exe))
            .unwrap_or(Place::Loose);
        Self::with(Source::github(), place, data_dir, config, events)
    }

    fn with(
        src: Source,
        place: Place,
        data_dir: &Path,
        config: &Path,
        events: broadcast::Sender<ServiceEvent>,
    ) -> Self {
        let dir = data_dir.join("updates");
        let memo: Memo = std::fs::read(dir.join("state.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let http = reqwest::Client::builder()
            .user_agent(format!("BoltTorrent/{}", src.current))
            .connect_timeout(Duration::from_secs(15))
            // No limit on the whole: an installer takes as long as the line needs.
            .read_timeout(Duration::from_secs(45))
            .https_only(!src.local);
        let http = if src.local { http.no_proxy() } else { http };
        let view = UpdateView {
            current: src.current.clone(),
            installed: matches!(place, Place::Installed { .. }),
            checked_unix: memo.checked_unix,
            news: memo
                .news
                .as_ref()
                .filter(|(v, _)| *v == src.current)
                .map(|(_, n)| n.clone()),
            ..UpdateView::default()
        };
        Updates {
            http: http.build().unwrap_or_default(),
            dir,
            config: config.to_owned(),
            place,
            events,
            view: Mutex::new(view),
            found: Mutex::new(None),
            memo: Mutex::new(memo),
            job: tokio::sync::Mutex::new(()),
            stop: AtomicBool::new(false),
            stopped: Notify::new(),
            held: AtomicBool::new(false),
            src,
        }
    }

    pub fn view(&self) -> UpdateView {
        self.view.lock().clone()
    }

    fn phase(&self) -> UpdatePhase {
        self.view.lock().phase.clone()
    }

    /// Changes what the window sees and tells it.
    fn set(&self, f: impl FnOnce(&mut UpdateView)) {
        let now = {
            let mut v = self.view.lock();
            f(&mut v);
            v.clone()
        };
        let _ = self.events.send(ServiceEvent::Update(Box::new(now)));
    }

    fn remember(&self, f: impl FnOnce(&mut Memo)) {
        let memo = {
            let mut m = self.memo.lock();
            f(&mut m);
            m.clone()
        };
        if let Err(e) = write_json(&self.dir.join("state.json"), &memo) {
            tracing::warn!("Could not note the state of updates: {e}");
        }
    }

    fn current(&self) -> Version {
        Version::parse(&self.src.current).unwrap_or(Version(0, 0, 0))
    }

    fn installed(&self) -> bool {
        matches!(self.place, Place::Installed { .. })
    }

    // ---- what is there after a start ---------------------------------------------------------

    /// What became of the update started before this run, and whether a downloaded one waits.
    async fn settle(&self) {
        let mut fault = None;
        let pending = self.memo.lock().pending.clone();
        if let Some(p) = pending {
            let code = self.take_result();
            if Version::parse(&p.to).is_some_and(|to| self.current() >= to) {
                tracing::info!("BoltTorrent was updated from {} to {}", p.from, self.src.current);
                self.remember(|m| {
                    m.pending = None;
                    m.tries = None;
                    m.news = (p.to == self.src.current).then(|| (p.to.clone(), p.notes.clone()));
                });
                self.clear_files();
                self.set(|v| {
                    v.updated_from = Some(p.from);
                    v.news = (p.to == v.current).then_some(p.notes);
                });
            } else if code.is_some() || unix_now().saturating_sub(p.at_unix) > PATIENCE {
                tracing::warn!(
                    "The update to {} did not go through (installer exit code: {code:?})",
                    p.to
                );
                self.remember(|m| m.pending = None);
                fault = Some(UpdateFault::Install(code));
            }
            // Else its installer may still be at work; the next start looks again.
        }
        let stored = self.stored().await;
        let ready = stored.is_some();
        self.take_found(stored);
        // The last look found nothing newer than this version: that still stands until the next.
        let latest = {
            let m = self.memo.lock();
            let newest = m.newest.as_deref().and_then(Version::parse);
            m.checked_unix.is_some() && newest.is_some_and(|v| v <= self.current())
        };
        self.set(|v| {
            if ready {
                v.phase = UpdatePhase::Ready;
            } else if latest {
                v.phase = UpdatePhase::Fresh;
            }
            v.fault = fault;
        });
    }

    /// The exit code the installer wrote, once.
    fn take_result(&self) -> Option<i32> {
        let file = self.dir.join("result");
        let code = std::fs::read_to_string(&file).ok()?.trim().parse().ok();
        let _ = std::fs::remove_file(file);
        code
    }

    fn setup_path(&self, version: &str) -> PathBuf {
        self.dir.join(format!("bolttorrent-setup-{version}.exe"))
    }

    /// A version downloaded earlier: its signed file and an installer that still fits it. What
    /// does not fit is thrown away.
    async fn stored(&self) -> Option<(Manifest, Vec<u8>)> {
        let raw = std::fs::read(self.dir.join(MANIFEST_FILE)).ok()?;
        let keys: Vec<&str> = self.src.keys.iter().map(String::as_str).collect();
        let m = Manifest::open(&raw, &keys)
            .ok()
            .filter(|m| m.number().is_some_and(|v| v > self.current()));
        if let Some(m) = m
            && fits(self.setup_path(&m.version), &m).await
        {
            return Some((m, raw));
        }
        self.clear_files();
        None
    }

    fn take_found(&self, found: Option<(Manifest, Vec<u8>)>) {
        let shown = found.as_ref().map(|(m, _)| FoundUpdate {
            version: m.version.clone(),
            size: m.setup.size,
            notes: m.notes.clone(),
        });
        let alone = found
            .as_ref()
            .is_none_or(|(m, _)| self.tries(&m.version) < ALONE_TRIES);
        *self.found.lock() = found;
        let mut v = self.view.lock();
        v.found = shown;
        v.alone = alone;
    }

    fn tries(&self, version: &str) -> u32 {
        let m = self.memo.lock();
        m.tries
            .as_ref()
            .filter(|(v, _)| v == version)
            .map_or(0, |(_, n)| *n)
    }

    /// Everything downloaded goes; the memory stays.
    fn clear_files(&self) {
        for f in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            if name == MANIFEST_FILE || name.starts_with("bolttorrent-setup-") {
                // The installer that has just started this run may still hold its file: the next
                // look takes it.
                let _ = std::fs::remove_file(f.path());
            }
        }
    }

    // ---- looking -----------------------------------------------------------------------------

    fn due(&self) -> bool {
        // Nothing is known yet in this run, or a newer version was seen and not downloaded.
        if self.phase() == UpdatePhase::Idle {
            return true;
        }
        let now = unix_now();
        self.memo
            .lock()
            .checked_unix
            // A clock set back must not stop the checks.
            .is_none_or(|t| t > now || now - t >= EVERY.as_secs())
    }

    /// Asks for the latest release. False when there was no usable answer.
    async fn check(&self) -> bool {
        let Ok(_job) = self.job.try_lock() else {
            return true;
        };
        let was = self.phase();
        self.set(|v| {
            v.phase = UpdatePhase::Checking;
            v.fault = None;
        });
        match self.fetch_manifest().await {
            Ok((m, raw)) => {
                let now = unix_now();
                self.remember(|memo| {
                    memo.checked_unix = Some(now);
                    memo.newest = Some(m.version.clone());
                });
                let newer = m.number().is_some_and(|v| v > self.current());
                let phase = if !newer {
                    self.take_found(None);
                    self.clear_files();
                    UpdatePhase::Fresh
                } else {
                    let same = self
                        .found
                        .lock()
                        .as_ref()
                        .is_some_and(|(old, _)| old.version == m.version && old.setup == m.setup);
                    tracing::info!("BoltTorrent {} is out", m.version);
                    self.take_found(Some((m, raw)));
                    if same && was == UpdatePhase::Ready {
                        UpdatePhase::Ready
                    } else {
                        UpdatePhase::Found
                    }
                };
                self.set(|v| {
                    v.phase = phase;
                    v.checked_unix = Some(now);
                });
                true
            }
            Err(fault) => {
                tracing::info!("Could not look for a new version: {fault:?}");
                self.set(|v| {
                    v.phase = was;
                    v.fault = Some(fault);
                });
                false
            }
        }
    }

    async fn fetch_manifest(&self) -> Result<(Manifest, Vec<u8>), UpdateFault> {
        let mut resp = self.get(&self.src.manifest_url()).await?;
        let mut raw = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(offline)? {
            raw.extend_from_slice(&chunk);
            if raw.len() > MANIFEST_MAX {
                return Err(UpdateFault::Untrusted("the update file is too large".into()));
            }
        }
        let keys: Vec<&str> = self.src.keys.iter().map(String::as_str).collect();
        match Manifest::open(&raw, &keys) {
            Ok(m) => Ok((m, raw)),
            Err(e) => Err(UpdateFault::Untrusted(format!("{e:#}"))),
        }
    }

    async fn get(&self, url: &str) -> Result<reqwest::Response, UpdateFault> {
        let resp = self.http.get(url).send().await.map_err(offline)?;
        match resp.status() {
            s if s.is_success() => Ok(resp),
            reqwest::StatusCode::NOT_FOUND => Err(UpdateFault::NoRelease),
            s => Err(UpdateFault::Offline(format!("the server answered {s}"))),
        }
    }

    // ---- downloading -------------------------------------------------------------------------

    /// Downloads the version `check` found. False when it did not work out.
    async fn download(&self) -> bool {
        let Ok(_job) = self.job.try_lock() else {
            return true;
        };
        let Some((m, raw)) = self.found.lock().clone() else {
            return true;
        };
        if self.phase() == UpdatePhase::Ready || !self.installed() {
            return true;
        }
        self.stop.store(false, Ordering::SeqCst);
        let total = m.setup.size;
        self.set(|v| {
            v.phase = UpdatePhase::Downloading { done: 0, total };
            v.fault = None;
        });
        let got = self.fetch_setup(&m, &raw).await;
        let (phase, fault) = match got {
            Ok(true) => {
                tracing::info!("BoltTorrent {} is downloaded and checked", m.version);
                (UpdatePhase::Ready, None)
            }
            // «Stop».
            Ok(false) => (UpdatePhase::Found, None),
            Err(fault) => {
                tracing::warn!("Could not download BoltTorrent {}: {fault:?}", m.version);
                (UpdatePhase::Found, Some(fault))
            }
        };
        let ok = fault.is_none();
        self.set(|v| {
            v.phase = phase;
            v.fault = fault;
        });
        ok
    }

    /// Ok(false): stopped by the user.
    async fn fetch_setup(&self, m: &Manifest, raw: &[u8]) -> Result<bool, UpdateFault> {
        use std::io::Write as _;

        let disk = |e: std::io::Error| match e.raw_os_error() {
            Some(112 | 39) => UpdateFault::NoSpace,
            _ => UpdateFault::Disk(e.to_string()),
        };
        self.clear_files();
        std::fs::create_dir_all(&self.dir).map_err(disk)?;
        let total = m.setup.size;
        // The installer unpacks about twice its size beside this file.
        if sys::free_space(&self.dir).is_some_and(|free| free < total * 4) {
            return Err(UpdateFault::NoSpace);
        }
        let mut resp = self.get(&self.src.setup_url(&m.version)).await?;
        let target = self.setup_path(&m.version);
        let part = target.with_extension("exe.part");
        let mut file = std::fs::File::create(&part).map_err(disk)?;
        let (mut hash, mut done) = (Sha256::new(), 0u64);
        let mut told = Instant::now();
        let wrong = |why: &str| Err(UpdateFault::Untrusted(why.to_owned()));
        let result = loop {
            let chunk = tokio::select! {
                c = resp.chunk() => c,
                _ = self.stopped.notified() => break Ok(false),
            };
            if self.stop.load(Ordering::SeqCst) {
                break Ok(false);
            }
            match chunk {
                Err(e) => break Err(offline(e)),
                Ok(None) if done != total => break wrong("the installer came cut short"),
                Ok(None) if hex::encode(hash.finalize_reset()) != m.setup.sha256 => {
                    break wrong("the installer's checksum does not match");
                }
                Ok(None) => break Ok(true),
                Ok(Some(c)) => {
                    done += c.len() as u64;
                    if done > total {
                        break wrong("the installer is larger than it should be");
                    }
                    hash.update(&c);
                    if let Err(e) = file.write_all(&c) {
                        break Err(disk(e));
                    }
                    if told.elapsed() >= Duration::from_millis(200) {
                        told = Instant::now();
                        self.set(|v| v.phase = UpdatePhase::Downloading { done, total });
                    }
                }
            }
        };
        let result = match result {
            Ok(true) => file
                .sync_all()
                .and_then(|()| {
                    drop(file);
                    std::fs::rename(&part, &target)?;
                    // Last: a signed file in the folder means a whole installer beside it.
                    write_whole(&self.dir.join(MANIFEST_FILE), raw)
                })
                .map(|()| true)
                .map_err(disk),
            other => {
                drop(file);
                other
            }
        };
        if !matches!(result, Ok(true)) {
            let _ = std::fs::remove_file(&part);
        }
        result
    }

    fn cancel(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.stopped.notify_waiters();
    }

    // ---- installing --------------------------------------------------------------------------

    /// Starts the installer, which waits for this BoltTorrent to quit. `again`: how to start
    /// BoltTorrent afterwards; None leaves it closed (it was quitting anyway).
    async fn install(&self, again: Option<&Relaunch>) -> Result<(), UpdateFault> {
        let _job = self.job.lock().await;
        let Some((m, _)) = self.found.lock().clone() else {
            return Err(UpdateFault::Untrusted("nothing is downloaded".into()));
        };
        let Place::Installed { sandbox } = &self.place else {
            return Err(UpdateFault::Install(None));
        };
        let setup = self.setup_path(&m.version);
        // Looked at once more: it may have lain there for days.
        if self.phase() != UpdatePhase::Ready || !fits(setup.clone(), &m).await {
            self.clear_files();
            let fault = UpdateFault::Untrusted("the downloaded installer has changed".into());
            self.set(|v| {
                v.phase = UpdatePhase::Found;
                v.fault = Some(fault.clone());
            });
            return Err(fault);
        }
        let result = self.dir.join("result");
        let _ = std::fs::remove_file(&result);
        let tries = self.tries(&m.version) + 1;
        self.remember(|memo| {
            memo.tries = Some((m.version.clone(), tries));
            memo.pending = Some(Pending {
                from: self.src.current.clone(),
                to: m.version.clone(),
                at_unix: unix_now(),
                notes: m.notes.clone(),
            });
        });
        let args = setup_args(
            &result,
            again.map(|r| launch_args(r, &self.config)),
            sandbox.as_deref(),
        );
        tracing::info!("Installing BoltTorrent {}", m.version);
        if let Err(e) = place::start(&setup, &args) {
            self.remember(|memo| memo.pending = None);
            let fault = UpdateFault::Disk(e.to_string());
            self.set(|v| v.fault = Some(fault.clone()));
            return Err(fault);
        }
        self.set(|v| {
            v.phase = UpdatePhase::Installing;
            v.fault = None;
        });
        Ok(())
    }

    /// Quitting leaves a downloaded version alone from now on.
    pub fn hold(&self) {
        self.held.store(true, Ordering::SeqCst);
    }

    /// Whether a downloaded version may be installed now without asking.
    fn may_install_alone(&self, mode: UpdateMode) -> bool {
        let v = self.view.lock();
        mode == UpdateMode::Auto
            && v.phase == UpdatePhase::Ready
            && v.installed
            && v.alone
            && !self.held.load(Ordering::SeqCst)
    }
}

/// The installer's command line.
fn setup_args(result: &Path, again: Option<String>, sandbox: Option<&Path>) -> Vec<String> {
    let mut args = vec![
        "--update".to_owned(),
        "--result".to_owned(),
        result.display().to_string(),
    ];
    if let Some(a) = again {
        args.push("--launch".to_owned());
        if !a.is_empty() {
            args.push("--launch-args".to_owned());
            args.push(a);
        }
    }
    if let Some(root) = sandbox {
        args.push("--root".to_owned());
        args.push(root.display().to_string());
    }
    args
}

/// How BoltTorrent is started again: as it was, with its own config file if it had one.
fn launch_args(r: &Relaunch, config: &Path) -> String {
    // `--shown`: the user pressed the button and waits for the window, whatever «Start
    // minimized» says.
    let mut args = vec![if r.minimized { "--minimized" } else { "--shown" }.to_owned()];
    if config != bolttorrent_core::Config::default_dir().join("config.toml") {
        let full = std::path::absolute(config).unwrap_or_else(|_| config.to_owned());
        args.push(format!("--config \"{}\"", full.display()));
    }
    args.join(" ")
}

/// The file is there, whole and the one that was signed.
async fn fits(file: PathBuf, m: &Manifest) -> bool {
    let want = m.setup.clone();
    tokio::task::spawn_blocking(move || {
        let f = std::fs::File::open(file)?;
        if f.metadata()?.len() != want.size {
            return Ok(false);
        }
        let mut h = Sha256::new();
        std::io::copy(&mut std::io::BufReader::with_capacity(1 << 18, f), &mut h)?;
        Ok::<_, std::io::Error>(hex::encode(h.finalize()) == want.sha256)
    })
    .await
    .is_ok_and(|r| r.unwrap_or(false))
}

fn offline(e: reqwest::Error) -> UpdateFault {
    UpdateFault::Offline(format!("{:#}", crate::feed::http_error(e)))
}

fn write_whole(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(tmp, path)
}

fn write_json(path: &Path, v: &impl Serialize) -> std::io::Result<()> {
    write_whole(path, &serde_json::to_vec_pretty(v)?)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

// ---- the app's side ------------------------------------------------------------------------------

/// Looks, and goes on as the mode says. False when there was no usable answer.
async fn round(state: &Arc<AppState>) -> bool {
    let u = &state.updates;
    let ok = u.check().await;
    if !ok || u.phase() != UpdatePhase::Found {
        return ok;
    }
    if mode(state) == UpdateMode::Auto && u.installed() {
        return u.download().await;
    }
    tell(state);
    true
}

fn mode(state: &AppState) -> UpdateMode {
    state.settings.lock().behaviour.updates
}

/// Windows' notification of a new version, once for each.
fn tell(state: &AppState) {
    let Some(version) = state.updates.view().found.map(|f| f.version) else {
        return;
    };
    // Not marked as told either: with notifications on again it is still news.
    if !state.alerts.get().show || state.updates.memo.lock().told.as_ref() == Some(&version) {
        return;
    }
    state.updates.remember(|m| m.told = Some(version.clone()));
    crate::notify::show(
        state,
        crate::notify::localize("A new version of BoltTorrent", "Новая версия BoltTorrent"),
        format!(
            "{version}. {}",
            crate::notify::localize(
                "Settings → General → Updates",
                "Настройки → Общие → Обновления"
            )
        ),
    );
}

/// The background job: what an earlier update came to, then a look twice a day.
pub(crate) fn start(state: &Arc<AppState>) {
    // Checks off screen never go online, unless a local server stands in for GitHub.
    if state.background && !state.updates.src.local {
        return;
    }
    let state = state.clone();
    state.rt.clone().spawn(async move {
        let u = &state.updates;
        u.settle().await;
        let wait = if u.src.local { Duration::from_millis(300) } else { FIRST };
        tokio::time::sleep(wait).await;
        let mut failed: Option<Instant> = None;
        loop {
            let rested = failed.is_none_or(|t| t.elapsed() >= RETRY);
            let now = mode(&state);
            if now != UpdateMode::Off && rested {
                let ok = if u.due() {
                    round(&state).await
                } else if now == UpdateMode::Auto && u.phase() == UpdatePhase::Found {
                    // Found while the mode was another, or a download that broke off.
                    u.download().await
                } else {
                    true
                };
                failed = (!ok).then(Instant::now);
            }
            tokio::time::sleep(TICK).await;
        }
    });
}

impl crate::Services {
    pub fn update_view(&self) -> UpdateView {
        self.state.updates.view()
    }

    /// «Check now»: the answer comes as `ServiceEvent::Update`.
    pub fn check_update(&self) {
        let state = self.state.clone();
        self.state.rt.spawn(async move { round(&state).await });
    }

    /// Downloads the version that was found, whatever the mode.
    pub fn download_update(&self) {
        let state = self.state.clone();
        self.state
            .rt
            .spawn(async move { state.updates.download().await });
    }

    pub fn cancel_update(&self) {
        self.state.updates.cancel();
    }

    /// A restart would cut something off: a player is being sent a file, or files are on their way
    /// to another folder (BoltTorrent would stay closed until that is over).
    pub fn busy(&self) -> bool {
        self.state.playing.load(Ordering::SeqCst) > 0 || self.state.engine.moves_running()
    }

    /// Starts the installer of the downloaded version; the caller then quits BoltTorrent.
    pub async fn install_update(&self, again: Relaunch) -> Result<(), UpdateFault> {
        if self.state.engine.moves_running() {
            return Err(UpdateFault::Moving);
        }
        self.state.updates.install(Some(&again)).await
    }

    /// Quitting leaves a downloaded update alone: the installer itself asked BoltTorrent to quit, or
    /// the computer is about to be switched off.
    pub fn hold_update(&self) {
        self.state.updates.hold();
    }

    /// The last thing a quitting BoltTorrent does: installs a downloaded version (`UpdateMode::Auto`).
    pub async fn install_update_on_exit(&self) {
        let u = &self.state.updates;
        if (!self.state.background || u.src.local)
            && u.may_install_alone(mode(&self.state))
            && !sys::windows_is_closing()
        {
            let _ = u.install(None).await;
        }
    }
}

/// A start into the tray with a downloaded version waiting: installs it before anything is opened.
/// True: the installer is running and starts BoltTorrent again, this one must end.
pub async fn install_at_start(data_dir: &Path, config: &Path) -> bool {
    if crate::state::saved_update_mode(data_dir) != UpdateMode::Auto {
        return false;
    }
    let u = Updates::load(data_dir, config, broadcast::channel(8).0);
    if !u.installed() || u.memo.lock().pending.is_some() {
        return false;
    }
    u.settle().await;
    u.may_install_alone(UpdateMode::Auto)
        && u.install(Some(&Relaunch { minimized: true })).await.is_ok()
}

#[cfg(test)]
mod tests;
