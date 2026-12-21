//! Torrents taken over from qBittorrent on the same computer: what its `BT_backup` folder keeps
//! about each one, read into the request that adds it to Intake where its files are.
//!
//! qBittorrent 4.4 to 5.x keeps two files per torrent (`bencoderesumedatastorage.cpp`):
//! `<hash>.torrent` with the metadata but without trackers, and `<hash>.fastresume` with
//! libtorrent's resume data (folder, trackers, priorities, renamed files, counters, dates) and
//! qBittorrent's own keys (`qBt-…`). Nothing is ever written there, and no file is moved: the
//! download goes on from the same folder, checked again unless qBittorrent had every piece.

use std::{
    collections::BTreeMap,
    ops::Range,
    path::{Path, PathBuf},
};

use anyhow::{Context, bail, ensure};

use crate::{
    adding::{AddOptions, Carried, ContentLayout, StopCondition},
    disk::INCOMPLETE_EXT,
    engine::{AddRequest, Source},
    preflight::{Metainfo, validate_component},
    share::{LimitChoice, SeedLimits, ShareAction},
    store::Kind,
};

/// A resume file bigger than this is not one.
const MAX_FILE: u64 = 64 * 1024 * 1024;

/// qBittorrent's global share limits (`qBittorrent.ini`): a torrent that follows them keeps
/// following the same numbers here, not BoltTorrent's.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct GlobalLimits {
    pub ratio: Option<f32>,
    pub seed_mins: Option<u32>,
    pub inactive_mins: Option<u32>,
}

impl GlobalLimits {
    /// From the text of `qBittorrent.ini`; -1 or a missing line means no limit.
    pub fn from_ini(text: &str) -> Self {
        let value = |key: &str| {
            text.lines()
                .filter_map(|l| l.trim().split_once('='))
                .find(|(k, _)| k.trim().ends_with(key))
                .map(|(_, v)| v.trim().trim_matches('"').to_owned())
        };
        let mins = |key: &str| value(key).and_then(|v| v.parse::<i64>().ok());
        Self {
            ratio: value("GlobalMaxRatio")
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|r| r.is_finite() && *r >= 0.),
            seed_mins: mins("GlobalMaxSeedingMinutes").and_then(|m| u32::try_from(m).ok()),
            inactive_mins: mins("GlobalMaxInactiveSeedingMinutes")
                .and_then(|m| u32::try_from(m).ok()),
        }
    }
}

/// One torrent of qBittorrent's list, ready to be added.
#[derive(Debug)]
pub struct Found {
    pub info_hash: String,
    /// The name qBittorrent shows.
    pub name: String,
    /// Its .torrent with the trackers put back in.
    pub torrent: Vec<u8>,
    /// Its category there; the caller makes it when BoltTorrent has none of that name.
    pub category: Option<String>,
    /// `source` is empty: the caller writes `torrent` somewhere and names the file.
    pub request: AddRequest,
    /// The files qBittorrent has in full, where they must be now. Empty for an unfinished one.
    files: Vec<(PathBuf, u64)>,
}

impl Found {
    /// It was finished there, but a file of it is gone or has another size (a drive that is not
    /// connected, a folder moved by hand). Started like that, it would be downloaded again.
    pub fn files_lost(&self) -> bool {
        self.files
            .iter()
            .any(|(path, len)| std::fs::metadata(path).map_or(true, |m| m.len() != *len))
    }
}

/// The hash of a .torrent.
pub fn info_hash(torrent: &[u8]) -> anyhow::Result<String> {
    Ok(Metainfo::parse(torrent)?.info_hash)
}

