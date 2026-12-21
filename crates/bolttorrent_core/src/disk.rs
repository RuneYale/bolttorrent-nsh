//! How a download keeps its files on disk (Intake only, never Air), as qBittorrent 5.3 does:
//!
//! * files and folders renamed inside a torrent (`Seed::renames`, applied to the metainfo so
//!   every path check of the engine sees the names on disk);
//! * the `.!qB` ending of files still downloading (`EngineSettings::incomplete_ext`): a file
//!   gets its real name once all its pieces are here, and the ending back if a recheck finds it
//!   incomplete;
//! * preallocation (`EngineSettings::preallocate`): a wanted file gets its full size on disk,
//!   not as a sparse file, once it has been checked. Skipped files are never preallocated.
//!
//! A `DiskStorage` reads and writes the files of one torrent; its `DiskLayout`, shared with
//! the engine, knows where each file is right now. Renaming a file renames it on disk while the
//! storage keeps it open (Windows allows that: files are opened with FILE_SHARE_DELETE).
//!
//! A file is opened when a piece of it is read or written, and only then: a queued or paused
//! download holds no file. A complete file is open for reading at most, so other programs can
//! run it, mount it or open it for themselves. A file nobody chose is created only when a piece
//! it shares with a chosen one is written, and then as a sparse file: without that Windows
//! fills everything before that piece with zeros on disk.

use std::{
    any::TypeId,
    collections::{BTreeMap, HashSet},
    fs::{File, OpenOptions},
    io::IoSlice,
    path::{Path, PathBuf},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, bail, ensure};
use librqbit::{
    ManagedTorrentShared, TorrentMetadata,
    storage::{
        BoxStorageFactory, StorageFactory, StorageFactoryExt, TorrentStorage,
        filesystem::{FilesystemStorageFactory, OurFileExt},
    },
};
use parking_lot::{Mutex, RwLock, RwLockWriteGuard};

use crate::preflight::{Metainfo, validate_component};

/// What qBittorrent appends to the name of a file that is not complete yet.
pub const INCOMPLETE_EXT: &str = ".!qB";

/// `path` with `.!qB` appended to its file name.
pub(crate) fn with_incomplete_ext(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(INCOMPLETE_EXT);
    PathBuf::from(name)
}

/// Both names a download's file may have on disk: its own and the one with `.!qB`.
pub(crate) fn both_names(path: &Path) -> [PathBuf; 2] {
    [path.to_owned(), with_incomplete_ext(path)]
}

/// Checks a new name for a file or folder of a torrent like qBittorrent 5.3: not empty, no
/// path separators, no characters or device names Windows refuses, no trailing dot or space.
pub fn validate_file_name(name: &str) -> anyhow::Result<()> {
    ensure!(!name.trim().is_empty(), "Type a name");
    ensure!(
        name != "." && name != "..",
        "\"{name}\" cannot be used as a name"
    );
    // No ": " in these messages: the window translates them link by link at ": ".
    ensure!(
        !name.chars().any(|c| "\\/:*?\"<>|".contains(c)),
        "A name cannot contain any of \\/:*?\"<>|"
    );
    ensure!(
        !name.chars().any(char::is_control),
        "A name cannot contain control characters"
    );
    ensure!(
        !name.ends_with(['.', ' ']),
        "A name cannot end with a dot or a space"
    );
    ensure!(
        !name.ends_with(INCOMPLETE_EXT),
        "A name cannot end with {INCOMPLETE_EXT}, which marks unfinished files"
    );
    // Windows counts UTF-16 units, 255 of them in a name, and an unfinished file needs room for
    // its ending.
    ensure!(
        name.encode_utf16().count() + INCOMPLETE_EXT.len() <= 255,
        "The name is too long"
    );
    validate_component(name).map_err(|_| anyhow::anyhow!("\"{name}\" is reserved by Windows"))
}

/// Gives the files their renamed paths (`Seed::renames`). Entries for unknown files, or that
/// are not safe paths, are ignored: the file keeps its name from the .torrent.
pub(crate) fn apply_renames(meta: &mut Metainfo, renames: &BTreeMap<usize, Vec<String>>) {
    if renames.is_empty() {
        return;
    }
    for file in &mut meta.files {
        if let Some(path) = renames.get(&file.index)
            && !path.is_empty()
            && path.iter().all(|c| validate_component(c).is_ok())
        {
            file.path = path.clone();
        }
    }
}

fn key(path: &[String]) -> Vec<String> {
    path.iter().map(|c| c.to_lowercase()).collect()
}

/// What renaming `from` (a file's path, or a folder: the path shared by the files under it)
/// to `new_name` changes: the new path of every file it moves. Refused when the name is not
/// valid or when two files would end up with the same path (Windows ignores case), or a file
/// where a folder is.
pub(crate) fn plan_rename(
    meta: &Metainfo,
    from: &[String],
    new_name: &str,
) -> anyhow::Result<Vec<(usize, Vec<String>)>> {
    validate_file_name(new_name)?;
    ensure!(!from.is_empty(), "Choose a file or a folder to rename");
    let depth = from.len();
    let is_file = meta.files.iter().any(|f| f.path == from);
    let moved: Vec<(usize, Vec<String>)> = meta
        .files
        .iter()
        .filter(|f| {
            if is_file {
                f.path == from
            } else {
                f.path.len() > depth && f.path[..depth] == *from
            }
        })
        .map(|f| {
            let mut path = f.path.clone();
            path[depth - 1] = new_name.to_owned();
            (f.index, path)
        })
        .collect();
    ensure!(!moved.is_empty(), "No such file or folder in the torrent");
    if from[depth - 1] == new_name {
        return Ok(Vec::new());
    }
    // The new set of paths: one name per file, no file where a folder is.
    let mut paths: Vec<Vec<String>> = meta
        .files
        .iter()
        .map(|f| {
            moved
                .iter()
                .find(|(i, _)| *i == f.index)
                .map_or_else(|| f.path.clone(), |(_, p)| p.clone())
        })
        .collect();
    paths.sort_by_key(|p| key(p));
    let mut seen = HashSet::new();
    for path in &paths {
        ensure!(
            seen.insert(key(path)),
            "The torrent already has a file named \"{}\"",
            path.join("\\")
        );
    }
    let files: HashSet<Vec<String>> = paths.iter().map(|p| key(p)).collect();
    for path in &paths {
        for depth in 1..path.len() {
            ensure!(
                !files.contains(&key(&path[..depth])),
                "\"{}\" would be both a file and a folder",
                path[..depth].join("\\")
            );
        }
    }
    Ok(moved)
}

