//! qBittorrent's options for adding torrents and placing their content (Options → Downloads and
//! the add dialog of qBittorrent 5.3/5.4): the content layout, excluded file names, stop
//! conditions, automatic torrent management by category folders, copies of .torrent files,
//! watch folder options and how removed content goes away (deleted or to the Recycle Bin).
//!
//! The settings live in `seeds.json` (`EngineSettings::adding`); every field has a default that
//! keeps the behaviour BoltTorrent had before them. Only Intake writes files: none of this ever
//! moves, renames or deletes a file Air seeds.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::preflight::Metainfo;

/// Where a torrent's files go inside the chosen folder (qBittorrent "Torrent content layout").
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentLayout {
    /// As the torrent has it: a multi-file torrent in a folder of its name, a single file
    /// straight in the folder.
    #[default]
    Original,
    /// Always a folder of the torrent's name, a single file too (its name without the
    /// extension).
    Subfolder,
    /// Never a folder of its own: the files go straight into the chosen folder.
    NoSubfolder,
}

/// When a torrent that starts is stopped again by itself (qBittorrent "Torrent stop condition").
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopCondition {
    #[default]
    None,
    /// Once the file list is known: a magnet link is added stopped after its metadata came.
    /// A .torrent file has it already, so for one this is the same as None, as in qBittorrent.
    MetadataReceived,
    /// After the files on disk were checked.
    FilesChecked,
}

/// What "remove with files" does with them (qBittorrent "Torrent content removing mode").
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoveMode {
    #[default]
    Delete,
    /// To the Recycle Bin of their drive, from where Explorer can put them back.
    RecycleBin,
}

/// What happens to a .torrent file a watch folder took (qBittorrent "Delete .torrent files
/// afterwards").
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TorrentFileAfter {
    /// It is renamed to `.added` (or `.error`), as before.
    #[default]
    Never,
    /// Deleted when the torrent was added; renamed to `.error` when it was not.
    IfAdded,
    /// Deleted either way.
    Always,
}

/// What happens to torrents in automatic mode when their category or its folder changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TmmChange {
    /// Their files move to the new folder.
    Relocate,
    /// They switch to manual mode and their files stay.
    Manual,
}

/// The options of one watch folder; a field left None takes the general default.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchFolder {
    pub folder: PathBuf,
    /// Where its torrents download. None = the category's folder or the download folder.
    pub save_path: Option<PathBuf>,
    pub category: Option<String>,
    pub start_paused: Option<bool>,
    pub layout: Option<ContentLayout>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AddingSettings {
    /// The window opens the add dialog for a dropped or opened torrent; off, it adds it to
    /// Intake with the defaults below.
    pub show_dialog: bool,
    /// New downloads are added paused ("Do not start the download automatically").
    pub start_paused: bool,
    pub stop_condition: StopCondition,
    /// New downloads go first in the queue instead of last.
    pub add_to_top: bool,
    pub content_layout: ContentLayout,
    /// Adding a torrent that is already in the list adds its trackers to the one there.
    pub merge_trackers: bool,
    /// Masks (`*`, `?`, `[a-z]`), one per entry: files whose name or folder matches are not
    /// downloaded.
    pub excluded_names: Vec<String>,
    /// Files without an extension are not downloaded either (qBittorrent 5.4).
    pub exclude_no_extension: bool,
    /// Every download is checked once more when it completes.
    pub recheck_on_completion: bool,
    /// A copy of each added .torrent file goes here.
    pub copy_torrents_to: Option<PathBuf>,
    /// A copy of the .torrent file of each finished download goes here.
    pub copy_finished_to: Option<PathBuf>,
    /// New downloads are in automatic mode: their folder follows their category.
    pub auto_tmm: bool,
    pub on_category_change: TmmChange,
    pub on_category_folder_change: TmmChange,
    pub on_save_path_change: TmmChange,
    pub remove_mode: RemoveMode,
    pub watch_after: TorrentFileAfter,
    pub watch: Vec<WatchFolder>,
    /// The download folder of the window, for automatic mode: kept here by the app, not set
    /// with the rest (`Engine::set_adding` leaves it as it is).
    pub save_path: Option<PathBuf>,
}

impl Default for AddingSettings {
    fn default() -> Self {
        Self {
            show_dialog: true,
            start_paused: false,
            stop_condition: StopCondition::None,
            add_to_top: false,
            content_layout: ContentLayout::Original,
            merge_trackers: false,
            excluded_names: Vec::new(),
            exclude_no_extension: false,
            recheck_on_completion: false,
            copy_torrents_to: None,
            copy_finished_to: None,
            auto_tmm: false,
            // qBittorrent's defaults: a new category moves the files, a changed folder of a
            // category or of the downloads leaves them and switches the torrents to manual.
            on_category_change: TmmChange::Relocate,
            on_category_folder_change: TmmChange::Manual,
            on_save_path_change: TmmChange::Manual,
            remove_mode: RemoveMode::Delete,
            watch_after: TorrentFileAfter::Never,
            watch: Vec::new(),
            save_path: None,
        }
    }
}

impl AddingSettings {
    /// The options of a watched folder (case and a trailing slash do not matter).
    pub fn watch_folder(&self, folder: &Path) -> Option<&WatchFolder> {
        self.watch.iter().find(|w| same_folder(&w.folder, folder))
    }
}