/// The hashes of qBittorrent's list: the queue's order first, then the rest by name.
pub fn list(backup: &Path) -> std::io::Result<Vec<String>> {
    let mut hashes: Vec<String> = std::fs::read_dir(backup)?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter_map(|n| Some(n.strip_suffix(".fastresume")?.to_ascii_lowercase()))
        .filter(|h| h.len() == 40 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .collect();
    hashes.sort();
    let queue: Vec<String> = std::fs::read_to_string(backup.join("queue"))
        .unwrap_or_default()
        .lines()
        .map(|l| l.trim().to_ascii_lowercase())
        .collect();
    let place: BTreeMap<&str, usize> = queue
        .iter()
        .enumerate()
        .map(|(i, h)| (h.as_str(), i))
        .collect();
    hashes.sort_by_key(|h| place.get(h.as_str()).copied().unwrap_or(usize::MAX));
    Ok(hashes)
}

/// Reads one torrent of qBittorrent's. The error says in plain words why it can't be taken over.
pub fn read(backup: &Path, hash: &str, global: GlobalLimits) -> anyhow::Result<Found> {
    let file = |ext: &str| -> anyhow::Result<Vec<u8>> {
        let path = backup.join(format!("{hash}.{ext}"));
        let len = std::fs::metadata(&path)
            .with_context(|| format!("Could not read {}", path.display()))?
            .len();
        ensure!(len <= MAX_FILE, "{} is too large", path.display());
        std::fs::read(&path).with_context(|| format!("Could not read {}", path.display()))
    };
    let resume = file("fastresume")?;
    ensure!(
        backup.join(format!("{hash}.torrent")).is_file(),
        "qBittorrent has only its magnet link yet, not its list of files"
    );
    let torrent = file("torrent")?;
    take(&resume, &torrent, global)
}

/// The same from the bytes of the two files.
fn take(resume: &[u8], torrent: &[u8], global: GlobalLimits) -> anyhow::Result<Found> {
    let r = parse(resume).context("qBittorrent's record of it is damaged")?;
    let torrent = with_sources(torrent, &r)?;
    let meta = Metainfo::parse(&torrent)?;

    let save_path = r.text("save_path").unwrap_or_default();
    let base = own_path(&save_path);
    ensure!(
        base.is_absolute(),
        "qBittorrent keeps it in a folder relative to itself (a portable copy): \"{save_path}\""
    );

    // The names its files have now, whole paths inside `save_path`; none where not renamed.
    let mapped: Vec<Option<Vec<String>>> = r
        .list("mapped_files")
        .iter()
        .map(|n| n.as_text().filter(|t| !t.is_empty()).map(|t| now_named(&t)))
        .collect();
    let (folder, layout, renames) = place(&meta, &mapped, &base)?;
    let content = crate::adding::content_folder(layout, &meta, &folder);

    let priorities: Vec<i64> = r.list("file_priority").iter().filter_map(Node::int).collect();
    let priority = |index: usize| priorities.get(index).copied().unwrap_or(4);
    let wanted: Vec<usize> = meta
        .files
        .iter()
        .map(|f| f.index)
        .filter(|&i| priority(i) > 0)
        .collect();
    ensure!(!wanted.is_empty(), "No file of it is chosen in qBittorrent");
    let high_files = wanted.iter().copied().filter(|&i| priority(i) >= 6).collect();
    let all = wanted.len() == meta.files.len();

    // One byte per piece, the lowest bit: qBittorrent has it.
    let pieces = r.bytes("pieces").unwrap_or_default();
    let complete = if pieces.is_empty() {
        r.number("qBt-seedStatus") == Some(1)
    } else {
        pieces.iter().all(|p| p & 1 == 1)
    };

    let flag = |key: &str| r.number(key) == Some(1);
    let (paused, managed) = (flag("paused"), flag("auto_managed"));
    let stopped = paused && !managed;
    let count = |key: &str| r.number(key).and_then(|n| u64::try_from(n).ok());
    let date = |key: &str| count(key).filter(|&t| t > 0);
    let kib = |key: &str| {
        count(key)
            .filter(|&b| b > 0 && b < i32::MAX as u64)
            .map(|b| u32::try_from(b.div_ceil(1024)).unwrap_or(u32::MAX))
    };
    // -2: the global limit, -1: none.
    let mins = |key: &str, global: Option<u32>| match r.number(key).unwrap_or(-2) {
        -2 => own_or_none(global),
        n => own_or_none(u32::try_from(n).ok()),
    };
    let ratio = match r.text("qBt-ratioLimit").and_then(|t| t.trim().parse::<f64>().ok()) {
        Some(text) => text,
        None => r.number("qBt-ratioLimit").unwrap_or(-2000) as f64 / 1000.,
    };
    let limits = SeedLimits {
        ratio: if ratio <= -2. {
            own_or_none(global.ratio)
        } else {
            own_or_none((ratio >= 0. && ratio.is_finite()).then_some(ratio as f32))
        },
        seed_time_mins: mins("qBt-seedingTimeLimit", global.seed_mins),
        inactive_mins: mins("qBt-inactiveSeedingTimeLimit", global.inactive_mins),
        // Its removing actions are left behind: nothing is deleted on the word of another
        // program's settings.
        action: match r.text("qBt-shareLimitAction").as_deref() {
            Some("EnableSuperSeeding") => Some(ShareAction::SuperSeed),
            _ => Some(ShareAction::Stop),
        },
    };
    // Unfinished in its folder for incomplete downloads: it moves on when finished.
    let final_folder = r
        .text("qBt-savePath")
        .map(|p| own_path(&p))
        .filter(|p| !complete && p.is_absolute() && !crate::adding::same_folder(p, &base));

    let own_name = r.text("qBt-name").filter(|n| !n.trim().is_empty());
    let category = r.text("qBt-category").filter(|c| !c.trim().is_empty());
    let added_unix = date("added_time");
    let carried = Carried {
        added_unix,
        finished_unix: complete
            .then(|| date("completed_time").or(added_unix))
            .flatten(),
        uploaded_total: count("total_uploaded").unwrap_or(0),
        downloaded_total: count("total_downloaded").unwrap_or(0),
        seeding_secs: count("seeding_time").unwrap_or(0),
        display_name: own_name.clone(),
        tags: r.list("qBt-tags").iter().filter_map(Node::as_text).collect(),
        renames,
        high_files,
        limits,
        up_limit_kib: kib("upload_rate_limit"),
        down_limit_kib: kib("download_rate_limit"),
        sequential: flag("sequential_download"),
        first_last_pieces: flag("qBt-firstLastPiecePriority"),
        super_seeding: flag("super_seeding"),
        forced: !paused && !managed,
        final_folder,
    };
    let files = meta
        .files
        .iter()
        .filter(|f| complete && priority(f.index) > 0)
        .map(|f| {
            let path = carried.renames.get(&f.index).unwrap_or(&f.path);
            (path.iter().fold(content.clone(), |p, c| p.join(c)), f.length)
        })
        .collect();
    Ok(Found {
        info_hash: meta.info_hash.clone(),
        files,
        name: own_name.unwrap_or_else(|| meta.name.clone()),
        torrent,
        category: category.clone(),
        request: AddRequest {
            source: Source::File(PathBuf::new()),
            kind: Kind::Intake,
            folder,
            only_files: (!all).then_some(wanted),
            start_paused: stopped,
            ratio_limit: None,
            opts: AddOptions {
                layout: Some(layout),
                auto_tmm: Some(false),
                category,
                stop_condition: Some(StopCondition::None),
                add_to_top: Some(false),
                skip_check: complete,
                files_chosen: true,
                carried: Some(Box::new(carried)),
            },
        },
    })
}

fn own_or_none<T>(v: Option<T>) -> LimitChoice<T> {
    v.map_or(LimitChoice::Unlimited, LimitChoice::Own)
}

/// A path as qBittorrent writes it: with `/` on every system.
fn own_path(path: &str) -> PathBuf {
    PathBuf::from(if cfg!(windows) {
        path.trim().replace('/', "\\")
    } else {
        path.trim().to_owned()
    })
}

/// A path of `mapped_files` in parts, without what qBittorrent adds for its own use: `.!qB` on
/// an unfinished file and the `.unwanted` folder of files that are not downloaded.
fn now_named(path: &str) -> Vec<String> {
    let path = path.strip_suffix(INCOMPLETE_EXT).unwrap_or(path);
    path.split(['\\', '/'])
        .filter(|c| !c.is_empty() && *c != ".unwanted")
        .map(str::to_owned)
        .collect()
}

type Placed = (PathBuf, ContentLayout, BTreeMap<usize, Vec<String>>);

/// Where the files are, said BoltTorrent's way: the folder, the layout in it, and the files
/// whose path there is not the torrent's own.
fn place(meta: &Metainfo, mapped: &[Option<Vec<String>>], base: &Path) -> anyhow::Result<Placed> {
    let root = meta.multi_file.then_some(meta.name.as_str());
    let now: Vec<(usize, &[String], Vec<String>)> = meta
        .files
        .iter()
        .map(|f| {
            let path = mapped.get(f.index).cloned().flatten().unwrap_or_else(|| {
                root.map(str::to_owned)
                    .into_iter()
                    .chain(f.path.iter().cloned())
                    .collect()
            });
            (f.index, f.path.as_slice(), path)
        })
        .collect();
    for (_, _, path) in &now {
        ensure!(!path.is_empty(), "One of its files has no name");
        for part in path {
            if validate_component(part).is_err() {
                bail!("One of its files is called \"{part}\", which Windows does not allow");
            }
        }
    }
    let differing = |strip: usize| -> BTreeMap<usize, Vec<String>> {
        now.iter()
            .filter(|(_, own, path)| path[strip..] != **own)
            .map(|(i, _, path)| (*i, path[strip..].to_vec()))
            .collect()
    };
    // Every file under one folder: which?
    let shared = now
        .first()
        .map(|(_, _, p)| p[0].clone())
        .filter(|top| now.iter().all(|(_, _, p)| p.len() > 1 && p[0] == *top));
    Ok(match (root, shared) {
        (Some(root), Some(top)) if top == root => (
            base.to_owned(),
            ContentLayout::Original,
            differing(1),
        ),
        (None, None) if now.iter().all(|(_, _, p)| p.len() == 1) => {
            (base.to_owned(), ContentLayout::Original, differing(0))
        }
        (_, Some(top)) => (base.join(top), ContentLayout::NoSubfolder, differing(1)),
        (_, None) => (base.to_owned(), ContentLayout::NoSubfolder, differing(0)),
    })
}

/// The .torrent of `BT_backup` with the trackers and web seeds of the resume data: qBittorrent
/// keeps them apart. The `info` part stays byte for byte, and with it the hash.
fn with_sources(torrent: &[u8], resume: &Node) -> anyhow::Result<Vec<u8>> {
    let root = parse(torrent).context("qBittorrent's copy of the .torrent is damaged")?;
    let Node::Dict(entries) = &root else {
        bail!("qBittorrent's copy of the .torrent is damaged");
    };
    let mut parts: BTreeMap<Vec<u8>, Vec<u8>> = entries
        .iter()
        .map(|(k, _, raw)| (k.to_vec(), torrent[raw.clone()].to_vec()))
        .collect();
    let tiers: Vec<Vec<&[u8]>> = resume
        .list("trackers")
        .iter()
        .map(|t| match t {
            Node::List(urls) => urls.iter().filter_map(Node::raw).collect(),
            Node::Bytes(url) => vec![*url],
            _ => Vec::new(),
        })
        .filter(|t: &Vec<&[u8]>| !t.is_empty())
        .collect();
    if let Some(first) = tiers.first().and_then(|t| t.first()) {
        parts.insert(b"announce".to_vec(), string(first));
        parts.insert(
            b"announce-list".to_vec(),
            listed(tiers.iter().map(|t| listed(t.iter().map(|u| string(u))))),
        );
    }
    for key in ["url-list", "httpseeds"] {
        let urls: Vec<&[u8]> = resume.list(key).iter().filter_map(Node::raw).collect();
        if !urls.is_empty() {
            parts.insert(
                key.as_bytes().to_vec(),
                listed(urls.iter().map(|u| string(u))),
            );
        }
    }
    let mut out = vec![b'd'];
    for (key, raw) in parts {
        out.extend(string(&key));
        out.extend(raw);
    }
    out.push(b'e');
    Ok(out)
}

fn string(bytes: &[u8]) -> Vec<u8> {
    let mut out = format!("{}:", bytes.len()).into_bytes();
    out.extend_from_slice(bytes);
    out
}

fn listed(items: impl Iterator<Item = Vec<u8>>) -> Vec<u8> {
    let mut out = vec![b'l'];
    items.for_each(|i| out.extend(i));
    out.push(b'e');
    out
}

// ---- bencode, with the place of each value -------------------------------------------------

enum Node<'a> {
    Int(i64),
    Bytes(&'a [u8]),
    List(Vec<Node<'a>>),
    Dict(Vec<(&'a [u8], Node<'a>, Range<usize>)>),
}

impl<'a> Node<'a> {
    fn get(&self, key: &str) -> Option<&Node<'a>> {
        match self {
            Node::Dict(d) => d
                .iter()
                .find(|(k, _, _)| *k == key.as_bytes())
                .map(|(_, v, _)| v),
            _ => None,
        }
    }

    fn raw(&self) -> Option<&'a [u8]> {
        match self {
            Node::Bytes(b) => Some(*b),
            _ => None,
        }
    }

    fn as_text(&self) -> Option<String> {
        self.raw().map(|b| String::from_utf8_lossy(b).into_owned())
    }

    fn int(&self) -> Option<i64> {
        match self {
            Node::Int(n) => Some(*n),
            _ => None,
        }
    }

    // Of a key.
    fn text(&self, key: &str) -> Option<String> {
        self.get(key)?.as_text()
    }
    fn bytes(&self, key: &str) -> Option<&'a [u8]> {
        self.get(key)?.raw()
    }
    fn number(&self, key: &str) -> Option<i64> {
        self.get(key)?.int()
    }
    fn list(&self, key: &str) -> &[Node<'a>] {
        match self.get(key) {
            Some(Node::List(l)) => l,
            _ => &[],
        }
    }
}

