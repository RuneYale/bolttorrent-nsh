//! File ownership, aliases, and checks shared by add, rename, move and removal.
use super::*;

/// Every file the entries of Air or Intake use, with the torrent's name.
#[derive(Default)]
pub(super) struct Owned {
    files: HashMap<PathBuf, String>,
    /// Folders of torrents whose files could not be listed (a damaged .torrent, a drive that
    /// does not answer): everything in them counts as theirs.
    folders: Vec<(PathBuf, String)>,
}

impl Owned {
    fn is_empty(&self) -> bool {
        self.files.is_empty() && self.folders.is_empty()
    }

    /// Whose file this is. `key` as `path_key` gives it.
    pub(super) fn owner(&self, key: &Path) -> Option<&str> {
        self.files.get(key).map(String::as_str).or_else(|| {
            self.folders
                .iter()
                .find(|(folder, _)| key.starts_with(folder))
                .map(|(_, name)| name.as_str())
        })
    }
}

impl Shared {
    /// Whose files are where. A download being moved uses its files in both folders.
    pub(super) fn files_for_kind(&self, kind: Kind) -> Owned {
        let mut seeds: Vec<Seed> = self
            .store
            .lock()
            .seeds
            .iter()
            .filter(|s| s.kind == kind)
            .cloned()
            .collect();
        if kind == Kind::Intake {
            let moving = self.moving.lock().clone();
            let targets: Vec<Seed> = seeds
                .iter()
                .filter_map(|seed| {
                    let folder = moving.get(&seed.info_hash)?.clone();
                    Some(Seed {
                        folder,
                        ..seed.clone()
                    })
                })
                .collect();
            seeds.extend(targets);
        }
        let mut out = Owned::default();
        for seed in &seeds {
            let listed = self
                .metainfo(&seed.info_hash)
                .or_else(|_| read_seed_metainfo(seed).map(|(_, meta)| Arc::new(meta)))
                .and_then(|meta| {
                    let mut keys = Vec::new();
                    for (rel, _) in meta.paths() {
                        let path = seed.folder.join(rel);
                        if kind == Kind::Intake {
                            // A download's unfinished file is `<name>.!qB` on disk.
                            keys.push(path_key(&crate::disk::with_incomplete_ext(&path))?);
                        }
                        keys.push(path_key(&path)?);
                    }
                    Ok(keys)
                });
            match listed {
                Ok(keys) => out
                    .files
                    .extend(keys.into_iter().map(|key| (key, seed.name.clone()))),
                Err(e) => {
                    // One such torrent must not stop every download.
                    tracing::debug!("The files of \"{}\" are not known: {e:#}", seed.name);
                    let folder = path_key(&seed.folder)
                        .unwrap_or_else(|_| normalize_path_case(seed.folder.as_os_str()));
                    out.folders.push((folder, seed.name.clone()));
                }
            }
        }
        out
    }

