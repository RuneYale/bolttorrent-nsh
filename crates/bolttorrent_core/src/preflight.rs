//! A quick look at a .torrent and a folder before adding: do the files exist with the
//! right sizes? This costs a few `stat` calls, no hashing, so the UI can show the answer
//! while the user is still choosing.

use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, bail};
use librqbit::torrent_from_bytes;

use crate::{engine::PreviewFile, status::host_of};

#[derive(Debug, Clone)]
pub struct Analysis {
    /// Lower-case hex.
    pub info_hash: String,
    pub name: String,
    pub total_bytes: u64,
    pub files_total: usize,
    pub files_found: usize,
    pub missing: Vec<String>,
    pub wrong_size: Vec<String>,
    /// The folder the files are really read from (the chosen one, or the release folder
    /// inside it).
    pub folder: PathBuf,
    pub private: bool,
    pub tracker_hosts: Vec<String>,
}

impl Analysis {
    pub fn is_complete(&self) -> bool {
        self.missing.is_empty() && self.wrong_size.is_empty()
    }

    /// Why this torrent cannot be seeded from the chosen folder, in plain words.
    pub fn problem(&self) -> Option<String> {
        if self.is_complete() {
            return None;
        }
        let show = |v: &[String]| {
            let mut s = v.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
            if v.len() > 3 {
                s.push_str(&format!(" and {} more", v.len() - 3));
            }
            s
        };
        let mut parts = Vec::new();
        if !self.missing.is_empty() {
            parts.push(format!("missing files: {}", show(&self.missing)));
        }
        if !self.wrong_size.is_empty() {
            parts.push(format!("size mismatch: {}", show(&self.wrong_size)));
        }
        Some(format!(
            "In {}, found {} of {} files. {}",
            self.folder.display(),
            self.files_found,
            self.files_total,
            parts.join("; ")
        ))
    }
}

fn sizes_match(base: &Path, files: &[(PathBuf, u64)]) -> usize {
    files
        .iter()
        .filter(|(rel, len)| {
            std::fs::metadata(base.join(rel))
                .map(|m| m.is_file() && m.len() == *len)
                .unwrap_or(false)
        })
        .count()
}

#[derive(Debug, Clone)]
pub(crate) struct Metainfo {
    pub info_hash: String,
    pub name: String,
    pub total_bytes: u64,
    pub private: bool,
    pub tracker_hosts: Vec<String>,
    /// Announce URLs with their tier, in the file's order.
    pub trackers: Vec<(String, u32)>,
    pub files: Vec<PreviewFile>,
    pub multi_file: bool,
    pub comment: Option<String>,
    pub created_by: Option<String>,
    pub creation_unix: Option<u64>,
    pub piece_length: u32,
    pub pieces: u32,
    /// HTTP sources (http and https): BEP 19 web seeds in the file's `url-list` and BEP 17
    /// HTTP seeds in its `httpseeds`, together.
    pub web_seeds: u32,
    /// BEP 52: the v2 info hash (lower-case hex, 64 digits) of a v2 or hybrid torrent.
    pub info_hash_v2: Option<String>,
    /// BEP 52: a v2 torrent without v1 piece hashes (`info_hash` is the v2 hash truncated).
    pub v2_only: bool,
    /// The BEP 19 web seeds, their URLs.
    pub web_seed_urls: Vec<String>,
    /// The BEP 17 HTTP seeds, their URLs.
    pub http_seed_urls: Vec<String>,
    /// A name in the .torrent that Windows does not allow, the first one. `name` and `files`
    /// have it as it can be on disk (`names_on_disk`).
    pub unfit_name: Option<String>,
}

impl Metainfo {
    pub fn parse(bytes: &[u8]) -> anyhow::Result<Self> {
        let meta = torrent_from_bytes(bytes).map_err(|e| anyhow!("Invalid .torrent file ({e})"))?;
        Self::from_torrent(meta)
    }

