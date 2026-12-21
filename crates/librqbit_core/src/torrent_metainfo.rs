use bencode::WithRawBytes;
use buffers::{ByteBuf, ByteBufOwned, StaticBytes};
use bytes::Bytes;
use clone_to_owned::CloneToOwned;
use encoding_rs::Encoding;
use itertools::Either;
use serde_derive::{Deserialize, Serialize};
use std::{borrow::Cow, collections::HashSet, iter::once, path::PathBuf, sync::Arc};
use tracing::debug;

pub use crate::v2::{PieceLayers, V2Data, V2File, V2FileAttrs, V2FileTree, V2TreeNode};
use crate::{
    Error,
    hash_id::{Id20, Id32},
    lengths::Lengths,
};

/// The most pieces a torrent may have (libtorrent's default `max_pieces`, 0x200000).
pub const MAX_PIECES: u32 = 0x20_0000;

pub type TorrentMetaV1Borrowed<'a> = TorrentMetaV1<ByteBuf<'a>>;
pub type TorrentMetaV1Owned = TorrentMetaV1<ByteBufOwned>;

pub struct ParsedTorrent<BufType> {
    /// The parsed torrent.
    pub meta: TorrentMetaV1<BufType>,

    /// The raw bytes of the torrent's "info" dict.
    pub info_bytes: BufType,
}

/// Parse torrent metainfo from bytes (includes info_hash).
#[cfg(any(feature = "sha1-ring", feature = "sha1-crypto-hash"))]
pub fn torrent_from_bytes<'de>(
    buf: &'de [u8],
) -> Result<TorrentMetaV1<ByteBuf<'de>>, bencode::DeserializeError> {
    let mut t: TorrentMetaV1<ByteBuf<'_>> = bencode::from_bytes(buf)
        .inspect_err(|e| tracing::trace!("error deserializing torrent: {e:#}"))
        .map_err(|e| e.into_kind())?;

    use sha1w::ISha1;

    let mut digest = sha1w::Sha1::new();
    digest.update(t.info.raw_bytes.as_ref());
    t.info_hash = Id20::new(digest.finish());
    // BEP 52: a v2 torrent's info hash is SHA-256 of the same bytes; a torrent without v1
    // piece hashes is known by it alone (truncated to 20 bytes on the wire).
    if t.info.data.is_v2() {
        let v2 = Id32::new(crate::merkle::sha256(t.info.raw_bytes.as_ref()));
        t.info_hash_v2 = Some(v2);
        if !t.info.data.has_v1_pieces() {
            t.info_hash = v2.truncate_for_dht();
        }
    }
    Ok(t)
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// A parsed .torrent file.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(bound(
    serialize = "BufType: serde::Serialize + AsRef<[u8]>",
    deserialize = "BufType: serde::Deserialize<'de> + Default"
))]
pub struct TorrentMetaV1<BufType> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub announce: Option<BufType>,
    #[serde(
        rename = "announce-list",
        default = "Vec::new",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub announce_list: Vec<Vec<BufType>>,
    pub info: WithRawBytes<TorrentMetaV1Info<BufType>, BufType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<BufType>,
    #[serde(rename = "created by", skip_serializing_if = "Option::is_none")]
    pub created_by: Option<BufType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoding: Option<BufType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publisher: Option<BufType>,
    #[serde(rename = "publisher-url", skip_serializing_if = "Option::is_none")]
    pub publisher_url: Option<BufType>,
    #[serde(rename = "creation date", skip_serializing_if = "Option::is_none")]
    pub creation_date: Option<usize>,
    /// BEP 19 web seeds. In a .torrent file `url-list` is either one string or a list of
    /// strings; anything else in it is ignored rather than failing the whole file.
    #[serde(
        rename = "url-list",
        default = "Vec::new",
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_url_list"
    )]
    pub url_list: Vec<BufType>,
    /// BEP 17 HTTP seeds (`httpseeds`): servers that hand out whole pieces by number. Read
    /// the same lenient way as `url-list`.
    #[serde(
        default = "Vec::new",
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "deserialize_url_list"
    )]
    pub httpseeds: Vec<BufType>,

    #[serde(skip)]
    pub info_hash: Id20,

    /// BEP 52 `piece layers`: pieces root -> the file's piece layer (v2 and hybrid torrents).
    #[serde(
        rename = "piece layers",
        default = "none",
        skip_serializing_if = "Option::is_none"
    )]
    pub piece_layers: Option<PieceLayers<BufType>>,

    /// The full v2 info hash (SHA-256 of the info dict) of a v2 or hybrid torrent. For a
    /// torrent without v1 piece hashes, `info_hash` is this hash truncated to 20 bytes.
    #[serde(skip)]
    pub info_hash_v2: Option<Id32>,
}

