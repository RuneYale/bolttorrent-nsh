//! BEP 52 merkle trees: SHA-256 over 16 KiB blocks of each file.
//!
//! Layers are counted from the leaves: layer 0 holds the hashes of the 16 KiB blocks, the
//! "piece layer" is the one where one hash covers `piece length` bytes
//! (`log2(piece_length / 16 KiB)`), and the root of a file's tree is its `pieces root`. Leaves
//! past the end of a file are 32 zero bytes; a node above only such leaves is a "pad" hash
//! ([`pad_hash`]).

use sha1w::{ISha256, Sha256};

/// The size of a merkle leaf.
pub const BLOCK_SIZE: u32 = 16384;

pub type Hash32 = [u8; 32];

pub fn sha256(data: &[u8]) -> Hash32 {
    let mut h = Sha256::new();
    h.update(data);
    h.finish()
}

pub fn hash_pair(left: &Hash32, right: &Hash32) -> Hash32 {
    let mut h = Sha256::new();
    h.update(left);
    h.update(right);
    h.finish()
}

/// The root of a subtree of `leaves` (a power of two) padding leaves.
pub fn pad_hash(leaves: usize) -> Hash32 {
    let mut h = [0u8; 32];
    let mut n = 1;
    while n < leaves {
        h = hash_pair(&h, &h);
        n *= 2;
    }
    h
}

/// The blocks a piece of `piece_length` bytes has (a power of two for valid v2 torrents).
pub fn blocks_per_piece(piece_length: u32) -> u32 {
    (piece_length / BLOCK_SIZE).max(1)
}

/// The number of the piece layer counted from the leaves.
pub fn piece_layer_level(piece_length: u32) -> u32 {
    blocks_per_piece(piece_length).trailing_zeros()
}

/// The root of a tree whose bottom layer is `layer`, filled up to `width` nodes (a power of
/// two, at least `layer.len()`) with `pad`, the hash of a padding node of that layer.
pub fn root_of_layer(layer: &[Hash32], width: usize, pad: Hash32) -> Hash32 {
    debug_assert!(width.is_power_of_two() && width >= layer.len());
    let mut cur: Vec<Hash32> = layer.to_vec();
    let mut pad = pad;
    let mut w = width.max(1);
    while w > 1 {
        let next: Vec<Hash32> = cur
            .chunks(2)
            .map(|pair| hash_pair(&pair[0], pair.get(1).unwrap_or(&pad)))
            .collect();
        pad = hash_pair(&pad, &pad);
        cur = next;
        w /= 2;
    }
    cur.first().copied().unwrap_or(pad)
}

/// The hashes of the 16 KiB blocks of `data` (the last block may be shorter).
pub fn block_hashes(data: &[u8]) -> Vec<Hash32> {
    data.chunks(BLOCK_SIZE as usize).map(sha256).collect()
}

/// The hash of one piece of a file: `data` is the piece's bytes inside the file (the last
/// piece of a file is shorter). A file that fits in one piece has no piece layer; its
/// `pieces root` covers `next_power_of_two(blocks)` leaves, so `whole_file` must be set for
/// it. Every other piece is the root of a subtree of `blocks_per_piece` leaves.
pub fn piece_hash(data: &[u8], piece_length: u32, whole_file: bool) -> Hash32 {
    piece_hash_from_leaves(&block_hashes(data), piece_length, whole_file)
}

/// [`piece_hash`] from the hashes of the piece's 16 KiB blocks.
pub fn piece_hash_from_leaves(leaves: &[Hash32], piece_length: u32, whole_file: bool) -> Hash32 {
    let width = if whole_file {
        leaves.len().max(1).next_power_of_two()
    } else {
        (blocks_per_piece(piece_length) as usize).max(leaves.len().next_power_of_two())
    };
    root_of_layer(leaves, width, [0u8; 32])
}

/// The `pieces root` of a file from its piece layer (two pieces or more).
pub fn root_from_piece_layer(layer: &[Hash32], piece_length: u32) -> Hash32 {
    let pad = pad_hash(blocks_per_piece(piece_length) as usize);
    root_of_layer(layer, layer.len().max(1).next_power_of_two(), pad)
}

/// Splits a `piece layers` value into hashes. None when the length is not a multiple of 32.
pub fn split_hashes(bytes: &[u8]) -> Option<Vec<Hash32>> {
    if !bytes.len().is_multiple_of(32) {
        return None;
    }
    Some(bytes.as_chunks::<32>().0.to_vec())
}

/// A file's tree from its piece layer up: what a seeder needs to answer BEP 52 hash requests.
#[derive(Debug, Clone)]
pub struct PieceTree {
    piece_level: u32,
    /// `layers[0]` is the piece layer filled up to a power of two with pad hashes; the last
    /// layer holds the root alone.
    layers: Vec<Vec<Hash32>>,
}

impl PieceTree {
    pub fn new(piece_layer: &[Hash32], piece_length: u32) -> Self {
        let width = piece_layer.len().max(1).next_power_of_two();
        let mut pad = pad_hash(blocks_per_piece(piece_length) as usize);
        let mut layer = piece_layer.to_vec();
        layer.resize(width, pad);
        let mut layers = vec![layer];
        while layers.last().unwrap().len() > 1 {
            let below = layers.last().unwrap();
            let next = below.chunks(2).map(|p| hash_pair(&p[0], &p[1])).collect();
            pad = hash_pair(&pad, &pad);
            layers.push(next);
        }
        Self {
            piece_level: piece_layer_level(piece_length),
            layers,
        }
    }

    pub fn root(&self) -> Hash32 {
        self.layers.last().unwrap()[0]
    }

