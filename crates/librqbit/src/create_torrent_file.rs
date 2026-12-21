use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use anyhow::Context;
use bencode::{WithRawBytes, bencode_serialize_to_writer};
use buffers::ByteBufOwned;
use bytes::Bytes;
use librqbit_core::magnet::Magnet;
use librqbit_core::merkle::{self, Hash32};
use librqbit_core::torrent_metainfo::{
    PieceLayers, TorrentMetaV1File, TorrentMetaV1Info, TorrentMetaV1Owned, V2FileAttrs,
    V2FileTree, V2TreeNode,
};
use librqbit_core::{Id20, Id32};
use sha1w::ISha1;

use crate::spawn_utils::BlockingSpawner;

/// How far the hashing of a new torrent got.
#[derive(Debug, Default)]
pub struct CreateTorrentProgress {
    done: AtomicU64,
    total: AtomicU64,
    cancel: AtomicBool,
}

impl CreateTorrentProgress {
    /// (bytes hashed, bytes to hash). The total is known once the files are listed.
    pub fn get(&self) -> (u64, u64) {
        (
            self.done.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
        )
    }

    /// Stops the creation: hashing ends with an error ("cancelled") at the next block.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// The error a cancelled creation ends with.
#[derive(Debug, thiserror::Error)]
#[error("torrent creation cancelled")]
pub struct CreateTorrentCancelled;

/// BitTorrent v1, v2 (BEP 52) or both in one info dict (hybrid), as qBittorrent offers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TorrentFormat {
    #[default]
    V1,
    V2,
    Hybrid,
}

#[derive(Debug, Clone, Default)]
pub struct CreateTorrentOptions<'a> {
    pub name: Option<&'a str>,
    /// Announce URLs. Each one becomes its own tier, in this order, and the first one is
    /// also written as `announce`.
    pub trackers: Vec<String>,
    /// None picks a size that gives roughly 1500 pieces (16 KiB..16 MiB).
    pub piece_length: Option<u32>,
    /// Sets `private=1` in the info dictionary (no DHT, PEX or LSD for this torrent).
    pub private: bool,
    pub comment: Option<String>,
    pub progress: Option<Arc<CreateTorrentProgress>>,
    /// BEP 19 web seeds written as `url-list`.
    pub web_seeds: Vec<String>,
    /// v1 (default), v2 or hybrid.
    pub format: TorrentFormat,
    /// The tier of each tracker in `trackers` (same order). Empty: each its own tier.
    pub tracker_tiers: Vec<u32>,
    /// `source` in the info dict (private trackers ask for it; it changes the info hash).
    pub source: Option<String>,
    /// Leave out files and folders whose names start with a dot (qBittorrent 5.3).
    pub ignore_dotfiles: bool,
    /// v1 only: BEP 47 pad files put every file of at least this many bytes at a piece
    /// boundary ("optimize alignment"). v2 and hybrid torrents align every file anyway.
    pub align_files_from: Option<u64>,
}

/// One file to put into the torrent.
struct InputFile {
    path: PathBuf,
    /// Path components inside the torrent (multi-file mode).
    components: Vec<Vec<u8>>,
    len: u64,
}

fn is_dotfile(name: &OsStr) -> bool {
    name.to_str().is_some_and(|n| n.starts_with('.'))
}

/// Every file under `dir` (symbolic links are not followed), in a stable order.
fn walk_dir_find_paths(dir: &Path, ignore_dotfiles: bool) -> anyhow::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let walker = walkdir::WalkDir::new(dir)
        .into_iter()
        .filter_entry(|e| !(ignore_dotfiles && e.depth() > 0 && is_dotfile(e.file_name())));
    for entry in walker {
        let entry = entry.with_context(|| format!("error walking {dir:?}"))?;
        if entry.file_type().is_file() {
            out.push(entry.into_path());
        }
    }
    out.sort();
    Ok(out)
}

fn compute_info_hash(t: &TorrentMetaV1Info<ByteBufOwned>) -> anyhow::Result<(Id20, Id32, Bytes)> {
    let mut bytes = Vec::new();
    bencode_serialize_to_writer(t, &mut bytes)?;
    let hash = Id20::new({
        let mut h = sha1w::Sha1::new();
        h.update(&bytes);
        h.finish()
    });
    let v2 = Id32::new(merkle::sha256(&bytes));
    Ok((hash, v2, bytes.into()))
}