/// A file of the torrent: where it belongs (inside the torrent's folder) and where it is now.
struct Place {
    rel: PathBuf,
    length: u64,
    /// Where the storage found or created it; None until then.
    on_disk: Option<PathBuf>,
    /// It got its full size on disk, so it must not become sparse.
    preallocated: bool,
}

/// The handle of one file.
enum Slot {
    /// Not open: opened by the next read or write.
    Shut,
    Open { file: File, writable: bool },
    /// The torrent paused or stopped and another storage took over (`take`).
    Gone,
}

type Slots = Vec<RwLock<Slot>>;

/// Where each file of one download is, shared by the engine and the download's storage.
pub(crate) struct DiskLayout {
    folder: PathBuf,
    /// By torrent file index; None for padding files.
    places: Mutex<Vec<Option<Place>>>,
    /// By torrent file index: written since its data was last sent to the drive.
    unflushed: Vec<AtomicBool>,
    /// Sent to the drive, which may still hold it in a cache of its own. Locked while data is
    /// being sent, so `flush_data` never passes over a file `settle` is busy with.
    in_drive_cache: Mutex<bool>,
    /// The handles of the storage in use now.
    open: Mutex<Weak<Slots>>,
    /// `settle` is at work.
    settling: AtomicBool,
    preallocate: bool,
    incomplete_ext: AtomicBool,
}

impl DiskLayout {
    pub(crate) fn new(
        folder: &Path,
        meta: &Metainfo,
        preallocate: bool,
        incomplete_ext: bool,
    ) -> Arc<Self> {
        let count = meta.files.iter().map(|f| f.index + 1).max().unwrap_or(0);
        let mut places: Vec<Option<Place>> = (0..count).map(|_| None).collect();
        for file in &meta.files {
            places[file.index] = Some(Place {
                rel: file.path.iter().collect(),
                length: file.length,
                on_disk: None,
                preallocated: false,
            });
        }
        Arc::new(Self {
            folder: folder.to_owned(),
            places: Mutex::new(places),
            unflushed: (0..count).map(|_| AtomicBool::new(false)).collect(),
            in_drive_cache: Mutex::new(false),
            open: Mutex::new(Weak::new()),
            settling: AtomicBool::new(false),
            preallocate,
            incomplete_ext: AtomicBool::new(incomplete_ext),
        })
    }

    pub(crate) fn set_incomplete_ext(&self, on: bool) {
        self.incomplete_ext.store(on, Ordering::SeqCst);
    }

    /// Where file `index` is on disk now, if it was opened.
    #[cfg(test)]
    pub(crate) fn on_disk(&self, index: usize) -> Option<PathBuf> {
        self.places
            .lock()
            .get(index)?
            .as_ref()?
            .on_disk
            .clone()
    }

    fn new_slots(&self, count: usize) -> Arc<Slots> {
        let slots = Arc::new((0..count).map(|_| RwLock::new(Slot::Shut)).collect());
        *self.open.lock() = Arc::downgrade(&slots);
        slots
    }

    /// Whichever of its two names the file has on disk, if any.
    fn find(&self, place: &Place) -> anyhow::Result<Option<PathBuf>> {
        let full = self.folder.join(&place.rel);
        let marked = with_incomplete_ext(&full);
        let has_full = full.try_exists()?;
        let has_marked = marked.try_exists()?;
        ensure!(
            !(has_full && has_marked),
            "Both {} and {} exist. Move one of them away first",
            full.display(),
            marked.display()
        );
        Ok(if has_marked {
            Some(marked)
        } else {
            has_full.then_some(full)
        })
    }

    fn open_for_reading(&self, index: usize) -> anyhow::Result<File> {
        // Held while opening, so that a rename (`sync_names`) does not move the file away.
        let mut places = self.places.lock();
        let place = places
            .get_mut(index)
            .and_then(Option::as_mut)
            .context("no such file")?;
        if place.on_disk.is_none() {
            place.on_disk = self.find(place)?;
        }
        let path = place.on_disk.as_ref().context("the file is not there yet")?;
        File::open(path).with_context(|| format!("Could not open {}", path.display()))
    }

