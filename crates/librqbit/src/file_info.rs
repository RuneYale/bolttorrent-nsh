use std::path::PathBuf;

use librqbit_core::torrent_metainfo::FileDetailsAttrs;

#[derive(Debug, Clone)]
pub struct FileInfo {
    pub relative_filename: PathBuf,
    pub offset_in_torrent: u64,
    pub piece_range: std::ops::Range<u32>,
    pub attrs: FileDetailsAttrs,
    pub len: u64,
}

// Iterate file pieces in the following order: first, last, everything else from start to end.
fn iter_piece_priorities(range: std::ops::Range<usize>) -> impl Iterator<Item = usize> {
    // First and last of each file first, then the rest of pieces in that file.
    let r = range;
    use std::iter::once;

    let first = once(r.start);
    let last = once(r.start + r.len().overflowing_sub(1).0); // it's ok if it repeats, doesn't matter
    let mid = r.clone().skip(1).take(r.len().overflowing_sub(2).0);

    // The take(r.len()) is to not yield start/end pieces in case of 0 and 1 lengths.
    first.chain(last).chain(mid).take(r.len())
}

impl FileInfo {
    pub fn piece_range_usize(&self) -> std::ops::Range<usize> {
        self.piece_range.start as usize..self.piece_range.end as usize
    }

    pub fn iter_piece_priorities(&self) -> impl Iterator<Item = usize> {
        iter_piece_priorities(self.piece_range_usize())
    }

    /// The pieces at both ends of the file, as qBittorrent's "first and last pieces first"
    /// picks them: 1 % of the file's pieces at each end, at least one.
    pub fn edge_pieces(&self) -> impl Iterator<Item = usize> {
        edge_pieces(self.piece_range_usize())
    }
}

/// The files (padding left out) that hold any of `pieces`, by index. Files lie in the torrent
/// one after another, so their first pieces never go down: the files of a piece are found by a
/// binary search, not by a walk over every file.
pub(crate) fn files_of_pieces(
    file_infos: &[FileInfo],
    pieces: impl IntoIterator<Item = u32>,
) -> Vec<usize> {
    let mut pieces: Vec<u32> = pieces.into_iter().collect();
    pieces.sort_unstable();
    pieces.dedup();
    let mut out = Vec::new();
    for piece in pieces {
        // The files that start at or before the piece; those that hold it are at the end.
        let starting = file_infos.partition_point(|fi| fi.piece_range.start <= piece);
        for (i, fi) in file_infos[..starting].iter().enumerate().rev() {
            if fi.piece_range.contains(&piece) {
                if !fi.attrs.padding {
                    out.push(i);
                }
            } else if !fi.piece_range.is_empty() {
                // A file that ends before the piece: every earlier one does too.
                break;
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn edge_pieces(range: std::ops::Range<usize>) -> impl Iterator<Item = usize> {
    let n = range.len();
    let k = n.div_ceil(100).max(1).min(n);
    let head = range.start..range.start + k;
    let tail = (range.end - k).max(head.end)..range.end;
    head.chain(tail)
}

/// How a download picks the pieces it needs (pieces a stream waits for always come first).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PieceOrder {
    /// Strictly in the torrent's order: files by their index (high-priority files first),
    /// each file from its first piece to its last.
    pub sequential: bool,
    /// The first and last pieces of every wanted file before all the others.
    pub first_last: bool,
}

impl PieceOrder {
    pub(crate) fn to_bits(self) -> u8 {
        u8::from(self.sequential) | (u8::from(self.first_last) << 1)
    }

    pub(crate) fn from_bits(bits: u8) -> Self {
        Self {
            sequential: bits & 1 != 0,
            first_last: bits & 2 != 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::iter_piece_priorities;

    #[test]
    fn test_iter_piece_priorities() {
        let it = |r: std::ops::Range<usize>| -> Vec<usize> { iter_piece_priorities(r).collect() };
        assert_eq!(it(0..0), Vec::<usize>::new());

        assert_eq!(it(0..1), vec![0]);
        assert_eq!(it(0..2), vec![0, 1]);
        assert_eq!(it(0..3), vec![0, 2, 1]);
        assert_eq!(it(0..4), vec![0, 3, 1, 2]);
    }

    /// The binary search finds the same files as a walk over all of them, with empty files,
    /// padding and files that share pieces.
    #[test]
    fn test_files_of_pieces() {
        use super::{FileInfo, files_of_pieces};
        let piece = 100u64;
        // (length, padding)
        let layout = [
            (250, false),
            (0, false),
            (50, true),
            (1, false),
            (0, false),
            (499, false),
            (100, false),
            (0, false),
            (33, false),
        ];
        let mut offset = 0u64;
        let files: Vec<FileInfo> = layout
            .iter()
            .enumerate()
            .map(|(i, &(len, padding))| {
                let start = u32::try_from(offset / piece).unwrap();
                let end = if len == 0 {
                    start
                } else {
                    u32::try_from((offset + len).div_ceil(piece)).unwrap()
                };
                let fi = FileInfo {
                    relative_filename: i.to_string().into(),
                    offset_in_torrent: offset,
                    piece_range: start..end,
                    attrs: librqbit_core::torrent_metainfo::FileDetailsAttrs {
                        padding,
                        ..Default::default()
                    },
                    len,
                };
                offset += len;
                fi
            })
            .collect();
        let total = u32::try_from(offset.div_ceil(piece)).unwrap();
        let naive = |pieces: &[u32]| -> Vec<usize> {
            (0..files.len())
                .filter(|&i| {
                    !files[i].attrs.padding
                        && pieces.iter().any(|p| files[i].piece_range.contains(p))
                })
                .collect()
        };
        for p in 0..total {
            assert_eq!(files_of_pieces(&files, [p]), naive(&[p]), "piece {p}");
        }
        assert_eq!(
            files_of_pieces(&files, [9, 2, 2, 0]),
            naive(&[0, 2, 9]),
            "several pieces, unsorted, repeated"
        );
        assert!(files_of_pieces(&files, []).is_empty());
    }

    #[test]
    fn test_edge_pieces() {
        let it = |r: std::ops::Range<usize>| -> Vec<usize> { super::edge_pieces(r).collect() };
        assert_eq!(it(0..0), Vec::<usize>::new());
        assert_eq!(it(5..6), vec![5]);
        assert_eq!(it(0..2), vec![0, 1]);
        assert_eq!(it(0..10), vec![0, 9]);
        assert_eq!(it(0..250), vec![0, 1, 2, 247, 248, 249]);
    }
}