fn deserialize_url_list<'de, D, B>(d: D) -> Result<Vec<B>, D::Error>
where
    D: serde::Deserializer<'de>,
    B: serde::Deserialize<'de>,
{
    use serde::de::{IntoDeserializer, value};

    /// One `url-list` value: a byte string becomes `Some`, any other value is skipped.
    struct One<B>(Option<B>);
    struct OneVisitor<B>(std::marker::PhantomData<B>);
    struct ListVisitor<B>(std::marker::PhantomData<B>);

    impl<'de, B: serde::Deserialize<'de>> serde::Deserialize<'de> for One<B> {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            d.deserialize_any(OneVisitor(std::marker::PhantomData))
        }
    }

    macro_rules! skip_other_values {
        ($de:lifetime, $value:ty) => {
            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<$value, E> {
                Ok(Default::default())
            }
            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<$value, E> {
                Ok(Default::default())
            }
            fn visit_map<A: serde::de::MapAccess<$de>>(
                self,
                mut map: A,
            ) -> Result<$value, A::Error> {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(Default::default())
            }
        };
    }

    impl<B> Default for One<B> {
        fn default() -> Self {
            Self(None)
        }
    }

    impl<'de, B: serde::Deserialize<'de>> serde::de::Visitor<'de> for OneVisitor<B> {
        type Value = One<B>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a web seed URL")
        }
        fn visit_borrowed_bytes<E: serde::de::Error>(self, v: &'de [u8]) -> Result<One<B>, E> {
            let d: value::BorrowedBytesDeserializer<'de, E> =
                value::BorrowedBytesDeserializer::new(v);
            Ok(One(B::deserialize(d).ok()))
        }
        fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<One<B>, E> {
            let d: value::BytesDeserializer<'_, E> = v.into_deserializer();
            Ok(One(B::deserialize(d).ok()))
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<One<B>, A::Error> {
            while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
            Ok(One(None))
        }
        skip_other_values!('de, One<B>);
    }

    impl<'de, B: serde::Deserialize<'de>> serde::de::Visitor<'de> for ListVisitor<B> {
        type Value = Vec<B>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a web seed URL or a list of them")
        }
        fn visit_borrowed_bytes<E: serde::de::Error>(self, v: &'de [u8]) -> Result<Vec<B>, E> {
            OneVisitor(std::marker::PhantomData)
                .visit_borrowed_bytes(v)
                .map(|one: One<B>| one.0.into_iter().collect())
        }
        fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Vec<B>, E> {
            OneVisitor(std::marker::PhantomData)
                .visit_bytes(v)
                .map(|one: One<B>| one.0.into_iter().collect())
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<B>, A::Error> {
            let mut out = Vec::new();
            while let Some(One(item)) = seq.next_element::<One<B>>()? {
                out.extend(item);
            }
            Ok(out)
        }
        skip_other_values!('de, Vec<B>);
    }

    d.deserialize_any(ListVisitor(std::marker::PhantomData))
}

impl<BufType> TorrentMetaV1<BufType> {
    pub fn iter_announce(&self) -> impl Iterator<Item = &BufType> {
        if self.announce_list.iter().flatten().next().is_some() {
            return itertools::Either::Left(self.announce_list.iter().flatten());
        }
        itertools::Either::Right(self.announce.iter())
    }
}

/// Main torrent information, shared by .torrent files and magnet link contents.
#[derive(Default, Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
#[serde(bound(
    serialize = "BufType: serde::Serialize + AsRef<[u8]>",
    deserialize = "BufType: serde::Deserialize<'de> + Default"
))]
pub struct TorrentMetaV1Info<BufType> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<BufType>,
    /// v1 piece hashes. A pure v2 torrent has none (the field is then empty).
    #[serde(default, skip_serializing_if = "buf_is_empty")]
    pub pieces: BufType,
    #[serde(rename = "piece length")]
    pub piece_length: u32,

    // Single-file mode
    #[serde(skip_serializing_if = "Option::is_none")]
    pub length: Option<u64>,
    #[serde(default = "none", skip_serializing_if = "Option::is_none")]
    pub attr: Option<BufType>,
    #[serde(default = "none", skip_serializing_if = "Option::is_none")]
    pub sha1: Option<BufType>,
    #[serde(
        default = "none",
        rename = "symlink path",
        skip_serializing_if = "Option::is_none"
    )]
    pub symlink_path: Option<Vec<BufType>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub md5sum: Option<BufType>,

    // Multi-file mode
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<Vec<TorrentMetaV1File<BufType>>>,

    #[serde(skip_serializing_if = "is_false", default)]
    pub private: bool,

    /// BEP 52 `meta version` (2 for v2 and hybrid torrents).
    #[serde(
        rename = "meta version",
        default = "none",
        skip_serializing_if = "Option::is_none"
    )]
    pub meta_version: Option<u32>,

    /// BEP 52 `file tree`.
    #[serde(
        rename = "file tree",
        default = "none",
        skip_serializing_if = "Option::is_none"
    )]
    pub file_tree: Option<V2FileTree<BufType>>,

    /// `source`: set by torrent creators for private trackers (it changes the info hash).
    #[serde(default = "none", skip_serializing_if = "Option::is_none")]
    pub source: Option<BufType>,
}

fn buf_is_empty<B: AsRef<[u8]>>(b: &B) -> bool {
    b.as_ref().is_empty()
}

impl<BufType> TorrentMetaV1Info<BufType> {
    /// The info dict describes a v2 torrent (pure or hybrid).
    pub fn is_v2(&self) -> bool {
        self.meta_version == Some(2) && self.file_tree.is_some()
    }
}

impl<BufType: AsRef<[u8]>> TorrentMetaV1Info<BufType> {
    /// The info dict has v1 (SHA-1) piece hashes.
    pub fn has_v1_pieces(&self) -> bool {
        !self.pieces.as_ref().is_empty()
    }
}

#[derive(Clone, Copy)]
pub struct FileIteratorName<'a, BufType> {
    encoding: &'static Encoding,
    data: FileIteratorNameData<'a, BufType>,
}

#[derive(Clone, Copy)]
pub enum FileIteratorNameData<'a, BufType> {
    Single(Option<&'a BufType>),
    Tree(&'a [BufType]),
}

impl<BufType> std::fmt::Debug for FileIteratorName<'_, BufType>
where
    BufType: AsRef<[u8]>,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        <Self as std::fmt::Display>::fmt(self, f)
    }
}

impl<BufType> std::fmt::Display for FileIteratorName<'_, BufType>
where
    BufType: AsRef<[u8]>,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (idx, bit) in self.iter_components().enumerate() {
            if idx > 0 {
                write!(f, "{}", std::path::MAIN_SEPARATOR)?;
            }
            write!(f, "{bit}")?;
        }
        Ok(())
    }
}