    /// Opens the file for writing. A file that was never there is created. One that was there
    /// and is gone (deleted or moved by hand) is made anew only `after_check`, which counted its
    /// pieces as missing; later they would pass for downloaded in a new empty file.
    fn open_for_writing(&self, index: usize, after_check: bool) -> anyhow::Result<File> {
        let mut places = self.places.lock();
        let place = places
            .get_mut(index)
            .and_then(Option::as_mut)
            .context("no such file")?;
        if place.on_disk.is_none() {
            place.on_disk = self.find(place)?;
        }
        let known = place.on_disk.is_some();
        let path = match &place.on_disk {
            Some(path) => path.clone(),
            None => {
                // A new file gets the ending while the option is on.
                let full = self.folder.join(&place.rel);
                if self.incomplete_ext.load(Ordering::SeqCst) {
                    with_incomplete_ext(&full)
                } else {
                    full
                }
            }
        };
        if !known || after_check {
            let dir = path.parent().context("bug: no parent")?;
            std::fs::create_dir_all(dir)
                .with_context(|| format!("Could not create {}", dir.display()))?;
        }
        // A download always resumes over its own files (`AddTorrentOptions::overwrite`).
        let file = match OpenOptions::new()
            .create(!known || after_check)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
        {
            Ok(file) => file,
            Err(e) if known && !after_check && e.kind() == std::io::ErrorKind::NotFound => {
                bail!(
                    "{} is gone from the disk. Check the files again to download it once more",
                    path.display()
                );
            }
            Err(e) => {
                return Err(e).with_context(|| format!("Could not open {}", path.display()));
            }
        };
        #[cfg(windows)]
        if !place.preallocated {
            librqbit::storage::filesystem::mark_file_sparse(&file);
        }
        place.on_disk = Some(path);
        Ok(file)
    }

    fn written(&self, index: usize) {
        if let Some(unflushed) = self.unflushed.get(index) {
            unflushed.store(true, Ordering::Release);
        }
    }

    /// Brings what was written since the last call from Windows' cache to the disk itself. The
    /// saved list of checked pieces is written after it, so that after a power cut it never
    /// vouches for data that did not reach the disk.
    pub(crate) fn flush_data(&self) -> anyhow::Result<()> {
        let mut in_drive_cache = self.in_drive_cache.lock();
        let mut last = None;
        for index in 0..self.unflushed.len() {
            if self.send_to_drive(index, &mut in_drive_cache)? {
                last = Some(index);
            }
        }
        if *in_drive_cache {
            // One flush of any file empties the cache of the drive, which all of them share:
            // with many small files that costs a small part of a flush of each.
            let file = last
                .into_iter()
                .chain(0..self.unflushed.len())
                .find_map(|index| self.flush_handle(index).ok().flatten());
            match file {
                Some(file) => file.sync_data().context("Could not flush the drive's cache")?,
                // No file is left there, or each is in use in a way that does not let us.
                None => bail!("Could not flush the drive's cache"),
            }
            *in_drive_cache = false;
        }
        Ok(())
    }

    /// Sends what was written to the file to its drive. False when there was nothing to send.
    fn send_to_drive(&self, index: usize, in_drive_cache: &mut bool) -> anyhow::Result<bool> {
        if !self.unflushed[index].swap(false, Ordering::AcqRel) {
            return Ok(false);
        }
        match self.flush_handle(index).and_then(|file| match file {
            Some(file) => Ok(Some(send_to_drive(&file)?)),
            None => Ok(None),
        }) {
            Ok(None) => Ok(false),
            Ok(Some(())) => {
                *in_drive_cache = true;
                Ok(true)
            }
            Err(e) => {
                self.unflushed[index].store(true, Ordering::Release);
                Err(e).context("Could not flush the downloaded data to the disk")
            }
        }
    }

    /// A handle of its own to flush the file with, so that reads, writes and a pause do not wait
    /// for the disk. None when the file is gone: the next check finds that.
    fn flush_handle(&self, index: usize) -> anyhow::Result<Option<File>> {
        if let Some(slots) = self.open.lock().upgrade()
            && let Some(slot) = slots.get(index)
            && let Slot::Open {
                file,
                writable: true,
            } = &*slot.read()
        {
            return Ok(Some(file.try_clone()?));
        }
        // Flushing any handle flushes all the cached data of the file.
        let places = self.places.lock();
        let Some(path) = places
            .get(index)
            .and_then(Option::as_ref)
            .and_then(|p| p.on_disk.as_ref())
        else {
            return Ok(None);
        };
        match OpenOptions::new().write(true).open(path) {
            Ok(file) => Ok(Some(file)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("Could not open {}", path.display())),
        }
    }

