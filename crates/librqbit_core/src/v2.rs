//! BitTorrent v2 (BEP 52) metainfo: the `file tree` of the info dict, the top-level `piece
//! layers`, and what a validated torrent keeps about its v2 hashes.
//!
//! A v2 torrent puts every non-empty file at a piece boundary. The engine works with a flat
//! v1 layout, so a pure v2 torrent gets BEP 47 pad files between its files (as libtorrent
//! does internally); a hybrid torrent already has them in its v1 `files` list.

use std::{marker::PhantomData, sync::Arc};

use bytes::Bytes;
use clone_to_owned::CloneToOwned;
use serde::{
    Deserialize, Serialize,
    de::{MapAccess, Visitor},
    ser::SerializeMap,
};
use serde_derive::{Deserialize as De, Serialize as Ser};

/// A dictionary key, and whether it is empty (an empty key marks a file in a `file tree`).
struct Key<B> {
    key: B,
    empty: bool,
}

impl<'de, B: Deserialize<'de>> Deserialize<'de> for Key<B> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<B>(PhantomData<B>);
        impl<'de, B: Deserialize<'de>> Visitor<'de> for V<B> {
            type Value = Key<B>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a byte string key")
            }
            fn visit_borrowed_bytes<E: serde::de::Error>(self, v: &'de [u8]) -> Result<Key<B>, E> {
                let d: serde::de::value::BorrowedBytesDeserializer<'de, E> =
                    serde::de::value::BorrowedBytesDeserializer::new(v);
                Ok(Key {
                    key: B::deserialize(d)?,
                    empty: v.is_empty(),
                })
            }
            fn visit_bytes<E: serde::de::Error>(self, v: &[u8]) -> Result<Key<B>, E> {
                use serde::de::IntoDeserializer;
                let d: serde::de::value::BytesDeserializer<'_, E> = v.into_deserializer();
                Ok(Key {
                    key: B::deserialize(d)?,
                    empty: v.is_empty(),
                })
            }
        }
        d.deserialize_bytes(V(PhantomData))
    }
}

const fn none<T>() -> Option<T> {
    None
}

/// The properties of one file in a `file tree` (the value of its empty key).
#[derive(Ser, De, Debug, Clone, PartialEq, Eq)]
pub struct V2FileAttrs<B> {
    pub length: u64,
    #[serde(
        rename = "pieces root",
        default = "none",
        skip_serializing_if = "Option::is_none"
    )]
    pub pieces_root: Option<B>,
    #[serde(default = "none", skip_serializing_if = "Option::is_none")]
    pub attr: Option<B>,
    #[serde(
        rename = "symlink path",
        default = "none",
        skip_serializing_if = "Option::is_none"
    )]
    pub symlink_path: Option<Vec<B>>,
}

/// A node of a `file tree`: a file, or a directory of named nodes in the file's order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum V2TreeNode<B> {
    File(V2FileAttrs<B>),
    Dir(Vec<(B, V2TreeNode<B>)>),
}

/// The `file tree` of a v2 info dict. Its root is always a directory.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct V2FileTree<B>(pub Vec<(B, V2TreeNode<B>)>);

impl<'de, B: Deserialize<'de>> Deserialize<'de> for V2TreeNode<B> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<B>(PhantomData<B>);
        impl<'de, B: Deserialize<'de>> Visitor<'de> for V<B> {
            type Value = V2TreeNode<B>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a file tree dictionary")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut file: Option<V2FileAttrs<B>> = None;
                let mut children = Vec::new();
                while let Some(k) = map.next_key::<Key<B>>()? {
                    if k.empty {
                        file = Some(map.next_value()?);
                    } else {
                        children.push((k.key, map.next_value::<V2TreeNode<B>>()?));
                    }
                }
                match (file, children.is_empty()) {
                    (Some(f), true) => Ok(V2TreeNode::File(f)),
                    (Some(_), false) => Err(serde::de::Error::custom(
                        "a file in the file tree has sibling entries",
                    )),
                    (None, _) => Ok(V2TreeNode::Dir(children)),
                }
            }
        }
        d.deserialize_map(V(PhantomData))
    }
}

