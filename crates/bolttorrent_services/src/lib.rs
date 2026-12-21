//! BoltTorrent app services shared by desktop windows.

mod achievements;
mod alerts;
mod automation;
pub mod behaviour;
pub mod log_file;
mod commands;
mod content;
mod dpapi;
mod feed;
mod files;
mod limits;
mod logs;
#[cfg(target_os = "macos")]
pub mod mac;
mod mailer;
mod netx;
mod i2p;
mod notify;
mod peerinfo;
mod pieces;
pub mod plugins;
mod qb_import;
#[cfg(any(windows, target_os = "macos"))]
mod power;
mod programs;
mod rss;
mod rss_match;
mod rss_qb;
mod schedule;
mod search;
mod server;
mod state;
pub mod sys;
pub mod update;
#[cfg(test)]
mod testserver;
mod watch;
mod webui;
/// Start with Windows, the .torrent / magnet handlers and the notification sender: shared with
/// the installer (`bolttorrent-setup`), so they live in a crate of their own.
use bolttorrent_winint as winint;
pub mod wire;

use std::{path::Path, sync::Arc, time::Duration};

use bolttorrent_core::{Engine, Snapshot, TorrentRow};
use tokio::{runtime::Handle, sync::broadcast};

pub use achievements::{
    Award, AwardGroup, AwardRule, AwardState, Book, Facts, Metric, Observed, RULES, Tier, Unit,
};
pub use alerts::{Alerts, Mail, MailSecurity};
pub use commands::TorrentExport;
pub use logs::{LogLine, Logging};
pub use notify::{APP_ID, ICON_PNG, check_program, program_warning, set_notification_localizer};
pub use plugins::{
    PluginSearchPage, PluginSettings, PluginUpdated, PluginsView, PythonState, PythonStatus,
    SavedFilter, SavedTab, SearchPlugin, SearchSession,
};
pub use qb_import::{QbImported, QbLook};
pub use rss::{
    FOLDER_SEP, FeedOp, MAX_MAX_ARTICLES, PreviewItem, RssOptions, clean_folder, rule_preview,
    validate_expr,
};
pub use rss::{NO_FEEDS, RssFeed, RssItem, Rule, validate_pattern};
pub use rss_match::{
    DEFAULT_SMART_FILTERS, matches_episode_filter, valid_episode_filter, validate_smart_filters,
};
pub use rss_qb::{export as rules_to_qb, import as rules_from_qb};
pub use schedule::{Schedule, ScheduleNow};
pub use search::{Found, Hit, Indexer, IndexerError};
pub use server::is_media;
pub use state::DEFAULT_DISK_GUARD_MIN_GB;
pub use state::{AfterDone, AppSettings, merge_settings, saved_log_level, update_window_json};
pub use webui::{
    AddressChoice, DynDnsService, Engines, SearchCategory, SearchFuture, SearchProvider, SearchRun,
    WebSearchPlugin, WebSearchResult, WebUiSettings,
    WebUiStatus,
    WebUiView,
};
pub use winint::{Assoc, quit};

use state::AppState;

#[derive(Clone)]
pub enum ServiceEvent {
    Snapshot(Arc<Snapshot>),
    Log(Vec<LogLine>),
    RssChanged,
    AfterDone {
        action: AfterDone,
        seconds: u64,
    },
    AfterDoneCancelled,
    /// What to do after the downloads is "nothing" again: the choice was used, or its countdown
    /// was cancelled by the user.
    AfterDoneOver,
    OpenItems(Vec<String>),
    DiskGuardPaused {
        volume: String,
    },
    ShowRequested,
    AppSettingsChanged,
    ExitRequested,
    /// Every achievement, when an unlock or a progress changed.
    Achievements(Vec<AwardState>),
    /// What is known of a new version of BoltTorrent changed.
    Update(Box<update::UpdateView>),
}

/// Shared application state. Background tasks use the supplied runtime for their lifetime.
#[derive(Clone)]
pub struct Services {
    state: Arc<AppState>,
}

impl Services {
    /// Settings are loaded from the engine's data directory. Background mode suppresses
    /// desktop notifications, completion programs and changes to Windows integration.
    pub fn new(
        engine: Arc<Engine>,
        rt: Handle,
        config_path: &Path,
        logging: Logging,
        background: bool,
    ) -> Self {
        Self {
            state: Arc::new(AppState::new(engine, rt, config_path, background, logging)),
        }
    }

