//! Taking over the torrents of a qBittorrent installed on this computer: its list is read from
//! `%LOCALAPPDATA%\qBittorrent\BT_backup`, on macOS from its folder in Application Support
//! (`bolttorrent_core::qb_import`), and each torrent is
//! added to Intake where its files are. qBittorrent must be closed: it writes its list on quit,
//! and two programs must not share one file. Nothing of its is changed, so it can go on with
//! the same list later.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use anyhow::{Context, Result, ensure};
use bolttorrent_core::{
    Category, Source,
    qb_import::{self, Found, GlobalLimits},
};
use parking_lot::Mutex;

use crate::{Services, state::AppState};

/// What there is to take over.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QbLook {
    /// Torrents in qBittorrent's list; 0 without a list.
    pub total: usize,
    /// Of them, not in BoltTorrent's list yet.
    pub fresh: usize,
    /// qBittorrent is open: the import waits for it to be closed.
    pub open: bool,
    /// Its list is in a database (an experimental option there), which is not read.
    pub database: bool,
    /// The network adapter qBittorrent was bound to ("Network interface" in its Advanced
    /// options): a VPN, usually. Intake may go another way.
    pub bound: Option<String>,
}

/// How the import went.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QbImported {
    pub added: usize,
    /// Of them, stopped because their files are not where qBittorrent left them.
    pub without_files: usize,
    /// In BoltTorrent's list before.
    pub already: usize,
    /// Name and reason of the ones left out.
    pub failed: Vec<(String, String)>,
}

/// Where qBittorrent keeps its things.
#[derive(Debug, Clone)]
struct Places {
    /// `%LOCALAPPDATA%\qBittorrent`: `BT_backup`, `torrents.db`.
    data: PathBuf,
    /// `%APPDATA%\qBittorrent`: `qBittorrent.ini`, `categories.json`.
    config: PathBuf,
}

impl Places {
    #[cfg(not(windows))]
    fn of_user() -> Option<Self> {
        let home = std::env::home_dir()?;
        Some(Self {
            data: home.join("Library/Application Support/qBittorrent"),
            config: home.join(".config/qBittorrent"),
        })
    }

    #[cfg(windows)]
    fn of_user() -> Option<Self> {
        let dir = |var: &str| Some(PathBuf::from(std::env::var_os(var)?).join("qBittorrent"));
        Some(Self {
            data: dir("LOCALAPPDATA")?,
            config: dir("APPDATA")?,
        })
    }

    fn backup(&self) -> PathBuf {
        self.data.join("BT_backup")
    }

    fn look(&self, have: &HashSet<String>, open: bool) -> QbLook {
        let hashes = qb_import::list(&self.backup()).unwrap_or_default();
        QbLook {
            total: hashes.len(),
            fresh: hashes.iter().filter(|h| !have.contains(*h)).count(),
            open,
            database: hashes.is_empty() && self.data.join("torrents.db").is_file(),
            bound: bound(&self.ini()),
        }
    }

    /// The text of `qBittorrent.ini`; empty without one.
    fn ini(&self) -> String {
        std::fs::read(self.config.join("qBittorrent.ini"))
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
    }

    /// The folder of one of its categories, when it has one of its own.
    fn category_folder(&self, name: &str) -> Option<PathBuf> {
        let text = std::fs::read(self.config.join("categories.json")).ok()?;
        let all: serde_json::Value = serde_json::from_slice(&text).ok()?;
        let same = |(n, v): (&String, _)| n.eq_ignore_ascii_case(name).then_some(v);
        let one: &serde_json::Value = all.get(name).or_else(|| all.as_object()?.iter().find_map(same))?;
        let folder = one.get("save_path")?.as_str()?;
        let folder = PathBuf::from(if cfg!(windows) {
            folder.trim().replace('/', "\\")
        } else {
            folder.trim().to_owned()
        });
        folder.is_absolute().then_some(folder)
    }
}

/// The adapter qBittorrent was bound to: its name, else its id. None: any.
fn bound(ini: &str) -> Option<String> {
    let value = |key: &str| {
        ini.lines()
            .filter_map(|l| l.trim().split_once('='))
            .find(|(k, _)| k.trim() == key)
            .map(|(_, v)| v.trim().trim_matches('"').to_owned())
            .filter(|v| !v.is_empty())
    };
    let id = value("Session\\Interface")?;
    Some(value("Session\\InterfaceName").unwrap_or(id))
}