    /// Looks Air's files up once for all the downloads of a session that starts: with many of
    /// both, a lookup for each download took minutes. Call with `op_lock` held, under which
    /// Air's list does not change; what it returns ends the use of that answer.
    pub(super) fn remember_air_files(&self) -> impl Drop + '_ {
        struct Forget<'a>(&'a Shared);
        impl Drop for Forget<'_> {
            fn drop(&mut self) {
                *self.0.air_files.lock() = None;
            }
        }
        let files = Arc::new(self.files_for_kind(Kind::Air));
        *self.air_files.lock() = Some(files);
        Forget(self)
    }

    fn air_files(&self) -> Arc<Owned> {
        let remembered = self.air_files.lock().clone();
        remembered.unwrap_or_else(|| Arc::new(self.files_for_kind(Kind::Air)))
    }

    /// A download writes to (and may later delete) every file of its torrent in its folder.
    /// None of them may be a file Air seeds: that file is the user's original.
    pub(super) fn ensure_apart_from_air(
        &self,
        folder: &Path,
        meta: &Metainfo,
    ) -> anyhow::Result<()> {
        let air = self.air_files();
        if air.is_empty() {
            return Ok(());
        }
        for (rel, _) in meta.paths() {
            // Its `.!qB` name too: the download writes there while the file is unfinished.
            for path in crate::disk::both_names(&folder.join(&rel)) {
                if let Some(name) = air.owner(&path_key(&path)?) {
                    anyhow::bail!(
                        "{} is being seeded in Air ({name}). The download would overwrite it. Choose a different folder",
                        path.display()
                    );
                }
            }
        }
        Ok(())
    }

    pub(super) fn ensure_apart_from_intake(
        &self,
        folder: &Path,
        meta: &Metainfo,
    ) -> anyhow::Result<()> {
        self.ensure_not_deleting(folder, meta)?;
        let intake = self.files_for_kind(Kind::Intake);
        for (rel, _) in meta.paths() {
            let path = folder.join(rel);
            if let Some(name) = intake.owner(&path_key(&path)?) {
                bail!(
                    "{} belongs to the download \"{name}\". Remove it from the list first and keep its files",
                    path.display()
                );
            }
        }
        Ok(())
    }

    /// Old lists can contain multiple downloads writing the same file. Block both
    /// owners before either one starts. Scan the list only once per session restore.
    pub(super) fn saved_download_conflicts(&self, seeds: &[Seed]) -> HashMap<String, PathBuf> {
        let mut owners = HashMap::new();
        let mut conflicts = HashMap::new();
        for seed in seeds.iter().filter(|s| s.kind == Kind::Intake) {
            let (Ok(root), Ok(meta)) = (path_key(&seed.folder), self.metainfo(&seed.info_hash))
            else {
                // attach reports a missing torrent or inaccessible folder separately.
                continue;
            };
            for path in download_names(&root, &meta) {
                if let Some(other) = owners.insert(path.clone(), &seed.info_hash) {
                    conflicts.insert(other.clone(), path.clone());
                    conflicts.insert(seed.info_hash.clone(), path);
                }
            }
        }
        conflicts
    }

    /// The files of a removed download may still be on their way out ("remove with files").
    pub(super) fn ensure_not_deleting(&self, folder: &Path, meta: &Metainfo) -> anyhow::Result<()> {
        let deleting: Vec<_> = self.deleting.lock().values().cloned().collect();
        if deleting.is_empty() {
            return Ok(());
        }
        let wanted: HashSet<_> = download_names(&path_key(folder)?, meta).collect();
        for (old, info) in deleting {
            if download_names(&path_key(&old)?, &info).any(|p| wanted.contains(&p)) {
                return Err(MoveBusy(format!(
                    "The files of \"{}\" in this folder are still being deleted. Try again when that is done",
                    info.name
                ))
                .into());
            }
        }
        Ok(())
    }

    /// Both names are reserved even before a queued download has opened its files.
    /// A move reserves its new paths as well until the record changes folders.
    pub(super) fn check_download_paths(
        &self,
        folder: &Path,
        meta: &Metainfo,
    ) -> anyhow::Result<()> {
        check_output_paths(folder, meta)?;
        self.ensure_apart_from_air(folder, meta)?;
        self.ensure_not_deleting(folder, meta)?;
        let root = path_key(folder)?;
        let wanted: HashSet<_> = download_names(&root, meta).collect();
        let moving = self.moving.lock().clone();
        let others: Vec<_> = self
            .store
            .lock()
            .seeds
            .iter()
            .filter(|s| s.kind == Kind::Intake && s.info_hash != meta.info_hash)
            .map(|s| {
                (
                    s.info_hash.clone(),
                    s.folder.clone(),
                    s.shown_name().to_owned(),
                )
            })
            .collect();
        for (hash, old, name) in others {
            for other in std::iter::once(&old).chain(moving.get(&hash)) {
                let other_root = path_key(other)?;
                if !root.starts_with(&other_root) && !other_root.starts_with(&root) {
                    continue;
                }
                let info = self.metainfo(&hash).with_context(|| {
                    format!("Could not check the file paths for torrent \"{name}\"")
                })?;
                if let Some(path) = download_names(&other_root, &info).find(|p| wanted.contains(p))
                {
                    if other != &old {
                        return Err(MoveBusy(format!(
                            "The download \"{name}\" is being moved to {}. Try again when that move is done",
                            path.display()
                        ))
                        .into());
                    }
                    bail!(
                        "{} belongs to the download \"{name}\". Choose a different folder",
                        path.display()
                    );
                }
            }
        }
        Ok(())
    }
}