fn choose_piece_length(total_bytes: u64) -> u32 {
    const MIN: u64 = 16 * 1024;
    const MAX: u64 = 16 * 1024 * 1024;
    let length = (total_bytes / 1500).next_power_of_two().clamp(MIN, MAX);
    u32::try_from(length).expect("clamped to 16 MiB")
}

fn osstr_to_bytes(o: &OsStr) -> anyhow::Result<Vec<u8>> {
    Ok(o.to_str()
        .with_context(|| format!("file name {o:?} is not valid Unicode"))?
        .as_bytes()
        .to_vec())
}

struct CreateTorrentRawResult {
    info: TorrentMetaV1Info<ByteBufOwned>,
    piece_layers: Option<PieceLayers<ByteBufOwned>>,
    output_folder: PathBuf,
}

/// SHA-1 piece hashes over the v1 layout (pad files hash as zeros).
struct V1Hasher {
    piece_length: u32,
    in_piece: u32,
    hash: sha1w::Sha1,
    out: Vec<u8>,
}

impl V1Hasher {
    fn new(piece_length: u32) -> Self {
        Self {
            piece_length,
            in_piece: 0,
            hash: sha1w::Sha1::new(),
            out: Vec::new(),
        }
    }

    fn feed(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            let room = (self.piece_length - self.in_piece) as usize;
            let take = room.min(data.len());
            self.hash.update(&data[..take]);
            // take <= room, which came from a u32.
            #[allow(clippy::cast_possible_truncation)]
            {
                self.in_piece += take as u32;
            }
            data = &data[take..];
            if self.in_piece == self.piece_length {
                let full = std::mem::replace(&mut self.hash, sha1w::Sha1::new());
                self.out.extend_from_slice(&full.finish());
                self.in_piece = 0;
            }
        }
    }

    fn feed_zeros(&mut self, mut n: u64) {
        let zeros = [0u8; 16384];
        while n > 0 {
            #[allow(clippy::cast_possible_truncation)]
            let take = n.min(zeros.len() as u64) as usize;
            self.feed(&zeros[..take]);
            n -= take as u64;
        }
    }

    /// The last, shorter piece; nothing when the data ended exactly on a piece boundary.
    fn finish(mut self) -> Vec<u8> {
        if self.in_piece > 0 {
            self.out.extend_from_slice(&self.hash.finish());
        }
        self.out
    }
}

/// BEP 52 merkle hashing of one file: 16 KiB leaves, the piece layer, the root.
struct V2FileHasher {
    piece_length: u32,
    whole_file: bool,
    block: Vec<u8>,
    leaves: Vec<Hash32>,
    layer: Vec<Hash32>,
}

impl V2FileHasher {
    fn new(piece_length: u32, file_len: u64) -> Self {
        Self {
            piece_length,
            whole_file: file_len <= piece_length as u64,
            block: Vec::with_capacity(merkle::BLOCK_SIZE as usize),
            leaves: Vec::new(),
            layer: Vec::new(),
        }
    }

    fn feed(&mut self, mut data: &[u8]) {
        let bpp = merkle::blocks_per_piece(self.piece_length) as usize;
        while !data.is_empty() {
            let take = (merkle::BLOCK_SIZE as usize - self.block.len()).min(data.len());
            self.block.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.block.len() == merkle::BLOCK_SIZE as usize {
                self.leaves.push(merkle::sha256(&self.block));
                self.block.clear();
                if !self.whole_file && self.leaves.len() == bpp {
                    self.layer.push(merkle::piece_hash_from_leaves(
                        &self.leaves,
                        self.piece_length,
                        false,
                    ));
                    self.leaves.clear();
                }
            }
        }
    }

    /// (pieces root, piece layer for files of two pieces or more).
    fn finish(mut self) -> (Hash32, Option<Vec<Hash32>>) {
        if !self.block.is_empty() {
            self.leaves.push(merkle::sha256(&self.block));
        }
        if self.whole_file {
            let root = merkle::piece_hash_from_leaves(&self.leaves, self.piece_length, true);
            return (root, None);
        }
        if !self.leaves.is_empty() {
            self.layer.push(merkle::piece_hash_from_leaves(
                &self.leaves,
                self.piece_length,
                false,
            ));
        }
        let root = merkle::root_from_piece_layer(&self.layer, self.piece_length);
        (root, Some(self.layer))
    }
}

/// A `file tree` being built from sorted paths.
enum TreeBuild {
    File(V2FileAttrs<ByteBufOwned>),
    Dir(BTreeMap<Vec<u8>, TreeBuild>),
}