/// Torrents done and all of them, while an import runs.
fn running() -> &'static Mutex<Option<(usize, usize)>> {
    static RUNNING: OnceLock<Mutex<Option<(usize, usize)>>> = OnceLock::new();
    RUNNING.get_or_init(Mutex::default)
}

/// Says that no import runs, however this one ended.
struct Done;

impl Drop for Done {
    fn drop(&mut self) {
        *running().lock() = None;
    }
}

impl Services {
    /// Looks at qBittorrent's list. Reads only names, so it is quick.
    pub async fn qb_look(&self) -> Result<QbLook> {
        let Some(places) = Places::of_user() else {
            return Ok(QbLook::default());
        };
        let have = listed(&self.state);
        Ok(tokio::task::spawn_blocking(move || places.look(&have, is_open())).await?)
    }

    /// Torrents done and all of them, while an import runs.
    pub fn qb_progress(&self) -> Option<(usize, usize)> {
        *running().lock()
    }

    /// Takes over every torrent of qBittorrent's that is not here yet, in the order of its
    /// queue. `stopped` adds them all stopped.
    pub async fn qb_import(&self, stopped: bool) -> Result<QbImported> {
        let places = Places::of_user().context("There is no qBittorrent on this computer")?;
        ensure!(
            !is_open(),
            "qBittorrent is open. Close it first: it saves its list when it quits"
        );
        import(&self.state, places, stopped).await
    }
}

/// The hashes in BoltTorrent's list.
fn listed(state: &AppState) -> HashSet<String> {
    let snap = state.engine.snapshot();
    snap.torrents.iter().map(|t| t.info_hash.clone()).collect()
}

async fn import(state: &Arc<AppState>, places: Places, stopped: bool) -> Result<QbImported> {
    let _done = {
        let mut running = running().lock();
        ensure!(running.is_none(), "The import is already running");
        *running = Some((0, 0));
        Done
    };
    let backup = places.backup();
    let hashes = qb_import::list(&backup)
        .with_context(|| format!("Could not read {}", backup.display()))?;
    ensure!(!hashes.is_empty(), "qBittorrent's list is empty");
    let limits = GlobalLimits::from_ini(&places.ini());
    let have = listed(state);
    let mut out = QbImported::default();
    let todo: Vec<String> = hashes.into_iter().filter(|h| !have.contains(h)).collect();
    tracing::info!("Import from qBittorrent: {} torrent(s)", todo.len());
    for (i, hash) in todo.iter().enumerate() {
        *running().lock() = Some((i, todo.len()));
        let (from, name) = (backup.clone(), hash.clone());
        let found =
            tokio::task::spawn_blocking(move || qb_import::read(&from, &name, limits)).await?;
        let (name, result) = match found {
            Ok(found) => (found.name.clone(), add(state, &places, found, stopped).await),
            Err(e) => (hash.clone(), Err(e)),
        };
        match result {
            Ok(Added::New) => out.added += 1,
            Ok(Added::WithoutFiles) => {
                out.added += 1;
                out.without_files += 1;
            }
            Ok(Added::Already) => out.already += 1,
            Err(e) => {
                tracing::warn!("Import from qBittorrent: \"{name}\" left out: {e:#}");
                out.failed.push((name, format!("{e:#}")));
            }
        }
    }
    tracing::info!(
        "Import from qBittorrent: {} added, {} already in the list, {} left out",
        out.added,
        out.already,
        out.failed.len()
    );
    Ok(out)
}

enum Added {
    New,
    WithoutFiles,
    Already,
}

async fn add(
    state: &Arc<AppState>,
    places: &Places,
    found: Found,
    stopped: bool,
) -> Result<Added> {
    // qBittorrent files a hybrid torrent under its other hash, so its name alone does not say.
    if listed(state).contains(&found.info_hash) {
        return Ok(Added::Already);
    }
    let lost = found.files_lost();
    let mut request = found.request;
    if let Some(name) = &found.category {
        let name = category(state, name, places.category_folder(name)).await?;
        request.opts.category = Some(name);
    }
    request.start_paused |= stopped || lost;
    if lost {
        tracing::warn!(
            "Import from qBittorrent: the files of \"{}\" are not in {}, so it is added stopped",
            found.name,
            request.folder.display()
        );
    }
    // The engine reads a .torrent from a file and keeps its own copy of it.
    let file = Temp(
        state
            .engine
            .data_dir()
            .join(format!("import-{}.torrent", found.info_hash)),
    );
    tokio::fs::write(&file.0, &found.torrent)
        .await
        .with_context(|| format!("Could not save {}", file.0.display()))?;
    request.source = Source::File(file.0.clone());
    state.engine.add_request(request).await?;
    Ok(if lost {
        Added::WithoutFiles
    } else {
        Added::New
    })
}