/// What one add asks besides the source, the folder and the files. None takes the default of
/// [`AddingSettings`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AddOptions {
    pub layout: Option<ContentLayout>,
    pub auto_tmm: Option<bool>,
    pub category: Option<String>,
    pub stop_condition: Option<StopCondition>,
    pub add_to_top: Option<bool>,
    /// Trust the files already on disk: every piece counts as verified and only a sample is
    /// read (one piece per file and a few more). Intake only. If a file differs, the sample
    /// usually notices and the full check runs anyway; a damaged piece outside the sample is
    /// not noticed, so the download could stay incomplete or hand peers bad data.
    pub skip_check: bool,
    /// The caller chose the files itself (the add dialog): the excluded names are not applied
    /// again on top of its choice.
    pub files_chosen: bool,
    /// What the torrent brings along from another client (`qb_import`). Intake only.
    pub carried: Option<Box<Carried>>,
}

/// A torrent's past in another client: its dates and counters, its renamed files and its own
/// settings, so it goes on here as it was there.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Carried {
    pub added_unix: Option<u64>,
    /// None for an unfinished download.
    pub finished_unix: Option<u64>,
    pub uploaded_total: u64,
    pub downloaded_total: u64,
    pub seeding_secs: u64,
    pub display_name: Option<String>,
    pub tags: Vec<String>,
    /// As in `Seed::renames`: the files already have these names on disk.
    pub renames: BTreeMap<usize, Vec<String>>,
    pub high_files: Vec<usize>,
    pub limits: crate::share::SeedLimits,
    pub up_limit_kib: Option<u32>,
    pub down_limit_kib: Option<u32>,
    pub sequential: bool,
    pub first_last_pieces: bool,
    pub super_seeding: bool,
    pub forced: bool,
    /// Where an unfinished download moves when it is done; None: it stays in its folder.
    pub final_folder: Option<PathBuf>,
}

impl Carried {
    /// Gives the new `seed` its past.
    pub(crate) fn apply(self, seed: &mut crate::store::Seed) {
        seed.added_unix = self.added_unix.unwrap_or(seed.added_unix);
        seed.finished_unix = self.finished_unix;
        seed.uploaded_total = self.uploaded_total;
        seed.downloaded_total = self.downloaded_total;
        seed.seeding_secs = self.seeding_secs;
        seed.display_name = self.display_name;
        seed.tags = self.tags;
        seed.renames = self.renames;
        seed.high_files = self.high_files;
        seed.up_limit_kib = self.up_limit_kib;
        seed.down_limit_kib = self.down_limit_kib;
        seed.sequential = self.sequential;
        seed.first_last_pieces = self.first_last_pieces;
        seed.super_seeding = self.super_seeding;
        seed.forced = self.forced;
        seed.final_folder = self.final_folder;
        seed.set_share_limits(self.limits);
    }
}

/// `a` and `b` name the same folder, whatever the case and a trailing slash.
pub fn same_folder(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        p.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    };
    norm(a) == norm(b)
}

// ---- content layout ------------------------------------------------------------------------

/// The folder a torrent's files are rooted in when it is put into `base` with `layout`.
pub(crate) fn content_folder(layout: ContentLayout, meta: &Metainfo, base: &Path) -> PathBuf {
    let name = if meta.name.is_empty() {
        meta.info_hash.as_str()
    } else {
        meta.name.as_str()
    };
    match layout {
        ContentLayout::Original if meta.multi_file => base.join(name),
        ContentLayout::Original | ContentLayout::NoSubfolder => base.to_owned(),
        ContentLayout::Subfolder if meta.multi_file => base.join(name),
        ContentLayout::Subfolder => base.join(stem(name)),
    }
}

/// Whether the folder a torrent's files are rooted in is its own (made for it, removed with
/// it once empty) or the chosen folder itself, which is never removed.
pub(crate) fn own_folder(layout: Option<ContentLayout>, meta: &Metainfo) -> bool {
    match layout.unwrap_or_default() {
        ContentLayout::Original => meta.multi_file,
        ContentLayout::Subfolder => true,
        ContentLayout::NoSubfolder => false,
    }
}

/// A file name without its last extension ("Film.mkv" → "Film"); a name that is all
/// extension (".hidden") or has none stays as it is.
fn stem(name: &str) -> &str {
    match name.rfind('.') {
        Some(0) | None => name,
        Some(i) => {
            // Windows refuses a folder name ending in a dot or a space.
            let s = name[..i].trim_end_matches([' ', '.']);
            if s.is_empty() { name } else { s }
        }
    }
}

// ---- excluded file names ---------------------------------------------------------------------

/// Whether a file of a torrent (its path inside the torrent) is excluded by the masks or, with
/// `no_extension`, because its name has no extension. A mask matches the file's name or the
/// name of any folder on its path, ignoring case, like qBittorrent's.
pub fn is_excluded(path: &[String], masks: &[String], no_extension: bool) -> bool {
    let Some(name) = path.last() else {
        return false;
    };
    if no_extension && !has_extension(name) {
        return true;
    }
    masks
        .iter()
        .map(|m| m.trim())
        .filter(|m| !m.is_empty())
        .any(|mask| path.iter().any(|part| glob_match(mask, part)))
}