    /// Starts the loopback listeners and background jobs. Call subscribe first to receive the
    /// initial snapshot and startup events. Repeated calls share the same listeners and jobs.
    pub async fn start(&self) -> anyhow::Result<()> {
        let state = self.state.clone();
        self.state
            .rt
            .spawn(async move {
                state
                    .started
                    .get_or_try_init(|| start_tasks(&state))
                    .await?;
                Ok(())
            })
            .await?
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ServiceEvent> {
        self.state.events.subscribe()
    }

    /// Forwards paths and magnets received from a launch to the attached window.
    pub fn open_items(&self, items: Vec<String>) {
        if !items.is_empty() {
            let _ = self.state.events.send(ServiceEvent::OpenItems(items));
        }
    }

    pub fn quiet_upload_bps(&self) -> u64 {
        self.state.quiet_upload_bps
    }

    /// The copy of `window.json` made at this start, because some of it could not be read and
    /// went back to the defaults.
    pub fn damaged_settings(&self) -> Option<std::path::PathBuf> {
        self.state.damaged.clone()
    }

    /// The ports of Air and Intake that config.toml sets.
    pub fn fixed_ports(&self) -> (Option<u16>, Option<u16>) {
        self.state.engine.fixed_ports()
    }

    pub fn network(&self) -> (bool, bool) {
        self.state.engine.network()
    }

    /// The name of Air's adapter: chosen in the window, else `interface` of config.toml.
    pub fn adapter_name(&self) -> String {
        self.state.engine.air_adapter()
    }

    pub fn content_hint(&self, torrent: &TorrentRow) -> &'static str {
        self.state.content_hint(torrent)
    }

    /// `shutdown` while Windows is closing, which gives a program a few seconds: the list is
    /// saved first, and the rest gets what is left of `wait`.
    pub async fn shutdown_within(&self, wait: Duration) {
        self.state.achievements.flush();
        let engine = &self.state.engine;
        if tokio::time::timeout(wait, engine.shutdown_with_timeout(wait))
            .await
            .is_err()
        {
            tracing::warn!("The system is closing: BoltTorrent did not finish in {wait:?}");
        }
    }

    /// Saves the torrent list and stops the engine's sessions before the runtime is dropped.
    pub async fn shutdown(&self) {
        #[cfg(any(windows, target_os = "macos"))]
        {
            let monitor = self.state.power.lock().take();
            if let Some(monitor) = monitor {
                monitor.stop().await;
            }
        }
        self.state.achievements.flush();
        // "Session shutdown timeout" (Advanced): None waits as long as closing takes.
        let limit = self.state.settings.lock().behaviour.shutdown_timeout_secs;
        match limit {
            Some(secs) => {
                let wait = Duration::from_secs(u64::from(secs));
                self.state.engine.shutdown_with_timeout(wait).await;
            }
            None => self.state.engine.shutdown().await,
        }
    }
}

async fn start_tasks(state: &Arc<AppState>) -> anyhow::Result<()> {
    let token = server::token();
    let (port, _) = server::start_player(state.clone(), token.clone()).await?;
    *state.streams.lock() = Some(server::Streams { port, token });
    sync_save_path(state).await;
    state.rt.spawn(watch::run(state.clone()));
    {
        let _turn = state.settings_lock.lock().await;
        let settings = state.settings.lock().clone();
        if settings.api_enabled && state.api_task.lock().is_none() {
            match server::bind_api(settings.api_port).await {
                Ok(listener) => replace_api(state, Some(listener)).await,
                Err(e) => tracing::warn!("Could not start local API: {e:#}"),
            }
        }
    }
    automation::start(state);
    webui::sync(state).await;
    webui::start_jobs(state);
    #[cfg(any(windows, target_os = "macos"))]
    if !state.background && !cfg!(test) {
        *state.power.lock() = Some(power::Monitor::start(state));
    }

    let st = state.clone();
    state.rt.spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let fresh = st.logging.buffer.take_fresh();
            if !fresh.is_empty() {
                let _ = st.events.send(ServiceEvent::Log(fresh));
            }
        }
    });
    let st = state.clone();
    state.rt.spawn(async move {
        let mut rx = st.engine.subscribe();
        loop {
            let snap = rx.borrow_and_update().clone();
            state::watch_after_done(&st, &snap);
            let _ = st.events.send(ServiceEvent::Snapshot(snap));
            if rx.changed().await.is_err() {
                break;
            }
        }
    });
    achievements::start(state);
    update::start(state);
    Ok(())
}

/// Tells the engine the download folder, where downloads in automatic mode without a category
/// folder go (it acts only when the folder changed).
async fn sync_save_path(state: &Arc<AppState>) {
    let dir = state.settings.lock().download_dir.clone();
    let dir = (!dir.trim().is_empty()).then(|| std::path::PathBuf::from(dir.trim()));
    if let Err(e) = state.engine.set_save_path(dir).await {
        tracing::warn!("Downloads in automatic mode did not follow the new download folder: {e:#}");
    }
}

