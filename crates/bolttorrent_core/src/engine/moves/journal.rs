//! Write-ahead manifest for one download. seeds.json is the commit point. If it
//! still names the source, only verified files missing there are moved back.
//!
//! A move that cannot be finished or undone (a drive is away, a file was replaced meanwhile)
//! does not keep the program from starting: its download waits with an error that names both
//! folders (`Shared::hold_move`), and what the user does with it decides.
use super::*;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};

fn yes() -> bool {
    true
}

/// How a file is told from another one: by its volume and number where the file system keeps
/// one for each file, else by its size and time.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Stamp {
    volume: u64,
    id: u64,
    bytes: u64,
    modified: SystemTime,
    /// False on FAT, exFAT and network drives, where the number of a file can change when it
    /// is renamed or the drive is connected again.
    #[serde(default = "yes")]
    lasting_id: bool,
}

impl Stamp {
    pub(super) fn read(file: &File) -> std::io::Result<Self> {
        let meta = file.metadata()?;
        #[cfg(windows)]
        let (volume, id, lasting_id) = {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
                GetVolumeInformationByHandleW,
            };
            /// winnt.h: the numbers of files are lasting enough to open files by them.
            const FILE_SUPPORTS_OPEN_BY_FILE_ID: u32 = 0x0100_0000;
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            // SAFETY: the File owns the live handle and info is writable throughout the call.
            if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut flags = 0;
            // SAFETY: the handle is live, `flags` is writable, the rest is not asked for.
            let known = unsafe {
                GetVolumeInformationByHandleW(
                    file.as_raw_handle(),
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    &mut flags,
                    std::ptr::null_mut(),
                    0,
                )
            } != 0;
            (
                u64::from(info.dwVolumeSerialNumber),
                (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
                known && flags & FILE_SUPPORTS_OPEN_BY_FILE_ID != 0,
            )
        };
        #[cfg(unix)]
        let (volume, id, lasting_id) = {
            use std::os::unix::fs::MetadataExt;
            (meta.dev(), meta.ino(), true)
        };
        Ok(Self {
            volume,
            id,
            bytes: meta.len(),
            modified: meta.modified()?,
            lasting_id,
        })
    }

    pub(super) fn at(path: &Path) -> anyhow::Result<Option<Self>> {
        match fs::symlink_metadata(path) {
            Err(e) if super::super::paths::is_absent(&e) => Ok(None),
            Err(e) => Err(e.into()),
            Ok(m) => {
                ensure!(m.is_file(), "Not a regular file: {}", path.display());
                Ok(Some(Self::read(&File::open(path)?)?))
            }
        }
    }

    /// The same file. Its time may have changed: Windows changes it when a Mark-of-the-Web is
    /// written, for one.
    fn same_file(&self, other: &Self) -> bool {
        self.volume == other.volume
            && self.bytes == other.bytes
            && if self.lasting_id && other.lasting_id {
                self.id == other.id
            } else {
                // FAT keeps times to two seconds.
                let (a, b) = (self.modified, other.modified);
                a.duration_since(b)
                    .or_else(|_| b.duration_since(a))
                    .is_ok_and(|d| d <= Duration::from_secs(2))
            }
    }

    /// The same file, not written to since.
    pub(super) fn unchanged(&self, other: &Self) -> bool {
        self.same_file(other) && self.modified == other.modified
    }
}

#[derive(Serialize, Deserialize)]
struct Entry {
    rel: PathBuf,
    original: Stamp,
}

/// A drive of the move is not there (or another disk has its letter): everything may still be
/// well once it is connected again.
#[derive(Debug)]
pub(super) struct DriveAway(String);

impl std::fmt::Display for DriveAway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DriveAway {}

/// A drive letter can be reused by an entirely different disk between launches.
/// Record the volume hosting each folder, including when a new folder has no files.
fn volume(path: &Path) -> anyhow::Result<u64> {
    let existing = path
        .ancestors()
        .find(|p| p.is_dir())
        .context("Drive unavailable")?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
        let dir = File::options()
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(existing)?;
        Ok(Stamp::read(&dir)?.volume)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(existing.metadata()?.dev())
    }
}