fn parse(d: &[u8]) -> Option<Node<'_>> {
    let mut pos = 0;
    node(d, &mut pos, 0)
}

fn node<'a>(d: &'a [u8], pos: &mut usize, depth: usize) -> Option<Node<'a>> {
    if depth > 64 {
        return None;
    }
    match *d.get(*pos)? {
        b'i' => {
            let end = *pos + d[*pos..].iter().take(24).position(|&c| c == b'e')?;
            let n = std::str::from_utf8(&d[*pos + 1..end]).ok()?.parse().ok()?;
            *pos = end + 1;
            Some(Node::Int(n))
        }
        b'l' => {
            *pos += 1;
            let mut list = Vec::new();
            while *d.get(*pos)? != b'e' {
                list.push(node(d, pos, depth + 1)?);
            }
            *pos += 1;
            Some(Node::List(list))
        }
        b'd' => {
            *pos += 1;
            let mut dict = Vec::new();
            while *d.get(*pos)? != b'e' {
                let key = node(d, pos, depth + 1)?.raw()?;
                let from = *pos;
                let value = node(d, pos, depth + 1)?;
                dict.push((key, value, from..*pos));
            }
            *pos += 1;
            Some(Node::Dict(dict))
        }
        b'0'..=b'9' => {
            let colon = *pos + d[*pos..].iter().take(20).position(|&c| c == b':')?;
            let len: usize = std::str::from_utf8(&d[*pos..colon]).ok()?.parse().ok()?;
            let end = (colon + 1).checked_add(len)?;
            let bytes = d.get(colon + 1..end)?;
            *pos = end;
            Some(Node::Bytes(bytes))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH_LEN: usize = 20;

    fn text(s: &str) -> Vec<u8> {
        string(s.as_bytes())
    }

    fn dict(items: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let sorted: BTreeMap<&str, &Vec<u8>> = items.iter().map(|(k, v)| (*k, v)).collect();
        let mut out = vec![b'd'];
        for (k, v) in sorted {
            out.extend(text(k));
            out.extend(v);
        }
        out.push(b'e');
        out
    }

    fn num(n: i64) -> Vec<u8> {
        format!("i{n}e").into_bytes()
    }

    /// A folder "Show" with `a.mkv`, `subs\a.srt` and `readme.txt`, three pieces.
    fn folder_torrent() -> Vec<u8> {
        let file = |path: &[&str], len: i64| {
            dict(&[
                ("length", num(len)),
                ("path", listed(path.iter().map(|p| text(p)))),
            ])
        };
        let info = dict(&[
            (
                "files",
                listed(
                    [
                        file(&["a.mkv"], 30_000),
                        file(&["subs", "a.srt"], 1_000),
                        file(&["readme.txt"], 500),
                    ]
                    .into_iter(),
                ),
            ),
            ("name", text("Show")),
            ("piece length", num(16_384)),
            ("pieces", string(&[7; 2 * HASH_LEN])),
        ]);
        dict(&[("comment", text("hi")), ("info", info)])
    }

    fn resume(extra: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut all = vec![
            ("save_path", text("D:/Torrents")),
            ("qBt-savePath", text("D:/Torrents")),
            ("paused", num(0)),
            ("auto_managed", num(1)),
            ("pieces", string(&[1, 1])),
            ("added_time", num(1_700_000_000)),
            ("completed_time", num(1_700_100_000)),
            ("total_uploaded", num(5_000)),
        ];
        for (k, v) in extra {
            all.retain(|(have, _)| have != k);
            all.push((k, v.clone()));
        }
        dict(&all)
    }

    fn found(extra: &[(&str, Vec<u8>)]) -> Found {
        take(&resume(extra), &folder_torrent(), GlobalLimits::default()).unwrap()
    }

    fn carried(f: &Found) -> &Carried {
        f.request.opts.carried.as_deref().unwrap()
    }

    #[cfg(not(windows))]
    #[test]
    fn a_folder_of_a_mac_is_taken_as_it_is() {
        let f = found(&[
            ("save_path", text("/Volumes/Data/Torrents")),
            ("qBt-savePath", text("/Volumes/Data/Torrents")),
            ("mapped_files", listed([text("Show/a.mkv"), text("Show/subs/b.srt")].into_iter())),
        ]);
        assert_eq!(f.request.folder, PathBuf::from("/Volumes/Data/Torrents"));
        assert_eq!(carried(&f).renames.len(), 1);
        let portable = take(
            &resume(&[("save_path", text("Torrents"))]),
            &folder_torrent(),
            GlobalLimits::default(),
        );
        assert!(portable.is_err(), "a folder relative to qBittorrent");
    }

    #[cfg(windows)]
    #[test]
    fn trackers_go_back_into_the_torrent_and_the_hash_stays() {
        let before = Metainfo::parse(&folder_torrent()).unwrap();
        let f = found(&[
            (
                "trackers",
                listed(
                    [
                        listed([text("https://one/ann"), text("https://two/ann")].into_iter()),
                        listed([text("udp://three:80")].into_iter()),
                    ]
                    .into_iter(),
                ),
            ),
            ("url-list", listed([text("https://seed/files/")].into_iter())),
        ]);
        let after = Metainfo::parse(&f.torrent).unwrap();
        assert_eq!(after.info_hash, before.info_hash);
        assert_eq!(
            after.trackers,
            [
                ("https://one/ann".to_owned(), 0),
                ("https://two/ann".to_owned(), 0),
                ("udp://three:80".to_owned(), 1)
            ]
        );
        assert_eq!(after.web_seed_urls, ["https://seed/files/"]);
        assert_eq!(after.comment.as_deref(), Some("hi"));
    }

    #[cfg(windows)]
    #[test]
    fn a_finished_torrent_goes_on_where_it_is() {
        let f = found(&[
            ("qBt-name", text("Мой сериал")),
            ("qBt-category", text("Films")),
            ("qBt-tags", listed([text("hd"), text("дом")].into_iter())),
            ("seeding_time", num(3_600)),
            ("upload_rate_limit", num(10_240)),
            ("download_rate_limit", num(-1)),
        ]);
        assert_eq!(f.name, "Мой сериал");
        assert_eq!(f.category.as_deref(), Some("Films"));
        let r = &f.request;
        assert_eq!(r.folder, Path::new("D:\\Torrents"));
        assert_eq!(r.opts.layout, Some(ContentLayout::Original));
        assert!(r.opts.skip_check && !r.start_paused && r.only_files.is_none());
        let c = carried(&f);
        assert!(c.renames.is_empty());
        assert_eq!(c.tags, ["hd", "дом"]);
        assert_eq!((c.uploaded_total, c.seeding_secs), (5_000, 3_600));
        assert_eq!(c.added_unix, Some(1_700_000_000));
        assert_eq!(c.finished_unix, Some(1_700_100_000));
        assert_eq!((c.up_limit_kib, c.down_limit_kib), (Some(10), None));
        assert!(!c.forced);
    }

    #[cfg(windows)]
    #[test]
    fn an_unfinished_one_is_checked_and_moves_on_when_done() {
        let f = found(&[
            ("pieces", string(&[1, 0])),
            ("save_path", text("E:\\Incomplete")),
            ("file_priority", listed([num(7), num(0), num(1)].into_iter())),
            ("paused", num(1)),
            ("auto_managed", num(0)),
            (
                "mapped_files",
                listed(
                    [
                        text("Show\\a.mkv.!qB"),
                        text("Show\\.unwanted\\subs\\a.srt"),
                        text(""),
                    ]
                    .into_iter(),
                ),
            ),
        ]);
        let r = &f.request;
        assert!(!r.opts.skip_check && r.start_paused);
        assert_eq!(r.folder, Path::new("E:\\Incomplete"));
        assert_eq!(r.only_files.as_deref(), Some(&[0, 2][..]));
        let c = carried(&f);
        assert!(c.renames.is_empty(), "qBittorrent's own marks are no renames: {:?}", c.renames);
        assert_eq!(c.high_files, [0]);
        assert_eq!(c.final_folder.as_deref(), Some(Path::new("D:\\Torrents")));
        assert_eq!(c.finished_unix, None);
    }

    #[cfg(windows)]
    #[test]
    fn layouts_and_renamed_files_are_found_again() {
        let mapped = |names: &[&str]| ("mapped_files", listed(names.iter().map(|n| text(n))));
        // "Don't create subfolder".
        let f = found(&[mapped(&["a.mkv", "subs\\a.srt", "readme.txt"])]);
        assert_eq!(f.request.folder, Path::new("D:\\Torrents"));
        assert_eq!(f.request.opts.layout, Some(ContentLayout::NoSubfolder));
        assert!(carried(&f).renames.is_empty());
        // The folder renamed, and one file in it.
        let f = found(&[mapped(&["Serial/S01E01.mkv", "Serial/subs/a.srt", "Serial/readme.txt"])]);
        assert_eq!(f.request.folder, Path::new("D:\\Torrents\\Serial"));
        assert_eq!(f.request.opts.layout, Some(ContentLayout::NoSubfolder));
        assert_eq!(
            carried(&f).renames,
            BTreeMap::from([(0, vec!["S01E01.mkv".to_owned()])])
        );
        // A path that climbs out, and a name Windows refuses.
        for bad in ["..\\a.mkv", "Show\\a?.mkv"] {
            let r = resume(&[mapped(&[bad])]);
            assert!(take(&r, &folder_torrent(), GlobalLimits::default()).is_err(), "{bad}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn limits_keep_their_meaning() {
        let ini = "[BitTorrent]\r\nSession\\GlobalMaxRatio=1.5\r\nSession\\GlobalMaxSeedingMinutes=-1\r\n";
        let global = GlobalLimits::from_ini(ini);
        assert_eq!((global.ratio, global.seed_mins), (Some(1.5), None));
        let of = |extra: &[(&str, Vec<u8>)]| {
            let f = take(&resume(extra), &folder_torrent(), global).unwrap();
            carried(&f).limits
        };
        // Follows qBittorrent's global ones, not ours.
        let l = of(&[("qBt-ratioLimit", num(-2000)), ("qBt-seedingTimeLimit", num(-2))]);
        assert_eq!((l.ratio, l.seed_time_mins), (LimitChoice::Own(1.5), LimitChoice::Unlimited));
        let l = of(&[("qBt-ratioLimit", num(-1000)), ("qBt-seedingTimeLimit", num(90))]);
        assert_eq!((l.ratio, l.seed_time_mins), (LimitChoice::Unlimited, LimitChoice::Own(90)));
        let l = of(&[
            ("qBt-ratioLimit", num(750)),
            ("qBt-shareLimitAction", text("RemoveWithContent")),
        ]);
        assert_eq!((l.ratio, l.action), (LimitChoice::Own(0.75), Some(ShareAction::Stop)));
    }

    #[test]
    fn damage_is_said_and_never_panics() {
        let (r, t) = (resume(&[]), folder_torrent());
        for cut in 0..r.len() {
            let _ = take(&r[..cut], &t, GlobalLimits::default());
        }
        for cut in 0..t.len() {
            assert!(take(&r, &t[..cut], GlobalLimits::default()).is_err());
        }
        let r = resume(&[("save_path", text("Downloads"))]);
        let why = format!("{:#}", take(&r, &t, GlobalLimits::default()).unwrap_err());
        assert!(why.contains("portable"), "{why}");
    }

    #[test]
    fn the_list_follows_the_queue() {
        let dir = tempfile::tempdir().unwrap();
        let hash = |c: char| c.to_string().repeat(40);
        for c in ['a', 'b', 'c'] {
            std::fs::write(dir.path().join(format!("{}.fastresume", hash(c))), b"").unwrap();
        }
        std::fs::write(dir.path().join("x.fastresume"), b"").unwrap();
        std::fs::write(dir.path().join("queue"), format!("{}\n{}\n", hash('c'), hash('b'))).unwrap();
        assert_eq!(list(dir.path()).unwrap(), [hash('c'), hash('b'), hash('a')]);
        let why = read(dir.path(), &hash('a'), GlobalLimits::default()).unwrap_err();
        assert!(format!("{why:#}").contains("magnet"), "{why:#}");
    }
}