/// Refuses a finished download whose files were deleted or moved by hand, or whose drive is not
/// there. Attached without this, it would count as a new download into empty files.
pub(super) fn ensure_files_in_place(seed: &Seed, meta: &Metainfo) -> anyhow::Result<()> {
    let wanted: Vec<_> = meta
        .files
        .iter()
        .filter(|f| {
            f.length > 0
                && seed
                    .only_files
                    .as_ref()
                    .is_none_or(|chosen| chosen.contains(&f.index))
        })
        .collect();
    let missing = wanted
        .iter()
        .filter(|f| {
            let path = seed.folder.join(f.path.iter().collect::<PathBuf>());
            !crate::disk::both_names(&path)
                .iter()
                .any(|p| p.try_exists().unwrap_or(false))
        })
        .count();
    // No ": " in these messages: the window translates them link by link at ": ".
    let todo = "Put them back and check again. A check without them downloads them once more";
    let folder = seed.folder.display();
    ensure!(
        missing < wanted.len() || wanted.is_empty(),
        "The files are not in {folder}. {todo}"
    );
    ensure!(
        missing == 0,
        "{missing} of {} files are not in {folder}. {todo}",
        wanted.len()
    );
    Ok(())
}

/// There is nothing at the path. One that goes through a file is told apart on a Mac; on Windows
/// it is not found like any other.
pub(super) fn is_absent(e: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

pub(super) fn normalize_path_case(part: &std::ffi::OsStr) -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(part.to_string_lossy().replace('/', "\\").to_lowercase())
    } else if cfg!(target_os = "macos") {
        // A Mac's drive keeps the case of a name and ignores it, as Windows does.
        PathBuf::from(part.to_string_lossy().to_lowercase())
    } else {
        PathBuf::from(part)
    }
}

pub(super) fn path_key(path: &Path) -> anyhow::Result<PathBuf> {
    let full =
        std::path::absolute(path).with_context(|| format!("Invalid path: {}", path.display()))?;
    for ancestor in full.ancestors().take_while(|path| path.is_absolute()) {
        let mut canonical = match std::fs::canonicalize(ancestor) {
            Ok(path) => path,
            Err(e) if is_absent(&e) => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("Could not check {}", path.display()));
            }
        };
        let tail = full.strip_prefix(ancestor).expect("ancestor is a prefix");
        for component in tail.components() {
            match component {
                Component::ParentDir => {
                    canonical.pop();
                }
                Component::Normal(name) => canonical.push(name),
                _ => {}
            }
        }
        return Ok(normalize_path_case(canonical.as_os_str()));
    }
    Ok(normalize_path_case(full.as_os_str()))
}

/// root has already been canonicalized. All components below it are checked for links.
fn download_names(root: &Path, meta: &Metainfo) -> impl Iterator<Item = PathBuf> {
    meta.paths()
        .flat_map(move |(rel, _)| crate::disk::both_names(&root.join(rel)))
        .map(|p| normalize_path_case(p.as_os_str()))
}

pub(super) fn check_output_paths(folder: &Path, meta: &Metainfo) -> anyhow::Result<()> {
    fn check(path: &Path, directory: bool) -> anyhow::Result<bool> {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if is_absent(&e) => return Ok(false),
            Err(e) => {
                return Err(e).with_context(|| format!("Could not check {}", path.display()));
            }
        };
        // Symbolic links and junctions, which lead elsewhere. Other marks of the same kind do
        // not: OneDrive puts one on every file and folder it keeps.
        ensure!(
            !metadata.is_symlink()
                && if directory {
                    metadata.is_dir()
                } else {
                    metadata.is_file()
                },
            "Unsafe download path: {}",
            path.display()
        );
        Ok(true)
    }

    ensure!(!folder.as_os_str().is_empty(), "Choose a download folder");
    // The folder itself may be a link: the user chose it, or made it so. Whose files are there
    // is compared by where it leads (`path_key`).
    match std::fs::metadata(folder) {
        Ok(meta) => ensure!(
            meta.is_dir(),
            "Unsafe download path: {}",
            folder.display()
        ),
        Err(e) if is_absent(&e) => {}
        Err(e) => return Err(e).with_context(|| format!("Could not check {}", folder.display())),
    }
    let mut names = HashSet::new();
    for (file, _) in meta.paths() {
        for rel in crate::disk::both_names(&file) {
            ensure!(
                names.insert(normalize_path_case(rel.as_os_str())),
                "Two files in the torrent would use the same path: {}",
                rel.display()
            );
        }
        let mut path = folder.to_owned();
        if let Some(parent) = file.parent() {
            for part in parent.components() {
                path.push(part);
                check(&path, true)?;
            }
        }
        let path = folder.join(file);
        let marked = crate::disk::with_incomplete_ext(&path);
        let full_exists = check(&path, false)?;
        let marked_exists = check(&marked, false)?;
        ensure!(
            !(full_exists && marked_exists),
            "Both {} and {} exist. Move one of them away first",
            path.display(),
            marked.display()
        );
    }
    Ok(())
}