fn tree_insert(
    dir: &mut BTreeMap<Vec<u8>, TreeBuild>,
    path: &[Vec<u8>],
    attrs: V2FileAttrs<ByteBufOwned>,
) -> anyhow::Result<()> {
    match path {
        [] => anyhow::bail!("a file without a name"),
        [name] => {
            anyhow::ensure!(
                dir.insert(name.clone(), TreeBuild::File(attrs)).is_none(),
                "two files with the same name"
            );
        }
        [name, rest @ ..] => {
            let node = dir
                .entry(name.clone())
                .or_insert_with(|| TreeBuild::Dir(BTreeMap::new()));
            match node {
                TreeBuild::Dir(d) => tree_insert(d, rest, attrs)?,
                TreeBuild::File(_) => anyhow::bail!("a file and a folder with the same name"),
            }
        }
    }
    Ok(())
}

fn tree_finish(dir: BTreeMap<Vec<u8>, TreeBuild>) -> Vec<(ByteBufOwned, V2TreeNode<ByteBufOwned>)> {
    dir.into_iter()
        .map(|(k, v)| {
            let node = match v {
                TreeBuild::File(a) => V2TreeNode::File(a),
                TreeBuild::Dir(d) => V2TreeNode::Dir(tree_finish(d)),
            };
            (ByteBufOwned::from(k), node)
        })
        .collect()
}

fn pad_file(len: u64) -> TorrentMetaV1File<ByteBufOwned> {
    TorrentMetaV1File {
        length: len,
        path: vec![
            ByteBufOwned::from(&b".pad"[..]),
            ByteBufOwned::from(len.to_string().into_bytes()),
        ],
        attr: Some(ByteBufOwned::from(&b"p"[..])),
        sha1: None,
        symlink_path: None,
    }
}