impl<'a, BufType> FileIteratorName<'a, BufType>
where
    BufType: AsRef<[u8]>,
{
    /// Convert path components into a vector.
    pub fn to_vec(&self) -> Vec<String> {
        self.iter_components().map(|c| c.into_owned()).collect()
    }

    /// Convert path components into a PathBuf, for use with local FS.
    pub fn to_pathbuf(&self) -> PathBuf {
        let mut buf = PathBuf::new();
        for bit in self.iter_components() {
            buf.push(&*bit)
        }
        buf
    }

    /// Iterate path components as strings. Will decode using the detected encoding, replacing
    /// unknown characters with a placeholder.
    pub fn iter_components(&self) -> impl Iterator<Item = Cow<'a, str>> + use<'a, BufType> {
        let encoding = self.encoding;
        self.iter_components_bytes()
            .map(move |part| encoding.decode(part).0)
    }

    /// Iterate path components as bytes.
    pub fn iter_components_bytes(&self) -> impl Iterator<Item = &'a [u8]> + use<'a, BufType> {
        let it = match self.data {
            FileIteratorNameData::Single(None) => {
                return Either::Left(once(&b"torrent-content"[..]));
            }
            FileIteratorNameData::Single(Some(name)) => Either::Left(once((*name).as_ref())),
            FileIteratorNameData::Tree(t) => Either::Right(t.iter().map(|bb| bb.as_ref())),
        };
        Either::Right(it)
    }
}

#[derive(Serialize, Deserialize, Default, Debug, Clone, Copy)]
pub struct FileDetailsAttrs {
    pub symlink: bool,
    pub hidden: bool,
    pub padding: bool,
    pub executable: bool,
}

pub struct FileDetails<'a, BufType> {
    pub filename: FileIteratorName<'a, BufType>,
    pub len: u64,

    // bep-47
    attr: Option<&'a BufType>,
    pub sha1: Option<&'a BufType>,
    pub symlink_path: Option<&'a [BufType]>,
}

impl<BufType> FileDetails<'_, BufType>
where
    BufType: AsRef<[u8]>,
{
    pub fn attrs(&self) -> FileDetailsAttrs {
        let attrs = match self.attr {
            Some(attrs) => attrs,
            None => return FileDetailsAttrs::default(),
        };
        let mut result = FileDetailsAttrs::default();
        for byte in attrs.as_ref().iter().copied() {
            match byte {
                b'l' => result.symlink = true,
                b'h' => result.hidden = true,
                b'p' => result.padding = true,
                b'x' => result.executable = true,
                other => debug!(attr = other, "unknown file attribute"),
            }
        }
        result
    }
}

pub struct FileDetailsExt<'a, BufType> {
    pub details: FileDetails<'a, BufType>,
    // absolute offset in torrent if it was a flat blob of bytes
    pub offset: u64,

    // the pieces that contain this file
    pub pieces: std::ops::Range<u32>,
}

impl<BufType> FileDetailsExt<'_, BufType> {
    pub fn pieces_usize(&self) -> std::ops::Range<usize> {
        self.pieces.start as usize..self.pieces.end as usize
    }
}

#[derive(Clone, Debug)]
pub struct ValidatedTorrentMetaV1Info<BufType> {
    encoding: &'static Encoding,
    lengths: Lengths,
    info: TorrentMetaV1Info<BufType>,
    /// BEP 52: the v2 hashes of a v2 or hybrid torrent.
    v2: Option<Arc<V2Data>>,
}

impl<BufType: AsRef<[u8]>> ValidatedTorrentMetaV1Info<BufType> {
    pub fn name(&self) -> Option<Cow<'_, str>> {
        self.info
            .name
            .as_ref()
            .map(|n| self.encoding.decode(n.as_ref()).0)
            .filter(|n| !n.is_empty())
    }

    pub fn info(&self) -> &TorrentMetaV1Info<BufType> {
        &self.info
    }

    pub fn lengths(&self) -> &Lengths {
        &self.lengths
    }

    /// BEP 52 data of a v2 or hybrid torrent (None for v1 torrents).
    pub fn v2(&self) -> Option<&V2Data> {
        self.v2.as_deref()
    }

    /// The torrent has v1 (SHA-1) piece hashes: a v1 or hybrid torrent.
    pub fn has_v1_hashes(&self) -> bool {
        !self.info.pieces.as_ref().is_empty()
    }

    /// Takes the piece layers of a .torrent file (`piece layers`), checking each against its
    /// file's `pieces root`. A layer for no file, of the wrong size or not matching its root
    /// is an error (as in libtorrent); files left without a layer get it from peers.
    pub fn attach_piece_layers<L: AsRef<[u8]>>(
        &mut self,
        layers: Option<&PieceLayers<L>>,
    ) -> crate::Result<()> {
        let Some(layers) = layers else {
            return Ok(());
        };
        if self.v2.is_none() {
            return Ok(());
        }
        for (root, layer) in &layers.0 {
            let root: [u8; 32] = root
                .as_ref()
                .try_into()
                .map_err(|_| Error::V2PieceLayersRootMismatch)?;
            let bytes = layer.as_ref();
            if !bytes.len().is_multiple_of(32) {
                return Err(Error::V2PieceLayersWrongSize {
                    expected: bytes.len() / 32 * 32,
                    actual: bytes.len(),
                });
            }
            let hashes = bytes.as_chunks::<32>().0.to_vec();
            self.set_piece_layer(&root, hashes)?;
        }
        Ok(())
    }

    /// Sets the piece layer of the files with this `pieces root` (several files may share
    /// one when their contents are the same).
    pub fn set_piece_layer(&mut self, root: &[u8; 32], hashes: Vec<[u8; 32]>) -> crate::Result<()> {
        let Some(v2) = self.v2.as_mut() else {
            return Ok(());
        };
        let v2 = Arc::make_mut(v2);
        let piece_length = v2.piece_length;
        let mut matched = false;
        let mut layer: Option<Arc<[[u8; 32]]>> = None;
        for f in v2.files.iter_mut().filter(|f| &f.root == root) {
            matched = true;
            if f.single_piece() {
                // A file of one piece has no layer; its root is enough.
                continue;
            }
            if hashes.len() != f.num_pieces as usize {
                return Err(Error::V2PieceLayerCountMismatch {
                    expected: f.num_pieces as usize,
                    actual: hashes.len(),
                });
            }
            if layer.is_none() {
                if !layer_matches_root(&hashes, piece_length, root) {
                    return Err(Error::V2PieceLayersRootMismatch);
                }
                layer = Some(hashes.clone().into());
            }
            f.layer = layer.clone();
        }
        if !matched {
            return Err(Error::V2MissingPieceLayersEntry(hex::encode(root)));
        }
        Ok(())
    }

    pub fn name_or_else<'a, DefaultT: Into<Cow<'a, str>>>(
        &'a self,
        default: impl Fn() -> DefaultT,
    ) -> Cow<'a, str> {
        self.name().unwrap_or_else(|| default().into())
    }

    /// Guaranteed to produce at least one file.
    pub fn iter_file_details(&self) -> impl Iterator<Item = FileDetails<'_, BufType>> {
        // .unwrap is ok here() as we checked errors at creation time.
        self.info.iter_file_details_raw(self.encoding).unwrap()
    }

    pub fn iter_file_lengths(&self) -> impl Iterator<Item = u64> + '_ {
        self.iter_file_details().map(|d| d.len)
    }

    // Iterate file details with additional computations for offsets.
    pub fn iter_file_details_ext<'a>(
        &'a self,
    ) -> impl Iterator<Item = FileDetailsExt<'a, BufType>> + 'a {
        self.iter_file_details()
            .scan(0u64, move |acc_offset, details| {
                let offset = *acc_offset;
                *acc_offset += details.len;
                Some(FileDetailsExt {
                    pieces: self.lengths.iter_pieces_within_offset(offset, details.len),
                    details,
                    offset,
                })
            })
    }
}