/// The indices of the excluded files among `files` (index, path).
pub fn excluded_indices<'a>(
    files: impl IntoIterator<Item = (usize, &'a [String])>,
    masks: &[String],
    no_extension: bool,
) -> Vec<usize> {
    files
        .into_iter()
        .filter(|(_, path)| is_excluded(path, masks, no_extension))
        .map(|(i, _)| i)
        .collect()
}

/// The excluded-name list as typed: one mask per line (commas and semicolons separate too).
pub fn parse_masks(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for m in text.split(['\n', '\r', ';']).map(str::trim) {
        if !m.is_empty() && !out.iter().any(|o| o.eq_ignore_ascii_case(m)) {
            out.push(m.to_owned());
        }
    }
    out
}

fn has_extension(name: &str) -> bool {
    name.rfind('.').is_some_and(|i| i > 0 && i + 1 < name.len())
}

/// Wildcard match of a whole name: `*` any run, `?` one character, `[abc]`, `[a-z]` and
/// `[!x]` a class; no case.
pub fn glob_match(mask: &str, name: &str) -> bool {
    let p: Vec<char> = mask.chars().flat_map(char::to_lowercase).collect();
    let s: Vec<char> = name.chars().flat_map(char::to_lowercase).collect();
    glob_at(&p, &s)
}

fn glob_at(p: &[char], s: &[char]) -> bool {
    // Iterative with one star to fall back to: linear for the common masks.
    let (mut pi, mut si) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while si < s.len() {
        if pi < p.len() {
            match p[pi] {
                '*' => {
                    star = Some((pi, si));
                    pi += 1;
                    continue;
                }
                '?' => {
                    pi += 1;
                    si += 1;
                    continue;
                }
                '[' => match class(&p[pi..], s[si]) {
                    Some((true, len)) => {
                        pi += len;
                        si += 1;
                        continue;
                    }
                    Some((false, _)) => {}
                    // A lone "[" is itself.
                    None if s[si] == '[' => {
                        pi += 1;
                        si += 1;
                        continue;
                    }
                    None => {}
                },
                c if c == s[si] => {
                    pi += 1;
                    si += 1;
                    continue;
                }
                _ => {}
            }
        }
        match star {
            Some((sp, ss)) => {
                pi = sp + 1;
                si = ss + 1;
                star = Some((sp, ss + 1));
            }
            None => return false,
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

/// `[...]` at the start of `p` against `c`: (matched, length of the class), None when the
/// bracket is not closed.
fn class(p: &[char], c: char) -> Option<(bool, usize)> {
    let end = p.iter().skip(1).position(|&x| x == ']').map(|i| i + 1)?;
    let mut body = &p[1..end];
    if body.is_empty() {
        return None;
    }
    let negate = matches!(body[0], '!' | '^');
    if negate {
        body = &body[1..];
    }
    let mut hit = false;
    let mut i = 0;
    while i < body.len() {
        if i + 2 < body.len() && body[i + 1] == '-' {
            hit |= (body[i]..=body[i + 2]).contains(&c);
            i += 3;
        } else {
            hit |= body[i] == c;
            i += 1;
        }
    }
    Some((hit != negate, end + 1))
}

// ---- automatic torrent management ------------------------------------------------------------

/// How a torrent was filed before its category went or changed (`Engine::restore_categories`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filed {
    pub info_hash: String,
    pub category: String,
    pub auto_tmm: bool,
}

/// `name` after the category `from` was renamed to `to`: itself, or the one inside it
/// ("Films/Old" of "Films"). Whether it changed.
pub fn rename_in(name: &mut String, from: &str, to: &str) -> bool {
    let new = if name == from {
        to.to_owned()
    } else if let Some(rest) = name.strip_prefix(from).and_then(|r| r.strip_prefix('/')) {
        format!("{to}/{rest}")
    } else {
        return false;
    };
    *name = new;
    true
}

/// The folder of a category in automatic mode: its own folder; a subcategory ("A/B") without
/// one takes its parent's folder with its last part added; else the download folder.
pub fn category_folder(
    categories: &[crate::store::Category],
    name: &str,
    save_path: Option<&Path>,
) -> Option<PathBuf> {
    let own = |n: &str| {
        categories
            .iter()
            .find(|c| c.name == n)
            .and_then(|c| c.folder.clone())
    };
    if let Some(folder) = own(name) {
        return Some(folder);
    }
    let parts: Vec<&str> = name.split('/').filter(|p| !p.is_empty()).collect();
    for cut in (1..parts.len()).rev() {
        if let Some(folder) = own(&parts[..cut].join("/")) {
            let mut path = folder;
            for part in &parts[cut..] {
                path.push(part);
            }
            return Some(path);
        }
    }
    save_path.map(Path::to_owned)
}

// ---- copies of .torrent files ------------------------------------------------------------------

/// A free path for `name`.torrent in `dir`: "Name.torrent", else "Name (2).torrent", … — an
/// existing file is never replaced. The name is cleaned of characters Windows refuses.
pub fn torrent_copy_path(dir: &Path, name: &str) -> PathBuf {
    let clean: String = name
        .chars()
        .map(|c| {
            if c < ' ' || ":<>\"|?*/\\".contains(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let clean = clean.trim().trim_end_matches('.');
    let base = if clean.is_empty() { "torrent" } else { clean };
    let first = dir.join(format!("{base}.torrent"));
    if std::fs::symlink_metadata(&first).is_err() {
        return first;
    }
    (2..)
        .map(|n| dir.join(format!("{base} ({n}).torrent")))
        .find(|p| std::fs::symlink_metadata(p).is_err())
        .expect("some number is free")
}

/// Writes a copy of a .torrent file into `dir` under the torrent's name. Never replaces a file.
pub fn copy_torrent(dir: &Path, name: &str, bytes: &[u8]) -> anyhow::Result<PathBuf> {
    use anyhow::Context as _;
    use std::io::Write as _;
    std::fs::create_dir_all(dir).with_context(|| format!("Could not create {}", dir.display()))?;
    // Two copies at once could pick the same free name: `create_new` refuses the second, which
    // then takes the next one.
    for _ in 0..16 {
        let path = torrent_copy_path(dir, name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                file.write_all(bytes)
                    .with_context(|| format!("Could not write {}", path.display()))?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e).with_context(|| format!("Could not write {}", path.display()));
            }
        }
    }
    anyhow::bail!(
        "Could not find a free name for {name}.torrent in {}",
        dir.display()
    )
}

// ---- removing content --------------------------------------------------------------------------

/// The files and folders "remove with files" takes away: the files of the torrent that exist
/// (under either name: an unfinished one may still end in `.!qB`), then its folders deepest
/// first (they go only when empty), then its own folder.
pub(crate) fn removal_paths(
    folder: &Path,
    meta: &Metainfo,
    own_folder: bool,
) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut files = Vec::new();
    let mut dirs = std::collections::HashSet::new();
    for (rel, _) in meta.paths() {
        for path in crate::disk::both_names(&folder.join(&rel)) {
            if std::fs::symlink_metadata(&path).is_ok() {
                files.push(path);
            }
        }
        dirs.extend(
            rel.ancestors()
                .skip(1)
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| folder.join(p)),
        );
    }
    let mut dirs: Vec<PathBuf> = dirs.into_iter().collect();
    dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    if own_folder {
        dirs.push(folder.to_owned());
    }
    (files, dirs)
}

/// The root of the volume `path` is on (`D:\`, or the folder a volume is mounted at).
#[cfg(windows)]
fn volume_root(path: &Path) -> Option<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;
    let full = std::path::absolute(path).ok()?;
    let wide: Vec<u16> = full.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut root = vec![0u16; wide.len().max(260) + 1];
    // SAFETY: `wide` ends with a 0 and `root` is as long as we say.
    let ok = unsafe { GetVolumePathNameW(wide.as_ptr(), root.as_mut_ptr(), root.len() as u32) };
    if ok == 0 {
        return None;
    }
    let end = root.iter().position(|&c| c == 0)?;
    root.truncate(end + 1);
    Some(root)
}

