//! BoltTorrent desktop UI library mounted by both `nsh dev` / `nsh run` and `cargo run`.

pub mod api;
pub mod format;
pub mod i18n;
pub mod icons;
pub mod present;
pub mod state;
pub mod theme;
pub mod views;
pub mod zh_cn;

use std::{
    path::PathBuf,
    sync::{Arc, OnceLock},
};

use bolttorrent_core::{Config, Engine, SystemProbe};
use bolttorrent_services::{Logging, Services};
use nsh_core::{
    desktop::{TitleBarControls, TitleBarOptions, TitleBarStyle, WindowAttributes},
    element::desktop::window as app_window,
    geometry::{px, size},
    prelude::*,
};

use crate::{
    api::{
        Backend, ThemePref, WindowAction,
        demo::{DemoBackend, DemoOptions, Scenario},
        live::LiveBackend,
    },
    i18n::Lang,
    state::{AppState, Prefs},
    theme::{Look, ThemeMode},
};

/// Bundled Inter & Inter Display font files registered into DirectWrite at startup.
const BUNDLED_FONTS: &[&[u8]] = &[
    include_bytes!("../assets/fonts/Inter-Regular.ttf"),
    include_bytes!("../assets/fonts/Inter-Medium.ttf"),
    include_bytes!("../assets/fonts/Inter-SemiBold.ttf"),
    include_bytes!("../assets/fonts/Inter-Bold.ttf"),
    include_bytes!("../assets/fonts/InterDisplay-Medium.ttf"),
    include_bytes!("../assets/fonts/InterDisplay-SemiBold.ttf"),
    include_bytes!("../assets/fonts/InterDisplay-Bold.ttf"),
];

/// Registers the app's root component for `nsh dev`, `nsh run`, `nsh test`, and `nsh package`.
#[native_module("bolttorrent/native")]
fn native(registry: &mut Registry) {
    registry.register::<App>();
}

/// Parsed command-line options for standalone `cargo run` launches.
#[derive(Clone, Debug, Default)]
pub struct CliArgs {
    pub demo: bool,
    pub scenario: Scenario,
    pub lang: Option<Lang>,
    pub look: Option<Look>,
    pub theme: Option<ThemeMode>,
    pub preset: Option<String>,
    pub config: Option<PathBuf>,
}

impl CliArgs {
    pub fn parse() -> Self {
        let mut args = Self::default();
        let mut it = std::env::args().skip(1);
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--demo" => args.demo = true,
                "--scenario" => {
                    if let Some(v) = it.next() {
                        args.scenario = Scenario::parse(&v).unwrap_or(Scenario::Normal);
                    }
                }
                "--lang" => {
                    if let Some(v) = it.next() {
                        args.lang = Lang::parse(&v);
                    }
                }
                "--look" => {
                    if let Some(v) = it.next() {
                        args.look = match v.to_ascii_lowercase().as_str() {
                            "classic" => Some(Look::Classic),
                            "tablo" => Some(Look::Tablo),
                            _ => None,
                        };
                    }
                }
                "--theme" => {
                    if let Some(v) = it.next() {
                        args.theme = match v.to_ascii_lowercase().as_str() {
                            "dark" => Some(ThemeMode::Dark),
                            "light" => Some(ThemeMode::Light),
                            "system" => Some(ThemeMode::System),
                            _ => None,
                        };
                    }
                }
                "--preset" => {
                    args.preset = it.next();
                }
                "--config" => {
                    args.config = it.next().map(PathBuf::from);
                }
                _ => {}
            }
        }
        args
    }
}

/// Holds the Tokio runtime and `Services` for graceful shutdown on standalone exit.
pub struct LiveGuard {
    rt: tokio::runtime::Runtime,
    services: Services,
}

impl LiveGuard {
    pub fn shutdown(self) {
        self.rt.block_on(self.services.shutdown());
    }
}

/// Launch configuration handed into the NSH root `App` component.
struct LaunchContext {
    backend: Arc<dyn Backend>,
    prefs: Prefs,
    prefs_path: Option<PathBuf>,
    /// Retained when initialized lazily inside `nsh dev` / `nsh run` without `src/main.rs`.
    _owned_live: Option<LiveGuard>,
}

static LAUNCH: OnceLock<LaunchContext> = OnceLock::new();

fn to_theme_pref(mode: ThemeMode) -> ThemePref {
    match mode {
        ThemeMode::System => ThemePref::System,
        ThemeMode::Dark => ThemePref::Dark,
        ThemeMode::Light => ThemePref::Light,
    }
}

struct LiveBundle {
    backend: Arc<dyn Backend>,
    prefs_path: Option<PathBuf>,
    guard: LiveGuard,
}

