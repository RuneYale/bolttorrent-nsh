//! Reactive NSH `Signal`-backed application state and backend action dispatch.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nsh_core::prelude::*;

use crate::{
    api::{
        AddRequest, AfterDone, AppSettings, AwardState, Backend, BackendEvent, ChartSpan, History,
        Kind, LogLine, Preview, SessionStats, Snapshot, Source, SpeedMode, UpdateView,
    },
    i18n::{self, Lang},
    state::Prefs,
    theme::{Look, ThemeMode},
};

const MAX_LOG_LINES: usize = 2000;
static NEXT_TOAST_ID: AtomicU64 = AtomicU64::new(1);

/// Top-level screen tabs in the Tablo title bar / Classic navigation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ActiveTab {
    #[default]
    Torrents,
    Air,
    Downloads,
    Stats,
    Rss,
    Search,
    Achievements,
    Settings,
}

/// Filter chip in the torrent list header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TorrentFilter {
    #[default]
    All,
    Active,
    Waiting,
    Done,
    Attention,
}

/// Sort column in the torrent list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SortBy {
    #[default]
    State,
    Name,
    Speed,
    Size,
    Progress,
    Added,
    Ratio,
}

/// List presentation mode in Tablo.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ListViewMode {
    #[default]
    Rows,
    Table,
}

/// Active tab inside the torrent Details panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DetailsTab {
    #[default]
    Overview,
    Journal,
    Peers,
    Trackers,
    Sources,
    Files,
    Pieces,
    Options,
}

/// Active section in the Settings screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SettingsSection {
    #[default]
    General,
    Appearance,
    Downloads,
    Air,
    Speed,
    Connection,
    BitTorrent,
    Categories,
    Rss,
    Search,
    WebUi,
    Alerts,
    Logs,
    About,
}

/// Modal dialogs opened over the main window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActiveDialog {
    AddTorrent { initial_source: Option<String> },
    AddLinks,
    CreateTorrent,
    RemoveConfirm { hashes: Vec<String> },
    SpeedLimits,
    Health,
    Relocate { hash: String, is_air: bool },
    Rename { hash: String, current_name: String },
    About,
    LookPicker,
    QbImport,
}

/// Toast notification severity.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastTone {
    Info,
    Success,
    Warning,
    Error,
}

/// Transient toast notification displayed above the status bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Toast {
    pub id: u64,
    pub message: String,
    pub tone: ToastTone,
}

/// Countdown state for `AfterDone` power action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AfterDoneCountdown {
    pub action: AfterDone,
    pub seconds: u64,
}

/// Root reactive state shared across all NSH views.
///
/// Cheap to clone (`Arc` + NSH `Signal` handles are Copy).
#[derive(Clone)]
pub struct AppState {
    pub backend: Arc<dyn Backend>,
    pub prefs_path: Option<PathBuf>,
    pub is_demo: bool,

    // Core backend telemetry
    pub snapshot: Signal<Option<Arc<Snapshot>>>,
    pub app_settings: Signal<Option<AppSettings>>,
    pub session_stats: Signal<Option<SessionStats>>,
    pub free_space: Signal<Option<u64>>,
    pub history: Signal<Option<History>>,
    pub chart_span: Signal<ChartSpan>,
    pub logs: Signal<Vec<LogLine>>,
    pub rss_rev: Signal<u64>,
    pub achievements: Signal<Vec<AwardState>>,
    pub update_view: Signal<UpdateView>,
    pub after_done_countdown: Signal<Option<AfterDoneCountdown>>,
    pub disk_guard_volume: Signal<Option<String>>,

    // Appearance & localization
    pub lang: Signal<Lang>,
    pub look: Signal<Look>,
    pub theme_mode: Signal<ThemeMode>,
    pub preset: Signal<Option<String>>,

    // Navigation & selection
    pub active_tab: Signal<ActiveTab>,
    pub selected_hash: Signal<Option<String>>,
    pub selected_hashes: Signal<Vec<String>>,
    pub filter: Signal<TorrentFilter>,
    pub search_query: Signal<String>,
    pub sort_by: Signal<SortBy>,
    pub sort_asc: Signal<bool>,
    pub category_filter: Signal<Option<String>>,
    pub view_mode: Signal<ListViewMode>,
    pub hero_compact: Signal<bool>,