    /// The complete files still open for writing. `progress` is the bytes each file has.
    pub(crate) fn to_settle(&self, progress: &[u64]) -> Vec<usize> {
        let Some(slots) = self.open.lock().upgrade() else {
            return Vec::new();
        };
        let places = self.places.lock();
        places
            .iter()
            .enumerate()
            .filter(|(index, place)| {
                let complete = place.as_ref().is_some_and(|p| {
                    progress.get(*index).is_some_and(|&have| have >= p.length)
                });
                complete
                    && slots.get(*index).and_then(|s| s.try_read()).is_some_and(|s| {
                        matches!(*s, Slot::Open { writable: true, .. })
                    })
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// Closes these complete files; they open again for reading. While a program holds a file
    /// open for writing, Windows does not run it, mount it, or give it to a program that wants
    /// it unchanged. Waits for the disk: not on an async thread.
    pub(crate) fn settle(&self, files: &[usize]) {
        if self.settling.swap(true, Ordering::AcqRel) {
            return;
        }
        for &index in files {
            let sent = self.send_to_drive(index, &mut self.in_drive_cache.lock());
            if let Err(e) = sent {
                tracing::debug!("{e:#}");
                continue;
            }
            let Some(slots) = self.open.lock().upgrade() else {
                break;
            };
            if let Some(slot) = slots.get(index) {
                let mut slot = slot.write();
                if matches!(*slot, Slot::Open { writable: true, .. })
                    && !self.unflushed[index].load(Ordering::Acquire)
                {
                    *slot = Slot::Shut;
                }
            }
        }
        self.settling.store(false, Ordering::Release);
    }

    /// Gives every file the name it should have now: `<name>.!qB` while it is incomplete and
    /// the option is on, its own name otherwise. `progress` is the bytes each file has.
    /// Returns what could not be renamed.
    pub(crate) fn sync_names(&self, progress: &[u64]) -> Vec<String> {
        let ext = self.incomplete_ext.load(Ordering::SeqCst);
        let mut problems = Vec::new();
        let mut places = self.places.lock();
        for (index, place) in places.iter_mut().enumerate() {
            let Some(place) = place else { continue };
            let Some(current) = &place.on_disk else {
                continue;
            };
            let Some(&have) = progress.get(index) else {
                continue;
            };
            let full = self.folder.join(&place.rel);
            let wanted = if ext && have < place.length {
                with_incomplete_ext(&full)
            } else {
                full
            };
            if *current == wanted {
                continue;
            }
            if std::fs::symlink_metadata(&wanted).is_ok() {
                problems.push(format!(
                    "Could not rename {}: {} already exists",
                    current.display(),
                    wanted.display()
                ));
                continue;
            }
            match rename_noreplace(current, &wanted) {
                Ok(()) => place.on_disk = Some(wanted),
                Err(e) => problems.push(format!(
                    "Could not rename {} to {}: {e}",
                    current.display(),
                    wanted.display()
                )),
            }
        }
        problems
    }

    /// Moves file `index` to `rel` inside the torrent's folder, on disk too (keeping its `.!qB`
    /// ending, if it has one). The storage may not have opened it yet (a paused or queued
    /// download after a restart): then whichever of its names is on disk moves. Returns the
    /// old and the new place on disk when a file was moved.
    pub(crate) fn rename(
        &self,
        index: usize,
        rel: &Path,
    ) -> anyhow::Result<Option<(PathBuf, PathBuf)>> {
        let mut places = self.places.lock();
        let place = places
            .get_mut(index)
            .and_then(Option::as_mut)
            .context("No such file in the torrent")?;
        let moved = match place.on_disk.clone() {
            Some(current) => {
                let full = self.folder.join(rel);
                let target = if current == with_incomplete_ext(&self.folder.join(&place.rel)) {
                    with_incomplete_ext(&full)
                } else {
                    full
                };
                rename_file(&current, &target)?;
                place.on_disk = Some(target.clone());
                Some((current, target))
            }
            None => {
                let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
                for (from, to) in both_names(&self.folder.join(&place.rel))
                    .into_iter()
                    .zip(both_names(&self.folder.join(rel)))
                {
                    if std::fs::symlink_metadata(&from).is_err() {
                        continue;
                    }
                    if let Err(e) = rename_file(&from, &to) {
                        for (from, to) in moved.iter().rev() {
                            let _ = rename_noreplace(to, from);
                        }
                        return Err(e);
                    }
                    moved.push((from, to));
                }
                moved.into_iter().next()
            }
        };
        place.rel = rel.to_owned();
        Ok(moved)
    }
}

/// Writes the file's data from Windows' cache to its drive, without the much slower order to
/// the drive to empty its own cache.
#[cfg(windows)]
fn send_to_drive(file: &File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::{
        Wdk::Storage::FileSystem::NtFlushBuffersFileEx, Win32::System::IO::IO_STATUS_BLOCK,
    };
    /// ntifs.h: write the data and the metadata, do not send the drive a SYNC.
    const FLUSH_FLAGS_NO_SYNC: u32 = 2;
    let mut status = IO_STATUS_BLOCK::default();
    // SAFETY: the File owns the live handle, `status` is writable throughout the call, and no
    // parameters are passed.
    let code = unsafe {
        NtFlushBuffersFileEx(
            file.as_raw_handle(),
            FLUSH_FLAGS_NO_SYNC,
            std::ptr::null(),
            0,
            &mut status,
        )
    };
    if code >= 0 {
        return Ok(());
    }
    // A file system that does not know the flag.
    file.sync_data()
}

/// macOS: `fsync` sends the data to the drive; only `F_FULLFSYNC` (what `sync_data` is there)
/// also orders the drive to empty its cache.
#[cfg(target_os = "macos")]
fn send_to_drive(file: &File) -> std::io::Result<()> {
    use std::os::fd::AsRawFd as _;
    // SAFETY: the File owns the live descriptor.
    if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
        return Ok(());
    }
    file.sync_data()
}

#[cfg(not(any(windows, target_os = "macos")))]
fn send_to_drive(file: &File) -> std::io::Result<()> {
    file.sync_data()
}

/// Gives the file its size and the room for it on the drive. Windows does both with the size;
/// elsewhere a size alone makes a sparse file.
pub(crate) fn set_len_with_room(file: &File, length: u64) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        use std::os::{fd::AsRawFd as _, unix::fs::MetadataExt as _};
        let has = file.metadata()?.blocks() * 512;
        if length > has {
            let mut want = libc::fstore_t {
                fst_flags: libc::F_ALLOCATECONTIG | libc::F_ALLOCATEALL,
                fst_posmode: libc::F_PEOFPOSMODE,
                fst_offset: 0,
                fst_length: i64::try_from(length - has).unwrap_or(i64::MAX),
                fst_bytesalloc: 0,
            };
            // SAFETY: the File owns the live descriptor and `want` outlives both calls.
            let given = unsafe {
                libc::fcntl(file.as_raw_fd(), libc::F_PREALLOCATE, &raw mut want) == 0 || {
                    want.fst_flags = libc::F_ALLOCATEALL; // not in one piece
                    libc::fcntl(file.as_raw_fd(), libc::F_PREALLOCATE, &raw mut want) == 0
                }
            };
            if !given {
                let e = std::io::Error::last_os_error();
                // exFAT and network drives do not know it: the size alone, as before.
                if e.kind() == std::io::ErrorKind::StorageFull {
                    return Err(e);
                }
            }
        }
    }
    file.set_len(length)
}