    /// The answer to a BEP 52 `hash request`: `count` hashes of layer `base` (counted from the
    /// leaves) from `index` on, then one uncle hash per proof layer that the requested hashes
    /// don't imply (as libtorrent sends them). None when the request can't be served: layers
    /// below the piece layer (we don't keep block hashes) or a malformed request.
    pub fn get_hashes(
        &self,
        base: u32,
        index: u32,
        count: u32,
        proof_layers: u32,
    ) -> Option<Vec<Hash32>> {
        let l = base.checked_sub(self.piece_level)? as usize;
        let layer = self.layers.get(l)?;
        if count == 0 || !count.is_power_of_two() || !index.is_multiple_of(count) {
            return None;
        }
        let (index, count) = (index as usize, count as usize);
        let end = index.checked_add(count)?;
        if end > layer.len() {
            return None;
        }
        let height = self.layers.len() - 1 - l;
        // libtorrent's limit: proofs never go past the root.
        if height == 0 || proof_layers as usize >= height {
            return None;
        }
        let mut out = layer[index..end].to_vec();
        let implied = count.trailing_zeros() as usize;
        for i in implied..=(proof_layers as usize) {
            let level = l + i;
            if level + 1 >= self.layers.len() {
                break;
            }
            let node = index >> i;
            out.push(self.layers[level][node ^ 1]);
        }
        Some(out)
    }
}

/// Checks a BEP 52 `hashes` answer against the file's `root`. `width` is the number of nodes
/// in the requested layer (a power of two); `hashes` holds the `count` requested hashes and
/// then the uncles. Returns the requested hashes when they prove out.
pub fn verify_hashes<'a>(
    root: &Hash32,
    width: usize,
    index: u32,
    count: u32,
    hashes: &'a [Hash32],
) -> Option<&'a [Hash32]> {
    if count == 0 || !count.is_power_of_two() || !width.is_power_of_two() {
        return None;
    }
    let count_us = count as usize;
    if hashes.len() < count_us || (index as usize) + count_us > width {
        return None;
    }
    let (base, uncles) = hashes.split_at(count_us);
    let mut h = root_of_layer(base, count_us, [0u8; 32]);
    let mut node = (index as usize) >> count.trailing_zeros();
    let mut level_width = width >> count.trailing_zeros();
    for uncle in uncles {
        if level_width <= 1 {
            return None;
        }
        h = if node.is_multiple_of(2) {
            hash_pair(&h, uncle)
        } else {
            hash_pair(uncle, &h)
        };
        node /= 2;
        level_width /= 2;
    }
    (level_width == 1 && &h == root).then_some(base)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    }

    /// The reference definition: hash all blocks, pad leaves with zeros to a power of two,
    /// fold.
    fn naive_root(file: &[u8]) -> Hash32 {
        let leaves = block_hashes(file);
        root_of_layer(&leaves, leaves.len().next_power_of_two(), [0; 32])
    }

    #[test]
    fn piece_layer_root_matches_full_tree() {
        let piece_length = 4 * BLOCK_SIZE;
        for len in [
            1usize,
            100,
            16384,
            16385,
            65536,
            65537,
            3 * 65536 + 7,
            5 * 65536,
        ] {
            let file = data(len, 3);
            let root = naive_root(&file);
            let pieces: Vec<_> = file.chunks(piece_length as usize).collect();
            if pieces.len() == 1 {
                assert_eq!(piece_hash(pieces[0], piece_length, true), root, "len {len}");
                continue;
            }
            let layer: Vec<_> = pieces
                .iter()
                .map(|p| piece_hash(p, piece_length, false))
                .collect();
            assert_eq!(
                root_from_piece_layer(&layer, piece_length),
                root,
                "len {len}"
            );
            assert_eq!(PieceTree::new(&layer, piece_length).root(), root);
        }
    }

    #[test]
    fn corrupted_block_changes_piece_hash() {
        let piece_length = 4 * BLOCK_SIZE;
        let mut piece = data(piece_length as usize, 9);
        let good = piece_hash(&piece, piece_length, false);
        piece[3 * BLOCK_SIZE as usize + 5] ^= 1;
        assert_ne!(piece_hash(&piece, piece_length, false), good);
    }

    #[test]
    fn hash_request_round_trip() {
        let piece_length = 2 * BLOCK_SIZE;
        // 11 pieces: layer width 16, piece layer is layer 1.
        let layer: Vec<Hash32> = (0..11u8).map(|i| sha256(&[i])).collect();
        let tree = PieceTree::new(&layer, piece_length);
        let root = tree.root();
        let height = 4; // 16 -> 1
        // The whole layer in one request: no uncles.
        let all = tree.get_hashes(1, 0, 16, height - 1).unwrap();
        assert_eq!(all.len(), 16);
        assert_eq!(
            &verify_hashes(&root, 16, 0, 16, &all).unwrap()[..11],
            &layer[..]
        );
        // Chunks of 4 with proofs up to the root: 2 uncles each.
        for index in [0u32, 4, 8, 12] {
            let got = tree.get_hashes(1, index, 4, height - 1).unwrap();
            assert_eq!(got.len(), 4 + 2);
            let base = verify_hashes(&root, 16, index, 4, &got).unwrap();
            assert_eq!(base.len(), 4);
            let mut bad = got.clone();
            bad[5][0] ^= 1;
            assert!(verify_hashes(&root, 16, index, 4, &bad).is_none());
        }
        // Block layer: not kept.
        assert!(tree.get_hashes(0, 0, 2, 0).is_none());
        // Misaligned.
        assert!(tree.get_hashes(1, 2, 4, 0).is_none());
    }
}