/// Whether Windows keeps a Recycle Bin on the drive `path` is on. Only local fixed drives
/// have one: on removable and network drives a "delete to the Recycle Bin" deletes for good.
#[cfg(windows)]
pub(crate) fn has_recycle_bin(path: &Path) -> bool {
    use windows_sys::Win32::{
        Storage::FileSystem::GetDriveTypeW,
        UI::Shell::{SHQUERYRBINFO, SHQueryRecycleBinW},
    };
    const DRIVE_FIXED: u32 = 3;
    let Some(root) = volume_root(path) else {
        return false;
    };
    // SAFETY: `root` ends with a 0.
    if unsafe { GetDriveTypeW(root.as_ptr()) } != DRIVE_FIXED {
        return false;
    }
    let mut info = SHQUERYRBINFO {
        cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `root` ends with a 0; `info` says its own size.
    unsafe { SHQueryRecycleBinW(root.as_ptr(), &mut info) >= 0 }
}

/// A file that was to be deleted and stays, with the reason.
#[derive(Debug)]
pub(crate) struct Kept {
    pub path: PathBuf,
    pub why: String,
}

/// Deletes files for good, as many as it can, and returns the ones that stay.
pub(crate) fn delete(paths: &[PathBuf]) -> Vec<Kept> {
    paths
        .iter()
        .filter_map(|path| match std::fs::remove_file(path) {
            Ok(()) => None,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => Some(Kept {
                path: path.clone(),
                why: e.to_string(),
            }),
        })
        .collect()
}

/// Refuses the Recycle Bin for a folder on a drive without one, where Windows would delete the
/// files for good without asking.
pub(crate) fn ensure_recycle_bin(folder: &Path) -> anyhow::Result<()> {
    #[cfg(windows)]
    anyhow::ensure!(
        has_recycle_bin(folder),
        "{} is on a drive without a Recycle Bin, so nothing was deleted. Delete the files by hand, or choose \"Permanently, at once\" in Settings → Downloads",
        folder.display()
    );
    #[cfg(not(windows))]
    let _ = folder;
    Ok(())
}

/// Puts files into the Recycle Bin and returns the ones that stay. Where Windows cannot recycle
/// a file (larger than the bin, or the bin set to delete at once), it asks before deleting it for
/// good when somebody is there to answer (`ask`); else the file stays. Waits for Windows, and
/// for the answer.
#[cfg(windows)]
pub(crate) fn recycle(paths: &[PathBuf], ask: bool) -> Vec<Kept> {
    if paths.is_empty() {
        return Vec::new();
    }
    let done = if ask {
        recycle_or_ask(paths)
    } else {
        // On a thread of its own: the pool's may have been set up for COM in another way.
        std::thread::scope(|s| s.spawn(|| recycle_quietly(paths)).join())
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the Recycle Bin worker stopped")))
    };
    let mut why = match done {
        Ok(kept) if !kept.is_empty() => return kept,
        Ok(_) => "Windows kept it".to_owned(),
        Err(e) => format!("{e:#}"),
    };
    paths
        .iter()
        .filter(|p| std::fs::symlink_metadata(p).is_ok())
        .map(|p| Kept {
            path: p.clone(),
            why: std::mem::take(&mut why),
        })
        .collect()
}

/// `SHFileOperationW` with undo and no dialogs but the question before deleting for good.
#[cfg(windows)]
fn recycle_or_ask(paths: &[PathBuf]) -> anyhow::Result<Vec<Kept>> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
        FOF_WANTNUKEWARNING, SHFILEOPSTRUCTW, SHFileOperationW,
    };
    // A list of full paths, each ending with a 0, the list with one more.
    let mut list: Vec<u16> = Vec::new();
    for path in paths {
        let full = std::path::absolute(path)?;
        list.extend(full.as_os_str().encode_wide());
        list.push(0);
    }
    list.push(0);
    let mut op = SHFILEOPSTRUCTW {
        hwnd: std::ptr::null_mut(),
        wFunc: FO_DELETE,
        pFrom: list.as_ptr(),
        pTo: std::ptr::null(),
        // FOF_WANTNUKEWARNING: a file Windows cannot recycle is deleted for good only after
        // its question, despite FOF_NOCONFIRMATION.
        fFlags: (FOF_ALLOWUNDO
            | FOF_NOCONFIRMATION
            | FOF_NOERRORUI
            | FOF_SILENT
            | FOF_WANTNUKEWARNING) as u16,
        fAnyOperationsAborted: 0,
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: std::ptr::null(),
    };
    // SAFETY: `op` points at a double-null-terminated list that outlives the call.
    let code = unsafe { SHFileOperationW(&mut op) };
    anyhow::ensure!(
        code == 0 && op.fAnyOperationsAborted == 0,
        "Windows could not move the files to the Recycle Bin (code {code:#x})"
    );
    Ok(Vec::new())
}

