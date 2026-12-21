//! Standalone desktop entry point for `cargo run` / `cargo build`.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(target_os = "windows")]
use nsh_platform_windows as platform;

#[cfg(target_os = "windows")]
fn main() -> impl std::process::Termination {
    let _ = env_logger::try_init();
    let cli = bolttorrent_nsh::CliArgs::parse();
    let live_guard = bolttorrent_nsh::init_from_cli(&cli);

    let res = platform::run_app(
        platform::AppSource::Rust(platform::Root::of::<bolttorrent_nsh::App>()),
        platform::AppOptions {
            title: "BoltTorrent".to_owned(),
            app_id: "io.bolttorrent.desktop".to_owned(),
            size: (1200, 820),
            ..Default::default()
        },
    );

    if let Some(guard) = live_guard {
        guard.shutdown();
    }
    res
}

#[cfg(not(target_os = "windows"))]
compile_error!("bolttorrent-nsh currently targets Windows (nsh-platform-windows).");
