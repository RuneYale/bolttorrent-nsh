use std::{
    marker::PhantomData,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use anyhow::{Context, bail};
use buffers::{ByteBuf, ByteBufOwned};
use librqbit_core::{
    lengths::{ChunkInfo, ValidPieceIndex},
    merkle,
    torrent_metainfo::ValidatedTorrentMetaV1Info,
};
use peer_binary_protocol::{DoubleBufHelper, Piece};
use sha1w::{ISha1, Sha1};
use tracing::{debug, trace, warn};

use crate::{
    file_info::FileInfo,
    storage::TorrentStorage,
    type_aliases::{BF, FileInfos, PeerHandle},
};

pub fn update_hash_from_file<Sha1: ISha1>(
    file_id: usize,
    file_info: &FileInfo,
    mut pos: u64,
    files: &dyn TorrentStorage,
    hash: &mut Sha1,
    buf: &mut [u8],
    mut bytes_to_read: usize,
) -> anyhow::Result<()> {
    let mut read = 0;
    while bytes_to_read > 0 {
        let chunk = std::cmp::min(buf.len(), bytes_to_read);
        if file_info.attrs.padding {
            buf[..chunk].fill(0);
        } else {
            files
                .pread_exact(file_id, pos, &mut buf[..chunk])
                .with_context(|| {
                    format!("failed reading chunk of size {chunk}, read so far {read}")
                })?;
        }
        bytes_to_read -= chunk;
        read += chunk;
        pos += chunk as u64;
        hash.update(&buf[..chunk]);
    }
    Ok(())
}

pub(crate) struct FileOps<'a> {
    torrent: &'a ValidatedTorrentMetaV1Info<ByteBufOwned>,
    files: &'a dyn TorrentStorage,
    file_infos: &'a FileInfos,
    phantom_data: PhantomData<Sha1>,
}

impl<'a> FileOps<'a> {
    pub fn new(
        torrent: &'a ValidatedTorrentMetaV1Info<ByteBufOwned>,
        files: &'a dyn TorrentStorage,
        file_infos: &'a FileInfos,
    ) -> Self {
        Self {
            torrent,
            files,
            file_infos,
            phantom_data: PhantomData,
        }
    }