    pub fn from_torrent<B: AsRef<[u8]> + Clone + From<librqbit::StaticBytes>>(
        meta: librqbit::TorrentMetaV1<B>,
    ) -> anyhow::Result<Self> {
        let mut tracker_hosts: Vec<_> = meta
            .iter_announce()
            .filter_map(|t| std::str::from_utf8(t.as_ref()).ok())
            .map(host_of)
            .collect();
        tracker_hosts.sort_unstable();
        tracker_hosts.dedup();
        let text = |b: &B| String::from_utf8_lossy(b.as_ref()).into_owned();
        let tiers: Vec<Vec<&B>> = if meta.announce_list.iter().flatten().next().is_some() {
            meta.announce_list
                .iter()
                .map(|tier| tier.iter().collect())
                .collect()
        } else {
            meta.announce.iter().map(|a| vec![a]).collect()
        };
        let mut trackers: Vec<(String, u32)> = Vec::new();
        for (tier, urls) in tiers.into_iter().filter(|t| !t.is_empty()).enumerate() {
            for url in urls {
                let Ok(url) = std::str::from_utf8(url.as_ref()) else {
                    continue;
                };
                if !trackers.iter().any(|(known, _)| known == url) {
                    trackers.push((url.to_owned(), u32::try_from(tier).unwrap_or(u32::MAX)));
                }
            }
        }
        fn http_only<B: AsRef<[u8]>>(list: &[B]) -> Vec<String> {
            list.iter()
                .filter_map(|u| std::str::from_utf8(u.as_ref()).ok())
                .filter(|u| {
                    url::Url::parse(u.trim())
                        .is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.has_host())
                })
                .map(|u| u.trim().to_owned())
                .collect()
        }
        let web_seed_urls = http_only(&meta.url_list);
        let http_seed_urls = http_only(&meta.httpseeds);
        let web_seeds = web_seed_urls.len() + http_seed_urls.len();
        let comment = meta.comment.as_ref().map(text);
        let created_by = meta.created_by.as_ref().map(text);
        let creation_unix = meta.creation_date.map(|d| d as u64);
        let info = meta
            .info
            .data
            .validate()
            .map_err(|e| anyhow!("Corrupt .torrent file: {e}"))?;

        let mut files = Vec::new();
        let mut total_bytes = 0u64;
        for (index, fd) in info.iter_file_details().enumerate() {
            if fd.attrs().padding {
                continue;
            }
            let path: Vec<_> = fd
                .filename
                .iter_components()
                .map(|c| c.into_owned())
                .collect();
            for component in &path {
                refuse_unsafe(component)?;
            }
            total_bytes += fd.len;
            files.push(PreviewFile {
                index,
                path,
                length: fd.len,
            });
        }
        anyhow::ensure!(!files.is_empty(), "The .torrent file contains no files");

        let mut name = info.name().map(|n| n.into_owned()).unwrap_or_default();
        if !name.is_empty() {
            refuse_unsafe(&name)?;
        }
        let unfit_name = std::iter::once(&name)
            .filter(|n| !n.is_empty())
            .chain(files.iter().flat_map(|f: &PreviewFile| &f.path))
            .find(|n| !fits(n))
            .cloned();
        if unfit_name.is_some() {
            names_on_disk(&mut files);
            name = fitted(&name);
        }
        Ok(Self {
            info_hash: meta.info_hash.as_string(),
            name,
            total_bytes,
            private: info.info().private,
            tracker_hosts,
            trackers,
            files,
            multi_file: info.info().files.is_some(),
            comment,
            created_by,
            creation_unix,
            piece_length: info.info().piece_length,
            pieces: info.lengths().total_pieces(),
            web_seeds: u32::try_from(web_seeds).unwrap_or(u32::MAX),
            info_hash_v2: meta.info_hash_v2.map(|h| h.as_string()),
            v2_only: info.v2().is_some() && !info.has_v1_hashes(),
            web_seed_urls,
            http_seed_urls,
            unfit_name,
        })
    }

    /// For Air, which seeds files under the names the .torrent has: no file on Windows can have
    /// such a name.
    pub fn ensure_names_fit(&self) -> anyhow::Result<()> {
        match &self.unfit_name {
            None => Ok(()),
            Some(name) => bail!("Unsafe Windows name in .torrent file: {name}"),
        }
    }

    pub fn selected_bytes(&self, selection: Option<&[usize]>) -> u64 {
        match selection {
            None => self.total_bytes,
            Some(indices) => indices
                .iter()
                .filter_map(|i| self.files.binary_search_by_key(i, |f| f.index).ok())
                .map(|pos| self.files[pos].length)
                .sum(),
        }
    }

    pub fn validate_selection(&self, selection: &mut Vec<usize>) -> anyhow::Result<()> {
        selection.sort_unstable();
        selection.dedup();
        anyhow::ensure!(!selection.is_empty(), "Select at least one file");
        for index in selection {
            anyhow::ensure!(
                self.files.binary_search_by_key(index, |f| f.index).is_ok(),
                "No selectable file at index {index} in the .torrent file"
            );
        }
        Ok(())
    }

    pub fn paths(&self) -> impl Iterator<Item = (PathBuf, u64)> + '_ {
        self.files
            .iter()
            .map(|f| (f.path.iter().collect(), f.length))
    }
}

pub(crate) fn validate_component(name: &str) -> anyhow::Result<()> {
    refuse_unsafe(name)?;
    if !fits(name) {
        bail!("Unsafe Windows name in .torrent file: {name}");
    }
    Ok(())
}