fn layer_matches_root(hashes: &[[u8; 32]], piece_length: u32, root: &[u8; 32]) -> bool {
    #[cfg(any(feature = "sha1-ring", feature = "sha1-crypto-hash"))]
    {
        crate::merkle::root_from_piece_layer(hashes, piece_length) == *root
    }
    #[cfg(not(any(feature = "sha1-ring", feature = "sha1-crypto-hash")))]
    {
        let _ = (hashes, piece_length, root);
        false
    }
}

impl<BufType: AsRef<[u8]> + Clone + From<StaticBytes>> TorrentMetaV1Info<BufType> {
    /// BEP 52. For a v2 torrent: checks the `file tree`, and for a pure v2 torrent lays its
    /// files out the v1 way (`length`, or `files` with pad files so that every file starts at
    /// a piece boundary). For a hybrid torrent: checks that the v1 file list describes the
    /// same files in the same order and alignment. Returns whether the v2 part is used.
    fn prepare_v2(&mut self) -> crate::Result<bool> {
        let has_v1 = self.has_v1_pieces();
        let Some(tree) = self.file_tree.as_ref() else {
            if self.meta_version.is_some() && !has_v1 {
                return Err(Error::V2MissingFileTree);
            }
            return Ok(false);
        };
        match self.meta_version {
            Some(2) => {}
            // A newer (unknown) version: use the v1 part when there is one.
            Some(_) | None if has_v1 => return Ok(false),
            Some(v) => return Err(Error::V2UnsupportedMetaVersion(v)),
            None => return Err(Error::V2MissingMetaVersion),
        }
        let pl = self.piece_length;
        if !pl.is_power_of_two() || pl < 16384 {
            return Err(Error::V2InvalidPieceLength(pl));
        }
        let flat = tree.flatten();
        if flat.is_empty() {
            return Err(Error::BadTorrentNoFiles);
        }
        for f in &flat {
            for bit in &f.path {
                match bit.as_ref() {
                    b"" => return Err(Error::BadTorrentEmptyFilename),
                    b"." => return Err(Error::V2FileTreeDotComponent),
                    _ => {}
                }
            }
            if f.attrs.length > 0 {
                let root = f
                    .attrs
                    .pieces_root
                    .as_ref()
                    .ok_or(Error::V2SmallFileMissingPiecesRoot)?
                    .as_ref();
                if root.len() != 32 || root.iter().all(|b| *b == 0) {
                    return Err(Error::V2SmallFileMissingPiecesRoot);
                }
            }
        }

        if has_v1 {
            // Hybrid: the v1 list must be the same files, aligned the v2 way.
            let mismatch = |what: &str| Error::V2HybridFileListMismatch(what.to_owned());
            let mut tree_files = flat.iter();
            let mut offset = 0u64;
            for fd in self.iter_file_details_raw(encoding_rs::UTF_8)? {
                let len = fd.len;
                let start = offset;
                offset += len;
                if fd.attrs().padding {
                    continue;
                }
                let t = tree_files.next().ok_or_else(|| mismatch("extra v1 file"))?;
                if t.attrs.length != len {
                    return Err(mismatch("file sizes differ"));
                }
                let v1_path: Vec<&[u8]> = fd.filename.iter_components_bytes().collect();
                let v2_path: Vec<&[u8]> = t.path.iter().map(|b| b.as_ref()).collect();
                if v1_path != v2_path {
                    return Err(mismatch("file names differ"));
                }
                if len > 0 && !start.is_multiple_of(pl as u64) {
                    return Err(mismatch("files are not aligned to pieces"));
                }
            }
            if tree_files.next().is_some() {
                return Err(mismatch("missing v1 file"));
            }
            return Ok(true);
        }

        // Pure v2: build the v1-shaped layout.
        if let Some((name, attrs)) = tree.single_file() {
            let (name, attrs) = (name.clone(), attrs.clone());
            if self.name.as_ref().map(|n| n.as_ref()) != Some(name.as_ref()) {
                self.name = Some(name);
            }
            self.length = Some(attrs.length);
            self.attr = attrs.attr;
            self.symlink_path = attrs.symlink_path;
            self.files = None;
            return Ok(true);
        }
        let last_non_empty = flat.iter().rposition(|f| f.attrs.length > 0);
        let mut files = Vec::with_capacity(flat.len() * 2);
        for (i, f) in flat.iter().enumerate() {
            files.push(TorrentMetaV1File {
                length: f.attrs.length,
                path: f.path.iter().map(|b| (*b).clone()).collect(),
                attr: f.attrs.attr.clone(),
                sha1: None,
                symlink_path: f.attrs.symlink_path.clone(),
            });
            let tail = f.attrs.length % pl as u64;
            if f.attrs.length > 0 && tail != 0 && Some(i) != last_non_empty {
                files.push(TorrentMetaV1File {
                    length: pl as u64 - tail,
                    path: vec![StaticBytes(b".pad").into()],
                    attr: Some(StaticBytes(b"p").into()),
                    sha1: None,
                    symlink_path: None,
                });
            }
        }
        self.length = None;
        self.files = Some(files);
        Ok(true)
    }