impl<'de, B: Deserialize<'de>> Deserialize<'de> for V2FileTree<B> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match V2TreeNode::<B>::deserialize(d)? {
            V2TreeNode::Dir(children) => Ok(V2FileTree(children)),
            V2TreeNode::File(_) => Err(serde::de::Error::custom(
                "the root of the file tree must be a directory",
            )),
        }
    }
}

impl<B: Serialize> Serialize for V2TreeNode<B> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            V2TreeNode::File(attrs) => {
                let mut m = s.serialize_map(Some(1))?;
                m.serialize_entry(&buffers::ByteBuf(b""), attrs)?;
                m.end()
            }
            V2TreeNode::Dir(children) => {
                let mut m = s.serialize_map(Some(children.len()))?;
                for (k, v) in children {
                    m.serialize_entry(k, v)?;
                }
                m.end()
            }
        }
    }
}

impl<B: Serialize> Serialize for V2FileTree<B> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(Some(self.0.len()))?;
        for (k, v) in &self.0 {
            m.serialize_entry(k, v)?;
        }
        m.end()
    }
}

impl<B: CloneToOwned> CloneToOwned for V2FileAttrs<B> {
    type Target = V2FileAttrs<B::Target>;
    fn clone_to_owned(&self, within_buffer: Option<&Bytes>) -> Self::Target {
        V2FileAttrs {
            length: self.length,
            pieces_root: self.pieces_root.clone_to_owned(within_buffer),
            attr: self.attr.clone_to_owned(within_buffer),
            symlink_path: self.symlink_path.clone_to_owned(within_buffer),
        }
    }
}

impl<B: CloneToOwned> CloneToOwned for V2TreeNode<B> {
    type Target = V2TreeNode<B::Target>;
    fn clone_to_owned(&self, within_buffer: Option<&Bytes>) -> Self::Target {
        match self {
            V2TreeNode::File(a) => V2TreeNode::File(a.clone_to_owned(within_buffer)),
            V2TreeNode::Dir(c) => V2TreeNode::Dir(
                c.iter()
                    .map(|(k, v)| {
                        (
                            k.clone_to_owned(within_buffer),
                            v.clone_to_owned(within_buffer),
                        )
                    })
                    .collect(),
            ),
        }
    }
}

impl<B: CloneToOwned> CloneToOwned for V2FileTree<B> {
    type Target = V2FileTree<B::Target>;
    fn clone_to_owned(&self, within_buffer: Option<&Bytes>) -> Self::Target {
        V2FileTree(
            self.0
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone_to_owned(within_buffer),
                        v.clone_to_owned(within_buffer),
                    )
                })
                .collect(),
        )
    }
}

/// One file of a `file tree`, in the tree's order.
pub struct V2FlatFile<'a, B> {
    pub path: Vec<&'a B>,
    pub attrs: &'a V2FileAttrs<B>,
}

impl<B> V2FileTree<B> {
    /// The files in the tree's order (depth first, keys as they appear in the dictionary).
    pub fn flatten(&self) -> Vec<V2FlatFile<'_, B>> {
        fn walk<'a, B>(
            children: &'a [(B, V2TreeNode<B>)],
            prefix: &mut Vec<&'a B>,
            out: &mut Vec<V2FlatFile<'a, B>>,
        ) {
            for (name, node) in children {
                prefix.push(name);
                match node {
                    V2TreeNode::File(attrs) => out.push(V2FlatFile {
                        path: prefix.clone(),
                        attrs,
                    }),
                    V2TreeNode::Dir(c) => walk(c, prefix, out),
                }
                prefix.pop();
            }
        }
        let mut out = Vec::new();
        walk(&self.0, &mut Vec::new(), &mut out);
        out
    }

    /// A tree with one file at the top: a single-file torrent.
    pub fn single_file(&self) -> Option<(&B, &V2FileAttrs<B>)> {
        match self.0.as_slice() {
            [(name, V2TreeNode::File(attrs))] => Some((name, attrs)),
            _ => None,
        }
    }
}

/// The top-level `piece layers` dictionary: pieces root -> the file's piece layer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PieceLayers<B>(pub Vec<(B, B)>);

