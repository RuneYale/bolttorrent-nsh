//! "Watch folders": a .torrent that lands in one of the chosen folders goes to Intake on its
//! own, like rqbit's --watch-folder. Each folder can have its own download folder, category,
//! "start paused" and content layout (qBittorrent's watched folder options). Afterwards the
//! file is renamed to `.added` / `.error` so it is taken only once, or deleted as Settings →
//! Downloads says ("Delete .torrent files afterwards").

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use bolttorrent_core::{
    AddOptions, AddRequest, AddingSettings, EngineSettings, Kind, Source, TorrentFileAfter,
    WatchFolder,
};

use crate::state::AppState;

#[cfg(windows)]
mod windows;

pub async fn run(state: Arc<AppState>) {
    let mut stuck = Stuck::default();
    let mut links: HashSet<PathBuf> = HashSet::new();
    loop {
        tokio::time::sleep(Duration::from_secs(3)).await;
        let (on, dirs, folder) = {
            let s = state.settings.lock();
            (
                s.watch_enabled,
                s.watch_dirs.clone(),
                s.download_dir.clone(),
            )
        };
        if !on || dirs.is_empty() || !state.engine.snapshot().intake_link.is_up() {
            continue;
        }
        stuck.0.retain(|path, _| path.exists());
        let mut failed = Vec::new();
        for dir in &dirs {
            let Ok(list) = std::fs::read_dir(dir) else {
                continue;
            };
            for entry in list.flatten() {
                let path = entry.path();
                let is_torrent = path
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("torrent"));
                if !is_torrent || !path.is_file() {
                    continue;
                }
                // a file still being written (a browser download) waits for the next round
                let before = match Watched::open(&path) {
                    Ok(before) => before,
                    Err(e) => {
                        if e.kind() == std::io::ErrorKind::InvalidInput && links.insert(path.clone()) {
                            tracing::warn!(
                                "Watch folder: {} is a link to another place and is left alone",
                                path.display()
                            );
                        }
                        continue;
                    }
                };
                if before
                    .metadata
                    .modified()
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age < Duration::from_secs(2))
                {
                    continue;
                }
                let settings = state.engine.snapshot().settings.clone();
                let after = settings.adding.watch_after;
                let Some(before) = stuck.still_new(&path, before, after) else {
                    continue;
                };
                let req = request(&path, Path::new(dir), &folder, &settings);
                let result = state.engine.add_request(req).await;
                if let Err(e) = &result {
                    let text = format!("{e:#}");
                    tracing::warn!("Watch folder: could not add {}: {text}", path.display());
                    if !text.contains("already in the list") {
                        let name = path.file_name().unwrap_or_default();
                        failed.push(name.to_string_lossy().into_owned());
                    }
                }
                match stuck.put_away(&path, before, result.is_ok(), after) {
                    Err(e) => tracing::warn!(
                        "Watch folder: {e:#}. The file stays there and is not added again"
                    ),
                    Ok(true) if result.is_ok() => {
                        tracing::info!("Watch folder: added {}", path.display())
                    }
                    Ok(_) => {}
                }
            }
        }
        crate::notify::on_watch_failed(&state, &failed);
    }
}

/// Files that were taken but could not be renamed or deleted (a share without the right to, a
/// file some program holds), with whether the torrent was added. They are not taken again.
#[derive(Default)]
struct Stuck(HashMap<PathBuf, (Mark, bool)>);

impl Stuck {
    /// The file back when it is still to be added. One that was taken is only put away, if that
    /// works by now.
    fn still_new(
        &mut self,
        path: &Path,
        file: Watched,
        after: TorrentFileAfter,
    ) -> Option<Watched> {
        match self.0.get(path) {
            Some((mark, added)) if mark.is(&file) => {
                if finish(path, file, *added, after).is_ok() {
                    self.0.remove(path);
                }
                None
            }
            // another file under the same name
            Some(_) => {
                self.0.remove(path);
                Some(file)
            }
            None => Some(file),
        }
    }

