//! Read-only storage for seed-only clients.
//!
//! The stock filesystem storage creates directories, creates missing files, grows or
//! shrinks files to the length from the torrent and writes downloaded pieces over the
//! data. For a user who seeds their own release that is dangerous: a wrong folder or a
//! damaged file would be "repaired" with data from strangers, or files would be created
//! and truncated in the original folder. This storage only ever opens files for reading.

use std::{
    any::TypeId,
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, bail};

use crate::{
    storage::{
        BoxStorageFactory, StorageFactory, StorageFactoryExt, TorrentStorage,
        filesystem::FilesystemStorageFactory,
    },
    torrent_state::{ManagedTorrentShared, TorrentMetadata},
};

#[derive(Default, Clone, Copy)]
pub struct ReadOnlyStorageFactory {}

impl StorageFactory for ReadOnlyStorageFactory {
    type Storage = ReadOnlyStorage;

    fn create(
        &self,
        shared: &ManagedTorrentShared,
        _metadata: &TorrentMetadata,
    ) -> anyhow::Result<ReadOnlyStorage> {
        Ok(ReadOnlyStorage {
            output_folder: shared.options.output_folder.clone(),
            files: Vec::new(),
        })
    }

    // Session persistence only accepts the filesystem storage. This one stores the same
    // data in the same place, so it identifies as one to keep persistence (and so
    // fast resume) working.
    fn is_type_id(&self, type_id: TypeId) -> bool {
        type_id == TypeId::of::<Self>() || type_id == TypeId::of::<FilesystemStorageFactory>()
    }

    fn clone_box(&self) -> BoxStorageFactory {
        self.boxed()
    }
}

struct Entry {
    path: PathBuf,
    file: Option<File>,
}

pub struct ReadOnlyStorage {
    output_folder: PathBuf,
    files: Vec<Arc<Entry>>,
}

#[cfg(windows)]
fn read_exact_at(f: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_read(buf, offset)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
        offset += n as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn read_exact_at(f: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    f.read_exact_at(buf, offset)
}

impl TorrentStorage for ReadOnlyStorage {
    fn init(
        &mut self,
        _shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<()> {
        self.files = metadata
            .file_infos
            .iter()
            .map(|fi| {
                let path = self.output_folder.join(&fi.relative_filename);
                // A missing or unreadable file is not an error here: the pieces that need
                // it just fail the check, and the torrent reports that files do not match.
                let file = if fi.attrs.padding {
                    None
                } else {
                    File::open(&path).ok()
                };
                Arc::new(Entry { path, file })
            })
            .collect();
        Ok(())
    }

    fn pread_exact(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        let entry = self.files.get(file_id).context("no such file")?;
        let file = entry
            .file
            .as_ref()
            .with_context(|| format!("file {:?} is missing or unreadable", entry.path))?;
        read_exact_at(file, buf, offset)
            .with_context(|| format!("error reading {:?} at {offset}", entry.path))
    }

    fn pwrite_all(&self, _file_id: usize, _offset: u64, _buf: &[u8]) -> anyhow::Result<()> {
        bail!("read-only storage: writing is not allowed")
    }

    fn remove_file(&self, _file_id: usize, _filename: &Path) -> anyhow::Result<()> {
        bail!("read-only storage: files are never removed")
    }

    fn remove_directory_if_empty(&self, _path: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    fn ensure_file_length(&self, _file_id: usize, _length: u64) -> anyhow::Result<()> {
        // Never grow or truncate the user's files.
        Ok(())
    }

    fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
        Ok(Box::new(Self {
            output_folder: self.output_folder.clone(),
            files: self.files.clone(),
        }))
    }
}