impl<'de, B: Deserialize<'de>> Deserialize<'de> for PieceLayers<B> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V<B>(PhantomData<B>);
        impl<'de, B: Deserialize<'de>> Visitor<'de> for V<B> {
            type Value = PieceLayers<B>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a piece layers dictionary")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::new();
                while let Some(k) = map.next_key::<Key<B>>()? {
                    out.push((k.key, map.next_value::<B>()?));
                }
                Ok(PieceLayers(out))
            }
        }
        d.deserialize_map(V(PhantomData))
    }
}

impl<B: Serialize> Serialize for PieceLayers<B> {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(Some(self.0.len()))?;
        for (k, v) in &self.0 {
            m.serialize_entry(k, v)?;
        }
        m.end()
    }
}

impl<B: CloneToOwned> CloneToOwned for PieceLayers<B> {
    type Target = PieceLayers<B::Target>;
    fn clone_to_owned(&self, within_buffer: Option<&Bytes>) -> Self::Target {
        PieceLayers(
            self.0
                .iter()
                .map(|(k, v)| {
                    (
                        k.clone_to_owned(within_buffer),
                        v.clone_to_owned(within_buffer),
                    )
                })
                .collect(),
        )
    }
}

#[cfg(all(test, any(feature = "sha1-ring", feature = "sha1-crypto-hash")))]
mod tests;

/// What a validated torrent keeps about one v2 file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V2File {
    /// The index of the file in the torrent's (v1-shaped) file list.
    pub file_index: usize,
    pub root: [u8; 32],
    pub length: u64,
    pub first_piece: u32,
    pub num_pieces: u32,
    /// The piece layer when known (files of two pieces or more). From the .torrent file's
    /// `piece layers` or fetched from peers; always checked against `root`.
    pub layer: Option<Arc<[[u8; 32]]>>,
}

impl V2File {
    /// The file fits in one piece: its root is the piece's hash, it has no piece layer.
    pub fn single_piece(&self) -> bool {
        self.num_pieces <= 1
    }

    pub fn needs_layer(&self) -> bool {
        !self.single_piece() && self.layer.is_none()
    }

    /// The expected v2 hash of a piece of this file, if known.
    pub fn piece_hash(&self, piece: u32) -> Option<[u8; 32]> {
        let i = piece.checked_sub(self.first_piece)?;
        if i >= self.num_pieces {
            return None;
        }
        if self.single_piece() {
            return Some(self.root);
        }
        self.layer.as_ref()?.get(i as usize).copied()
    }
}

/// The v2 side of a validated torrent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V2Data {
    pub piece_length: u32,
    /// The torrent also has v1 piece hashes (a hybrid torrent).
    pub hybrid: bool,
    /// Non-empty files, in piece order.
    pub files: Vec<V2File>,
}

impl V2Data {
    /// The v2 file a piece belongs to.
    pub fn file_for_piece(&self, piece: u32) -> Option<&V2File> {
        let pos = self
            .files
            .partition_point(|f| f.first_piece <= piece)
            .checked_sub(1)?;
        let f = &self.files[pos];
        (piece < f.first_piece + f.num_pieces).then_some(f)
    }

    /// Every file of two pieces or more has its piece layer.
    pub fn has_all_layers(&self) -> bool {
        self.files.iter().all(|f| !f.needs_layer())
    }

    /// Files whose piece layer is still unknown.
    pub fn missing_layers(&self) -> impl Iterator<Item = &V2File> {
        self.files.iter().filter(|f| f.needs_layer())
    }

    /// The `piece layers` dictionary for the known layers (sorted by root, deduplicated).
    pub fn piece_layers(&self) -> Vec<([u8; 32], Vec<u8>)> {
        let mut out: Vec<([u8; 32], Vec<u8>)> = self
            .files
            .iter()
            .filter_map(|f| {
                let layer = f.layer.as_ref()?;
                Some((f.root, layer.iter().flatten().copied().collect()))
            })
            .collect();
        out.sort_by_key(|a| a.0);
        out.dedup_by(|a, b| a.0 == b.0);
        out
    }
}
