//! The program's log written to a file, as qBittorrent's "Log file" (Options → Behaviour): a
//! folder, a backup once the file passes a size, and backups older than some days, months or
//! years deleted. Off by default: nothing is written until the owner turns it on.

use std::{
    fs::{File, OpenOptions},
    io::Write as _,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::logs::LogLine;

/// The name of the file; its backups are `bolttorrent.log.<time>.bak`.
pub const FILE_NAME: &str = "bolttorrent.log";

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum AgeUnit {
    Days,
    #[default]
    Months,
    Years,
}

impl AgeUnit {
    fn secs(self) -> u64 {
        const DAY: u64 = 24 * 3600;
        match self {
            AgeUnit::Days => DAY,
            AgeUnit::Months => 30 * DAY,
            AgeUnit::Years => 365 * DAY,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct LogFileSettings {
    pub enabled: bool,
    /// The folder of the file; None: `<data folder>\logs`.
    pub folder: Option<String>,
    /// Keep the full file as a backup and start a new one past `backup_kib`.
    pub backup: bool,
    pub backup_kib: u32,
    /// Delete backups older than `keep` × `unit`.
    pub delete_old: bool,
    pub keep: u32,
    pub unit: AgeUnit,
}

impl Default for LogFileSettings {
    /// qBittorrent's defaults (65 KiB, a month), but off.
    fn default() -> Self {
        Self {
            enabled: false,
            folder: None,
            backup: true,
            backup_kib: 65,
            delete_old: true,
            keep: 1,
            unit: AgeUnit::Months,
        }
    }
}

impl LogFileSettings {
    /// Sizes and ages within bounds (1 KiB … 1 GiB, 1 … 365).
    pub fn tidied(mut self) -> Self {
        self.backup_kib = self.backup_kib.clamp(1, 1024 * 1024);
        self.keep = self.keep.clamp(1, 365);
        self.folder = self
            .folder
            .map(|f| f.trim().to_owned())
            .filter(|f| !f.is_empty());
        self
    }

    pub fn dir(&self, data_dir: &Path) -> PathBuf {
        self.folder
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("logs"))
    }

    fn max_age(&self) -> Duration {
        Duration::from_secs(u64::from(self.keep) * self.unit.secs())
    }
}

struct Open {
    dir: PathBuf,
    file: File,
    size: u64,
    cfg: LogFileSettings,
}

/// Where the lines go; does nothing while off.
#[derive(Default)]
pub struct Sink {
    open: Mutex<Option<Open>>,
}

impl Sink {
    /// Turns the file on or off, or moves it; old backups are tidied right away.
    pub fn configure(&self, cfg: &LogFileSettings, data_dir: &Path) -> anyhow::Result<()> {
        self.prepare(cfg, data_dir)?();
        Ok(())
    }

    /// Check the destination now, switch writers and prune only after the settings are saved.
    pub(crate) fn prepare<'a>(
        &'a self,
        cfg: &LogFileSettings,
        data_dir: &Path,
    ) -> anyhow::Result<impl FnOnce() + use<'a>> {
        let next = cfg
            .enabled
            .then(|| Self::open_file(cfg, data_dir))
            .transpose()?;
        Ok(move || {
            if let Some(o) = &next
                && o.cfg.delete_old
            {
                delete_old(&o.dir, o.cfg.max_age(), SystemTime::now());
            }
            *self.open.lock() = next;
        })
    }

    fn open_file(cfg: &LogFileSettings, data_dir: &Path) -> anyhow::Result<Open> {
        let cfg = cfg.clone().tidied();
        let dir = cfg.dir(data_dir);
        std::fs::create_dir_all(&dir)
            .map_err(|e| anyhow::anyhow!("Could not create {}: {e}", dir.display()))?;
        let path = dir.join(FILE_NAME);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|e| anyhow::anyhow!("Could not open {}: {e}", path.display()))?;
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Open {
            dir,
            file,
            size,
            cfg,
        })
    }

    pub fn write(&self, line: &LogLine) {
        let mut guard = self.open.lock();
        let Some(o) = guard.as_mut() else { return };
        let text = format_line(line);
        if o.cfg.backup
            && o.size > 0
            && o.size + text.len() as u64 > u64::from(o.cfg.backup_kib) * 1024
        {
            // On a failure, logging about logging would only loop: the old file goes on.
            if let Ok(file) = rotate(&o.dir, SystemTime::now()) {
                o.file = file;
                o.size = 0;
                if o.cfg.delete_old {
                    delete_old(&o.dir, o.cfg.max_age(), SystemTime::now());
                }
            }
        }
        if o.file.write_all(text.as_bytes()).is_ok() {
            o.size += text.len() as u64;
        }
    }
}

/// `2026-12-11 15:30:00.123 INFO librqbit::session — text`
fn format_line(l: &LogLine) -> String {
    let at = chrono::DateTime::from_timestamp_millis(l.at_ms as i64)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S%.3f")
                .to_string()
        })
        .unwrap_or_default();
    format!("{at} {:<5} {} — {}\r\n", l.level, l.target, l.text)
}