/// A file removed when it is not needed any more.
struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The category of that name here (names that differ only in capital letters are one category
/// in BoltTorrent); made when there is none.
async fn category(state: &Arc<AppState>, name: &str, folder: Option<PathBuf>) -> Result<String> {
    let name = name.trim();
    let mut all = state.engine.snapshot().settings.categories.clone();
    if let Some(here) = all.iter().find(|c| c.name.eq_ignore_ascii_case(name)) {
        return Ok(here.name.clone());
    }
    all.push(Category {
        name: name.to_owned(),
        folder,
    });
    state.engine.set_categories(all).await?;
    Ok(name.to_owned())
}

/// qBittorrent runs on this computer.
#[cfg(windows)]
fn is_open() -> bool {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, INVALID_HANDLE_VALUE},
        System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
    };
    // SAFETY: the snapshot handle is checked and closed; the entry is a plain struct whose size
    // is set as the API asks.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = false;
        let mut more = Process32FirstW(snap, &mut e);
        while more != 0 && !found {
            let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(0);
            found = is_qbittorrent(&String::from_utf16_lossy(&e.szExeFile[..len]));
            more = Process32NextW(snap, &mut e);
        }
        CloseHandle(snap);
        found
    }
}

#[cfg(not(windows))]
fn is_open() -> bool {
    // The programs of this user, by name only.
    std::process::Command::new("/bin/ps")
        .args(["-x", "-c", "-o", "comm="])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| is_qbittorrent(l.trim())))
}