async fn create_torrent_raw<'a>(
    path: &'a Path,
    options: CreateTorrentOptions<'a>,
    spawner: &BlockingSpawner,
) -> anyhow::Result<CreateTorrentRawResult> {
    anyhow::ensure!(
        path.try_exists()
            .with_context(|| format!("cannot access {path:?}"))?,
        "path {path:?} doesn't exist"
    );
    let basename = path
        .file_name()
        .ok_or_else(|| anyhow::anyhow!("cannot determine basename of {path:?}"))?;
    let is_dir = path.is_dir();
    let single_file_mode = !is_dir;
    let name: ByteBufOwned = match options.name {
        Some(name) => name.as_bytes().into(),
        None => osstr_to_bytes(basename)?.into(),
    };
    let output_folder: PathBuf;
    let format = options.format;
    let v1 = format != TorrentFormat::V2;
    let v2 = format != TorrentFormat::V1;

    let input_paths = if is_dir {
        output_folder = path.to_owned();
        let files = walk_dir_find_paths(path, options.ignore_dotfiles)?;
        anyhow::ensure!(!files.is_empty(), "there are no files in {path:?}");
        files
    } else {
        output_folder = path
            .canonicalize()?
            .parent()
            .context("single file has no parent")?
            .to_path_buf();
        vec![path.to_owned()]
    };

    let mut input_files = Vec::with_capacity(input_paths.len());
    let mut total_bytes = 0u64;
    for file in input_paths {
        let len = std::fs::metadata(&file)
            .with_context(|| format!("error reading the size of {file:?}"))?
            .len();
        total_bytes += len;
        let components = if single_file_mode {
            vec![name.as_ref().to_vec()]
        } else {
            file.strip_prefix(path)
                .context("internal error, can't strip prefix")?
                .components()
                .map(|c| osstr_to_bytes(c.as_os_str()))
                .collect::<anyhow::Result<Vec<_>>>()?
        };
        input_files.push(InputFile {
            path: file,
            components,
            len,
        });
    }
    if v2 {
        // The v1 file list of a hybrid torrent must be in the `file tree` order: names
        // sorted as bytes, folder by folder.
        input_files.sort_by(|a, b| a.components.cmp(&b.components));
    }
    let progress = options.progress.clone().unwrap_or_default();
    progress.done.store(0, Ordering::Relaxed);
    progress.total.store(total_bytes, Ordering::Relaxed);

    let piece_length = options
        .piece_length
        .unwrap_or_else(|| choose_piece_length(total_bytes));
    anyhow::ensure!(piece_length > 0, "piece length must be positive");
    if v2 {
        anyhow::ensure!(
            piece_length.is_power_of_two() && piece_length >= merkle::BLOCK_SIZE,
            "a v2 torrent needs a piece size that is a power of two of at least 16 KiB"
        );
    }

    const READ_SIZE: usize = 1024 * 1024;
    let mut read_buf = vec![0; READ_SIZE];

    let _permit = spawner.semaphore().acquire_owned().await?;

    let mut v1_hasher = V1Hasher::new(piece_length);
    let mut output_files: Vec<TorrentMetaV1File<ByteBufOwned>> = Vec::new();
    let mut single_length = 0;
    let mut tree = BTreeMap::new();
    let mut layers: Vec<(Hash32, Vec<Hash32>)> = Vec::new();
    let mut offset = 0u64;
    let last_non_empty = input_files.iter().rposition(|f| f.len > 0);

    for (index, file) in input_files.iter().enumerate() {
        // v1 "optimize alignment": a pad file puts a large file at a piece boundary.
        if format == TorrentFormat::V1
            && !single_file_mode
            && let Some(limit) = options.align_files_from
            && file.len >= limit.max(1)
            && !offset.is_multiple_of(piece_length as u64)
        {
            let pad = piece_length as u64 - offset % piece_length as u64;
            v1_hasher.feed_zeros(pad);
            output_files.push(pad_file(pad));
            offset += pad;
        }

        let mut length = 0u64;
        let mut v2_hasher = V2FileHasher::new(piece_length, file.len);
        let mut fd = std::fs::File::open(&file.path)
            .with_context(|| format!("error opening {:?}", file.path))?;

        loop {
            if progress.is_cancelled() {
                return Err(CreateTorrentCancelled.into());
            }
            // Reading and hashing a block happen together outside the async workers. The hash
            // state is not Send on every platform, so there is no await from here on.
            let size = spawner.block_in_place(|| -> anyhow::Result<usize> {
                let size = fd
                    .read(&mut read_buf)
                    .with_context(|| format!("error reading {:?}", file.path))?;
                let data = &read_buf[..size];
                if v1 {
                    v1_hasher.feed(data);
                }
                if v2 {
                    v2_hasher.feed(data);
                }
                Ok(size)
            })?;
            if size == 0 {
                break;
            }
            length += size as u64;
            progress.done.fetch_add(size as u64, Ordering::Relaxed);
        }
        offset += length;

        let mut attrs = None;
        if v2 {
            anyhow::ensure!(
                length == file.len,
                "{:?} changed while it was hashed",
                file.path
            );
            let pieces_root = if length > 0 {
                let (root, layer) = v2_hasher.finish();
                if let Some(layer) = layer {
                    layers.push((root, layer));
                }
                Some(ByteBufOwned::from(root.to_vec()))
            } else {
                None
            };
            attrs = Some(V2FileAttrs {
                length,
                pieces_root,
                attr: None,
                symlink_path: None,
            });
        }

        if single_file_mode {
            single_length = length;
        } else {
            output_files.push(TorrentMetaV1File {
                length,
                path: file
                    .components
                    .iter()
                    .map(|c| ByteBufOwned::from(c.clone()))
                    .collect(),
                attr: None,
                sha1: None,
                symlink_path: None,
            });
        }
        if let Some(attrs) = attrs {
            tree_insert(&mut tree, &file.components, attrs)?;
        }

        // Hybrid: pad files put every following non-empty file at a piece boundary.
        let tail = offset % piece_length as u64;
        if format == TorrentFormat::Hybrid
            && !single_file_mode
            && length > 0
            && tail != 0
            && Some(index) != last_non_empty
        {
            let pad = piece_length as u64 - tail;
            v1_hasher.feed_zeros(pad);
            output_files.push(pad_file(pad));
            offset += pad;
        }
    }

    let pieces = if v1 { v1_hasher.finish() } else { Vec::new() };
    let piece_layers = v2.then(|| {
        layers.sort_by_key(|a| a.0);
        layers.dedup_by(|a, b| a.0 == b.0);
        PieceLayers(
            layers
                .into_iter()
                .map(|(root, layer)| {
                    (
                        ByteBufOwned::from(root.to_vec()),
                        ByteBufOwned::from(layer.concat()),
                    )
                })
                .collect(),
        )
    });
    Ok(CreateTorrentRawResult {
        info: TorrentMetaV1Info {
            name: Some(name),
            pieces: pieces.into(),
            piece_length,
            length: (single_file_mode && v1).then_some(single_length),
            md5sum: None,
            files: (!single_file_mode && v1).then_some(output_files),
            attr: None,
            sha1: None,
            symlink_path: None,
            private: options.private,
            meta_version: v2.then_some(2),
            file_tree: v2.then(|| V2FileTree(tree_finish(tree))),
            source: options
                .source
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| ByteBufOwned::from(s.as_bytes())),
        },
        piece_layers,
        output_folder,
    })
}