/// The largest file the Recycle Bin of a drive takes: the user's setting, else what Windows
/// gives a drive nobody changed it for.
#[cfg(windows)]
fn recycle_bin_capacity(folder: &Path) -> Option<u64> {
    use windows_sys::Win32::{
        Storage::FileSystem::{GetDiskFreeSpaceExW, GetVolumeNameForVolumeMountPointW},
        System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
    };
    let root = volume_root(folder)?;
    let mut name = [0u16; 64];
    // SAFETY: `root` ends with a 0 and `name` is as long as we say.
    let known = unsafe {
        GetVolumeNameForVolumeMountPointW(root.as_ptr(), name.as_mut_ptr(), name.len() as u32)
    };
    if known != 0 {
        let end = name.iter().position(|&c| c == 0)?;
        let name = String::from_utf16_lossy(&name[..end]);
        let guid = &name[name.find('{')?..=name.find('}')?];
        let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        let key = wide(&format!(
            "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\BitBucket\\Volume\\{guid}"
        ));
        let mut megabytes = 0u32;
        let mut size = 4u32;
        // SAFETY: both names end with a 0, and a DWORD goes into 4 writable bytes.
        let read = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                wide("MaxCapacity").as_ptr(),
                RRF_RT_REG_DWORD,
                std::ptr::null_mut(),
                std::ptr::from_mut(&mut megabytes).cast(),
                &mut size,
            )
        };
        if read == 0 {
            return Some(u64::from(megabytes) << 20);
        }
    }
    let mut total = 0;
    // SAFETY: `root` ends with a 0, `total` is writable, the rest is not asked for.
    let known = unsafe {
        GetDiskFreeSpaceExW(
            root.as_ptr(),
            std::ptr::null_mut(),
            &mut total,
            std::ptr::null_mut(),
        )
    };
    // A tenth of the first 40 GB and a twentieth of the rest; a little less, to be sure.
    (known != 0).then(|| {
        let first = total.min(40 << 30);
        (first / 10 + (total - first) / 20) / 10 * 9
    })
}

