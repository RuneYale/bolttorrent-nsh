//! Where this BoltTorrent runs from, and starting the installer.

use std::path::{Path, PathBuf};

use serde::Deserialize;

/// `bolttorrent_setup::state::UNINSTALL_KEY`: the Settings > Apps entry.
const UNINSTALL_KEY: &str = "Microsoft\\Windows\\CurrentVersion\\Uninstall\\BoltTorrent";
/// `bolttorrent_setup::state::RECORD`: what the installer leaves beside the app.
const RECORD: &str = "install.json";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// The installer put it here, so the installer can update it. `sandbox`: it did so inside a
    /// folder of its own (`--root`, checks), and stays in it.
    Installed { sandbox: Option<PathBuf> },
    /// A portable copy or a build: never changed by itself.
    Loose,
}

#[derive(Deserialize)]
struct Record {
    #[serde(default)]
    sandbox: Option<PathBuf>,
}

pub fn of(exe: &Path) -> Place {
    let entry = crate::winint::Root::user();
    let dir = entry.reg().get(&entry.at(UNINSTALL_KEY), "InstallLocation");
    of_with(exe, dir.as_deref())
}

/// `entry`: the folder Settings > Apps names for BoltTorrent.
fn of_with(exe: &Path, entry: Option<&str>) -> Place {
    let Some(dir) = exe.parent() else {
        return Place::Loose;
    };
    if let Some(r) = std::fs::read(dir.join(RECORD))
        .ok()
        .and_then(|b| serde_json::from_slice::<Record>(&b).ok())
        .filter(|r| r.sandbox.is_some())
    {
        return Place::Installed { sandbox: r.sandbox };
    }
    // A folder copied elsewhere carries the record along: the entry in Settings decides.
    let plain = |p: &str| p.trim().trim_matches('"').trim_end_matches(['\\', '/']).to_lowercase();
    let here = entry
        .is_some_and(|e| !e.trim().is_empty() && plain(e) == plain(&dir.display().to_string()));
    if here {
        Place::Installed { sandbox: None }
    } else {
        Place::Loose
    }
}

/// Starts the installer on its own: it outlives this process.
#[cfg(windows)]
pub fn start(setup: &Path, args: &[String]) -> std::io::Result<()> {
    use std::{
        os::windows::process::CommandExt as _,
        process::{Command, Stdio},
    };
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    let run = |flags: u32| {
        let mut cmd = Command::new(setup);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(flags);
        if let Some(dir) = setup.parent() {
            cmd.current_dir(dir);
        }
        cmd.spawn().map(|_| ())
    };
    // A job that does not let its processes go refuses the first.
    run(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB).or_else(|_| run(CREATE_NO_WINDOW))
}

#[cfg(not(windows))]
pub fn start(_setup: &Path, _args: &[String]) -> std::io::Result<()> {
    Err(std::io::Error::other("only on Windows"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_installed_copy_updates_itself() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("Programs").join("BoltTorrent");
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("bolttorrent.exe");
        let installed = Place::Installed { sandbox: None };
        assert_eq!(of_with(&exe, None), Place::Loose);
        let text = dir.display().to_string();
        assert_eq!(of_with(&exe, Some(&text)), installed);
        assert_eq!(of_with(&exe, Some(&format!("{}\\", text.to_uppercase()))), installed);
        assert_eq!(of_with(&exe, Some("C:\\elsewhere")), Place::Loose);
        assert_eq!(of_with(&exe, Some("")), Place::Loose);

        // The installed folder copied to a stick: the record is there, the entry names another.
        std::fs::write(dir.join(RECORD), r#"{"version":"2.1.0","files":[]}"#).unwrap();
        assert_eq!(of_with(&exe, Some("C:\\elsewhere")), Place::Loose);
        // A sandboxed install says which sandbox it is in.
        std::fs::write(dir.join(RECORD), r#"{"version":"2.1.0","sandbox":"D:\\sb"}"#).unwrap();
        assert_eq!(
            of_with(&exe, None),
            Place::Installed { sandbox: Some("D:\\sb".into()) }
        );
    }
}