fn is_qbittorrent(exe: &str) -> bool {
    Path::new(exe)
        .file_stem()
        .is_some_and(|s| s.to_string_lossy().to_ascii_lowercase().starts_with("qbittorrent"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bolttorrent_core::{Config, Engine, Kind, LimitChoice, PauseReason, SystemProbe};

    fn text(s: &str) -> String {
        format!("{}:{s}", s.len())
    }

    /// A finished one-file torrent of qBittorrent's: the two files of `BT_backup`. Returns its
    /// hash.
    fn put(places: &Places, name: &str, save_path: &Path, category: &str) -> String {
        let info = format!(
            "d6:lengthi5e4:name{}12:piece lengthi16384e6:pieces20:{}e",
            text(name),
            "x".repeat(20)
        );
        let torrent = format!("d4:info{info}e");
        let hash = bolttorrent_core::qb_import::info_hash(torrent.as_bytes()).unwrap();
        let resume = format!(
            "d10:added_timei1700000000e12:auto_managedi1e14:completed_timei1700000100e6:pausedi0e\
             6:pieces1:\u{1}12:qBt-category{}9:save_path{}14:total_uploadedi9e8:trackersll{}eee",
            text(category),
            text(&save_path.display().to_string().replace('\\', "/")),
            text("http://tracker.test/announce"),
        );
        let backup = places.backup();
        std::fs::create_dir_all(&backup).unwrap();
        std::fs::write(backup.join(format!("{hash}.torrent")), torrent).unwrap();
        std::fs::write(backup.join(format!("{hash}.fastresume")), resume).unwrap();
        hash
    }

    #[tokio::test]
    async fn the_list_of_qbittorrent_comes_over_once_and_stays_there() {
        let tmp = tempfile::tempdir().unwrap();
        let at = |name: &str| tmp.path().join(name);
        let places = Places {
            data: at("local"),
            config: at("roaming"),
        };
        let films = at("Films");
        std::fs::create_dir_all(&films).unwrap();
        std::fs::create_dir_all(&places.config).unwrap();
        std::fs::write(films.join("film.mkv"), b"12345").unwrap();
        let there = put(&places, "film.mkv", &films, "Movies");
        let lost = put(&places, "gone.mkv", &films, "movies");
        std::fs::write(
            places.backup().join(format!("{}.fastresume", "a".repeat(40))),
            b"damaged",
        )
        .unwrap();
        std::fs::write(
            places.config.join("qBittorrent.ini"),
            "[BitTorrent]\r\nSession\\GlobalMaxRatio=2\r\n",
        )
        .unwrap();
        let folder = films.display().to_string().replace('\\', "/");
        std::fs::write(
            places.config.join("categories.json"),
            serde_json::json!({"Movies": {"save_path": folder}}).to_string(),
        )
        .unwrap();

        let config = Config {
            data_dir: Some(at("data")),
            ..Config::default()
        };
        let rt = tokio::runtime::Handle::current();
        let probe = Arc::new(SystemProbe::new(config.interface.clone()));
        let engine = Arc::new(Engine::start_offline(config, probe, rt.clone()).unwrap());
        let logging = crate::Logging::install("info");
        let services = Services::new(engine, rt, &at("config.toml"), logging, true);
        let look = || places.look(&listed(&services.state), false);
        assert_eq!((look().total, look().fresh, look().database), (3, 3, false));

        let done = import(&services.state, places.clone(), false).await.unwrap();
        assert_eq!((done.added, done.without_files, done.already), (2, 1, 0));
        assert_eq!(done.failed.len(), 1, "{:?}", done.failed);
        let snap = services.snapshot();
        let row = |hash: &str| {
            let found = snap.torrents.iter().find(|t| t.info_hash == hash);
            found.unwrap().clone()
        };
        let film = row(&there);
        assert_eq!((film.kind, film.folder.as_path()), (Kind::Intake, films.as_path()));
        assert_eq!(film.pause_reason, None);
        assert_eq!(
            row(&lost).pause_reason,
            Some(PauseReason::Manual),
            "without its file it would be downloaded again"
        );
        assert_eq!(snap.settings.categories.len(), 1, "one category, not two");
        let category = Some(snap.settings.categories[0].name.clone());
        assert_eq!((&film.category, &row(&lost).category), (&category, &category));
        assert_eq!(film.uploaded_bytes, 9);
        assert_eq!(film.share.ratio, LimitChoice::Own(2.));
        assert_eq!(snap.settings.categories[0].folder.as_deref(), Some(films.as_path()));

        // A second time only the damaged one is left to try, and qBittorrent's files are as
        // they were.
        assert_eq!(look().fresh, 1);
        let again = import(&services.state, places.clone(), false).await.unwrap();
        assert_eq!((again.added, again.failed.len()), (0, 1));
        assert_eq!(std::fs::read_dir(places.backup()).unwrap().count(), 5);
        assert!(services.qb_progress().is_none());
        let leftovers = std::fs::read_dir(at("data")).unwrap().flatten();
        assert!(
            !leftovers.into_iter().any(|e| e.file_name().to_string_lossy().starts_with("import-")),
            "the temporary .torrent files are gone"
        );
        services.shutdown().await;
    }

    #[test]
    fn the_adapter_it_was_bound_to_is_read() {
        let of = |lines: &str| bound(&format!("[BitTorrent]\r\n{lines}\r\n"));
        let both = "Session\\Interface={1A-2B}\r\nSession\\InterfaceName=My VPN";
        assert_eq!(of(both).as_deref(), Some("My VPN"));
        assert_eq!(of("Session\\Interface={1A-2B}").as_deref(), Some("{1A-2B}"));
        assert_eq!(of("Session\\Interface=\r\nSession\\InterfaceName="), None);
        assert_eq!(of("Session\\Port=1"), None);
    }

    #[test]
    fn qbittorrent_is_known_by_its_exe() {
        for exe in ["qbittorrent.exe", "qBittorrent.exe", "qbittorrent-nox.exe"] {
            assert!(is_qbittorrent(exe), "{exe}");
        }
        assert!(!is_qbittorrent("bolttorrent.exe") && !is_qbittorrent(""));
    }

    #[test]
    fn a_list_in_the_database_is_said() {
        let tmp = tempfile::tempdir().unwrap();
        let places = Places {
            data: tmp.path().into(),
            config: tmp.path().into(),
        };
        assert_eq!(places.look(&HashSet::new(), false), QbLook::default());
        std::fs::write(tmp.path().join("torrents.db"), b"x").unwrap();
        assert!(places.look(&HashSet::new(), false).database);
    }
}