/// Without a question or a window: a file that would be deleted for good stays.
#[cfg(windows)]
fn recycle_quietly(paths: &[PathBuf]) -> anyhow::Result<Vec<Kept>> {
    use windows::Win32::{
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        UI::Shell::{
            FOF_ALLOWUNDO, FOF_NO_UI, FOFX_RECYCLEONDELETE, FileOperation, IFileOperation,
            IFileOperationProgressSink, IShellItem, SHCreateItemFromParsingName,
        },
    };
    use windows_core::HSTRING;

    struct Com;
    impl Drop for Com {
        fn drop(&mut self) {
            // SAFETY: made only after CoInitializeEx succeeded on this thread.
            unsafe { CoUninitialize() }
        }
    }
    // SAFETY: plain COM calls on a thread of ours; `_com` is dropped last.
    let _com = unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        Com
    };
    let mut kept = Vec::new();
    // Windows tells the sink about a drive without a bin, or with the bin off, but deletes a
    // file too large for the bin for good without a word.
    let capacity = paths.first().and_then(|p| recycle_bin_capacity(p));
    for path in paths {
        let Ok(size) = std::fs::symlink_metadata(path).map(|m| m.len()) else {
            continue;
        };
        if capacity.is_none_or(|most| size >= most) {
            kept.push(Kept {
                path: path.clone(),
                why: "it does not fit into the Recycle Bin".to_owned(),
            });
            continue;
        }
        let recycled = (|| -> windows_core::Result<()> {
            let sink: IFileOperationProgressSink = keep_unrecyclable::Sink.into();
            // SAFETY: as above, every interface lives until the end of the block.
            unsafe {
                let op: IFileOperation =
                    CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)?;
                op.SetOperationFlags(FOF_ALLOWUNDO | FOF_NO_UI | FOFX_RECYCLEONDELETE)?;
                let item: IShellItem = SHCreateItemFromParsingName(
                    &HSTRING::from(std::path::absolute(path)?.as_os_str()),
                    None,
                )?;
                op.DeleteItem(&item, &sink)?;
                op.PerformOperations()
            }
        })();
        if std::fs::symlink_metadata(path).is_ok() {
            kept.push(Kept {
                path: path.clone(),
                why: match recycled {
                    Err(e) if e.code() != windows::Win32::Foundation::E_ABORT => e.message(),
                    _ => "it does not fit into the Recycle Bin".to_owned(),
                },
            });
        }
    }
    Ok(kept)
}

/// Told by Windows before each file whether it will go to the Recycle Bin or for good.
#[cfg(windows)]
mod keep_unrecyclable {
    use windows::Win32::{
        Foundation::E_ABORT,
        UI::Shell::{
            IFileOperationProgressSink, IFileOperationProgressSink_Impl, IShellItem,
            TSF_DELETE_RECYCLE_IF_POSSIBLE,
        },
    };
    use windows_core::{HRESULT, PCWSTR, Ref, Result, implement};

    #[implement(IFileOperationProgressSink)]
    pub(super) struct Sink;

    impl IFileOperationProgressSink_Impl for Sink_Impl {
        fn PreDeleteItem(&self, flags: u32, _: Ref<IShellItem>) -> Result<()> {
            // Not set for a file that cannot be recycled: it would be deleted for good.
            if flags & TSF_DELETE_RECYCLE_IF_POSSIBLE.0 as u32 == 0 {
                return Err(E_ABORT.into());
            }
            Ok(())
        }
        fn StartOperations(&self) -> Result<()> {
            Ok(())
        }
        fn FinishOperations(&self, _: HRESULT) -> Result<()> {
            Ok(())
        }
        fn PreRenameItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> Result<()> {
            Ok(())
        }
        fn PostRenameItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: &PCWSTR,
            _: HRESULT,
            _: Ref<IShellItem>,
        ) -> Result<()> {
            Ok(())
        }
        fn PreMoveItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: Ref<IShellItem>,
            _: &PCWSTR,
        ) -> Result<()> {
            Ok(())
        }
        fn PostMoveItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: Ref<IShellItem>,
            _: &PCWSTR,
            _: HRESULT,
            _: Ref<IShellItem>,
        ) -> Result<()> {
            Ok(())
        }
        fn PreCopyItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: Ref<IShellItem>,
            _: &PCWSTR,
        ) -> Result<()> {
            Ok(())
        }
        fn PostCopyItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: Ref<IShellItem>,
            _: &PCWSTR,
            _: HRESULT,
            _: Ref<IShellItem>,
        ) -> Result<()> {
            Ok(())
        }
        fn PostDeleteItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: HRESULT,
            _: Ref<IShellItem>,
        ) -> Result<()> {
            Ok(())
        }
        fn PreNewItem(&self, _: u32, _: Ref<IShellItem>, _: &PCWSTR) -> Result<()> {
            Ok(())
        }
        fn PostNewItem(
            &self,
            _: u32,
            _: Ref<IShellItem>,
            _: &PCWSTR,
            _: &PCWSTR,
            _: u32,
            _: HRESULT,
            _: Ref<IShellItem>,
        ) -> Result<()> {
            Ok(())
        }
        fn UpdateProgress(&self, _: u32, _: u32) -> Result<()> {
            Ok(())
        }
        fn ResetTimer(&self) -> Result<()> {
            Ok(())
        }
        fn PauseTimer(&self) -> Result<()> {
            Ok(())
        }
        fn ResumeTimer(&self) -> Result<()> {
            Ok(())
        }
    }
}

/// Puts files into the Trash and returns the ones that stay: on a drive without one (a network
/// share) macOS refuses, and nothing is deleted for good.
#[cfg(target_os = "macos")]
pub(crate) fn recycle(paths: &[PathBuf], _ask: bool) -> Vec<Kept> {
    use objc2_foundation::{NSFileManager, NSString, NSURL};
    paths
        .iter()
        .filter(|path| std::fs::symlink_metadata(path).is_ok())
        .filter_map(|path| {
            let result = objc2::rc::autoreleasepool(|_| {
                let full = std::path::absolute(path).map_err(|e| e.to_string())?;
                let full = full.to_str().ok_or("The path is not valid Unicode")?;
                let url = NSURL::fileURLWithPath_isDirectory(&NSString::from_str(full), false);
                NSFileManager::defaultManager()
                    .trashItemAtURL_resultingItemURL_error(&url, None)
                    .map_err(|e| e.localizedDescription().to_string())
            });
            result.err().map(|why| Kept {
                path: path.clone(),
                why,
            })
        })
        .collect()
}