/// The full file becomes a backup named by the time; a new empty one is opened.
fn rotate(dir: &Path, now: SystemTime) -> std::io::Result<File> {
    let stamp = chrono::DateTime::<chrono::Local>::from(now).format("%Y%m%d-%H%M%S%.3f");
    let mut backup = dir.join(format!("{FILE_NAME}.{stamp}.bak"));
    let mut n = 1;
    while backup.exists() {
        backup = dir.join(format!("{FILE_NAME}.{stamp}-{n}.bak"));
        n += 1;
    }
    std::fs::rename(dir.join(FILE_NAME), &backup)?;
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(FILE_NAME))
}

fn is_backup(name: &str) -> bool {
    name.starts_with(&format!("{FILE_NAME}.")) && name.ends_with(".bak")
}

/// Deletes the backups last written more than `max_age` before `now`; the live file stays.
fn delete_old(dir: &Path, max_age: Duration, now: SystemTime) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut gone = 0;
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !is_backup(&name) {
            continue;
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age > max_age);
        if old && std::fs::remove_file(e.path()).is_ok() {
            gone += 1;
        }
    }
    gone
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str) -> LogLine {
        LogLine {
            at_ms: 1_765_000_000_000,
            level: "INFO",
            target: "bolttorrent_core".into(),
            text: text.into(),
        }
    }

    fn backups(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| is_backup(n))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn nothing_is_written_while_off() {
        let dir = tempfile::tempdir().unwrap();
        let sink = Sink::default();
        sink.configure(&LogFileSettings::default(), dir.path())
            .unwrap();
        sink.write(&line("hello"));
        assert!(!dir.path().join("logs").exists());
    }

    #[test]
    fn a_full_file_becomes_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = LogFileSettings {
            enabled: true,
            folder: Some(dir.path().display().to_string()),
            backup_kib: 1,
            ..Default::default()
        };
        let sink = Sink::default();
        sink.configure(&cfg, Path::new("unused")).unwrap();
        let text = "x".repeat(300);
        for _ in 0..8 {
            sink.write(&line(&text));
        }
        let live = std::fs::read_to_string(dir.path().join(FILE_NAME)).unwrap();
        assert!(live.len() <= 1024, "the live file stays under the size");
        assert!(live.ends_with("\r\n") && live.contains(" INFO  bolttorrent_core — "));
        let b = backups(dir.path());
        assert!(!b.is_empty(), "the full file was kept");
        for name in &b {
            let len = std::fs::metadata(dir.path().join(name)).unwrap().len();
            assert!(len <= 1024 && len > 0, "{name}: {len}");
        }
        // Without backups the file just grows.
        let dir2 = tempfile::tempdir().unwrap();
        let sink = Sink::default();
        sink.configure(
            &LogFileSettings {
                backup: false,
                folder: Some(dir2.path().display().to_string()),
                ..cfg
            },
            Path::new("unused"),
        )
        .unwrap();
        for _ in 0..8 {
            sink.write(&line(&text));
        }
        assert!(backups(dir2.path()).is_empty());
        assert!(
            std::fs::metadata(dir2.path().join(FILE_NAME))
                .unwrap()
                .len()
                > 2048
        );
    }

    #[test]
    fn old_backups_are_deleted_and_the_rest_kept() {
        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let make = |name: &str, age_days: u64| {
            let p = dir.path().join(name);
            std::fs::write(&p, b"x").unwrap();
            let f = File::options().write(true).open(&p).unwrap();
            f.set_modified(now - Duration::from_secs(age_days * 86_400))
                .unwrap();
        };
        make("bolttorrent.log.20260101-000000.000.bak", 40);
        make("bolttorrent.log.20261201-000000.000.bak", 5);
        make("bolttorrent.log", 400);
        make("other.bak", 400);
        let cfg = LogFileSettings {
            keep: 1,
            unit: AgeUnit::Months,
            ..Default::default()
        };
        assert_eq!(delete_old(dir.path(), cfg.max_age(), now), 1);
        assert_eq!(
            backups(dir.path()),
            ["bolttorrent.log.20261201-000000.000.bak"]
        );
        assert!(
            dir.path().join("bolttorrent.log").exists(),
            "the live file stays"
        );
        assert!(dir.path().join("other.bak").exists(), "not ours");
        let days = LogFileSettings {
            keep: 3,
            unit: AgeUnit::Days,
            ..Default::default()
        };
        assert_eq!(delete_old(dir.path(), days.max_age(), now), 1);
    }

    #[test]
    fn settings_are_tidied() {
        let s = LogFileSettings {
            backup_kib: 0,
            keep: 0,
            folder: Some("  ".into()),
            ..Default::default()
        }
        .tidied();
        assert_eq!((s.backup_kib, s.keep, s.folder), (1, 1, None));
        let old: LogFileSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(old, LogFileSettings::default());
    }
}