    fn put_away(
        &mut self,
        path: &Path,
        file: Watched,
        added: bool,
        after: TorrentFileAfter,
    ) -> anyhow::Result<bool> {
        let mark = file.mark();
        let done = finish(path, file, added, after);
        if done.is_err() {
            self.0.insert(path.to_owned(), (mark, added));
        }
        done
    }
}

/// What a .torrent found in `dir` is added with: the folder's own options, else the defaults.
fn request(path: &Path, dir: &Path, download_dir: &str, settings: &EngineSettings) -> AddRequest {
    let adding: &AddingSettings = &settings.adding;
    let opts: WatchFolder = adding.watch_folder(dir).cloned().unwrap_or_default();
    // The engine refuses a category it does not have. One removed since must not stop the
    // folder: its torrents come without a category.
    let category = opts
        .category
        .as_deref()
        .and_then(|c| settings.categories.iter().find(|x| x.name == c));
    let category_dir = category.and_then(|x| x.folder.clone());
    let folder = opts
        .save_path
        .clone()
        .or(category_dir)
        .unwrap_or_else(|| PathBuf::from(download_dir));
    AddRequest {
        source: Source::File(path.to_owned()),
        kind: Kind::Intake,
        folder,
        only_files: None,
        start_paused: opts.start_paused.unwrap_or(adding.start_paused),
        ratio_limit: settings.default_ratio_limit,
        opts: AddOptions {
            layout: opts.layout,
            category: category.map(|c| c.name.clone()),
            // A folder of its own wins over automatic mode.
            auto_tmm: opts.save_path.is_some().then_some(false),
            ..AddOptions::default()
        },
    }
}

struct Watched {
    metadata: std::fs::Metadata,
    // Keeping the original handle alive also prevents reuse of its file ID during the add.
    #[cfg(windows)]
    original: windows::File,
}

/// What tells a file from another one of the same name, without keeping it open.
struct Mark {
    metadata: std::fs::Metadata,
    #[cfg(windows)]
    id: (u32, u32, u32),
}

impl Mark {
    fn is(&self, file: &Watched) -> bool {
        #[cfg(windows)]
        if self.id != file.original.id {
            return false;
        }
        file.unchanged(&self.metadata)
    }
}

impl Watched {
    fn mark(&self) -> Mark {
        Mark {
            metadata: self.metadata.clone(),
            #[cfg(windows)]
            id: self.original.id,
        }
    }

    fn open(path: &Path) -> std::io::Result<Self> {
        #[cfg(windows)]
        {
            let original = windows::File::open(path, false)?;
            Ok(Self {
                metadata: original.handle.metadata()?,
                original,
            })
        }
        #[cfg(not(windows))]
        {
            Ok(Self {
                metadata: path.metadata()?,
            })
        }
    }

    fn unchanged(&self, now: &std::fs::Metadata) -> bool {
        let before = &self.metadata;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if before.dev() != now.dev() || before.ino() != now.ino() {
                return false;
            }
        }
        now.len() == before.len()
            && now.modified().ok() == before.modified().ok()
            && now.created().ok() == before.created().ok()
    }
}