    // Panels, overlays & dialogs
    pub details_open: Signal<bool>,
    pub details_tab: Signal<DetailsTab>,
    pub settings_section: Signal<SettingsSection>,
    pub active_dialog: Signal<Option<ActiveDialog>>,
    pub palette_open: Signal<bool>,
    pub toasts: Signal<Vec<Toast>>,
}

impl AppState {
    /// Creates reactive signals initialized from `prefs` and starts background
    /// event pumping + periodic polling on the NSH engine thread.
    pub fn new(backend: Arc<dyn Backend>, prefs: Prefs, prefs_path: Option<PathBuf>) -> Self {
        i18n::set_lang(prefs.lang);
        let is_demo = backend.is_demo();
        let update_view = backend.update_view();

        let state = Self {
            backend,
            prefs_path,
            is_demo,

            snapshot: signal(None),
            app_settings: signal(None),
            session_stats: signal(None),
            free_space: signal(None),
            history: signal(None),
            chart_span: signal(ChartSpan::HalfHour),
            logs: signal(Vec::new()),
            rss_rev: signal(0),
            achievements: signal(Vec::new()),
            update_view: signal(update_view),
            after_done_countdown: signal(None),
            disk_guard_volume: signal(None),

            lang: signal(prefs.lang),
            look: signal(prefs.look),
            theme_mode: signal(prefs.theme_mode),
            preset: signal(prefs.preset),

            active_tab: signal(ActiveTab::Torrents),
            selected_hash: signal(None),
            selected_hashes: signal(Vec::new()),
            filter: signal(TorrentFilter::All),
            search_query: signal(String::new()),
            sort_by: signal(SortBy::State),
            sort_asc: signal(false),
            category_filter: signal(None),
            view_mode: signal(if prefs.table_mode {
                ListViewMode::Table
            } else {
                ListViewMode::Rows
            }),
            hero_compact: signal(prefs.hero_compact),

            details_open: signal(false),
            details_tab: signal(DetailsTab::Overview),
            settings_section: signal(SettingsSection::General),
            active_dialog: signal(None),
            palette_open: signal(false),
            toasts: signal(Vec::new()),
        };

        state.start_event_pump();
        state.bootstrap_initial_data();
        state
    }

    fn persist_prefs(&self) {
        let prefs = Prefs {
            lang: self.lang.get_untracked(),
            look: self.look.get_untracked(),
            theme_mode: self.theme_mode.get_untracked(),
            preset: self.preset.get_untracked(),
            hero_compact: self.hero_compact.get_untracked(),
            table_mode: self.view_mode.get_untracked() == ListViewMode::Table,
        };
        prefs.save_to(self.prefs_path.as_deref());
    }

    fn start_event_pump(&self) {
        let rx = self.backend.events();
        let st = self.clone();
        spawn(async move {
            while let Ok(ev) = rx.recv().await {
                match ev {
                    BackendEvent::Snapshot(snap) => {
                        st.snapshot.set(Some(snap));
                    }
                    BackendEvent::Log(mut lines) => {
                        st.logs.update(|buf| {
                            buf.append(&mut lines);
                            if buf.len() > MAX_LOG_LINES {
                                let excess = buf.len() - MAX_LOG_LINES;
                                buf.drain(0..excess);
                            }
                        });
                    }
                    BackendEvent::RssChanged => {
                        st.rss_rev.update(|n| *n = n.wrapping_add(1));
                    }
                    BackendEvent::Opened(items) => {
                        if let Some(first) = items.into_iter().next() {
                            st.active_dialog.set(Some(ActiveDialog::AddTorrent {
                                initial_source: Some(first),
                            }));
                        }
                    }
                    BackendEvent::DiskGuardPaused(vol) => {
                        st.disk_guard_volume.set(Some(vol.clone()));
                        st.push_toast(
                            format!("Disk space low on {vol}; downloads paused"),
                            ToastTone::Warning,
                        );
                    }
                    BackendEvent::AfterDone { action, seconds } => {
                        st.after_done_countdown
                            .set(Some(AfterDoneCountdown { action, seconds }));
                    }
                    BackendEvent::AfterDoneCancelled | BackendEvent::AfterDoneOver => {
                        st.after_done_countdown.set(None);
                    }
                    BackendEvent::Achievements(list) => {
                        st.achievements.set(list);
                    }
                    BackendEvent::Update(view) => {
                        st.update_view.set(*view);
                    }
                }
            }
        });
    }