/// Whether the file can have parts that were never written and take no room.
pub(crate) fn is_sparse(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_SPARSE_FILE;
        meta.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE != 0
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::MetadataExt as _;
        meta.blocks() * 512 < meta.len()
    }
}

#[cfg(windows)]
fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// The room a file of `length` takes: less than its length when it is sparse.
pub(crate) fn room_taken(path: &Path, length: u64) -> u64 {
    #[cfg(windows)]
    if std::fs::metadata(path).is_ok_and(|m| is_sparse(&m)) {
        use windows_sys::Win32::Storage::FileSystem::{GetCompressedFileSizeW, INVALID_FILE_SIZE};
        let mut high = 0;
        // SAFETY: the path ends with a 0 and `high` is writable.
        let low = unsafe { GetCompressedFileSizeW(wide(path).as_ptr(), &mut high) };
        if low != INVALID_FILE_SIZE {
            return length.min((u64::from(high) << 32) | u64::from(low));
        }
    }
    #[cfg(not(windows))]
    if let Ok(meta) = std::fs::metadata(path) {
        use std::os::unix::fs::MetadataExt as _;
        return length.min(meta.blocks() * 512);
    }
    length
}

/// The room left for us on the drive of an existing folder.
pub fn free_room(folder: &Path) -> Option<u64> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let mut free = 0;
        // SAFETY: the path ends with a 0, `free` is writable, the rest is not asked for.
        let known = unsafe {
            GetDiskFreeSpaceExW(
                wide(folder).as_ptr(),
                &mut free,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        } != 0;
        known.then_some(free)
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let path = std::ffi::CString::new(folder.as_os_str().as_bytes()).ok()?;
        // `statfs`, not `statvfs`: the latter counts blocks in 32 bits here.
        // SAFETY: all zeros is a valid statfs, the path ends with a 0.
        let mut s: libc::statfs = unsafe { std::mem::zeroed() };
        let known = unsafe { libc::statfs(path.as_ptr(), &raw mut s) } == 0;
        known.then(|| s.f_bavail.saturating_mul(u64::from(s.f_bsize)))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = folder;
        None
    }
}

/// "1.5 GB" for a message.
pub(crate) fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000. && unit + 1 < UNITS.len() {
        value /= 1024.;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// The destination can appear after preflight. Ask the system to check at the rename itself.
#[cfg(windows)]
pub fn rename_noreplace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

    fn wide(path: &Path) -> std::io::Result<Vec<u16>> {
        let mut units: Vec<_> = path.as_os_str().encode_wide().collect();
        if units.contains(&0) {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        if units.len() >= 248
            && let (Some(dir), Some(name)) = (path.parent(), path.file_name())
        {
            // Canonical Windows paths use the extended-length prefix. The destination
            // itself must not exist, so only resolve its parent.
            units = dir
                .canonicalize()?
                .join(name)
                .as_os_str()
                .encode_wide()
                .collect();
        }
        units.push(0);
        Ok(units)
    }
    let (from, to) = (wide(from)?, wide(to)?);
    // SAFETY: both UTF-16 buffers are NUL-terminated and live through the call.
    // No MOVEFILE_REPLACE_EXISTING and no implicit copy across volumes.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn rename_noreplace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::unix::{ffi::OsStrExt as _, fs::MetadataExt as _};
    let c = |p: &Path| {
        std::ffi::CString::new(p.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))
    };
    let (c_from, c_to) = (c(from)?, c(to)?);
    // SAFETY: both paths end with a 0 and live through the call.
    if unsafe { libc::renamex_np(c_from.as_ptr(), c_to.as_ptr(), libc::RENAME_EXCL) } == 0 {
        return Ok(());
    }
    let e = std::io::Error::last_os_error();
    let same_file = || {
        let id = |p: &Path| std::fs::symlink_metadata(p).map(|m| (m.dev(), m.ino()));
        id(from).is_ok_and(|a| id(to).is_ok_and(|b| a == b))
    };
    match e.raw_os_error() {
        // Only the case changes: the "other" file is this one.
        Some(libc::EEXIST) if same_file() => std::fs::rename(from, to),
        // A drive that cannot promise it (exFAT, a network share).
        Some(libc::ENOTSUP | libc::EINVAL) => {
            if std::fs::symlink_metadata(to).is_ok() {
                return Err(std::io::ErrorKind::AlreadyExists.into());
            }
            std::fs::rename(from, to)
        }
        _ => Err(e),
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn rename_noreplace(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::hard_link(from, to)?;
    if let Err(e) = std::fs::remove_file(from) {
        let _ = std::fs::remove_file(to);
        return Err(e);
    }
    Ok(())
}

/// Renames a file, making its folder first. Never over another file; a change of case only
/// is allowed (the same file on Windows and macOS).
pub(crate) fn rename_file(from: &Path, to: &Path) -> anyhow::Result<()> {
    let same_file = from.to_string_lossy().to_lowercase() == to.to_string_lossy().to_lowercase();
    if !same_file && std::fs::symlink_metadata(to).is_ok() {
        bail!("{} already exists", to.display());
    }
    if let Some(dir) = to.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("Could not create {}", dir.display()))?;
    }
    rename_noreplace(from, to)
        .with_context(|| format!("Could not rename {} to {}", from.display(), to.display()))
}