/// Called under settings_lock with the replacement port already bound.
async fn replace_api(state: &Arc<AppState>, listener: Option<tokio::net::TcpListener>) {
    let old = state.api_task.lock().take();
    if let Some(listener) = listener {
        let token = state
            .streams
            .lock()
            .as_ref()
            .map(|s| s.token.clone())
            .unwrap_or_else(server::token);
        let port = state.settings.lock().api_port;
        let task = server::start_api(state.clone(), listener, token);
        *state.api_task.lock() = Some(task);
        tracing::info!("Local API: http://127.0.0.1:{port}/");
    }
    if let Some(task) = old {
        task.abort();
        let _ = task.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bolttorrent_core::{Config, SystemProbe};

    fn offline(data: &Path) -> Services {
        let config = Config {
            data_dir: Some(data.into()),
            ..Config::default()
        };
        let rt = Handle::current();
        let probe = Arc::new(SystemProbe::new(config.interface.clone()));
        let engine = Arc::new(Engine::start_offline(config, probe, rt.clone()).unwrap());
        Services::new(
            engine,
            rt,
            &data.join("config.toml"),
            Logging::install("info"),
            true,
        )
    }

    #[tokio::test]
    async fn failed_window_save_leaves_running_settings_unchanged() {
        let data = tempfile::tempdir().unwrap();
        let services = offline(data.path());
        let file = data.path().join("window.json");
        std::fs::write(&file, b"{broken").unwrap();
        let before = services.app_settings();
        let next = AppSettings {
            after_done: AfterDone::Shutdown,
            watch_enabled: !before.watch_enabled,
            download_dir: "uncommitted".into(),
            ..before.clone()
        };
        assert!(services.set_app_settings(next).await.is_err());
        assert_eq!(
            serde_json::to_value(services.app_settings()).unwrap(),
            serde_json::to_value(before).unwrap()
        );
        assert_eq!(std::fs::read(file).unwrap(), b"{broken");
        services.shutdown().await;
    }

    /// One bad value used to put every setting back to its default, and the next save wrote
    /// those over the file.
    #[tokio::test]
    async fn a_bad_value_in_window_json_costs_only_itself() {
        let data = tempfile::tempdir().unwrap();
        let file = data.path().join("window.json");
        let hash = crate::behaviour::hash_password("secret");
        let old = serde_json::json!({
            "lang": "ru",
            "download_dir": "D:\\Films",
            "notify_done": "yes",
            "watch_dirs": ["D:\\A", 5, "D:\\B"],
            "schedule": {"enabled": true, "from": "01:00", "to": 7, "days": [1, 2]},
            "behaviour": {"lock_hash": hash, "refresh_ms": "often", "confirm_remove": false},
        })
        .to_string();
        std::fs::write(&file, &old).unwrap();
        let services = offline(data.path());
        let s = services.app_settings();
        assert_eq!((s.download_dir.as_str(), s.notify_done), ("D:\\Films", false));
        assert_eq!(s.watch_dirs, ["D:\\A", "D:\\B"]);
        assert!(s.schedule.enabled && s.schedule.from == "01:00" && s.schedule.days == [1, 2]);
        assert_eq!(s.behaviour.lock_hash.as_ref(), Some(&hash), "the lock still locks");
        assert!(!s.behaviour.confirm_remove);
        let bad = services.damaged_settings().expect("the user is told");
        assert_eq!(std::fs::read_to_string(&bad).unwrap(), old);
        // The next save keeps the window's own keys.
        services
            .set_app_settings(AppSettings { notify_done: true, ..s })
            .await
            .unwrap();
        services.shutdown().await;
        let json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!((&json["lang"], &json["notify_done"]), (&"ru".into(), &true.into()));
        assert!(offline(data.path()).damaged_settings().is_none(), "said once");
    }

    /// A power cut can leave a file of zeros: the settings can be saved again.
    #[tokio::test]
    async fn a_window_json_of_zeros_is_set_aside_and_saves_work() {
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join("window.json"), [0u8; 64]).unwrap();
        let services = offline(data.path());
        assert!(services.damaged_settings().is_some());
        let s = services.app_settings();
        services
            .set_app_settings(AppSettings { notify_done: true, ..s })
            .await
            .unwrap();
        services.shutdown().await;
        assert!(offline(data.path()).app_settings().notify_done);
    }

    /// The window saves what it changed, not its whole copy: what the Web UI or the local API
    /// changed since the window read the settings stays.
    #[tokio::test]
    async fn a_window_with_old_settings_changes_only_what_it_meant_to() {
        let data = tempfile::tempdir().unwrap();
        let services = offline(data.path());
        let base = services.app_settings();
        let mut elsewhere = base.clone();
        elsewhere.download_dir = data.path().display().to_string();
        elsewhere.behaviour.confirm_remove = !base.behaviour.confirm_remove;
        services.set_app_settings(elsewhere.clone()).await.unwrap();

        let mut next = base.clone();
        next.notify_done = !base.notify_done;
        next.behaviour.speed_in_title = !base.behaviour.speed_in_title;
        next.watch_dirs = vec!["D:\\Watch".into()];
        services.change_app_settings(base.clone(), next).await.unwrap();
        let got = services.app_settings();
        assert_eq!(got.notify_done, !base.notify_done);
        assert_eq!(got.behaviour.speed_in_title, !base.behaviour.speed_in_title);
        assert_eq!(got.watch_dirs, ["D:\\Watch"]);
        assert_eq!(got.download_dir, elsewhere.download_dir, "changed elsewhere, kept");
        assert_eq!(got.behaviour.confirm_remove, !base.behaviour.confirm_remove);
        services.shutdown().await;
    }

    #[tokio::test]
    async fn a_log_off_saves_the_list_in_its_few_seconds() {
        let data = tempfile::tempdir().unwrap();
        let services = offline(data.path());
        let list = data.path().join("seeds.json");
        let _ = std::fs::remove_file(&list);
        services.shutdown_within(Duration::from_secs(3)).await;
        assert!(list.exists(), "saved");
        services.shutdown().await;
    }

    #[tokio::test]
    async fn api_stays_up_on_unrelated_edits_and_a_busy_replacement_port() {
        use tokio::net::{TcpListener, TcpStream};
        let data = tempfile::tempdir().unwrap();
        let services = offline(data.path());
        let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let spare = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = spare.local_addr().unwrap();
        drop(spare);
        let mut settings = services.app_settings();
        settings.api_enabled = true;
        settings.api_port = addr.port();
        services.set_app_settings(settings.clone()).await.unwrap();
        let id = || services.state.api_task.lock().as_ref().unwrap().id();
        let original = id();
        settings.notify_done = !settings.notify_done;
        services.set_app_settings(settings.clone()).await.unwrap();
        assert_eq!(id(), original);
        settings.api_port = occupied.local_addr().unwrap().port();
        assert!(services.set_app_settings(settings.clone()).await.is_err());
        assert_eq!(id(), original);
        assert_eq!(services.app_settings().api_port, addr.port());
        let json = std::fs::read(data.path().join("window.json")).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&json).unwrap()["api_port"],
            addr.port()
        );
        TcpStream::connect(addr).await.unwrap();
        drop(occupied);
        services.set_app_settings(settings.clone()).await.unwrap();
        assert_ne!(id(), original);
        TcpStream::connect(("127.0.0.1", settings.api_port))
            .await
            .unwrap();
        settings.api_enabled = false;
        services.set_app_settings(settings).await.unwrap();
        assert!(services.state.api_task.lock().is_none());
        services.shutdown().await;
    }

    #[tokio::test]
    async fn startup_publishes_to_subscribers_and_reuses_the_player() {
        let data = tempfile::tempdir().unwrap();
        let settings_path = data.path().join("window.json");
        std::fs::write(&settings_path, r#"{"lang":"ru"}"#).unwrap();
        let config = Config {
            data_dir: Some(data.path().into()),
            ..Config::default()
        };
        let rt = Handle::current();
        let probe = Arc::new(SystemProbe::new(config.interface.clone()));
        let engine = Arc::new(Engine::start_offline(config, probe, rt.clone()).unwrap());
        let services = Services::new(
            engine,
            rt,
            &data.path().join("config.toml"),
            Logging::install("info"),
            true,
        );
        let mut events = services.subscribe();
        services.start().await.unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), events.recv())
                .await
                .unwrap()
                .unwrap(),
            ServiceEvent::Snapshot(_)
        ));

        let url = services.stream_url("hash", 0).unwrap();
        services.clone().start().await.unwrap();
        assert_eq!(services.stream_url("hash", 0).unwrap(), url);

        let mut events = services.subscribe();
        let items = vec!["a.torrent".to_owned(), "magnet:?xt=1".to_owned()];
        services.open_items(items.clone());
        assert!(matches!(
            events.try_recv().unwrap(),
            ServiceEvent::OpenItems(opened) if opened == items
        ));

        let settings = services.app_settings();
        assert!(settings.keep_awake && settings.disk_guard);
        assert_eq!(settings.disk_guard_min_gb, 2);
        services
            .set_app_settings(AppSettings {
                keep_awake: false,
                disk_guard: false,
                disk_guard_min_gb: 5,
                ..settings
            })
            .await
            .unwrap();
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(settings_path).unwrap()).unwrap();
        assert_eq!(saved["lang"], "ru");
        assert_eq!(saved["keep_awake"], false);
        assert_eq!(saved["disk_guard"], false);
        assert_eq!(saved["disk_guard_min_gb"], 5);
        services.shutdown().await;
    }
}