    fn bootstrap_initial_data(&self) {
        let st = self.clone();
        spawn(async move {
            let snap_fut = st.backend.snapshot();
            let settings_fut = st.backend.app_settings();
            let stats_fut = st.backend.session_stats();
            let hist_fut = st.backend.history(st.chart_span.get_untracked());
            let logs_fut = st.backend.logs();
            let awards_fut = st.backend.achievements();

            if let Ok(snap) = snap_fut.await {
                st.snapshot.set(Some(Arc::new(snap)));
            }
            if let Ok(s) = settings_fut.await {
                let dl_dir = s.download_dir.clone();
                st.app_settings.set(Some(s));
                if !dl_dir.is_empty()
                    && let Ok(free) = st.backend.free_space(&dl_dir).await
                {
                    st.free_space.set(free);
                }
            }
            if let Ok(stats) = stats_fut.await {
                st.session_stats.set(Some(stats));
            }
            if let Ok(hist) = hist_fut.await {
                st.history.set(Some(hist));
            }
            if let Ok(logs) = logs_fut.await {
                st.logs.set(logs);
            }
            if let Ok(awards) = awards_fut.await {
                st.achievements.set(awards);
            }
        });

        // 2-second session stats poll
        let st_stats = self.clone();
        spawn(async move {
            loop {
                timer(Duration::from_secs(2)).await;
                if let Ok(stats) = st_stats.backend.session_stats().await {
                    st_stats.session_stats.set(Some(stats));
                }
            }
        });

        // 30-second free disk space poll
        let st_space = self.clone();
        spawn(async move {
            loop {
                timer(Duration::from_secs(30)).await;
                let dl_dir = st_space
                    .app_settings
                    .get_untracked()
                    .map(|s| s.download_dir)
                    .unwrap_or_default();
                if !dl_dir.is_empty()
                    && let Ok(free) = st_space.backend.free_space(&dl_dir).await
                {
                    st_space.free_space.set(free);
                }
            }
        });
    }

    // ---- UI & Preference Mutators ------------------------------------------------------------

    pub fn set_lang(&self, lang: Lang) {
        i18n::set_lang(lang);
        self.lang.set(lang);
        self.persist_prefs();
    }

    pub fn set_look(&self, look: Look) {
        self.look.set(look);
        self.persist_prefs();
    }

    pub fn set_theme_mode(&self, mode: ThemeMode) {
        self.theme_mode.set(mode);
        self.persist_prefs();
    }

    pub fn set_preset(&self, preset: Option<String>) {
        self.preset.set(preset);
        self.persist_prefs();
    }

    pub fn set_view_mode(&self, mode: ListViewMode) {
        self.view_mode.set(mode);
        self.persist_prefs();
    }

    pub fn toggle_hero_compact(&self) {
        self.hero_compact.update(|v| *v = !*v);
        self.persist_prefs();
    }

    pub fn select_torrent(&self, hash: Option<String>) {
        self.selected_hash.set(hash.clone());
        match hash {
            Some(h) => {
                self.selected_hashes.set(vec![h]);
                self.details_open.set(true);
            }
            None => {
                self.selected_hashes.set(Vec::new());
                self.details_open.set(false);
            }
        }
    }

    pub fn open_dialog(&self, dialog: ActiveDialog) {
        self.active_dialog.set(Some(dialog));
    }

    pub fn close_dialog(&self) {
        self.active_dialog.set(None);
    }

    pub fn push_toast(&self, message: impl Into<String>, tone: ToastTone) {
        let id = NEXT_TOAST_ID.fetch_add(1, Ordering::Relaxed);
        let toast = Toast {
            id,
            message: message.into(),
            tone,
        };
        self.toasts.update(|list| list.push(toast));

        let st = self.clone();
        spawn(async move {
            timer(Duration::from_secs(4)).await;
            st.dismiss_toast(id);
        });
    }

    pub fn dismiss_toast(&self, id: u64) {
        self.toasts.update(|list| list.retain(|t| t.id != id));
    }

    // ---- Backend Actions ---------------------------------------------------------------------

    pub fn refresh_session_stats(&self) {
        let st = self.clone();
        spawn(async move {
            if let Ok(stats) = st.backend.session_stats().await {
                st.session_stats.set(Some(stats));
            }
        });
    }

    pub fn set_chart_span(&self, span: ChartSpan) {
        self.chart_span.set(span);
        let st = self.clone();
        spawn(async move {
            if let Ok(hist) = st.backend.history(span).await {
                st.history.set(Some(hist));
            }
        });
    }