/// Removes the folders under `root` that held `rels` and are empty now (deepest first).
pub(crate) fn remove_empty_parents(root: &Path, rels: &[PathBuf]) {
    let mut dirs: Vec<PathBuf> = rels
        .iter()
        .flat_map(|rel| {
            rel.ancestors()
                .skip(1)
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| root.join(p))
                .collect::<Vec<_>>()
        })
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for dir in dirs {
        let _ = std::fs::remove_dir(dir);
    }
}

/// Makes `DiskStorage`s over one `DiskLayout`. It counts as a filesystem storage, so the
/// session keeps its fast-resume data.
#[derive(Clone)]
pub(crate) struct DiskStorageFactory {
    layout: Arc<DiskLayout>,
}

impl DiskStorageFactory {
    pub(crate) fn new(layout: Arc<DiskLayout>) -> Self {
        Self { layout }
    }
}

impl StorageFactory for DiskStorageFactory {
    type Storage = DiskStorage;

    fn create(
        &self,
        _shared: &ManagedTorrentShared,
        _metadata: &TorrentMetadata,
    ) -> anyhow::Result<DiskStorage> {
        Ok(DiskStorage {
            layout: self.layout.clone(),
            slots: Arc::new(Vec::new()),
            checked: false,
        })
    }

    fn is_type_id(&self, type_id: TypeId) -> bool {
        type_id == TypeId::of::<Self>() || type_id == TypeId::of::<FilesystemStorageFactory>()
    }

    fn clone_box(&self) -> BoxStorageFactory {
        self.clone().boxed()
    }
}

pub(crate) struct DiskStorage {
    layout: Arc<DiskLayout>,
    /// By torrent file index.
    slots: Arc<Slots>,
    /// False until the check of the files is over (the storage that ran it is then replaced).
    checked: bool,
}

impl DiskStorage {
    fn slot(&self, index: usize) -> anyhow::Result<&RwLock<Slot>> {
        self.slots.get(index).context("no such file")
    }

    /// Runs `f` on the file, opened for writing.
    fn write<R>(
        &self,
        index: usize,
        f: impl FnOnce(&File) -> anyhow::Result<R>,
    ) -> anyhow::Result<R> {
        let lock = self.slot(index)?;
        let mut slot = lock.read();
        if !matches!(*slot, Slot::Open { writable: true, .. }) {
            drop(slot);
            let mut open = lock.write();
            match *open {
                Slot::Open { writable: true, .. } => {}
                Slot::Gone => bail!("the file is closed"),
                _ => {
                    *open = Slot::Open {
                        file: self.layout.open_for_writing(index, !self.checked)?,
                        writable: true,
                    }
                }
            }
            slot = RwLockWriteGuard::downgrade(open);
        }
        let Slot::Open { file, .. } = &*slot else {
            bail!("the file is closed");
        };
        f(file)
    }
}