    /// The v2 files with their pieces (after `prepare_v2`).
    fn v2_data(&self, lengths: &Lengths) -> crate::Result<V2Data> {
        let tree = self.file_tree.as_ref().ok_or(Error::V2MissingFileTree)?;
        let flat = tree.flatten();
        let mut tree_files = flat.iter();
        let mut files = Vec::new();
        let mut offset = 0u64;
        for (file_index, fd) in self.iter_file_details_raw(encoding_rs::UTF_8)?.enumerate() {
            let start = offset;
            offset += fd.len;
            if fd.attrs().padding {
                continue;
            }
            let Some(t) = tree_files.next() else {
                return Err(Error::V2HybridFileListMismatch("extra file".into()));
            };
            if fd.len == 0 {
                continue;
            }
            let root: [u8; 32] = t
                .attrs
                .pieces_root
                .as_ref()
                .and_then(|r| r.as_ref().try_into().ok())
                .ok_or(Error::V2SmallFileMissingPiecesRoot)?;
            let pieces = lengths.iter_pieces_within_offset(start, fd.len);
            files.push(V2File {
                file_index,
                root,
                length: fd.len,
                first_piece: pieces.start,
                num_pieces: pieces.end - pieces.start,
                layer: None,
            });
        }
        // Files with the same root must be the same file (libtorrent: inconsistent roots).
        let mut by_root: Vec<(&[u8; 32], u64)> = files.iter().map(|f| (&f.root, f.length)).collect();
        by_root.sort();
        if by_root.windows(2).any(|w| w[0].0 == w[1].0 && w[0].1 != w[1].1) {
            return Err(Error::V2PieceLayersRootMismatch);
        }
        Ok(V2Data {
            piece_length: self.piece_length,
            hybrid: self.has_v1_pieces(),
            files,
        })
    }

    pub fn validate(mut self) -> crate::Result<ValidatedTorrentMetaV1Info<BufType>> {
        let is_v2 = self.prepare_v2()?;
        if !is_v2 && !self.has_v1_pieces() {
            return Err(Error::BadTorrentMissingPieces);
        }
        // libtorrent's `max_pieces`: a torrent declaring more pieces is refused before anything
        // is sized by its piece count (a v2 torrent has no pieces string to bound it). Only v2
        // and hybrid torrents: a v1 torrent's count is bounded by its pieces string (checked
        // below), which the metadata size cap already bounds, and existing v1 torrents above the
        // cap must load.
        if is_v2 && self.piece_length > 0 {
            let total: u64 = self
                .iter_file_details_raw(encoding_rs::UTF_8)?
                .fold(0u64, |acc, d| acc.saturating_add(d.len));
            if total.div_ceil(self.piece_length as u64) > MAX_PIECES as u64 {
                return Err(Error::BadTorrentTooManyPieces);
            }
        }
        let lengths = Lengths::from_torrent(&self)?;
        // One hash for each piece (libtorrent: `torrent_invalid_hashes`). Without this a file of
        // 300 bytes could declare billions of pieces, and everything sized by the piece count
        // took the whole process down.
        if self.has_v1_pieces()
            && self.pieces.as_ref().len() as u64 != u64::from(lengths.total_pieces()) * 20
        {
            return Err(Error::BadTorrentPieceCount);
        }
        let v2 = if is_v2 {
            Some(Arc::new(self.v2_data(&lengths)?))
        } else {
            None
        };
        let encoding = self.detect_encoding();
        let validated = ValidatedTorrentMetaV1Info {
            encoding,
            lengths,
            info: self,
            v2,
        };

        // Ensure:
        // - there's at least one file
        // - each filename has at least one path component
        // - there's no path traversal
        // - all non-padding filenames are unique
        let mut seen_files = 0;
        for file in validated.info.iter_file_details_raw(encoding)? {
            seen_files += 1;
            let mut seen_a_bit = false;
            for bit in file.filename.iter_components_bytes() {
                seen_a_bit = true;
                if bit == b".." {
                    return Err(Error::BadTorrentPathTraversal);
                }
                use memchr::memchr;
                if memchr(b'/', bit).is_some() || memchr(b'\\', bit).is_some() {
                    return Err(Error::BadTorrentSeparatorInName);
                }
            }
            if !seen_a_bit {
                return Err(Error::BadTorrentFileNoName);
            }
        }
        if seen_files == 0 {
            return Err(Error::BadTorrentNoFiles);
        }

        // Padding files (BEP 47 "p" attr; the BEP 52 v1-compat layer names
        // them ".pad/<length>") are never materialized on disk - every
        // storage backend skips them (filesystem storage doesn't create
        // them, file_ops reads/writes ignore them) - and their conventional
        // name is just the pad length, so two equal-length pads legitimately
        // share a path. Exempt padding from the uniqueness check so hybrid
        // v1+v2 torrents with repeated pad lengths validate; duplicate
        // non-padding filenames still error (they would genuinely share one
        // on-disk file).
        let mut unique_filenames = HashSet::<PathBuf>::new();
        let mut unique_checkable = 0usize;
        for fd in validated.iter_file_details() {
            if fd.attrs().padding {
                continue;
            }
            unique_checkable += 1;
            let pb = fd.filename.to_pathbuf();
            if pb.as_os_str().is_empty() {
                return Err(Error::BadTorrentFileNoName);
            }
            unique_filenames.insert(pb);
        }
        if unique_filenames.len() != unique_checkable {
            return Err(Error::BadTorrentDuplicateFilenames);
        }

        Ok(validated)
    }
}