/// False leaves a replacement for the next scan, including in "always delete" mode.
fn finish(
    path: &Path,
    before: Watched,
    added: bool,
    after: TorrentFileAfter,
) -> anyhow::Result<bool> {
    #[cfg(windows)]
    let file = {
        let file = windows::File::open(path, true)?;
        if file.id != before.original.id || !before.unchanged(&file.handle.metadata()?) {
            return Ok(false);
        }
        file
    };
    #[cfg(not(windows))]
    if !before.unchanged(&path.metadata()?) {
        return Ok(false);
    }
    let delete = match after {
        TorrentFileAfter::Never => false,
        TorrentFileAfter::IfAdded => added,
        TorrentFileAfter::Always => true,
    };
    if delete {
        #[cfg(windows)]
        let result = file.delete();
        #[cfg(not(windows))]
        let result = std::fs::remove_file(path);
        result.map_err(|e| anyhow::anyhow!("could not delete {}: {e}", path.display()))?;
        return Ok(true);
    }
    let suffix = if added { ".added" } else { ".error" };
    for n in 0u32.. {
        let mut done = path.as_os_str().to_owned();
        done.push(suffix);
        if n != 0 {
            done.push(format!(".{n}"));
        }
        #[cfg(windows)]
        let result = file.rename_noreplace(Path::new(&done));
        #[cfg(not(windows))]
        let result = bolttorrent_core::disk::rename_noreplace(path, Path::new(&done));
        match result {
            Ok(()) => return Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => anyhow::bail!("could not rename {}: {e}", path.display()),
        }
    }
    anyhow::bail!("no free archive name for {}", path.display())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bolttorrent_core::{Category, ContentLayout};

    #[test]
    fn a_watched_folder_adds_with_its_own_options() {
        let mut settings = EngineSettings::default();
        settings.categories.push(Category {
            name: "Films".into(),
            folder: Some("D:\\Films".into()),
        });
        settings.adding.start_paused = true;
        settings.adding.watch.push(WatchFolder {
            folder: "D:\\Watch\\Films".into(),
            category: Some("Films".into()),
            start_paused: Some(false),
            layout: Some(ContentLayout::NoSubfolder),
            ..WatchFolder::default()
        });
        let f = Path::new("D:\\Watch\\Films\\a.torrent");
        let req = request(f, Path::new("d:\\watch\\films\\"), "D:\\dl", &settings);
        assert_eq!(req.folder, PathBuf::from("D:\\Films"));
        assert!(!req.start_paused);
        assert_eq!(req.opts.category.as_deref(), Some("Films"));
        assert_eq!(req.opts.layout, Some(ContentLayout::NoSubfolder));
        // Another folder takes the defaults.
        let req = request(f, Path::new("D:\\Other"), "D:\\dl", &settings);
        assert_eq!(req.folder, PathBuf::from("D:\\dl"));
        assert!(req.start_paused);
        assert_eq!(req.opts, AddOptions::default());
        // The category was removed: the torrent still comes, without it.
        settings.categories.clear();
        let req = request(f, Path::new("D:\\Watch\\Films"), "D:\\dl", &settings);
        assert_eq!(req.folder, PathBuf::from("D:\\dl"));
        assert_eq!(req.opts.category, None);
        assert_eq!(req.opts.layout, Some(ContentLayout::NoSubfolder));
    }

    #[test]
    fn a_repeated_name_keeps_previous_results_and_a_replacement_waits() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("release.torrent");
        for suffix in ["added", "error"] {
            std::fs::write(&file, b"first").unwrap();
            let archive =
                |before| finish(&file, before, suffix == "added", TorrentFileAfter::Never).unwrap();
            assert!(archive(Watched::open(&file).unwrap()));
            std::fs::write(&file, b"still writing").unwrap();
            let before = Watched::open(&file).unwrap();
            std::fs::write(&file, b"second").unwrap();
            assert!(!archive(before));
            assert!(archive(Watched::open(&file).unwrap()));
            let archived = |tail: &str| {
                std::fs::read(dir.path().join(format!("release.torrent.{suffix}{tail}"))).unwrap()
            };
            assert_eq!(archived(""), b"first");
            assert_eq!(archived(".1"), b"second");
        }
    }

    #[cfg(windows)]
    #[test]
    fn replacement_with_identical_size_and_times_is_never_archived_or_deleted() {
        use std::{fs::FileTimes, os::windows::fs::FileTimesExt};

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("release.torrent");
        let next = dir.path().join("next");
        for after in [
            TorrentFileAfter::Never,
            TorrentFileAfter::IfAdded,
            TorrentFileAfter::Always,
        ] {
            std::fs::write(&file, b"first").unwrap();
            let before = Watched::open(&file).unwrap();
            let times = FileTimes::new()
                .set_created(before.metadata.created().unwrap())
                .set_modified(before.metadata.modified().unwrap());
            std::fs::write(&next, b"other").unwrap();
            std::fs::rename(&next, &file).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&file)
                .unwrap()
                .set_times(times)
                .unwrap();
            let replacement = Watched::open(&file).unwrap();
            assert!(before.unchanged(&replacement.metadata)); // old size/time check alone passes
            assert_ne!(before.original.id, replacement.original.id);
            assert!(!finish(&file, before, true, after).unwrap());
            assert_eq!(std::fs::read(&file).unwrap(), b"other");
            assert!(!dir.path().join("release.torrent.added").exists());
        }
    }

    /// A file that cannot be renamed is added once, and put away as soon as that works.
    #[cfg(windows)]
    #[test]
    fn a_file_that_stays_is_not_taken_again() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.torrent");
        let after = TorrentFileAfter::Never;
        let mut stuck = Stuck::default();
        let look = |stuck: &mut Stuck| stuck.still_new(&file, Watched::open(&file).unwrap(), after);
        let hold = || {
            let mut o = std::fs::File::options();
            o.read(true).share_mode(1).open(&file).unwrap()
        };
        std::fs::write(&file, b"d").unwrap();
        let held = hold();
        let new = look(&mut stuck).expect("not seen before");
        assert!(stuck.put_away(&file, new, true, after).is_err());
        assert!(look(&mut stuck).is_none() && look(&mut stuck).is_none());
        assert!(file.exists());
        drop(held);
        assert!(look(&mut stuck).is_none());
        assert!(dir.path().join("a.torrent.added").exists() && !file.exists());
        // another file of that name is a new one
        std::fs::write(&file, b"d").unwrap();
        let held = hold();
        let new = look(&mut stuck).expect("a new file");
        assert!(stuck.put_away(&file, new, false, after).is_err());
        drop(held);
        std::fs::write(&file, b"longer").unwrap();
        assert!(look(&mut stuck).is_some());
        assert!(stuck.0.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn a_read_only_file_is_deleted_when_asked() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.torrent");
        std::fs::write(&file, b"d").unwrap();
        let mut p = std::fs::metadata(&file).unwrap().permissions();
        p.set_readonly(true);
        std::fs::set_permissions(&file, p).unwrap();
        let before = Watched::open(&file).unwrap();
        assert!(finish(&file, before, true, TorrentFileAfter::IfAdded).unwrap());
        assert!(!file.exists());
    }

    #[test]
    fn torrent_files_are_renamed_or_deleted_afterwards() {
        let dir = tempfile::tempdir().unwrap();
        let file = |n: &str| {
            let p = dir.path().join(n);
            std::fs::write(&p, b"d").unwrap();
            p
        };
        let a = file("a.torrent");
        finish(
            &a,
            Watched::open(&a).unwrap(),
            true,
            TorrentFileAfter::Never,
        )
        .unwrap();
        assert!(dir.path().join("a.torrent.added").exists() && !a.exists());
        let b = file("b.torrent");
        finish(
            &b,
            Watched::open(&b).unwrap(),
            false,
            TorrentFileAfter::IfAdded,
        )
        .unwrap();
        assert!(dir.path().join("b.torrent.error").exists());
        let c = file("c.torrent");
        finish(
            &c,
            Watched::open(&c).unwrap(),
            true,
            TorrentFileAfter::IfAdded,
        )
        .unwrap();
        assert!(!c.exists() && !dir.path().join("c.torrent.added").exists());
        let d = file("d.torrent");
        finish(
            &d,
            Watched::open(&d).unwrap(),
            false,
            TorrentFileAfter::Always,
        )
        .unwrap();
        assert!(!d.exists() && !dir.path().join("d.torrent.error").exists());
    }
}
