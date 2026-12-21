//! BoltTorrent desktop application built on Native Shell (NSH).

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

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

#[cfg(target_os = "windows")]
use nsh_platform_windows as platform;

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

/// Parsed command-line options.
#[derive(Clone, Debug, Default)]
struct CliArgs {
    demo: bool,
    scenario: Scenario,
    lang: Option<Lang>,
    look: Option<Look>,
    theme: Option<ThemeMode>,
    preset: Option<String>,
    config: Option<PathBuf>,
}

impl CliArgs {
    fn parse() -> Self {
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

/// Launch configuration handed into the NSH root `App` component.
struct LaunchContext {
    backend: Arc<dyn Backend>,
    prefs: Prefs,
    prefs_path: Option<PathBuf>,
}

static LAUNCH: OnceLock<LaunchContext> = OnceLock::new();

/// Root NSH component mounted by `platform::run_app`.
#[component]
pub fn App() -> impl IntoElement {
    spawn(async {
        for bytes in BUNDLED_FONTS {
            let _ = register_font(bytes.to_vec()).await;
        }
    });

    let ctx = LAUNCH.get().expect("LaunchContext initialized before run_app");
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
    rt: tokio::runtime::Runtime,
    services: Services,
}

fn build_live_backend(cli: &CliArgs) -> anyhow::Result<LiveBundle> {
    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(|| Config::default_dir().join("config.toml"));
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
        rt,
        services,
    })
}

#[cfg(target_os = "windows")]
fn main() -> impl std::process::Termination {
    let _ = env_logger::try_init();
    let cli = CliArgs::parse();

    bolttorrent_services::set_notification_localizer(i18n::L);

    let mut live_guard: Option<(tokio::runtime::Runtime, Services)> = None;

    let (backend, prefs_path): (Arc<dyn Backend>, Option<PathBuf>) = if cli.demo {
        let mut prefs = Prefs::default();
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
        i18n::set_lang(prefs.lang);
        let demo: Arc<dyn Backend> = DemoBackend::start(DemoOptions {
            scenario: cli.scenario,
            reach_none: false,
            theme: to_theme_pref(prefs.theme_mode),
        });
        let _ = LAUNCH.set(LaunchContext {
            backend: demo.clone(),
            prefs,
            prefs_path: None,
        });
        (demo, None)
    } else {
        match build_live_backend(&cli) {
            Ok(LiveBundle {
                backend,
                prefs_path,
                rt,
                services,
            }) => {
                let mut prefs = Prefs::load_from(prefs_path.as_deref());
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
                i18n::set_lang(prefs.lang);
                live_guard = Some((rt, services));
                let _ = LAUNCH.set(LaunchContext {
                    backend: backend.clone(),
                    prefs,
                    prefs_path: prefs_path.clone(),
                });
                (backend, prefs_path)
            }
            Err(e) => {
                eprintln!("Live engine startup failed ({e:#}); falling back to demo mode.");
                let mut prefs = Prefs::default();
                if let Some(l) = cli.lang {
                    prefs.lang = l;
                }
                i18n::set_lang(prefs.lang);
                let demo: Arc<dyn Backend> = DemoBackend::start(DemoOptions {
                    scenario: Scenario::Normal,
                    reach_none: false,
                    theme: to_theme_pref(prefs.theme_mode),
                });
                let _ = LAUNCH.set(LaunchContext {
                    backend: demo.clone(),
                    prefs,
                    prefs_path: None,
                });
                (demo, None)
            }
        }
    };
    let _ = (backend, prefs_path);

    let res = platform::run_app(
        platform::AppSource::Rust(platform::Root::of::<App>()),
        platform::AppOptions {
            title: "BoltTorrent".to_owned(),
            app_id: "io.bolttorrent.desktop".to_owned(),
            size: (1200, 820),
            ..Default::default()
        },
    );

    if let Some((rt, services)) = live_guard {
        rt.block_on(services.shutdown());
    }
    res
}

#[cfg(not(target_os = "windows"))]
compile_error!("bolttorrent-nsh currently targets Windows (nsh-platform-windows).");