fn build_live_backend(config_override: Option<PathBuf>) -> anyhow::Result<LiveBundle> {
    let config_path =
        config_override.unwrap_or_else(|| Config::default_dir().join("config.toml"));
    let cfg = Config::load_or_create(&config_path)?;
    let data_dir = cfg.data_dir();
    let prefs_path = Some(data_dir.join("window.json"));

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_name("bolttorrent-rt")
        .enable_all()
        .build()?;

    let logging = Logging::install(&bolttorrent_services::saved_log_level(&data_dir));
    let handle = rt.handle().clone();
    let probe = Arc::new(SystemProbe::new(cfg.interface.clone()));
    let engine = Arc::new(Engine::start(cfg, probe, handle.clone())?);
    let services = Services::new(engine, handle.clone(), &config_path, logging, false);
    let (win_tx, _win_rx) = async_channel::unbounded::<WindowAction>();
    let backend: Arc<dyn Backend> = LiveBackend::new(services.clone(), handle, win_tx);

    rt.block_on(services.start())?;
    Ok(LiveBundle {
        backend,
        prefs_path,
        guard: LiveGuard { rt, services },
    })
}

fn apply_cli_overrides(prefs: &mut Prefs, cli: &CliArgs) {
    if let Some(l) = cli.lang {
        prefs.lang = l;
    }
    if let Some(l) = cli.look {
        prefs.look = l;
    }
    if let Some(t) = cli.theme {
        prefs.theme_mode = t;
    }
    if let Some(p) = cli.preset.clone() {
        prefs.preset = Some(p);
    }
}

/// Initializes the backend and preferences from CLI args before `platform::run_app`.
pub fn init_from_cli(cli: &CliArgs) -> Option<LiveGuard> {
    bolttorrent_services::set_notification_localizer(i18n::L);

    if cli.demo {
        let mut prefs = Prefs::default();
        apply_cli_overrides(&mut prefs, cli);
        i18n::set_lang(prefs.lang);
        let demo: Arc<dyn Backend> = DemoBackend::start(DemoOptions {
            scenario: cli.scenario,
            reach_none: false,
            theme: to_theme_pref(prefs.theme_mode),
        });
        let _ = LAUNCH.set(LaunchContext {
            backend: demo,
            prefs,
            prefs_path: None,
            _owned_live: None,
        });
        return None;
    }

    match build_live_backend(cli.config.clone()) {
        Ok(LiveBundle {
            backend,
            prefs_path,
            guard,
        }) => {
            let mut prefs = Prefs::load_from(prefs_path.as_deref());
            apply_cli_overrides(&mut prefs, cli);
            i18n::set_lang(prefs.lang);
            let _ = LAUNCH.set(LaunchContext {
                backend,
                prefs,
                prefs_path,
                _owned_live: None,
            });
            Some(guard)
        }
        Err(e) => {
            eprintln!("Live engine startup failed ({e:#}); falling back to demo mode.");
            let mut prefs = Prefs::default();
            apply_cli_overrides(&mut prefs, cli);
            i18n::set_lang(prefs.lang);
            let demo: Arc<dyn Backend> = DemoBackend::start(DemoOptions {
                scenario: Scenario::Normal,
                reach_none: false,
                theme: to_theme_pref(prefs.theme_mode),
            });
            let _ = LAUNCH.set(LaunchContext {
                backend: demo,
                prefs,
                prefs_path: None,
                _owned_live: None,
            });
            None
        }
    }
}

/// Default initialization when `App` is mounted directly by `nsh dev`, `nsh run`, or `nsh test`.
fn default_launch_context() -> LaunchContext {
    bolttorrent_services::set_notification_localizer(i18n::L);

    let force_demo = std::env::var("BOLTTORRENT_DEMO")
        .map(|v| matches!(v.as_str(), "1" | "true" | "TRUE"))
        .unwrap_or(false);

    if !force_demo && let Ok(LiveBundle {
        backend,
        prefs_path,
        guard,
    }) = build_live_backend(None)
    {
        let prefs = Prefs::load_from(prefs_path.as_deref());
        i18n::set_lang(prefs.lang);
        return LaunchContext {
            backend,
            prefs,
            prefs_path,
            _owned_live: Some(guard),
        };
    }

    let prefs = Prefs::default();
    i18n::set_lang(prefs.lang);
    let demo: Arc<dyn Backend> = DemoBackend::start(DemoOptions {
        scenario: Scenario::Normal,
        reach_none: false,
        theme: to_theme_pref(prefs.theme_mode),
    });
    LaunchContext {
        backend: demo,
        prefs,
        prefs_path: None,
        _owned_live: None,
    }
}

/// Root NSH component mounted by `nsh dev`, `nsh run`, `nsh package`, and `cargo run`.
#[component]
pub fn App() -> impl IntoElement {
    spawn(async {
        for bytes in BUNDLED_FONTS {
            let _ = register_font(bytes.to_vec()).await;
        }
    });

    let ctx = LAUNCH.get_or_init(default_launch_context);
    let state = AppState::new(
        ctx.backend.clone(),
        ctx.prefs.clone(),
        ctx.prefs_path.clone(),
    );

    let mut title_bar = TitleBarOptions::default();
    title_bar.style = TitleBarStyle::Hidden;
    title_bar.height = Some(px(44.0));
    title_bar.controls = TitleBarControls::System;

    let mut attrs = WindowAttributes::default();
    attrs.title = Some("BoltTorrent".to_owned());
    attrs.title_bar = Some(title_bar);
    attrs.min_size = Some(Some(size(px(960.0), px(640.0))));

    app_window()
        .id("main")
        .default_size(size(px(1200.0), px(820.0)))
        .attributes(attrs)
        .content(move || views::app_root(state.clone()))
}