/// What is left to do for a move found at the start, or one that failed.
enum Step {
    Move {
        entry: usize,
        src: PathBuf,
        dst: PathBuf,
        stamp: Stamp,
    },
    /// Our own copy of a file that is safe in its place.
    DropCopy { path: PathBuf, stamp: Stamp },
}

#[derive(Serialize, Deserialize)]
pub(super) struct Journal {
    hash: String,
    operation: u64,
    volumes: [u64; 2],
    from: PathBuf,
    to: PathBuf,
    entries: Vec<Entry>,
    #[serde(skip)]
    path: PathBuf,
    #[serde(skip)]
    pub(super) share: Arc<MoveShare>,
}

pub(super) fn path_of(data: &Path, hash: &str) -> PathBuf {
    data.join("moves").join(format!("{hash}.json"))
}

impl Journal {
    pub(super) fn begin(
        data: &Path,
        hash: &str,
        from: &Path,
        to: &Path,
        files: &[(PathBuf, u64)],
    ) -> anyhow::Result<Self> {
        let path = path_of(data, hash);
        ensure!(!path.try_exists()?, "A previous move still needs recovery");
        let mut entries = Vec::new();
        for (rel, _) in files {
            if let Some(original) = Stamp::at(&from.join(rel))? {
                ensure!(
                    !to.join(rel).try_exists()?,
                    "Destination already exists: {}",
                    to.join(rel).display()
                );
                entries.push(Entry {
                    rel: rel.clone(),
                    original,
                });
            }
        }
        let plan = Self {
            hash: hash.into(),
            operation: rand::random(),
            volumes: [volume(from)?, volume(to)?],
            from: from.into(),
            to: to.into(),
            entries,
            path,
            share: Arc::default(),
        };
        plan.ensure_room()?;
        fs::create_dir_all(data.join("moves"))?;
        crate::store::save_json(&plan.path, &plan)?;
        Ok(plan)
    }

    /// Refuses a move to another drive that has no room for it, before the first file is
    /// copied.
    fn ensure_room(&self) -> anyhow::Result<()> {
        if self.volumes[0] == self.volumes[1] {
            return Ok(());
        }
        let needed = self.entries.iter().fold(0u64, |sum, e| {
            sum.saturating_add(crate::disk::room_taken(&self.from.join(&e.rel), e.original.bytes))
        });
        // The folder may not exist yet.
        let free = self.to.ancestors().find_map(crate::disk::free_room);
        if let Some(free) = free
            && free < needed
        {
            bail!(
                "Not enough room in {} ({} needed, {} free)",
                self.to.display(),
                crate::disk::size_text(needed),
                crate::disk::size_text(free)
            );
        }
        Ok(())
    }

    // A rename keeps its file ID. A copy gets a new ID, recorded before publication.
    pub(super) fn receipt(&self, n: usize, forward: bool) -> PathBuf {
        self.path.with_extension(format!(
            "{}.{n}.{}",
            self.operation,
            if forward { "out" } else { "back" }
        ))
    }

    /// Whether `stamp`, found in the old folder (`at_new` false) or the new one, is the file
    /// that was to be moved, or the copy made of it there.
    fn ours(&self, n: usize, at_new: bool, stamp: &Stamp) -> anyhow::Result<bool> {
        Ok(stamp.same_file(&self.entries[n].original) || self.our_copy(n, at_new, stamp)?)
    }

    fn our_copy(&self, n: usize, at_new: bool, stamp: &Stamp) -> anyhow::Result<bool> {
        let proof = self.receipt(n, at_new);
        if !proof.try_exists()? {
            return Ok(false);
        }
        Ok(serde_json::from_slice::<Stamp>(&fs::read(proof)?)?.same_file(stamp))
    }