    // Returns the bitvector with pieces we have.
    pub fn initial_check(
        &self,
        progress: &AtomicU64,
        pause_requested: &AtomicBool,
    ) -> anyhow::Result<BF> {
        if !self.torrent.has_v1_hashes() {
            return self.initial_check_v2(progress, pause_requested);
        }
        let mut have_pieces =
            BF::from_boxed_slice(vec![0u8; self.torrent.lengths().piece_bitfield_bytes()].into());
        let mut piece_files = Vec::<usize>::new();

        #[derive(Debug)]
        struct CurrentFile<'a> {
            index: usize,
            fi: &'a FileInfo,
            processed_bytes: u64,
            is_broken: bool,
        }
        impl CurrentFile<'_> {
            fn remaining(&self) -> u64 {
                self.fi.len - self.processed_bytes
            }
            fn mark_processed_bytes(&mut self, bytes: u64) {
                self.processed_bytes += bytes
            }
        }
        let mut file_iterator = self
            .file_infos
            .iter()
            .enumerate()
            .map(|(idx, fi)| CurrentFile {
                index: idx,
                fi,
                processed_bytes: 0,
                is_broken: false,
            });

        let mut current_file = file_iterator.next().context("empty input file list")?;

        let mut read_buffer = vec![0u8; 65536];

        for piece_info in self.torrent.lengths().iter_piece_infos() {
            if pause_requested.load(Ordering::Relaxed) {
                bail!("initial check paused");
            }

            piece_files.clear();
            let mut computed_hash = Sha1::new();
            let mut piece_remaining = piece_info.len as usize;
            let mut some_files_broken = false;
            progress.fetch_add(piece_info.len as u64, Ordering::Relaxed);

            while piece_remaining > 0 {
                let mut to_read_in_file: usize =
                    std::cmp::min(current_file.remaining(), piece_remaining as u64).try_into()?;

                // Keep changing the current file to next until we find a file that has greater than 0 length.
                while to_read_in_file == 0 {
                    current_file = file_iterator.next().context("broken torrent metadata")?;

                    to_read_in_file =
                        std::cmp::min(current_file.remaining(), piece_remaining as u64)
                            .try_into()?;
                }

                piece_files.push(current_file.index);

                let pos = current_file.processed_bytes;
                piece_remaining -= to_read_in_file;
                current_file.mark_processed_bytes(to_read_in_file as u64);

                if current_file.is_broken {
                    // no need to read.
                    continue;
                }

                if let Err(err) = update_hash_from_file(
                    current_file.index,
                    current_file.fi,
                    pos,
                    self.files,
                    &mut computed_hash,
                    &mut read_buffer,
                    to_read_in_file,
                ) {
                    debug!(
                        "error reading from file {} ({:?}) at {}: {:#}",
                        current_file.index, current_file.fi.relative_filename, pos, &err
                    );
                    current_file.is_broken = true;
                    some_files_broken = true;
                }
            }

            if some_files_broken {
                trace!(
                    "piece {} had errors, marking as needed",
                    piece_info.piece_index
                );
                continue;
            }

            if self
                .torrent
                .info()
                .compare_hash(piece_info.piece_index.get(), computed_hash.finish())
                .context("bug: either torrent info broken or we have a bug - piece index invalid")?
            {
                have_pieces.set(piece_info.piece_index.get() as usize, true);
            }
        }

        Ok(have_pieces)
    }

    /// BEP 52: the piece checked against its v2 (merkle) hash. None when the torrent is v1 or
    /// the hash is not known (a piece layer not fetched yet).
    pub fn check_piece_v2(&self, piece_index: ValidPieceIndex) -> anyhow::Result<Option<bool>> {
        Ok(self
            .read_piece_v2(piece_index, &mut |_| {})?
            .map(|(matches, _)| matches))
    }

    /// Reads the piece's bytes in its v2 file and checks them against its v2 hash; every
    /// block read also goes to `also`. The match and the bytes read, or None when the torrent
    /// is v1 or the hash is not known.
    fn read_piece_v2(
        &self,
        piece_index: ValidPieceIndex,
        also: &mut dyn FnMut(&[u8]),
    ) -> anyhow::Result<Option<(bool, u64)>> {
        let Some(v2) = self.torrent.v2() else {
            return Ok(None);
        };
        let Some(f) = v2.file_for_piece(piece_index.get()) else {
            return Ok(None);
        };
        let Some(expected) = f.piece_hash(piece_index.get()) else {
            return Ok(None);
        };
        let fi = self
            .file_infos
            .get(f.file_index)
            .context("bug: v2 file index out of range")?;
        let in_file = self.torrent.lengths().piece_offset(piece_index) - fi.offset_in_torrent;
        let total = (f.length - in_file).min(v2.piece_length as u64);
        let mut left = total;
        let mut pos = in_file;
        let mut buf = [0u8; merkle::BLOCK_SIZE as usize];
        let mut leaves = Vec::with_capacity(merkle::blocks_per_piece(v2.piece_length) as usize);
        while left > 0 {
            #[allow(clippy::cast_possible_truncation)]
            let n = left.min(merkle::BLOCK_SIZE as u64) as usize;
            self.files
                .pread_exact(f.file_index, pos, &mut buf[..n])
                .with_context(|| {
                    format!(
                        "error reading {n} bytes at {pos}, file_id: {} (\"{:?}\")",
                        f.file_index, fi.relative_filename
                    )
                })?;
            leaves.push(merkle::sha256(&buf[..n]));
            also(&buf[..n]);
            pos += n as u64;
            left -= n as u64;
        }
        let got = merkle::piece_hash_from_leaves(&leaves, v2.piece_length, f.single_piece());
        if got != expected {
            warn!("the piece={} v2 hash does not match", piece_index);
        }
        Ok(Some((got == expected, total)))
    }

    /// A hybrid piece checked against both hashes from one read: its v1 bytes are its v2
    /// file's bytes then padding (hybrid files start at piece boundaries). None when that
    /// does not hold or the v2 hash is not known; the caller checks the v1 hash alone then.
    fn check_piece_hybrid(&self, piece_index: ValidPieceIndex) -> anyhow::Result<Option<bool>> {
        let Some(v2) = self.torrent.v2() else {
            return Ok(None);
        };
        let Some(f) = v2.file_for_piece(piece_index.get()) else {
            return Ok(None);
        };
        let v1_len = self.torrent.lengths().piece_length(piece_index) as u64;
        let piece_end = self.torrent.lengths().piece_offset(piece_index) + v1_len;
        // Past the file, only padding (or empty files) up to the piece's end.
        let tail_is_padding = self.file_infos[f.file_index + 1..]
            .iter()
            .take_while(|fi| fi.offset_in_torrent < piece_end)
            .all(|fi| fi.attrs.padding || fi.len == 0);
        if !tail_is_padding {
            return Ok(None);
        }
        let mut h = Sha1::new();
        let Some((v2_ok, read)) = self.read_piece_v2(piece_index, &mut |b| h.update(b))? else {
            return Ok(None);
        };
        if read > v1_len {
            return Ok(None);
        }
        let zeros = [0u8; 16384];
        let mut pad = v1_len - read;
        while pad > 0 {
            #[allow(clippy::cast_possible_truncation)]
            let n = pad.min(zeros.len() as u64) as usize;
            h.update(&zeros[..n]);
            pad -= n as u64;
        }
        let v1_ok = self
            .torrent
            .info()
            .compare_hash(piece_index.get(), h.finish())
            .context("compare_hash() did not find the piece")?;
        if !v1_ok {
            warn!("the piece={} hash does not match", piece_index);
        }
        Ok(Some(v2_ok && v1_ok))
    }
    /// The pieces of a torrent without v1 hashes, checked by their v2 hashes.
    fn initial_check_v2(
        &self,
        progress: &AtomicU64,
        pause_requested: &AtomicBool,
    ) -> anyhow::Result<BF> {
        let mut have_pieces =
            BF::from_boxed_slice(vec![0u8; self.torrent.lengths().piece_bitfield_bytes()].into());
        for piece_info in self.torrent.lengths().iter_piece_infos() {
            if pause_requested.load(Ordering::Relaxed) {
                bail!("initial check paused");
            }
            progress.fetch_add(piece_info.len as u64, Ordering::Relaxed);
            match self.check_piece_v2(piece_info.piece_index) {
                Ok(Some(true)) => have_pieces.set(piece_info.piece_index.get() as usize, true),
                Ok(_) => {}
                Err(e) => trace!("piece {} not readable: {e:#}", piece_info.piece_index),
            }
        }
        Ok(have_pieces)
    }

    pub fn check_piece(&self, piece_index: ValidPieceIndex) -> anyhow::Result<bool> {
        if cfg!(feature = "_disable_disk_write_net_benchmark") {
            return Ok(true);
        }
        // BEP 52: a hybrid piece must match both hashes where both are known (read once);
        // a v2 piece its merkle hash.
        if !self.torrent.has_v1_hashes() {
            return self
                .check_piece_v2(piece_index)?
                .with_context(|| format!("the v2 hash of piece {piece_index} is not known"));
        }
        if let Some(both) = self.check_piece_hybrid(piece_index)? {
            return Ok(both);
        }
        if self.check_piece_v2(piece_index)? == Some(false) {
            return Ok(false);
        }
        self.check_piece_v1(piece_index)
    }

    fn check_piece_v1(&self, piece_index: ValidPieceIndex) -> anyhow::Result<bool> {
        let mut h = Sha1::new();
        let piece_length = self.torrent.lengths().piece_length(piece_index);
        let mut absolute_offset = self.torrent.lengths().piece_offset(piece_index);
        let mut buf = vec![0u8; std::cmp::min(65536, piece_length as usize)];

        let mut piece_remaining_bytes = piece_length as usize;

        for (file_idx, fi) in self.file_infos.iter().enumerate() {
            let file_len = fi.len;
            if absolute_offset > file_len {
                absolute_offset -= file_len;
                continue;
            }
            let file_remaining_len = file_len - absolute_offset;

            let to_read_in_file: usize =
                std::cmp::min(file_remaining_len, piece_remaining_bytes as u64).try_into()?;
            trace!(
                "piece={}, file_idx={}, seeking to {}",
                piece_index, file_idx, absolute_offset,
            );
            update_hash_from_file(
                file_idx,
                fi,
                absolute_offset,
                self.files,
                &mut h,
                &mut buf,
                to_read_in_file,
            )
            .with_context(|| {
                format!(
                    "error reading {to_read_in_file} bytes, file_id: {file_idx} (\"{:?}\")",
                    fi.relative_filename
                )
            })?;

            piece_remaining_bytes -= to_read_in_file;

            if piece_remaining_bytes == 0 {
                break;
            }

            absolute_offset = 0;
        }

        match self
            .torrent
            .info()
            .compare_hash(piece_index.get(), h.finish())
        {
            Some(true) => {
                trace!("piece={} hash matches", piece_index);
                Ok(true)
            }
            Some(false) => {
                let piece_length = self.torrent.lengths().piece_length(piece_index);
                let absolute_offset = self.torrent.lengths().piece_offset(piece_index);
                warn!(
                    piece_length,
                    absolute_offset, "the piece={} hash does not match", piece_index
                );
                Ok(false)
            }
            None => {
                // this is probably a bug?
                warn!("compare_hash() did not find the piece");
                anyhow::bail!("compare_hash() did not find the piece");
            }
        }
    }

    pub fn read_chunk(
        &self,
        who_sent: PeerHandle,
        chunk_info: &ChunkInfo,
        result_buf: &mut [u8],
    ) -> anyhow::Result<()> {
        if result_buf.len() < chunk_info.size as usize {
            anyhow::bail!("read_chunk(): not enough capacity in the provided buffer")
        }
        let mut absolute_offset = self.torrent.lengths().chunk_absolute_offset(chunk_info);
        let mut buf = result_buf;

        for (file_idx, file_info) in self.file_infos.iter().enumerate() {
            let file_len = file_info.len;
            if absolute_offset > file_len {
                absolute_offset -= file_len;
                continue;
            }
            let file_remaining_len = file_len - absolute_offset;
            let to_read_in_file = std::cmp::min(file_remaining_len, buf.len() as u64).try_into()?;

            trace!(
                "piece={}, handle={}, file_idx={}, seeking to {}. To read chunk: {:?}",
                chunk_info.piece_index, who_sent, file_idx, absolute_offset, &chunk_info
            );
            if file_info.attrs.padding {
                buf[..to_read_in_file].fill(0);
            } else {
                self.files
                    .pread_exact(file_idx, absolute_offset, &mut buf[..to_read_in_file])
                    .with_context(|| {
                        format!("error reading {file_idx} bytes, file_id: {to_read_in_file}")
                    })?;
            }

            buf = &mut buf[to_read_in_file..];

            if buf.is_empty() {
                break;
            }

            absolute_offset = 0;
        }

        Ok(())
    }

    pub fn write_chunk(
        &self,
        who_sent: PeerHandle,
        data: &Piece<ByteBuf<'a>>,
        chunk_info: &ChunkInfo,
    ) -> anyhow::Result<()> {
        let mut absolute_offset = self.torrent.lengths().chunk_absolute_offset(chunk_info);
        let mut data = DoubleBufHelper::new(data.data().0, data.data().1);

        for (file_idx, file_info) in self.file_infos.iter().enumerate() {
            let file_len = file_info.len;
            if absolute_offset > file_len {
                absolute_offset -= file_len;
                continue;
            }

            let remaining_len = file_len - absolute_offset;
            let to_write = std::cmp::min(data.len() as u64, remaining_len).try_into()?;

            trace!(
                "piece={}, chunk={:?}, handle={}, begin={}, file={}, writing {} bytes at {}",
                chunk_info.piece_index,
                chunk_info,
                who_sent,
                chunk_info.offset,
                file_idx,
                to_write,
                absolute_offset
            );
            let slices = data.as_ioslices(to_write);
            debug_assert_eq!(slices[0].len() + slices[1].len(), to_write);
            if !file_info.attrs.padding {
                let written = self
                    .files
                    .pwrite_all_vectored(file_idx, absolute_offset, slices)
                    .with_context(|| {
                        format!(
                            "error writing to {:?}",
                            file_info.relative_filename
                        )
                    })?;
                debug_assert_eq!(written, to_write);
            }
            data.advance(to_write);
            if data.is_empty() {
                break;
            }

            absolute_offset = 0;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::Path,
        sync::atomic::{AtomicU64, Ordering},
    };

    use parking_lot::RwLock;

    use super::FileOps;
    use crate::{
        ManagedTorrentShared, TorrentFormat, TorrentMetadata, file_info::FileInfo,
        storage::TorrentStorage,
    };

    /// Files in memory that count the bytes read from them.
    struct MemFiles {
        files: RwLock<Vec<Vec<u8>>>,
        read: AtomicU64,
    }

    impl TorrentStorage for MemFiles {
        fn init(&mut self, _: &ManagedTorrentShared, _: &TorrentMetadata) -> anyhow::Result<()> {
            Ok(())
        }
        fn pread_exact(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
            let files = self.files.read();
            let o = usize::try_from(offset)?;
            buf.copy_from_slice(&files[file_id][o..o + buf.len()]);
            self.read.fetch_add(buf.len() as u64, Ordering::Relaxed);
            Ok(())
        }
        fn pwrite_all(&self, _: usize, _: u64, _: &[u8]) -> anyhow::Result<()> {
            unimplemented!()
        }
        fn remove_file(&self, _: usize, _: &Path) -> anyhow::Result<()> {
            Ok(())
        }
        fn remove_directory_if_empty(&self, _: &Path) -> anyhow::Result<()> {
            Ok(())
        }
        fn ensure_file_length(&self, _: usize, _: u64) -> anyhow::Result<()> {
            Ok(())
        }
        fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
            unimplemented!()
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hybrid_pieces_are_read_once_and_checked_against_both_hashes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("t");
        std::fs::create_dir_all(&root).unwrap();
        // Sizes that need pad files between them.
        let a: Vec<u8> = (0..3 * 16384 + 100u32).map(|i| (i * 7).to_le_bytes()[0]).collect();
        let b: Vec<u8> = (0..16384 + 5u32).map(|i| (i * 13).to_le_bytes()[0]).collect();
        std::fs::write(root.join("a.bin"), &a).unwrap();
        std::fs::write(root.join("b.bin"), &b).unwrap();
        let created = crate::create_torrent(
            &root,
            crate::CreateTorrentOptions {
                piece_length: Some(16384),
                format: TorrentFormat::Hybrid,
                ..Default::default()
            },
            &crate::spawn_utils::BlockingSpawner::new(1),
        )
        .await
        .unwrap();
        let meta = created.as_info();
        let mut info = meta.info.data.clone().validate().unwrap();
        info.attach_piece_layers(meta.piece_layers.as_ref()).unwrap();
        let file_infos: Vec<FileInfo> = info
            .iter_file_details_ext()
            .map(|fd| FileInfo {
                relative_filename: fd.details.filename.to_pathbuf(),
                offset_in_torrent: fd.offset,
                piece_range: fd.pieces,
                len: fd.details.len,
                attrs: fd.details.attrs(),
            })
            .collect();
        assert!(file_infos.iter().any(|f| f.attrs.padding), "the layout has pad files");
        let contents: Vec<Vec<u8>> = file_infos
            .iter()
            .map(|f| {
                if f.attrs.padding {
                    Vec::new()
                } else if f.relative_filename.ends_with("a.bin") {
                    a.clone()
                } else {
                    b.clone()
                }
            })
            .collect();
        let files = MemFiles {
            files: RwLock::new(contents),
            read: AtomicU64::new(0),
        };
        let ops = FileOps::new(&info, &files, &file_infos);
        let pieces = info.lengths().total_pieces();
        for p in 0..pieces {
            let p = info.lengths().validate_piece_index(p).unwrap();
            assert!(ops.check_piece(p).unwrap(), "piece {p}");
        }
        // Each byte of the files was read once.
        assert_eq!(
            files.read.load(Ordering::Relaxed),
            (a.len() + b.len()) as u64
        );
        // A changed byte fails the piece.
        let a_index = file_infos
            .iter()
            .position(|f| f.relative_filename.ends_with("a.bin"))
            .unwrap();
        files.files.write()[a_index][16384 + 3] ^= 1;
        let piece = |i| info.lengths().validate_piece_index(i).unwrap();
        assert!(!ops.check_piece(piece(1)).unwrap());
        assert!(ops.check_piece(piece(0)).unwrap());
    }
}
