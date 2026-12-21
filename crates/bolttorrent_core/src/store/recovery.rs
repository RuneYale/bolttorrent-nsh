//! Inspect first, apply only the exact copy the user reviewed. No network or engine is running.
use super::{Kind, Store};
use anyhow::{Context, ensure};
use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

pub struct Recovery {
    root: PathBuf,
    primary: Option<Vec<u8>>,
    backup: Vec<u8>,
    date: String,
    air: usize,
    intake: usize,
    diff: Option<(usize, usize, usize)>,
}

fn primary(path: &Path) -> anyhow::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(data) => Ok(Some(data)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

impl Recovery {
    /// Called only on startup failure, after the single-instance lock was obtained.
    pub fn inspect(root: &Path) -> anyhow::Result<Option<Self>> {
        let path = root.join("seeds.json");
        let original = primary(&path)?;
        let bak = root.join("seeds.json.bak");
        if !bak.try_exists()?
            || original
                .as_ref()
                .is_some_and(|b| serde_json::from_slice::<Store>(b).is_ok())
        {
            return Ok(None);
        }
        let backup = fs::read(&bak)?;
        let store: Store = serde_json::from_slice(&backup).context("Cannot read seeds.json.bak")?;
        let date = chrono::DateTime::<chrono::Local>::from(fs::metadata(&bak)?.modified()?)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        let air = store.seeds.iter().filter(|s| s.kind == Kind::Air).count();
        // A broken setting can leave a perfectly readable list. A truncated file cannot
        // supply a reliable diff, so never report all torrents as new in that case.
        let diff = original.as_deref().and_then(|b| {
            let json: serde_json::Value = serde_json::from_slice(b).ok()?;
            let mut rows = HashMap::new();
            for row in json.get("seeds")?.as_array()? {
                if rows.insert(row.get("info_hash")?.as_str()?, row).is_some() {
                    return None;
                }
            }
            let (mut added, mut changed) = (0, 0);
            for seed in &store.seeds {
                if let Some(row) = rows.remove(seed.info_hash.as_str()) {
                    if row.get("folder").and_then(|p| p.as_str()) != seed.folder.to_str()
                        || row.get("paused").and_then(|p| p.as_bool()) != Some(seed.paused)
                    {
                        changed += 1;
                    }
                } else {
                    added += 1;
                }
            }
            Some((added, rows.len(), changed))
        });
        Ok(Some(Self {
            root: root.into(),
            primary: original,
            backup,
            date,
            air,
            intake: store.seeds.len() - air,
            diff,
        }))
    }

    pub fn message(&self, ru: bool) -> String {
        let date = &self.date;
        let (air, intake) = (self.air, self.intake);
        let count = air + intake;
        let dir = self.root.display();
        let comparison = match (ru, self.diff) {
            (true, Some((a, b, c))) => format!(
                "Только в копии — {a}. Только в основном списке — {b}. Другая папка или пауза — {c}."
            ),
            (false, Some((a, b, c))) => format!(
                "Only in backup: {a}. Only in current list: {b}. Different folder or pause: {c}."
            ),
            (true, None) => "Сравнить задачи нельзя. Основной список недоступен.".into(),
            (false, None) => "The current list is unavailable for comparison.".into(),
        };
        if ru {
            format!(
                "Не удалось загрузить список раздач.\n\nКопия от {date}\nТоррентов — {count}: {intake} в обычной сети, {air} через VPN.\n{comparison}\n\nПапка данных\n{dir}\n\nЕсли исходный файл сохранился, его копия останется в этой папке под именем «seeds.json.damaged-…». Вернутся настройки движка и старые задачи, включая автоматические действия.\n\nВосстановить список из копии и запустить BoltTorrent?"
            )
        } else {
            format!(
                "The torrent list could not be loaded.\n\nBackup from {date}\n{count} torrents: {intake} on the regular network, {air} through the VPN.\n{comparison}\n\nData folder\n{dir}\n\nAny existing file will be kept as seeds.json.damaged-… in this folder. Previous engine settings, tasks and automatic actions will return.\n\nRestore this backup and start BoltTorrent?"
            )
        }
    }

    pub fn restore(self) -> anyhow::Result<()> {
        let path = self.root.join("seeds.json");
        ensure!(
            fs::read(self.root.join("seeds.json.bak"))? == self.backup
                && primary(&path)? == self.primary,
            "The torrent list or backup changed. Please restart and review it again."
        );
        if let Some(original) = &self.primary {
            let mut archive = tempfile::Builder::new()
                .prefix("seeds.json.damaged-")
                .tempfile_in(&self.root)?;
            archive.write_all(original)?;
            archive.as_file().sync_all()?;
            archive.keep().map_err(|e| e.error)?;
        }
        ensure!(
            primary(&path)? == self.primary,
            "Torrent list changed during recovery"
        );
        super::write_atomic(&path, &self.backup)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_preserves_everything_and_accept_keeps_exact_bad_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let main = root.join("seeds.json");
        let bak = root.join("seeds.json.bak");
        let good = br#"{"seeds":[]}"#;
        fs::write(&bak, good).unwrap();
        let bad = br#"{"seeds":[{"info_hash":"missing"}],"settings":false}"#;
        fs::write(&main, bad).unwrap();
        let offer = Recovery::inspect(root).unwrap().unwrap();
        assert_eq!(offer.diff, Some((0, 1, 0)));
        assert!(offer.message(true).contains("Только в основном списке — 1"));
        drop(offer);
        assert_eq!(fs::read(&main).unwrap(), bad);
        Recovery::inspect(root).unwrap().unwrap().restore().unwrap();
        assert_eq!(fs::read(&main).unwrap(), good);
        assert_eq!(fs::read(&bak).unwrap(), good);
        assert!(fs::read_dir(root).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("seeds.json.damaged-")
                && fs::read(e.path()).unwrap() == bad
        }));
        assert!(Recovery::inspect(root).unwrap().is_none());
    }

    #[test]
    fn missing_primary_and_changes_while_confirmation_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let main = root.join("seeds.json");
        let bak = root.join("seeds.json.bak");
        fs::write(&bak, br#"{"seeds":[]}"#).unwrap();
        let offer = Recovery::inspect(root).unwrap().unwrap();
        assert!(offer.diff.is_none());
        fs::write(&main, [0; 8]).unwrap();
        assert!(offer.restore().is_err());
        let offer = Recovery::inspect(root).unwrap().unwrap();
        fs::write(&bak, b"broken").unwrap();
        assert!(offer.restore().is_err());
        assert!(Recovery::inspect(root).is_err());
        assert_eq!(fs::read(main).unwrap(), [0; 8]);
    }
}