    /// Whether the disk that had this folder when the move began is there.
    fn drive_is_back(&self, new: bool) -> Result<(), DriveAway> {
        let folder = if new { &self.to } else { &self.from };
        match volume(folder) {
            Ok(now) if now == self.volumes[usize::from(new)] => Ok(()),
            Ok(_) => Err(DriveAway(format!(
                "A different disk is mounted at {}",
                folder.display()
            ))),
            Err(e) => {
                tracing::debug!("{}: {e:#}", folder.display());
                Err(DriveAway(format!("{} is not connected", folder.display())))
            }
        }
    }

    /// Moves every file to the new folder. A file there already is never replaced.
    pub(super) fn transfer(&self, name: &str) -> anyhow::Result<()> {
        self.drive_is_back(false)?;
        self.drive_is_back(true)?;
        let mut steps = Vec::new();
        // Preflight every entry before changing even one.
        for (i, entry) in self.entries.iter().enumerate() {
            let (src, dst) = (self.from.join(&entry.rel), self.to.join(&entry.rel));
            ensure!(
                Stamp::at(&dst)?.is_none(),
                "File already exists: {}",
                dst.display()
            );
            let stamp = Stamp::at(&src)?
                .with_context(|| format!("File not found: {}", src.display()))?;
            ensure!(
                self.ours(i, false, &stamp)?,
                "File changed: {}",
                src.display()
            );
            steps.push(Step::Move {
                entry: i,
                src,
                dst,
                stamp,
            });
        }
        self.run(steps, true, name)
    }

    /// Puts every file back where it was.
    pub(super) fn undo(&self, name: &str) -> anyhow::Result<()> {
        self.run(self.plan(false)?, false, name)
    }

    /// What brings the files into the folder seeds.json names: the new one when the move was
    /// `saved`, else the old one. Looks at every file before anything is changed: a detached
    /// drive must not be mistaken for an empty folder or for a successful rollback.
    fn plan(&self, saved: bool) -> anyhow::Result<Vec<Step>> {
        self.drive_is_back(saved)?;
        let other_away = self.drive_is_back(!saved).err();
        let (home, other) = if saved {
            (&self.to, &self.from)
        } else {
            (&self.from, &self.to)
        };
        let mut steps = Vec::new();
        for (i, entry) in self.entries.iter().enumerate() {
            let (here, there) = (home.join(&entry.rel), other.join(&entry.rel));
            let found = Stamp::at(&here)?;
            if let Some(away) = &other_away {
                // The file is in its place: what is on the other drive is not needed.
                match &found {
                    Some(found) if self.ours(i, saved, found)? => continue,
                    _ => return Err(DriveAway(away.0.clone()).into()),
                }
            }
            match (found, Stamp::at(&there)?) {
                (Some(found), None) => ensure!(
                    !saved || self.ours(i, true, &found)?,
                    "File changed: {}",
                    here.display()
                ),
                (Some(found), Some(copy)) => {
                    ensure!(
                        self.ours(i, saved, &found)?,
                        "File already exists or changed: {}",
                        here.display()
                    );
                    if !saved && self.our_copy(i, true, &copy)? {
                        steps.push(Step::DropCopy {
                            path: there,
                            stamp: copy,
                        });
                    }
                }
                (None, Some(stamp)) => {
                    ensure!(
                        self.ours(i, !saved, &stamp)?,
                        "File changed: {}",
                        there.display()
                    );
                    steps.push(Step::Move {
                        entry: i,
                        src: there,
                        dst: here,
                        stamp,
                    });
                }
                (None, None) => bail!("File missing from both folders: {}", entry.rel.display()),
            }
        }
        Ok(steps)
    }