impl<BufType: AsRef<[u8]>> TorrentMetaV1Info<BufType> {
    pub fn get_hash(&self, piece: u32) -> Option<&[u8]> {
        let start = piece as usize * 20;
        let end = start + 20;
        let expected_hash = self.pieces.as_ref().get(start..end)?;
        Some(expected_hash)
    }

    pub fn compare_hash(&self, piece: u32, hash: [u8; 20]) -> Option<bool> {
        let start = piece as usize * 20;
        let end = start + 20;
        let expected_hash = self.pieces.as_ref().get(start..end)?;
        Some(expected_hash == hash)
    }

    pub fn detect_encoding(&self) -> &'static Encoding {
        let mut encdetect = chardetng::EncodingDetector::new(chardetng::Iso2022JpDetection::Deny);
        if let Some(name) = self.name.as_ref() {
            encdetect.feed(name.as_ref(), false);
        }

        for file in self.files.iter().flat_map(|f| f.iter()) {
            for component in file.path.iter() {
                encdetect.feed(component.as_ref(), false);
            }
        }

        encdetect.guess(None, chardetng::Utf8Detection::Allow)
    }

    pub(crate) fn iter_file_details_raw(
        &self,
        encoding: &'static Encoding,
    ) -> crate::Result<impl Iterator<Item = FileDetails<'_, BufType>>> {
        match (self.length, self.files.as_ref()) {
            // Single-file
            (Some(length), None) => Ok(Either::Left(once(FileDetails {
                filename: FileIteratorName {
                    encoding,
                    data: FileIteratorNameData::Single(self.name.as_ref()),
                },
                len: length,
                attr: self.attr.as_ref(),
                sha1: self.sha1.as_ref(),
                symlink_path: self.symlink_path.as_deref(),
            }))),

            // Multi-file
            (None, Some(files)) => {
                if files.is_empty() {
                    return Err(Error::BadTorrentMultiFileEmpty);
                }
                Ok(Either::Right(files.iter().map(move |f| FileDetails {
                    filename: FileIteratorName {
                        encoding,
                        data: FileIteratorNameData::Tree(&f.path),
                    },
                    len: f.length,
                    attr: f.attr.as_ref(),
                    sha1: f.sha1.as_ref(),
                    symlink_path: f.symlink_path.as_deref(),
                })))
            }
            _ => Err(Error::BadTorrentBothSingleAndMultiFile),
        }
    }
}

const fn none<T>() -> Option<T> {
    None
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct TorrentMetaV1File<BufType> {
    pub length: u64,
    pub path: Vec<BufType>,

    #[serde(default = "none", skip_serializing_if = "Option::is_none")]
    pub attr: Option<BufType>,
    #[serde(default = "none", skip_serializing_if = "Option::is_none")]
    pub sha1: Option<BufType>,
    #[serde(
        default = "none",
        rename = "symlink path",
        skip_serializing_if = "Option::is_none"
    )]
    pub symlink_path: Option<Vec<BufType>>,
}

impl<BufType> CloneToOwned for TorrentMetaV1File<BufType>
where
    BufType: CloneToOwned,
{
    type Target = TorrentMetaV1File<<BufType as CloneToOwned>::Target>;

    fn clone_to_owned(&self, within_buffer: Option<&Bytes>) -> Self::Target {
        TorrentMetaV1File {
            length: self.length,
            path: self.path.clone_to_owned(within_buffer),
            attr: self.attr.clone_to_owned(within_buffer),
            sha1: self.sha1.clone_to_owned(within_buffer),
            symlink_path: self.symlink_path.clone_to_owned(within_buffer),
        }
    }
}

impl<BufType> CloneToOwned for TorrentMetaV1Info<BufType>
where
    BufType: CloneToOwned,
{
    type Target = TorrentMetaV1Info<<BufType as CloneToOwned>::Target>;

    fn clone_to_owned(&self, within_buffer: Option<&Bytes>) -> Self::Target {
        TorrentMetaV1Info {
            name: self.name.clone_to_owned(within_buffer),
            pieces: self.pieces.clone_to_owned(within_buffer),
            piece_length: self.piece_length,
            length: self.length,
            md5sum: self.md5sum.clone_to_owned(within_buffer),
            files: self.files.clone_to_owned(within_buffer),
            attr: self.attr.clone_to_owned(within_buffer),
            sha1: self.sha1.clone_to_owned(within_buffer),
            symlink_path: self.symlink_path.clone_to_owned(within_buffer),
            private: self.private,
            meta_version: self.meta_version,
            file_tree: self.file_tree.clone_to_owned(within_buffer),
            source: self.source.clone_to_owned(within_buffer),
        }
    }
}

impl<BufType> CloneToOwned for TorrentMetaV1<BufType>
where
    BufType: CloneToOwned,
{
    type Target = TorrentMetaV1<<BufType as CloneToOwned>::Target>;

    fn clone_to_owned(&self, within_buffer: Option<&Bytes>) -> Self::Target {
        TorrentMetaV1 {
            announce: self.announce.clone_to_owned(within_buffer),
            announce_list: self.announce_list.clone_to_owned(within_buffer),
            info: self.info.clone_to_owned(within_buffer),
            comment: self.comment.clone_to_owned(within_buffer),
            created_by: self.created_by.clone_to_owned(within_buffer),
            encoding: self.encoding.clone_to_owned(within_buffer),
            publisher: self.publisher.clone_to_owned(within_buffer),
            publisher_url: self.publisher_url.clone_to_owned(within_buffer),
            creation_date: self.creation_date,
            url_list: self.url_list.clone_to_owned(within_buffer),
            httpseeds: self.httpseeds.clone_to_owned(within_buffer),
            info_hash: self.info_hash,
            piece_layers: self.piece_layers.clone_to_owned(within_buffer),
            info_hash_v2: self.info_hash_v2,
        }
    }
}

#[cfg(test)]
mod tests {
    use bencode::{BencodeValue, from_bytes};

    use super::*;