impl TorrentStorage for DiskStorage {
    /// Finds the files that are there. Nothing is opened or created yet.
    fn init(
        &mut self,
        _shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<()> {
        // An unplugged drive must not pass for a download that has nothing yet: the check
        // would forget its pieces.
        ensure!(
            self.layout.folder.ancestors().any(Path::is_dir),
            "Could not open {}. Is its drive connected?",
            self.layout.folder.display()
        );
        {
            let mut places = self.layout.places.lock();
            for (index, info) in metadata.file_infos.iter().enumerate() {
                if info.attrs.padding {
                    continue;
                }
                let place = places
                    .get_mut(index)
                    .and_then(Option::as_mut)
                    .with_context(|| format!("bug: no place for file {index}"))?;
                place.on_disk = self.layout.find(place)?;
            }
        }
        self.slots = self.layout.new_slots(metadata.file_infos.len());
        Ok(())
    }

    fn pread_exact(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let lock = self.slot(file_id)?;
        let mut slot = lock.read();
        if matches!(*slot, Slot::Shut) {
            drop(slot);
            let mut open = lock.write();
            if matches!(*open, Slot::Shut) {
                *open = Slot::Open {
                    file: self.layout.open_for_reading(file_id)?,
                    writable: false,
                };
            }
            slot = RwLockWriteGuard::downgrade(open);
        }
        let Slot::Open { file, .. } = &*slot else {
            bail!("the file is closed");
        };
        file.pread_exact(offset, buf)
    }

    fn pwrite_all(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        self.write(file_id, |file| file.pwrite_all(offset, buf))?;
        self.layout.written(file_id);
        Ok(())
    }

    fn pwrite_all_vectored(
        &self,
        file_id: usize,
        offset: u64,
        bufs: [IoSlice<'_>; 2],
    ) -> anyhow::Result<usize> {
        if bufs.iter().all(|b| b.is_empty()) {
            return Ok(0);
        }
        let written = self.write(file_id, |file| file.pwrite_all_vectored(offset, bufs))?;
        self.layout.written(file_id);
        Ok(written)
    }

    fn remove_file(&self, file_id: usize, _filename: &Path) -> anyhow::Result<()> {
        let path = self
            .layout
            .places
            .lock()
            .get(file_id)
            .and_then(Option::as_ref)
            .and_then(|p| p.on_disk.clone())
            .context("no such file")?;
        Ok(std::fs::remove_file(path)?)
    }

    fn remove_directory_if_empty(&self, path: &Path) -> anyhow::Result<()> {
        let path = self.layout.folder.join(path);
        if path.is_dir() && std::fs::read_dir(&path)?.next().is_none() {
            std::fs::remove_dir(&path)?;
        }
        Ok(())
    }

    /// Called for every wanted file once the torrent is checked, and for a file chosen later.
    /// Preallocated files get their clusters now; the others are sparse, as rqbit's own storage
    /// makes them.
    fn ensure_file_length(&self, file_id: usize, length: u64) -> anyhow::Result<()> {
        {
            let mut places = self.layout.places.lock();
            let place = places
                .get_mut(file_id)
                .and_then(Option::as_mut)
                .context("no such file")?;
            place.preallocated = self.layout.preallocate;
            // A complete file, or one that got its size before: no need to open it for writing.
            if let Some(path) = &place.on_disk
                && std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == length)
            {
                return Ok(());
            }
        }
        let reserve = self.layout.preallocate;
        self.write(file_id, |file| {
            if reserve {
                set_len_with_room(file, length)?;
            } else {
                file.set_len(length)?;
            }
            Ok(())
        })
    }

    fn data_flusher(&self) -> Option<librqbit::storage::DataFlusher> {
        let layout = self.layout.clone();
        Some(Arc::new(move || layout.flush_data()))
    }

    fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
        for slot in self.slots.iter() {
            // Waits for a read or a write under way; later ones are refused.
            *slot.write() = Slot::Gone;
        }
        Ok(Box::new(Self {
            layout: self.layout.clone(),
            slots: self.layout.new_slots(self.slots.len()),
            checked: true,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::PreviewFile;

    fn meta(paths: &[&str]) -> Metainfo {
        let mut meta = Metainfo::parse(&single_torrent()).unwrap();
        meta.files = paths
            .iter()
            .enumerate()
            .map(|(index, p)| PreviewFile {
                index,
                path: p.split('/').map(str::to_owned).collect(),
                length: 10,
            })
            .collect();
        meta
    }

    fn single_torrent() -> Vec<u8> {
        // d4:infod6:lengthi10e4:name1:a12:piece lengthi16384e6:pieces20:<20 bytes>ee
        let mut t = b"d4:infod6:lengthi10e4:name1:a12:piece lengthi16384e6:pieces20:".to_vec();
        t.extend_from_slice(&[0u8; 20]);
        t.extend_from_slice(b"ee");
        t
    }

    fn s(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|p| (*p).to_owned()).collect()
    }

    #[test]
    fn names_are_checked_like_qbittorrent() {
        for ok in ["Movie (2026).mkv", "файл.txt", ".hidden", "a b"] {
            validate_file_name(ok).unwrap_or_else(|e| panic!("{ok}: {e:#}"));
        }
        for bad in [
            "", "  ", ".", "..", "a/b", "a\\b", "a:b", "a*b", "a?b", "a\"b", "a<b", "a>b", "a|b",
            "a\u{1}b", "name.", "name ", "x.!qB",
        ] {
            assert!(validate_file_name(bad).is_err(), "{bad:?} must be refused");
        }
        // Names of devices on Windows, ordinary ones elsewhere.
        for device in ["CON", "con.txt", "LPT1", "COM9.log", "NUL"] {
            assert_eq!(validate_file_name(device).is_err(), cfg!(windows), "{device:?}");
        }
        // Windows counts UTF-16 units, and ".!qB" must still fit.
        validate_file_name(&"ю".repeat(251)).unwrap();
        for long in ["ю".repeat(252), "a".repeat(252), "😀".repeat(126)] {
            assert!(validate_file_name(&long).is_err());
        }
    }

    #[test]
    fn a_file_and_a_folder_are_renamed() {
        let m = meta(&["a.bin", "sub/b.bin", "sub/deep/c.bin", "notes.txt"]);
        assert_eq!(
            plan_rename(&m, &s(&["a.bin"]), "A movie.bin").unwrap(),
            vec![(0, s(&["A movie.bin"]))]
        );
        assert_eq!(
            plan_rename(&m, &s(&["sub"]), "Extras").unwrap(),
            vec![
                (1, s(&["Extras", "b.bin"])),
                (2, s(&["Extras", "deep", "c.bin"]))
            ]
        );
        assert_eq!(
            plan_rename(&m, &s(&["sub", "deep"]), "more").unwrap(),
            vec![(2, s(&["sub", "more", "c.bin"]))]
        );
        assert!(plan_rename(&m, &s(&["a.bin"]), "a.bin").unwrap().is_empty());
        // Only the case changes: allowed, it is the same name to nobody else.
        assert_eq!(
            plan_rename(&m, &s(&["a.bin"]), "A.BIN").unwrap(),
            vec![(0, s(&["A.BIN"]))]
        );
    }

    #[test]
    fn renames_that_clash_are_refused() {
        let m = meta(&["a.bin", "sub/b.bin", "notes.txt"]);
        let err = |from: &[&str], to: &str| {
            format!("{:#}", plan_rename(&m, &s(from), to).unwrap_err())
        };
        assert!(err(&["a.bin"], "NOTES.txt").contains("already has"));
        assert!(err(&["a.bin"], "sub").contains("both a file and a folder"));
        assert!(err(&["sub"], "a.bin").contains("both a file and a folder"));
        assert!(err(&["missing"], "x").contains("No such"));
        assert!(err(&["a.bin"], "bad|name").contains("cannot contain"));
    }

    #[test]
    fn renames_are_applied_to_the_metainfo() {
        let mut m = meta(&["a.bin", "sub/b.bin"]);
        let mut renames = BTreeMap::new();
        renames.insert(1, s(&["Extras", "b.bin"]));
        renames.insert(7, s(&["ghost"]));
        renames.insert(0, s(&["..", "escape"]));
        apply_renames(&mut m, &renames);
        assert_eq!(m.files[0].path, s(&["a.bin"]), "an unsafe path is ignored");
        assert_eq!(m.files[1].path, s(&["Extras", "b.bin"]));
    }

    #[test]
    fn names_follow_progress_and_the_option() {
        let dir = tempfile::tempdir().unwrap();
        let m = meta(&["a.bin", "sub/b.bin"]);
        let layout = DiskLayout::new(dir.path(), &m, false, true);
        {
            let mut places = layout.places.lock();
            for (i, rel) in ["a.bin.!qB", "sub/b.bin.!qB"].iter().enumerate() {
                let path = dir.path().join(rel);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, b"0123456789").unwrap();
                places[i].as_mut().unwrap().on_disk = Some(path);
            }
        }
        assert!(layout.sync_names(&[10, 3]).is_empty());
        assert_eq!(layout.on_disk(0).unwrap(), dir.path().join("a.bin"));
        assert!(dir.path().join("a.bin").exists());
        assert_eq!(
            layout.on_disk(1).unwrap(),
            dir.path().join("sub/b.bin.!qB")
        );
        layout.set_incomplete_ext(false);
        assert!(layout.sync_names(&[10, 3]).is_empty());
        assert!(dir.path().join("sub/b.bin").exists());
        layout.set_incomplete_ext(true);
        assert!(layout.sync_names(&[10, 3]).is_empty());
        assert!(dir.path().join("sub/b.bin.!qB").exists());

        // A rename keeps the ending of an unfinished file.
        layout
            .rename(1, Path::new("Extras/b2.bin"))
            .unwrap()
            .unwrap();
        assert!(dir.path().join("Extras/b2.bin.!qB").exists());
        assert!(!dir.path().join("sub/b.bin.!qB").exists());
        layout.rename(0, Path::new("A.bin")).unwrap();
        assert_eq!(layout.on_disk(0).unwrap(), dir.path().join("A.bin"));
    }

    /// A storage over `layout`, as the session has it after the check.
    fn storage(layout: &Arc<DiskLayout>, files: usize) -> DiskStorage {
        DiskStorage {
            layout: layout.clone(),
            slots: layout.new_slots(files),
            checked: true,
        }
    }

    #[test]
    fn complete_files_are_closed_for_writing_once_their_data_is_on_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let m = meta(&["a.bin", "sub/b.bin"]);
        let layout = DiskLayout::new(dir.path(), &m, false, true);
        let disk = storage(&layout, 2);
        assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none(), "nothing yet");
        disk.pwrite_all(0, 0, b"0123456789").unwrap();
        disk.pwrite_all(1, 0, b"012").unwrap();
        assert!(dir.path().join("a.bin.!qB").exists() && dir.path().join("sub/b.bin.!qB").exists());
        let unflushed = || {
            layout
                .unflushed
                .iter()
                .map(|f| f.load(Ordering::SeqCst))
                .collect::<Vec<_>>()
        };
        assert_eq!(unflushed(), [true, true]);

        let progress = [10, 3];
        assert_eq!(layout.to_settle(&progress), [0], "only the complete one");
        layout.settle(&[0]);
        assert!(layout.to_settle(&progress).is_empty());
        assert_eq!(unflushed(), [false, true]);
        assert!(*layout.in_drive_cache.lock(), "the drive has not been told to write it yet");
        let mut buf = [0u8; 10];
        disk.pread_exact(0, 0, &mut buf).unwrap();
        assert_eq!(&buf, b"0123456789");
        assert!(layout.to_settle(&progress).is_empty(), "reading opens it for reading");

        layout.flush_data().unwrap();
        assert_eq!(unflushed(), [false, false]);
        assert!(!*layout.in_drive_cache.lock());

        // A pause closes everything; what was not flushed yet still is.
        disk.pwrite_all(1, 3, b"345").unwrap();
        let next = disk.take().unwrap();
        assert!(disk.pwrite_all(1, 6, b"6").is_err(), "the old storage is closed");
        layout.flush_data().unwrap();
        assert_eq!(unflushed(), [false, false]);

        // A file deleted by hand does not come back empty, with its pieces counted as there.
        std::fs::remove_file(dir.path().join("sub/b.bin.!qB")).unwrap();
        let err = next.pwrite_all(1, 6, b"6789").unwrap_err();
        assert!(format!("{err:#}").contains("gone from the disk"), "{err:#}");
        assert!(!dir.path().join("sub/b.bin.!qB").exists());
    }