    fn run(&self, steps: Vec<Step>, to_new: bool, name: &str) -> anyhow::Result<()> {
        let mut progress = MoveProgress {
            name,
            total: steps.iter().fold(0u64, |n, step| match step {
                Step::Move { stamp, .. } => n.saturating_add(stamp.bytes),
                Step::DropCopy { .. } => n,
            }),
            done: 0,
            logged: Instant::now(),
            share: &self.share,
        };
        let (moves, copies): (Vec<_>, Vec<_>) = steps
            .into_iter()
            .partition(|step| matches!(step, Step::Move { .. }));
        // The copies go last, when every original is known to be in its place.
        for step in moves.into_iter().chain(copies) {
            match step {
                Step::Move {
                    entry,
                    src,
                    dst,
                    stamp,
                } => {
                    ensure!(
                        Stamp::at(&src)?.is_some_and(|now| now.same_file(&stamp)),
                        "File changed: {}",
                        src.display()
                    );
                    move_file(&src, &dst, &mut progress, Some(&self.receipt(entry, to_new)))?;
                    progress.done = progress.done.saturating_add(stamp.bytes);
                    progress.report(0);
                }
                Step::DropCopy { path, stamp } => {
                    if Stamp::at(&path)?.is_some_and(|now| now.unchanged(&stamp))
                        && let Err(e) = fs::remove_file(&path)
                    {
                        tracing::warn!(
                            "A copy of an unfinished move stays at {}: {e}",
                            path.display()
                        );
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn clear(&self) -> anyhow::Result<()> {
        fs::remove_file(&self.path)?;
        // Most moves are on one volume and have no receipts. Avoid a pair of
        // failing filesystem operations per file in that common case.
        let prefix = format!("{}.{}.", self.hash, self.operation);
        if let Some(dir) = self.path.parent()
            && let Ok(entries) = fs::read_dir(dir)
        {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(tail) = name.to_str().and_then(|s| s.strip_prefix(&prefix)) else {
                    continue;
                };
                if let Some((index, "out" | "back")) = tail.split_once('.')
                    && index.parse::<usize>().is_ok_and(|i| i < self.entries.len())
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        Ok(())
    }

    /// Both folders, the one `seed` does not name first.
    fn other_folder(&self, seed: &Seed) -> PathBuf {
        if seed.folder == self.to {
            self.from.clone()
        } else {
            self.to.clone()
        }
    }

    /// Checks that the manifest is about this download, and says what is left to do.
    fn recovery(&self, shared: &Shared, seed: &Seed) -> anyhow::Result<Vec<Step>> {
        ensure!(
            seed.kind == Kind::Intake && (seed.folder == self.from || seed.folder == self.to),
            "The saved folder has changed"
        );
        let meta = shared.metainfo(&self.hash)?;
        ensure!(
            self.from.is_absolute()
                && self.to.is_absolute()
                && path_key(&self.from)? != path_key(&self.to)?,
            "Invalid move roots"
        );
        let mut allowed: HashSet<_> = meta
            .paths()
            .flat_map(|(p, _)| crate::disk::both_names(&p))
            .collect();
        for entry in &self.entries {
            ensure!(allowed.remove(&entry.rel), "Unknown file in move manifest");
        }
        let steps = self.plan(seed.folder == self.to)?;
        if !steps.is_empty() {
            // Something is to be changed: not through a link, nor in another torrent's files.
            shared.check_download_paths(&self.from, &meta)?;
            shared.check_download_paths(&self.to, &meta)?;
        }
        Ok(steps)
    }

    fn finish(&self, steps: Vec<Step>, seed: &Seed) -> anyhow::Result<()> {
        self.run(steps, seed.folder == self.to, seed.shown_name())?;
        for folder in [&self.from, &self.to] {
            self.remove_half_copies(folder);
        }
        self.clear()
    }

    /// A copy that a power cut broke off in the middle still has its temporary name.
    fn remove_half_copies(&self, folder: &Path) {
        let dirs: HashSet<PathBuf> = self
            .entries
            .iter()
            .filter_map(|e| Some(folder.join(&e.rel).parent()?.to_owned()))
            .collect();
        for dir in dirs {
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                let name = entry.file_name();
                if name
                    .to_str()
                    .and_then(|n| n.strip_prefix(COPY_PREFIX))
                    .is_some_and(|n| n.len() == 6 && n.chars().all(|c| c.is_ascii_alphanumeric()))
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
}

/// A recovery that has files to copy from one drive to another, which can take long.
pub(in crate::engine) struct Unfinished {
    journal: Journal,
    steps: Vec<Step>,
    seed: Seed,
}

impl Unfinished {
    pub(in crate::engine) fn hash(&self) -> &str {
        &self.seed.info_hash
    }

    /// How far it is, for the rows.
    pub(in crate::engine) fn share(&self) -> Arc<MoveShare> {
        self.journal.share.clone()
    }

    /// Waits for the disks: not on an async thread.
    pub(in crate::engine) fn finish(self) -> anyhow::Result<()> {
        self.journal.finish(self.steps, &self.seed)
    }
}

fn read(path: &Path) -> anyhow::Result<Journal> {
    let mut journal: Journal = serde_json::from_slice(&fs::read(path)?)
        .with_context(|| format!("Unreadable move manifest: {}", path.display()))?;
    ensure!(
        path.file_stem() == Some(journal.hash.as_ref()) && Id20::from_str(&journal.hash).is_ok(),
        "Invalid move manifest: {}",
        path.display()
    );
    path.clone_into(&mut journal.path);
    Ok(journal)
}

/// Recovers one move: at once when only names change, else the work comes back to be done by
/// the caller. The folders of the move are reserved while it lasts.
pub(super) fn recover(shared: &Shared, path: &Path) -> anyhow::Result<Option<Unfinished>> {
    let hash = path.file_stem().unwrap_or_default().to_string_lossy();
    let seed = shared.seed(&hash)?;
    let journal = read(path)?;
    let steps = journal.recovery(shared, &seed)?;
    shared
        .moving
        .lock()
        .insert(seed.info_hash.clone(), journal.other_folder(&seed));
    if journal.volumes[0] != journal.volumes[1]
        && steps.iter().any(|s| matches!(s, Step::Move { .. }))
    {
        return Ok(Some(Unfinished {
            journal,
            steps,
            seed,
        }));
    }
    journal.finish(steps, &seed)?;
    Ok(None)
}

/// The folders of a move that could not be recovered: the old one, the new one.
pub(super) fn folders(shared: &Shared, hash: &str) -> Option<[PathBuf; 2]> {
    let journal = read(&path_of(&shared.data_dir, hash)).ok()?;
    Some([journal.from, journal.to])
}

/// Forgets the move: the user decided what to do with the download. The files stay where they
/// are, in both folders.
pub(super) fn give_up(shared: &Shared, hash: &str) -> anyhow::Result<()> {
    let path = path_of(&shared.data_dir, hash);
    match read(&path) {
        Ok(journal) => {
            tracing::warn!(
                "The move from {} to {} is not finished: files can be in both folders",
                journal.from.display(),
                journal.to.display()
            );
            journal.clear()
        }
        Err(_) => Ok(fs::remove_file(&path)?),
    }
}

/// Runs before either session opens any files. Returns the recoveries that have files to copy
/// between drives. A move that cannot be recovered holds only its own download.
pub(in crate::engine) fn recover_all(shared: &Shared) -> Vec<Unfinished> {
    let dir = shared.data_dir.join("moves");
    let mut unfinished = Vec::new();
    for path in fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.path()) {
        if path.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let hash = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        if shared.seed(&hash).is_err() {
            // Not in the list (an older list was restored, or the file is not ours). Out of the
            // way of the next move of that torrent, kept for who looks for the files.
            tracing::warn!("{} is about a torrent that is not in the list", path.display());
            let _ = fs::rename(&path, path.with_extension("json.old"));
            continue;
        }
        match recover(shared, &path) {
            Ok(None) => {
                shared.moving.lock().remove(&hash);
            }
            Ok(Some(work)) => unfinished.push(work),
            Err(e) => shared.hold_move(&hash, e),
        }
    }
    unfinished
}