    const TORRENT_BYTES: &[u8] =
        include_bytes!("../../librqbit/resources/ubuntu-21.04-desktop-amd64.iso.torrent");

    #[test]
    fn test_deserialize_torrent_borrowed() {
        let torrent: TorrentMetaV1Borrowed = from_bytes(TORRENT_BYTES).unwrap();
        dbg!(torrent);
    }

    #[test]
    #[cfg(any(feature = "sha1-ring", feature = "sha1-crypto-hash"))]
    fn test_deserialize_torrent_with_info_hash() {
        let torrent: TorrentMetaV1Borrowed = torrent_from_bytes(TORRENT_BYTES).unwrap();
        assert_eq!(
            torrent.info_hash.as_string(),
            "64a980abe6e448226bb930ba061592e44c3781a1"
        );
    }

    #[test]
    fn test_serialize_then_deserialize_bencode() {
        let torrent = from_bytes::<TorrentMetaV1<ByteBuf>>(TORRENT_BYTES)
            .unwrap()
            .info
            .data;
        let mut writer = Vec::new();
        bencode::bencode_serialize_to_writer(&torrent, &mut writer).unwrap();
        let deserialized = from_bytes::<TorrentMetaV1Info<ByteBuf>>(&writer).unwrap();

        assert_eq!(torrent, deserialized);
    }

    #[test]
    fn test_private_serialize_deserialize() {
        for private in [false, true] {
            let info: TorrentMetaV1Info<ByteBufOwned> = TorrentMetaV1Info {
                private,
                ..Default::default()
            };
            let mut buf = Vec::new();
            bencode::bencode_serialize_to_writer(&info, &mut buf).unwrap();

            let deserialized = from_bytes::<TorrentMetaV1Info<ByteBuf>>(&buf).unwrap();
            assert_eq!(info.private, deserialized.private);

            let deserialized_dyn = ::bencode::dyn_from_bytes::<ByteBuf>(&buf).unwrap();
            let hm = match deserialized_dyn {
                bencode::BencodeValue::Dict(hm) => hm,
                _ => panic!("expected dict"),
            };
            match (private, hm.get(&ByteBuf(b"private"))) {
                (true, Some(BencodeValue::Integer(1))) => {}
                (false, None) => {}
                (_, v) => {
                    panic!("unexpected value for \"private\": {v:?}")
                }
            }
        }
    }

    fn with_url_list(url_list: &[u8]) -> Vec<u8> {
        let mut bytes = harness_multi_named("ws", &[("a.bin", 10)]);
        bytes.pop();
        bytes.extend_from_slice(&bstr(b"url-list"));
        bytes.extend_from_slice(url_list);
        bytes.push(b'e');
        bytes
    }

    #[test]
    fn test_url_list_string_or_list() {
        let one = with_url_list(&bstr(b"http://a/"));
        let t = from_bytes::<TorrentMetaV1Borrowed>(&one).unwrap();
        assert_eq!(t.url_list, vec![ByteBuf(b"http://a/")]);

        let mut list = vec![b'l'];
        list.extend_from_slice(&bstr(b"http://a/"));
        list.extend_from_slice(&bint(5));
        list.extend_from_slice(&bstr(b"https://b/x"));
        list.push(b'e');
        let many = with_url_list(&list);
        let t = from_bytes::<TorrentMetaV1Borrowed>(&many).unwrap();
        assert_eq!(
            t.url_list,
            vec![ByteBuf(b"http://a/"), ByteBuf(b"https://b/x")]
        );
        let owned = from_bytes::<TorrentMetaV1Owned>(&many).unwrap();
        assert_eq!(owned.url_list.len(), 2);
        assert_eq!(t.clone_to_owned(None).url_list[1].as_ref(), b"https://b/x");

        // An unexpected type is ignored, not an error.
        for bytes in [with_url_list(&bint(1)), harness_multi_named("ws", &[])] {
            let t = from_bytes::<TorrentMetaV1Borrowed>(&bytes).unwrap();
            assert!(t.url_list.is_empty());
        }

        // Written back only when there is one.
        let mut out = Vec::new();
        bencode::bencode_serialize_to_writer(&owned, &mut out).unwrap();
        let again = from_bytes::<TorrentMetaV1Borrowed>(&out).unwrap();
        assert_eq!(again.url_list.len(), 2);
    }

    #[test]
    fn test_httpseeds_bep17() {
        let mut bytes = with_url_list(&bstr(b"http://a/"));
        bytes.pop();
        bytes.extend_from_slice(&bstr(b"httpseeds"));
        let mut list = vec![b'l'];
        list.extend_from_slice(&bstr(b"http://seed.example/seed.php"));
        list.push(b'e');
        bytes.extend_from_slice(&list);
        bytes.push(b'e');
        let t = from_bytes::<TorrentMetaV1Borrowed>(&bytes).unwrap();
        assert_eq!(
            t.httpseeds,
            vec![ByteBuf(b"http://seed.example/seed.php")]
        );
        assert_eq!(t.url_list.len(), 1);
        let plain = with_url_list(&bint(1));
        let none = from_bytes::<TorrentMetaV1Borrowed>(&plain).unwrap();
        assert!(none.httpseeds.is_empty());
    }

    #[test]
    #[cfg(any(feature = "sha1-ring", feature = "sha1-crypto-hash"))]
    fn test_private_real_torrent() {
        let buf = include_bytes!("resources/test/private.torrent");
        let torrent: TorrentMetaV1Borrowed = from_bytes(buf).unwrap();
        assert!(torrent.info.data.private);
    }

    // BEP 47 padding files ("p" attr) are synthetic and never written to
    // disk, and their recommended path is [".pad", "<length>"], so two
    // equal-length pads legitimately share a name. Hybrid v1+v2 (BEP 52)
    // torrents rely on this: the v1 compat layer repeats ".pad/<length>"
    // whenever two files need the same alignment padding.
    #[test]
    fn test_validate_duplicate_pad_paths() {
        let bytes = harness_padded_multi(
            "hybrid",
            &[("a.bin", 1000), ("b.bin", 1000)],
            &[("42", 42), ("42", 42)],
        );
        let torrent = from_bytes::<TorrentMetaV1Borrowed>(&bytes).unwrap();
        let validated = torrent.info.data.validate().unwrap();

        // Pads still count as file entries, but only the real files make it
        // to disk / into "unique" accounting.
        let details: Vec<_> = validated.iter_file_details().collect();
        assert_eq!(details.len(), 4);
        assert_eq!(details.iter().filter(|d| !d.attrs().padding).count(), 2);
        assert_eq!(validated.lengths().total_length(), 2084);
    }