#[cfg(not(any(windows, target_os = "macos")))]
pub(crate) fn recycle(paths: &[PathBuf], _ask: bool) -> Vec<Kept> {
    let why = "The Recycle Bin is not available on this system";
    let kept = |p: &PathBuf| Kept {
        path: p.clone(),
        why: why.to_owned(),
    };
    paths.iter().map(kept).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(p: &str) -> Vec<String> {
        p.split('/').map(str::to_owned).collect()
    }

    #[test]
    fn masks_match_names_and_folders_without_case() {
        let masks = vec![
            "*.txt".to_owned(),
            "sample*".to_owned(),
            "[!a]b?".to_owned(),
        ];
        assert!(is_excluded(&path("Show/readme.TXT"), &masks, false));
        assert!(is_excluded(&path("Show/Sample/clip.mkv"), &masks, false));
        assert!(is_excluded(&path("Show/cbx"), &masks, false));
        assert!(!is_excluded(&path("Show/abx"), &masks, false));
        assert!(!is_excluded(&path("Show/episode.mkv"), &masks, false));
        assert!(!is_excluded(&path("Show/episode.mkv"), &[], false));
        assert!(glob_match("*", "anything"));
        assert!(glob_match("a*b*c", "aXXbYYc"));
        assert!(!glob_match("a*b*c", "aXXbYY"));
        assert!(glob_match("ep[0-9][0-9].mkv", "EP07.mkv"));
        assert!(!glob_match("ep[0-9][0-9].mkv", "epx7.mkv"));
        assert!(glob_match("a[b", "a[b"), "an unclosed bracket is itself");
        assert!(glob_match("???", "abc") && !glob_match("???", "ab"));
        assert!(glob_match("Отчёт*", "отчёт 2025.pdf"));
    }

    #[test]
    fn files_without_an_extension_are_excluded_on_request() {
        assert!(is_excluded(&path("d/README"), &[], true));
        assert!(is_excluded(&path("d/.hidden"), &[], true));
        assert!(is_excluded(&path("d/name."), &[], true));
        assert!(!is_excluded(&path("d/README"), &[], false));
        assert!(!is_excluded(&path("d/a.bin"), &[], true));
        let files = [
            (0, path("x/a.mkv")),
            (1, path("x/LICENSE")),
            (2, path("x/b.nfo")),
        ];
        let got = excluded_indices(
            files.iter().map(|(i, p)| (*i, p.as_slice())),
            &["*.nfo".to_owned()],
            true,
        );
        assert_eq!(got, [1, 2]);
        assert_eq!(
            parse_masks(" *.txt \n\n*.nfo;*.TXT\r\nsample*"),
            ["*.txt", "*.nfo", "sample*"]
        );
    }

    fn meta(multi: bool, name: &str) -> Metainfo {
        let files = if multi {
            vec![
                crate::engine::PreviewFile {
                    index: 0,
                    path: vec!["a.mkv".into()],
                    length: 1,
                },
                crate::engine::PreviewFile {
                    index: 1,
                    path: vec!["sub".into(), "b.srt".into()],
                    length: 1,
                },
            ]
        } else {
            vec![crate::engine::PreviewFile {
                index: 0,
                path: vec![name.into()],
                length: 1,
            }]
        };
        Metainfo {
            info_hash: "ab".repeat(20),
            name: name.to_owned(),
            total_bytes: files.len() as u64,
            private: false,
            tracker_hosts: Vec::new(),
            trackers: Vec::new(),
            files,
            multi_file: multi,
            comment: None,
            created_by: None,
            creation_unix: None,
            piece_length: 16384,
            pieces: 1,
            web_seeds: 0,
            info_hash_v2: None,
            v2_only: false,
            web_seed_urls: Vec::new(),
            http_seed_urls: Vec::new(),
            unfit_name: None,
        }
    }

    #[test]
    fn layouts_place_single_and_multi_file_torrents() {
        let base = Path::new("D:\\dl");
        let multi = meta(true, "Show");
        let single = meta(false, "Film.2024.mkv");
        use ContentLayout::*;
        assert_eq!(content_folder(Original, &multi, base), base.join("Show"));
        assert_eq!(content_folder(Original, &single, base), base);
        assert_eq!(content_folder(Subfolder, &multi, base), base.join("Show"));
        assert_eq!(
            content_folder(Subfolder, &single, base),
            base.join("Film.2024")
        );
        assert_eq!(content_folder(NoSubfolder, &multi, base), base);
        assert_eq!(content_folder(NoSubfolder, &single, base), base);
        assert!(own_folder(None, &multi) && !own_folder(None, &single));
        assert!(own_folder(Some(Subfolder), &single));
        assert!(!own_folder(Some(NoSubfolder), &multi));
        assert_eq!(stem(".hidden"), ".hidden");
        assert_eq!(stem("noext"), "noext");
        assert_eq!(stem("a. .mkv"), "a");
    }

    #[test]
    fn removal_never_lists_the_chosen_folder_without_a_folder_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let multi = meta(true, "Show");
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("a.mkv"), b"x").unwrap();
        let (files, dirs) = removal_paths(dir.path(), &multi, false);
        assert_eq!(files, [dir.path().join("a.mkv")], "only what exists");
        assert_eq!(dirs, [dir.path().join("sub")]);
        let (_, dirs) = removal_paths(dir.path(), &multi, true);
        assert_eq!(dirs.last().unwrap(), dir.path());
    }

    #[test]
    fn removal_takes_unfinished_files_by_their_qb_name() {
        let dir = tempfile::tempdir().unwrap();
        let multi = meta(true, "Show");
        std::fs::write(dir.path().join("a.mkv.!qB"), b"x").unwrap();
        let (files, _) = removal_paths(dir.path(), &multi, false);
        assert_eq!(files, [dir.path().join("a.mkv.!qB")]);
    }

    #[cfg(windows)]
    #[test]
    fn only_drives_with_a_recycle_bin_recycle() {
        let dir = tempfile::tempdir().unwrap();
        assert!(has_recycle_bin(dir.path()), "the temp folder is on a fixed drive");
        // A drive letter nothing is mounted at.
        let free = ('D'..='Z')
            .rev()
            .map(|l| PathBuf::from(format!("{l}:\\")))
            .find(|root| !root.exists())
            .expect("a free drive letter");
        let file = free.join("x.bin");
        assert!(!has_recycle_bin(&file));
        let err = ensure_recycle_bin(&file).unwrap_err();
        assert!(format!("{err:#}").contains("without a Recycle Bin"), "{err:#}");
    }

    #[test]
    fn categories_give_their_folder_and_subcategories_inherit() {
        use crate::store::Category;
        let cats = vec![
            Category {
                name: "Films".into(),
                folder: Some("D:\\Films".into()),
            },
            Category {
                name: "Films/Old".into(),
                folder: None,
            },
            Category {
                name: "Music".into(),
                folder: None,
            },
        ];
        let save = Path::new("D:\\dl");
        assert_eq!(
            category_folder(&cats, "Films", Some(save)),
            Some("D:\\Films".into())
        );
        assert_eq!(
            category_folder(&cats, "Films/Old", Some(save)),
            Some(PathBuf::from("D:\\Films").join("Old"))
        );
        assert_eq!(
            category_folder(&cats, "Music", Some(save)),
            Some(save.into())
        );
        assert_eq!(category_folder(&cats, "Music", None), None);
    }

    #[test]
    fn copies_are_named_after_the_torrent_and_never_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let a = copy_torrent(dir.path(), "Show: S01?", b"one").unwrap();
        assert_eq!(a, dir.path().join("Show_ S01_.torrent"));
        let b = copy_torrent(dir.path(), "Show: S01?", b"two").unwrap();
        assert_eq!(b, dir.path().join("Show_ S01_ (2).torrent"));
        assert_eq!(std::fs::read(&a).unwrap(), b"one");
        assert_eq!(std::fs::read(&b).unwrap(), b"two");
        assert_eq!(
            torrent_copy_path(dir.path(), "..."),
            dir.path().join("torrent.torrent")
        );
    }

    #[test]
    fn old_settings_read_with_todays_behaviour() {
        let s: AddingSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(s, AddingSettings::default());
        assert!(s.show_dialog && !s.start_paused && !s.auto_tmm);
        assert_eq!(s.content_layout, ContentLayout::Original);
        assert_eq!(s.remove_mode, RemoveMode::Delete);
        let s: AddingSettings = serde_json::from_str(
            r#"{"content_layout":"no_subfolder","watch":[{"folder":"D:\\W","start_paused":true}]}"#,
        )
        .unwrap();
        assert_eq!(s.content_layout, ContentLayout::NoSubfolder);
        let w = s.watch_folder(Path::new("d:\\w\\")).unwrap();
        assert_eq!(w.start_paused, Some(true));
    }

    /// Puts a file into the real Recycle Bin of the user running the test: run by hand.
    #[cfg(windows)]
    #[test]
    #[ignore = "puts a file into the Recycle Bin of the user who runs it"]
    fn recycle_moves_a_file_out_of_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("bolttorrent-recycle-test.txt");
        for ask in [true, false] {
            std::fs::write(&file, b"x").unwrap();
            let kept = recycle(std::slice::from_ref(&file), ask);
            assert!(kept.is_empty() && !file.exists(), "{kept:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn the_recycle_bin_has_a_size() {
        let dir = tempfile::tempdir().unwrap();
        let capacity = recycle_bin_capacity(dir.path()).unwrap();
        assert!((1 << 20..8 << 40).contains(&capacity), "{capacity}");
    }

    /// Nobody is there to answer when a share limit removes a download: what would be deleted
    /// for good stays. A sparse file of 8 TB fits into no Recycle Bin and takes no room.
    #[cfg(windows)]
    #[test]
    fn a_file_too_large_for_the_recycle_bin_stays_without_a_question() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bolttorrent-huge.bin");
        let file = std::fs::File::create_new(&path).unwrap();
        librqbit::storage::filesystem::mark_file_sparse(&file);
        file.set_len(8 << 40).unwrap();
        drop(file);
        let kept = recycle(std::slice::from_ref(&path), false);
        assert!(path.exists(), "deleted for good");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].path, path);
        assert!(kept[0].why.contains("Recycle Bin"), "{}", kept[0].why);
    }
}