    #[test]
    fn files_not_opened_yet_are_renamed_on_disk() {
        // A paused download after a restart: its storage never opened the files.
        let dir = tempfile::tempdir().unwrap();
        let m = meta(&["a.bin", "sub/b.bin", "c.bin"]);
        let layout = DiskLayout::new(dir.path(), &m, false, true);
        std::fs::write(dir.path().join("a.bin"), b"done").unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/b.bin.!qB"), b"part").unwrap();

        let moved = layout.rename(0, Path::new("A movie.bin")).unwrap();
        assert_eq!(
            moved,
            Some((dir.path().join("a.bin"), dir.path().join("A movie.bin")))
        );
        assert!(dir.path().join("A movie.bin").exists());
        assert!(!dir.path().join("a.bin").exists());
        assert_eq!(layout.on_disk(0), None, "still not opened");

        layout.rename(1, Path::new("Extras/b.bin")).unwrap();
        assert!(dir.path().join("Extras/b.bin.!qB").exists());
        assert!(!dir.path().join("sub/b.bin.!qB").exists());

        // Nothing on disk yet: only the name in the list changes.
        assert_eq!(layout.rename(2, Path::new("d.bin")).unwrap(), None);
        assert_eq!(layout.places.lock()[2].as_ref().unwrap().rel, Path::new("d.bin"));
        assert_eq!(
            layout.places.lock()[0].as_ref().unwrap().rel,
            Path::new("A movie.bin")
        );
    }
}