#[derive(Debug)]
pub struct CreateTorrentResult {
    pub meta: TorrentMetaV1Owned,
    pub output_folder: PathBuf,
}

impl CreateTorrentResult {
    pub fn as_info(&self) -> &TorrentMetaV1Owned {
        &self.meta
    }

    pub fn info_hash(&self) -> Id20 {
        self.meta.info_hash
    }

    /// BEP 52: the v2 info hash of a v2 or hybrid torrent.
    pub fn info_hash_v2(&self) -> Option<Id32> {
        self.meta.info_hash_v2
    }

    pub fn as_magnet(&self) -> Magnet {
        let trackers = self
            .meta
            .iter_announce()
            .map(|i| std::str::from_utf8(i.as_ref()).unwrap().to_owned())
            .collect();
        let v1 = self.meta.info.data.has_v1_pieces().then_some(self.info_hash());
        Magnet::new(v1, self.info_hash_v2(), trackers, None)
            .unwrap_or_else(|_| Magnet::from_id20(self.info_hash(), Vec::new(), None))
    }

    pub fn as_bytes(&self) -> anyhow::Result<Bytes> {
        let mut b = Vec::new();
        bencode_serialize_to_writer(&self.meta, &mut b).context("error serializing torrent")?;
        Ok(b.into())
    }
}

/// `announce-list` from trackers and their tiers (lowest tier first, file order inside a
/// tier). Without tiers each tracker is its own tier.
fn announce_tiers(trackers: &[String], tiers: &[u32]) -> Vec<Vec<ByteBufOwned>> {
    let mut by_tier: BTreeMap<u32, Vec<ByteBufOwned>> = BTreeMap::new();
    for (i, t) in trackers.iter().enumerate() {
        let tier = if tiers.is_empty() {
            u32::try_from(i).unwrap_or(u32::MAX)
        } else {
            tiers.get(i).copied().unwrap_or(u32::MAX)
        };
        by_tier
            .entry(tier)
            .or_default()
            .push(ByteBufOwned::from(t.as_bytes()));
    }
    by_tier.into_values().collect()
}

pub async fn create_torrent<'a>(
    path: &'a Path,
    options: CreateTorrentOptions<'a>,
    spawner: &BlockingSpawner,
) -> anyhow::Result<CreateTorrentResult> {
    let announce_list = announce_tiers(&options.trackers, &options.tracker_tiers);
    let comment = options
        .comment
        .as_deref()
        .map(|c| ByteBufOwned::from(c.as_bytes()));
    let url_list: Vec<ByteBufOwned> = options
        .web_seeds
        .iter()
        .map(|u| ByteBufOwned::from(u.as_bytes()))
        .collect();
    let format = options.format;
    let res = create_torrent_raw(path, options, spawner).await?;
    let (sha1_hash, v2_hash, bytes) =
        compute_info_hash(&res.info).context("error computing info hash")?;
    let (info_hash, info_hash_v2) = match format {
        TorrentFormat::V1 => (sha1_hash, None),
        TorrentFormat::Hybrid => (sha1_hash, Some(v2_hash)),
        TorrentFormat::V2 => (v2_hash.truncate_for_dht(), Some(v2_hash)),
    };
    let creation_date = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| usize::try_from(d.as_secs()).ok());
    Ok(CreateTorrentResult {
        meta: TorrentMetaV1Owned {
            announce: announce_list.first().and_then(|t| t.first()).cloned(),
            announce_list,
            info: WithRawBytes {
                data: res.info,
                raw_bytes: ByteBufOwned(bytes),
            },
            comment,
            created_by: None,
            encoding: Some(b"utf-8"[..].into()),
            publisher: None,
            publisher_url: None,
            creation_date,
            url_list,
            httpseeds: Vec::new(),
            info_hash,
            piece_layers: res.piece_layers,
            info_hash_v2,
        },
        output_folder: res.output_folder,
    })
}

#[cfg(test)]
mod tests {
    use clone_to_owned::CloneToOwned;
    use librqbit_core::torrent_metainfo::torrent_from_bytes;

    use crate::{create_torrent, spawn_utils::BlockingSpawner};