    pub fn set_paused(&self, hashes: Vec<String>, paused: bool) {
        let st = self.clone();
        spawn(async move {
            if let Err(e) = st.backend.set_paused(hashes, paused).await {
                st.push_toast(format!("{e:#}"), ToastTone::Error);
            }
        });
    }

    pub fn pause_all(&self, kind: Option<Kind>, paused: bool) {
        let st = self.clone();
        spawn(async move {
            if let Err(e) = st.backend.pause_all(kind, paused).await {
                st.push_toast(format!("{e:#}"), ToastTone::Error);
            }
        });
    }

    pub fn recheck(&self, hash: String) {
        let st = self.clone();
        spawn(async move {
            if let Err(e) = st.backend.recheck(&hash).await {
                st.push_toast(format!("{e:#}"), ToastTone::Error);
            }
        });
    }

    pub fn recheck_many(&self, hashes: Vec<String>) {
        let st = self.clone();
        spawn(async move {
            if let Err(e) = st.backend.recheck_many(hashes).await {
                st.push_toast(format!("{e:#}"), ToastTone::Error);
            }
        });
    }

    pub fn remove_many(&self, hashes: Vec<String>, delete_files: bool) {
        let st = self.clone();
        spawn(async move {
            match st.backend.remove_many(hashes.clone(), delete_files).await {
                Ok(_) => {
                    if let Some(sel) = st.selected_hash.get_untracked()
                        && hashes.contains(&sel)
                    {
                        st.select_torrent(None);
                    }
                }
                Err(e) => st.push_toast(format!("{e:#}"), ToastTone::Error),
            }
        });
    }

    pub fn preview_source(
        &self,
        source: Source,
        air_folder: Option<String>,
        kind: Kind,
        on_done: impl FnOnce(anyhow::Result<Preview>) + 'static,
    ) {
        let st = self.clone();
        spawn(async move {
            let res = st.backend.preview(source, air_folder, kind).await;
            on_done(res);
        });
    }

    pub fn add_torrent(&self, req: AddRequest) {
        let st = self.clone();
        spawn(async move {
            match st.backend.add(req).await {
                Ok(hash) => {
                    st.close_dialog();
                    st.select_torrent(Some(hash));
                }
                Err(e) => st.push_toast(format!("{e:#}"), ToastTone::Error),
            }
        });
    }

    pub fn set_speed_mode(&self, mode: SpeedMode) {
        let st = self.clone();
        spawn(async move {
            if let Err(e) = st.backend.set_speed_mode(mode).await {
                st.push_toast(format!("{e:#}"), ToastTone::Error);
            }
        });
    }

    pub fn set_limits(&self, upload_kib: Option<u32>, download_kib: Option<u32>) {
        let st = self.clone();
        spawn(async move {
            if let Err(e) = st.backend.set_limits(upload_kib, download_kib).await {
                st.push_toast(format!("{e:#}"), ToastTone::Error);
            }
        });
    }

    pub fn set_max_active(&self, n: u32) {
        let st = self.clone();
        spawn(async move {
            if let Err(e) = st.backend.set_max_active(n).await {
                st.push_toast(format!("{e:#}"), ToastTone::Error);
            }
        });
    }

    pub fn set_default_ratio(&self, ratio: Option<f32>) {
        let st = self.clone();
        spawn(async move {
            if let Err(e) = st.backend.set_default_ratio(ratio).await {
                st.push_toast(format!("{e:#}"), ToastTone::Error);
            }
        });
    }

    pub fn save_app_settings(&self, next: AppSettings) {
        let base = self.app_settings.get_untracked();
        self.app_settings.set(Some(next.clone()));
        let st = self.clone();
        spawn(async move {
            let res = match base {
                Some(b) => st.backend.edit_app_settings(b, next).await,
                None => st.backend.set_app_settings(next).await,
            };
            if let Err(e) = res {
                st.push_toast(format!("{e:#}"), ToastTone::Error);
            }
        });
    }

    pub fn reveal_path(&self, path: String) {
        let st = self.clone();
        spawn(async move {
            if let Err(e) = st.backend.reveal(&path).await {
                st.push_toast(format!("{e:#}"), ToastTone::Error);
            }
        });
    }

    pub fn cancel_after_done(&self) {
        let st = self.clone();
        spawn(async move {
            if let Err(e) = st.backend.cancel_after_done().await {
                st.push_toast(format!("{e:#}"), ToastTone::Error);
            }
        });
    }

    pub fn toggle_adapter(&self) {
        self.backend.toggle_adapter();
    }
}
