use std::{collections::HashSet, sync::Arc, time::Instant};

use size_format::SizeFormatterBinary as SF;
use tracing::{trace, warn};

use crate::{
    chunk_tracker::{ChunkTracker, HaveNeededSelected},
    storage::TorrentStorage,
    type_aliases::FileStorage,
};

use super::{ManagedTorrentShared, TorrentMetadata, streaming::TorrentStreams};

pub struct TorrentStatePaused {
    pub(crate) shared: Arc<ManagedTorrentShared>,
    pub(crate) metadata: Arc<TorrentMetadata>,
    pub(crate) files: FileStorage,
    pub(crate) chunk_tracker: ChunkTracker,
    pub(crate) streams: Arc<TorrentStreams>,
}

/// Gives the chosen files their length on disk. One that cannot get it is only logged: the
/// first piece written to it fails with the reason.
pub(crate) fn size_chosen_files(
    shared: &ManagedTorrentShared,
    metadata: &TorrentMetadata,
    files: &dyn TorrentStorage,
    chosen: impl Iterator<Item = usize>,
) {
    for idx in chosen {
        let Some(fi) = metadata.file_infos.get(idx) else {
            continue;
        };
        if fi.attrs.padding {
            continue;
        }
        let now = Instant::now();
        if let Err(err) = files.ensure_file_length(idx, fi.len) {
            warn!(
                id=?shared.id, info_hash = ?shared.info_hash,
                "Error setting length for file {:?} to {}: {:#?}",
                fi.relative_filename, fi.len, err
            );
        } else {
            trace!(
                "Set length for file {:?} to {} in {:?}",
                fi.relative_filename,
                SF::new(fi.len),
                now.elapsed()
            );
        }
    }
}

impl TorrentStatePaused {
    /// `added` are the files that were not chosen before: they get their length now, as the
    /// ones chosen from the start did after the check.
    pub(crate) fn update_only_files(
        &mut self,
        only_files: &HashSet<usize>,
        added: &[usize],
    ) -> anyhow::Result<()> {
        self.chunk_tracker
            .update_only_files(&self.metadata.file_infos, only_files)?;
        if !added.is_empty() {
            size_chosen_files(&self.shared, &self.metadata, &*self.files, added.iter().copied());
            // Closes what that opened: nothing is written while the torrent is paused.
            self.files = self.files.take()?;
        }
        Ok(())
    }

    pub(crate) fn hns(&self) -> &HaveNeededSelected {
        self.chunk_tracker.get_hns()
    }
}