    #[test]
    fn test_validate_duplicate_real_filenames() {
        let bytes = harness_multi_named("dup", &[("same.bin", 10), ("same.bin", 10)]);
        let torrent = from_bytes::<TorrentMetaV1Borrowed>(&bytes).unwrap();
        let err = torrent.info.data.validate().unwrap_err();
        assert!(
            matches!(err, Error::BadTorrentDuplicateFilenames),
            "duplicate real filenames must still be rejected, got {err:?}"
        );
    }

    fn single(length: i64, piece_length: i64, hashes: usize) -> crate::Result<()> {
        let info = bdict(&[
            (b"length".as_slice(), bint(length)),
            (b"name".as_slice(), bstr(b"x")),
            (b"piece length".as_slice(), bint(piece_length)),
            (b"pieces".as_slice(), bstr(&vec![0u8; hashes * 20])),
        ]);
        from_bytes::<TorrentMetaV1Info<ByteBuf>>(&info)
            .unwrap()
            .validate()
            .map(|_| ())
    }

    // A v1 torrent's piece count must be the number of its hashes: a tiny file could declare
    // billions of pieces and end the process.
    #[test]
    fn test_validate_v1_piece_count() {
        single(40_000, 16384, 3).unwrap();
        for (length, piece_length, hashes) in [
            (4_000_000_000, 1, 1),
            (40_000, 16384, 2),
            (40_000, 16384, 4),
            // Cut to 32 bits these are 1 piece.
            ((1 << 32) + 1, 1, 1),
        ] {
            assert!(
                matches!(
                    single(length, piece_length, hashes),
                    Err(Error::BadTorrentPieceCount | Error::BadTorrentTooManyPieces)
                ),
                "{length} {piece_length} {hashes}"
            );
        }
        assert!(matches!(
            single(40_000, 0, 1),
            Err(Error::BadTorrentZeroPieceLength)
        ));
        // More blocks than 32 bits can number.
        assert!(matches!(
            single(1 << 47, 1 << 31, 1 << 16),
            Err(Error::BadTorrentTooLarge)
        ));
        let sum = harness_multi_named("s", &[("a", i64::MAX as u64), ("b", i64::MAX as u64), ("c", 9)]);
        let sum = from_bytes::<TorrentMetaV1Borrowed>(&sum).unwrap();
        assert!(matches!(
            sum.info.data.validate(),
            Err(Error::BadTorrentTooLarge)
        ));
    }

    fn bstr(b: &[u8]) -> Vec<u8> {
        let mut o = format!("{}:", b.len()).into_bytes();
        o.extend_from_slice(b);
        o
    }

    fn bint(v: i64) -> Vec<u8> {
        format!("i{v}e").into_bytes()
    }

    fn bdict(entries: &[(&[u8], Vec<u8>)]) -> Vec<u8> {
        let mut o = vec![b'd'];
        for (k, v) in entries {
            o.extend_from_slice(&bstr(k));
            o.extend_from_slice(v);
        }
        o.push(b'e');
        o
    }

    fn harness_multi_named(name: &str, files: &[(&str, u64)]) -> Vec<u8> {
        let mut flist = vec![b'l'];
        for (fname, len) in files {
            let mut path = vec![b'l'];
            path.extend_from_slice(&bstr(fname.as_bytes()));
            path.push(b'e');
            flist.extend_from_slice(&bdict(&[
                (b"length".as_slice(), bint(*len as i64)),
                (b"path".as_slice(), path),
            ]));
        }
        flist.push(b'e');
        harness_multi_with_files(name, flist)
    }

    // Multi-file metainfo with BEP-47 padding entries: each pad is
    // ".pad/<len>" with attr "p".
    fn harness_padded_multi(name: &str, files: &[(&str, u64)], pads: &[(&str, u64)]) -> Vec<u8> {
        let mut flist = vec![b'l'];
        let push = |flist: &mut Vec<u8>, fname: &[&[u8]], len: i64, attr: Option<&[u8]>| {
            let mut path = vec![b'l'];
            for bit in fname {
                path.extend_from_slice(&bstr(bit));
            }
            path.push(b'e');
            let mut entries: Vec<(&[u8], Vec<u8>)> = vec![
                (b"length".as_slice(), bint(len)),
                (b"path".as_slice(), path),
            ];
            if let Some(a) = attr {
                entries.push((b"attr".as_slice(), bstr(a)));
            }
            flist.extend_from_slice(&bdict(&entries));
        };
        for (fname, len) in files {
            push(&mut flist, &[fname.as_bytes()], *len as i64, None);
        }
        for (fname, len) in pads {
            push(
                &mut flist,
                &[b".pad", fname.as_bytes()],
                *len as i64,
                Some(b"p"),
            );
        }
        flist.push(b'e');
        harness_multi_with_files(name, flist)
    }

    fn harness_multi_with_files(name: &str, flist: Vec<u8>) -> Vec<u8> {
        let pieces = vec![0u8; 20];
        let info = bdict(&[
            (b"files".as_slice(), flist),
            (b"name".as_slice(), bstr(name.as_bytes())),
            (b"piece length".as_slice(), bint(16384)),
            (b"pieces".as_slice(), bstr(&pieces)),
        ]);
        let mut top = vec![b'd'];
        top.extend_from_slice(&bstr(b"announce"));
        top.extend_from_slice(&bstr(b"http"));
        top.extend_from_slice(&bstr(b"info"));
        top.extend_from_slice(&info);
        top.push(b'e');
        top
    }
}