    #[tokio::test]
    async fn test_create_torrent() {
        use crate::tests::test_util;

        let dir = test_util::create_default_random_dir_with_torrents(
            3,
            1000 * 1000,
            Some("rqbit_test_create_torrent"),
        );
        let torrent = create_torrent(dir.path(), Default::default(), &BlockingSpawner::new(1))
            .await
            .unwrap();

        let bytes = torrent.as_bytes().unwrap();

        let deserialized = torrent_from_bytes(&bytes).unwrap();
        assert_eq!(torrent.info_hash(), deserialized.info_hash);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn private_flag_trackers_and_exact_piece_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Release");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        // 3 pieces of 16 KiB exactly: no extra hash for an empty last piece.
        std::fs::write(root.join("a.bin"), vec![1u8; 16 * 1024]).unwrap();
        std::fs::write(root.join("sub").join("b.bin"), vec![2u8; 32 * 1024]).unwrap();
        let progress = std::sync::Arc::new(crate::CreateTorrentProgress::default());
        let torrent = create_torrent(
            &root,
            crate::CreateTorrentOptions {
                trackers: vec![
                    "http://a.example/ann".into(),
                    "udp://b.example:1/ann".into(),
                ],
                piece_length: Some(16 * 1024),
                private: true,
                comment: Some("hello".into()),
                progress: Some(progress.clone()),
                ..Default::default()
            },
            &BlockingSpawner::new(1),
        )
        .await
        .unwrap();
        assert_eq!(progress.get(), (48 * 1024, 48 * 1024));
        let bytes = torrent.as_bytes().unwrap();
        let parsed = torrent_from_bytes(&bytes).unwrap();
        assert_eq!(parsed.info_hash, torrent.info_hash());
        assert!(parsed.info.data.private);
        assert_eq!(parsed.info.data.pieces.as_ref().len(), 3 * 20);
        assert_eq!(parsed.announce_list.len(), 2, "one tier per tracker");
        assert_eq!(
            parsed.announce.as_ref().map(|a| a.as_ref().to_vec()),
            Some(b"http://a.example/ann".to_vec())
        );
        assert_eq!(
            parsed.comment.as_ref().map(|c| c.as_ref().to_vec()),
            Some(b"hello".to_vec())
        );
    }

    #[test]
    fn automatic_piece_length() {
        use super::choose_piece_length;
        assert_eq!(choose_piece_length(0), 16 * 1024);
        assert_eq!(choose_piece_length(700_000_000), 512 * 1024);
        assert_eq!(choose_piece_length(4_000_000_000), 4 * 1024 * 1024);
        assert_eq!(choose_piece_length(u64::MAX / 2), 16 * 1024 * 1024);
    }