/// A name that could lead out of the folder is refused, never changed.
fn refuse_unsafe(name: &str) -> anyhow::Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
        bail!("Unsafe name in .torrent file: {name}");
    }
    #[cfg(not(windows))]
    if !matches!(
        Path::new(name).components().next(),
        Some(std::path::Component::Normal(part)) if part == name
    ) {
        bail!("Unsafe name in .torrent file: {name}");
    }
    Ok(())
}

/// Windows keeps these names for devices, with any extension.
fn is_device(name: &str) -> bool {
    let device = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    matches!(
        device.as_str(),
        "CON" | "CONIN$" | "CONOUT$" | "PRN" | "AUX" | "NUL"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        device.strip_prefix(prefix).is_some_and(|suffix| {
            matches!(
                suffix,
                "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

fn is_refused(c: char) -> bool {
    c < ' ' || ":<>\"|?*".contains(c)
}

/// The longest name of a file or folder, in UTF-16 units: on Windows and on a Mac's drive.
const LONGEST_NAME: usize = 255;

/// Whether a file here can have this name. A Mac takes any but one that is too long.
fn fits(name: &str) -> bool {
    let too_long = || name.encode_utf16().count() > LONGEST_NAME;
    if cfg!(windows) {
        !(is_device(name)
            || name.ends_with(['.', ' '])
            || name.chars().any(is_refused)
            || too_long())
    } else {
        !(cfg!(target_os = "macos") && too_long())
    }
}

/// The name as it can be on disk, changed the way qBittorrent (libtorrent) does: "_" for each
/// character Windows refuses, no dots or spaces at the end, a name that is too long cut with
/// its extension kept.
fn fitted(name: &str) -> String {
    if fits(name) {
        return name.to_owned();
    }
    let mut fit: String = name
        .chars()
        .map(|c| if cfg!(windows) && is_refused(c) { '_' } else { c })
        .collect();
    if fit.encode_utf16().count() > LONGEST_NAME {
        let extension = fit
            .rfind('.')
            .map(|dot| fit[dot..].to_owned())
            .filter(|e| e.encode_utf16().count() <= 10)
            .unwrap_or_default();
        let mut units = 0;
        fit = fit
            .chars()
            .take_while(|c| {
                units += c.len_utf16();
                units <= 240
            })
            .collect();
        fit.push_str(&extension);
    }
    fit.truncate(fit.trim_end_matches(['.', ' ']).len());
    if fit.is_empty() || is_device(&fit) {
        fit.insert(0, '_');
    }
    fit
}

/// Gives the files whose names Windows refuses the names they get on disk. Always the same
/// for the same torrent. Two names that become one get a number, and a name that Windows
/// takes is never changed.
fn names_on_disk(files: &mut [PreviewFile]) {
    use std::collections::{HashMap, HashSet};
    // Windows ignores case, so "Extras" and "extras" are one folder here.
    let key = |path: &[String]| path.iter().map(|c| c.to_lowercase()).collect::<Vec<_>>();
    // By folder, as the .torrent names it: the names in use there.
    let mut taken: HashMap<Vec<String>, HashSet<String>> = HashMap::new();
    for file in files.iter() {
        for (depth, name) in file.path.iter().enumerate() {
            if fits(name) {
                taken
                    .entry(key(&file.path[..depth]))
                    .or_default()
                    .insert(name.to_lowercase());
            }
        }
    }
    let mut given: HashMap<Vec<String>, String> = HashMap::new();
    for file in files {
        let own = file.path.clone();
        for depth in 0..own.len() {
            if fits(&own[depth]) {
                continue;
            }
            let name = given.entry(key(&own[..=depth])).or_insert_with(|| {
                let taken = taken.entry(key(&own[..depth])).or_default();
                let free = |name: &str| {
                    let name = name.to_lowercase();
                    // An unfinished file has a second name, `<name>.!qB`.
                    !taken.contains(&name)
                        && !taken.contains(&format!("{name}.!qb"))
                        && name.strip_suffix(".!qb").is_none_or(|n| !taken.contains(n))
                };
                let fit = fitted(&own[depth]);
                let name = std::iter::once(fit.clone())
                    .chain((2..).map(|n| {
                        let (stem, extension) = match fit.rfind('.') {
                            Some(dot) if dot > 0 => fit.split_at(dot),
                            _ => (fit.as_str(), ""),
                        };
                        format!("{stem} ({n}){extension}")
                    }))
                    .find(|name| free(name))
                    .expect("some number is free");
                taken.insert(name.to_lowercase());
                name
            });
            file.path[depth].clone_from(name);
        }
    }
}

/// Parses the torrent and compares it with the folder. The folder may be the release
/// folder itself or the folder that contains it.
pub fn analyze(torrent_bytes: &[u8], chosen: &Path) -> anyhow::Result<Analysis> {
    let meta = Metainfo::parse(torrent_bytes)?;
    meta.ensure_names_fit()?;
    analyze_metainfo(&meta, chosen)
}

pub(crate) fn analyze_metainfo(meta: &Metainfo, chosen: &Path) -> anyhow::Result<Analysis> {
    let files: Vec<_> = meta.paths().collect();
    let mut candidates = Vec::new();
    if chosen.is_file() {
        if let Some(parent) = chosen.parent() {
            candidates.push(parent.to_path_buf());
        }
    } else {
        candidates.push(chosen.to_path_buf());
        if meta.multi_file && !meta.name.is_empty() {
            candidates.push(chosen.join(&meta.name));
        }
    }
    let folder = candidates
        .iter()
        .max_by_key(|c| {
            // max_by_key keeps the last of equal elements; prefer the first (chosen) one.
            (
                sizes_match(c, &files),
                std::cmp::Reverse(c.as_os_str().len()),
            )
        })
        .cloned()
        .context("no folder")?;

    let mut missing = Vec::new();
    let mut wrong_size = Vec::new();
    let mut found = 0;
    for (rel, len) in &files {
        match std::fs::metadata(folder.join(rel)) {
            Ok(m) if m.is_file() && m.len() == *len => found += 1,
            Ok(m) if m.is_file() => wrong_size.push(rel.display().to_string()),
            _ => missing.push(rel.display().to_string()),
        }
    }

    Ok(Analysis {
        info_hash: meta.info_hash.clone(),
        name: meta.name.clone(),
        total_bytes: meta.total_bytes,
        files_total: files.len(),
        files_found: found,
        missing,
        wrong_size,
        folder,
        private: meta.private,
        tracker_hosts: meta.tracker_hosts.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(paths: &[&str]) -> Vec<PreviewFile> {
        paths
            .iter()
            .enumerate()
            .map(|(index, p)| PreviewFile {
                index,
                path: p.split('/').map(str::to_owned).collect(),
                length: 1,
            })
            .collect()
    }

    /// A Mac takes the names Windows refuses; only one too long for its drive is cut.
    #[cfg(target_os = "macos")]
    #[test]
    fn only_names_too_long_are_changed_on_a_mac() {
        let long = format!("{}.mkv", "ж".repeat(300));
        let mut files = files(&["What?.mkv", "nul.txt", "dots. .", &long]);
        names_on_disk(&mut files);
        let names: Vec<_> = files.iter().map(|f| f.path.join("/")).collect();
        assert_eq!(names[..3], ["What?.mkv", "nul.txt", "dots. ."]);
        assert_eq!(names[3], format!("{}.mkv", "ж".repeat(240)));
    }

    #[cfg(windows)]
    #[test]
    fn names_windows_refuses_are_changed_and_never_meet() {
        let named = |paths: &[&str]| {
            let mut files = files(paths);
            names_on_disk(&mut files);
            files.iter().map(|f| f.path.join("/")).collect::<Vec<_>>()
        };
        assert_eq!(
            named(&["What?.mkv", "a: b/1.srt", "a: b/2*.srt", "dots. .", "nul.txt", "ok.txt"]),
            ["What_.mkv", "a_ b/1.srt", "a_ b/2_.srt", "dots", "_nul.txt", "ok.txt"]
        );
        // A name that is fine stays, whatever the order; the others get numbers.
        assert_eq!(
            named(&["a?.txt", "a*.txt", "A_.txt", "b?", "b_.!qB"]),
            ["a_ (2).txt", "a_ (3).txt", "A_.txt", "b_ (2)", "b_.!qB"]
        );
        // One folder stays one folder, also when its case differs.
        assert_eq!(
            named(&["X?/a", "x?/b", "x_/c"]),
            ["X_ (2)/a", "X_ (2)/b", "x_/c"]
        );
        let long = format!("{}.mkv", "я".repeat(300));
        assert_eq!(named(&[&long])[0], format!("{}.mkv", "я".repeat(240)));
        assert_eq!(fitted("?"), "_");
        assert_eq!(fitted("..."), "_");
    }

    #[test]
    fn names_that_lead_out_of_the_folder_are_refused() {
        for name in ["", ".", "..", "a/b", "a\\b", "a\0"] {
            assert!(refuse_unsafe(name).is_err(), "{name:?}");
        }
        for name in ["a", "...", "c:", "..a"] {
            refuse_unsafe(name).unwrap();
        }
    }
}