    fn opts(format: super::TorrentFormat, piece_length: u32) -> crate::CreateTorrentOptions<'static> {
        crate::CreateTorrentOptions {
            piece_length: Some(piece_length),
            format,
            ..Default::default()
        }
    }

    async fn create(
        path: &std::path::Path,
        o: crate::CreateTorrentOptions<'_>,
    ) -> super::CreateTorrentResult {
        create_torrent(path, o, &BlockingSpawner::new(1)).await.unwrap()
    }

    /// libtorrent's test torrents `v2_only.torrent` and `v2_multipiece_file.torrent` describe
    /// `test1MB`, 1 MiB of zeros in pieces of 64 KiB (their v1 piece hash is the SHA-1 of 64 KiB
    /// of zeros). The same file made here must give the same info dict byte for byte.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v2_and_hybrid_match_libtorrent_byte_for_byte() {
        use super::TorrentFormat;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test1MB");
        std::fs::write(&file, vec![0u8; 1 << 20]).unwrap();

        let v2 = create(&file, opts(TorrentFormat::V2, 65536)).await;
        assert_eq!(
            v2.info_hash_v2().unwrap().as_string(),
            "95e04d0c4bad94ab206efa884666fd89777dbe4f7bd9945af1829037a85c6192"
        );
        assert_eq!(v2.info_hash(), v2.info_hash_v2().unwrap().truncate_for_dht());
        let lt = include_bytes!("../../librqbit_core/src/resources/test/v2/v2_only.torrent");
        let lt = torrent_from_bytes(lt).unwrap();
        assert_eq!(v2.meta.info.raw_bytes.0, lt.info.raw_bytes.0);
        assert_eq!(
            v2.meta.piece_layers.as_ref().unwrap(),
            &lt.piece_layers.as_ref().unwrap().clone_to_owned(None)
        );
        assert!(v2.as_magnet().to_string().contains(
            "xt=urn:btmh:122095e04d0c4bad94ab206efa884666fd89777dbe4f7bd9945af1829037a85c6192"
        ));

        let hybrid = create(&file, opts(TorrentFormat::Hybrid, 65536)).await;
        assert_eq!(
            hybrid.info_hash_v2().unwrap().as_string(),
            "108ac2c3718ce722e6896edc56c4afa98f1d711ecaace7aad74fca418ebd03de"
        );
        assert_eq!(
            hybrid.info_hash().as_string(),
            "6c68c1bcc24c65b6fef4724d8234b67e0e9ac6a4"
        );
        let magnet = hybrid.as_magnet().to_string();
        assert!(magnet.contains("xt=urn:btih:6c68c1bc") && magnet.contains("xt=urn:btmh:1220108a"));

        // The test64K file of v2.torrent (hybrid, one piece).
        let small = dir.path().join("test64K");
        std::fs::write(&small, vec![0u8; 65536]).unwrap();
        let t = create(&small, opts(TorrentFormat::Hybrid, 65536)).await;
        assert_eq!(
            t.info_hash_v2().unwrap().as_string(),
            "597b180c1a170a585dfc5e85d834d69013ceda174b8f357d5bb1a0ca509faf0a"
        );
    }

    fn files_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Release");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let data = |n: usize, seed: u8| -> Vec<u8> {
            (0..n)
                .map(|i| u8::try_from(i % 256).unwrap().wrapping_mul(13).wrapping_add(seed))
                .collect()
        };
        std::fs::write(root.join("a.bin"), data(100, 1)).unwrap();
        std::fs::write(root.join("empty"), b"").unwrap();
        std::fs::write(root.join("sub").join("b.bin"), data(3 * 32768 + 5, 2)).unwrap();
        std::fs::write(root.join("sub").join("c.bin"), data(70000, 3)).unwrap();
        std::fs::write(root.join(".hidden"), b"secret").unwrap();
        std::fs::write(root.join(".git").join("HEAD"), b"ref").unwrap();
        dir
    }

    /// The content of the v1 layout (pad files as zeros) and the expected v1 piece hashes.
    fn v1_pieces(
        root: &std::path::Path,
        info: &librqbit_core::torrent_metainfo::TorrentMetaV1Info<buffers::ByteBuf<'_>>,
    ) -> Vec<u8> {
        use sha1w::ISha1;
        let mut blob = Vec::new();
        for f in info.files.as_ref().unwrap() {
            let attr = f.attr.as_ref().map(|a| a.as_ref().to_vec()).unwrap_or_default();
            if attr == b"p" {
                blob.extend(std::iter::repeat_n(0u8, usize::try_from(f.length).unwrap()));
            } else {
                let mut p = root.to_owned();
                for c in &f.path {
                    p.push(std::str::from_utf8(c.as_ref()).unwrap());
                }
                blob.extend(std::fs::read(p).unwrap());
            }
        }
        blob.chunks(info.piece_length as usize)
            .flat_map(|c| {
                let mut h = sha1w::Sha1::new();
                h.update(c);
                h.finish()
            })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v2_and_hybrid_folders_validate_and_verify() {
        use super::TorrentFormat;
        use librqbit_core::merkle;
        let dir = files_dir();
        let root = dir.path().join("Release");
        for format in [TorrentFormat::V2, TorrentFormat::Hybrid] {
            let t = create(&root, opts(format, 32768)).await;
            let bytes = t.as_bytes().unwrap();
            let parsed = torrent_from_bytes(&bytes).unwrap();
            assert_eq!(parsed.info_hash, t.info_hash());
            assert_eq!(parsed.info_hash_v2, t.info_hash_v2());
            let mut v = parsed.info.data.clone().validate().unwrap();
            v.attach_piece_layers(parsed.piece_layers.as_ref()).unwrap();
            let v2 = v.v2().unwrap();
            assert!(v2.has_all_layers());
            // Dot files stay in unless asked to leave them out.
            let names: Vec<String> = v
                .iter_file_details()
                .filter(|f| !f.attrs().padding)
                .map(|f| f.filename.to_string().replace('\\', "/"))
                .collect();
            assert_eq!(
                names,
                [".git/HEAD", ".hidden", "a.bin", "empty", "sub/b.bin", "sub/c.bin"]
            );
            // Every file's root is the merkle root of its data (independent naive check).
            for f in &v2.files {
                let path = v
                    .iter_file_details()
                    .nth(f.file_index)
                    .unwrap()
                    .filename
                    .to_pathbuf();
                let data = std::fs::read(root.join(path)).unwrap();
                let leaves = merkle::block_hashes(&data);
                let naive = merkle::root_of_layer(&leaves, leaves.len().next_power_of_two(), [0; 32]);
                assert_eq!(f.root, naive);
            }
            if format == TorrentFormat::Hybrid {
                assert_eq!(
                    parsed.info.data.pieces.as_ref(),
                    &v1_pieces(&root, &parsed.info.data)[..]
                );
            } else {
                assert!(parsed.info.data.pieces.as_ref().is_empty());
                assert!(parsed.info.data.files.is_none());
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn creator_options_dotfiles_source_tiers_alignment_cancel() {
        use super::TorrentFormat;
        let dir = files_dir();
        let root = dir.path().join("Release");
        let t = create(
            &root,
            crate::CreateTorrentOptions {
                piece_length: Some(16384),
                ignore_dotfiles: true,
                source: Some(" TRK ".into()),
                trackers: vec!["http://a/1".into(), "http://b/2".into(), "http://c/3".into()],
                tracker_tiers: vec![0, 1, 0],
                align_files_from: Some(50_000),
                ..Default::default()
            },
        )
        .await;
        let bytes = t.as_bytes().unwrap();
        let parsed = torrent_from_bytes(&bytes).unwrap();
        let info = &parsed.info.data;
        assert_eq!(info.source.as_ref().map(|s| s.as_ref()), Some(&b"TRK"[..]));
        let files: Vec<(String, u64, bool)> = info
            .files
            .as_ref()
            .unwrap()
            .iter()
            .map(|f| {
                (
                    f.path
                        .iter()
                        .map(|c| std::str::from_utf8(c.as_ref()).unwrap())
                        .collect::<Vec<_>>()
                        .join("/"),
                    f.length,
                    f.attr.is_some(),
                )
            })
            .collect();
        // No dot files; b.bin and c.bin (>= 50000 bytes) start at piece boundaries.
        assert_eq!(
            files,
            [
                ("a.bin".into(), 100, false),
                ("empty".into(), 0, false),
                (".pad/16284".into(), 16284, true),
                ("sub/b.bin".into(), 3 * 32768 + 5, false),
                (".pad/16379".into(), 16379, true),
                ("sub/c.bin".into(), 70000, false),
            ]
        );
        assert_eq!(info.pieces.as_ref(), &v1_pieces(&root, info)[..]);
        let tiers: Vec<Vec<&[u8]>> = parsed
            .announce_list
            .iter()
            .map(|t| t.iter().map(|u| u.as_ref()).collect())
            .collect();
        assert_eq!(tiers, vec![vec![&b"http://a/1"[..], b"http://c/3"], vec![b"http://b/2"]]);
        info.clone().validate().unwrap();

        // Cancelled before it starts hashing.
        let progress = std::sync::Arc::new(crate::CreateTorrentProgress::default());
        progress.cancel();
        let err = create_torrent(
            &root,
            crate::CreateTorrentOptions {
                progress: Some(progress),
                format: TorrentFormat::Hybrid,
                ..Default::default()
            },
            &BlockingSpawner::new(1),
        )
        .await
        .unwrap_err();
        assert!(err.is::<super::CreateTorrentCancelled>(), "{err:#}");
    }

    /// The v1 output is what it was before v2 support: the same info dict, byte for byte.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn v1_info_dict_is_unchanged() {
        use sha1w::ISha1;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Rel");
        std::fs::create_dir_all(root.join("d")).unwrap();
        std::fs::write(root.join("x.bin"), vec![7u8; 20000]).unwrap();
        std::fs::write(root.join("d").join("y.bin"), vec![9u8; 100]).unwrap();
        let t = create(
            &root,
            crate::CreateTorrentOptions {
                piece_length: Some(16384),
                private: true,
                ..Default::default()
            },
        )
        .await;
        let mut blob = vec![9u8; 100];
        blob.extend(vec![7u8; 20000]);
        let pieces: Vec<u8> = blob
            .chunks(16384)
            .flat_map(|c| {
                let mut h = sha1w::Sha1::new();
                h.update(c);
                h.finish()
            })
            .collect();
        let mut expected = b"d5:filesld6:lengthi100e4:pathl1:d5:y.bineed6:lengthi20000e4:pathl5:x.bineee4:name3:Rel12:piece lengthi16384e6:pieces40:".to_vec();
        expected.extend(&pieces);
        expected.extend(b"7:privatei1ee");
        assert_eq!(t.meta.info.raw_bytes.0, &expected[..]);
        assert!(t.info_hash_v2().is_none() && t.meta.piece_layers.is_none());
        let bytes = t.as_bytes().unwrap();
        assert!(!bytes.windows(12).any(|w| w == b"piece layers"));
    }
}
