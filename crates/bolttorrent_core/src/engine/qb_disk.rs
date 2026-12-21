//! qBittorrent 5.3 parity for how a download fetches and stores its data (Intake only):
//! sequential download and first-and-last-pieces-first per torrent; preallocation, the folder
//! for incomplete downloads and the `.!qB` ending as engine settings; renaming files and
//! folders inside a torrent. The file side lives in `crate::disk`.

use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, ensure};
use librqbit::{Session, TorrentStatsState, file_info::PieceOrder};

use super::{Engine, Shared, path_key, read_seed_metainfo, torrent_handle};
use crate::{
    disk::{self, DiskLayout},
    preflight::Metainfo,
    store::{Kind, Seed},
};

pub(super) fn piece_order(seed: &Seed) -> PieceOrder {
    PieceOrder {
        sequential: seed.kind == Kind::Intake && seed.sequential,
        first_last: seed.kind == Kind::Intake && seed.first_last_pieces,
    }
}

impl Engine {
    /// Downloads the pieces in the torrent's order (qBittorrent's "Download in sequential
    /// order"). Pieces a player waits for still come first. Intake only; applies at once.
    pub fn set_sequential(
        &self,
        hash: &str,
        on: bool,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        self.on_rt(async move { sh.set_piece_order(&hash, Some(on), None).await })
    }

    /// Fetches the first and last pieces of each file before the others (qBittorrent's
    /// "Download first and last pieces first"). Intake only; applies at once.
    pub fn set_first_last_pieces(
        &self,
        hash: &str,
        on: bool,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        self.on_rt(async move { sh.set_piece_order(&hash, None, Some(on)).await })
    }

    /// Renames a file of a download, or a folder (every file under it), on disk and in the
    /// list: `from` is the path inside the torrent as `files()` gives it, `new_name` the new
    /// last part. Kept across restarts, rechecks and moves. Never for Air.
    pub fn rename_path(
        &self,
        hash: &str,
        from: Vec<String>,
        new_name: String,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let hash = hash.to_owned();
        self.on_rt(async move { sh.rename_path(&hash, from, new_name).await })
    }

    /// Intake's disk options (qBittorrent: Options → Downloads): preallocate wanted files,
    /// keep new downloads in `incomplete_folder` until finished, name unfinished files
    /// `<name>.!qB`. The folder applies to downloads added from now on; the ending at once.
    pub fn set_disk_options(
        &self,
        preallocate: bool,
        incomplete_folder: Option<PathBuf>,
        incomplete_ext: bool,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        let incomplete_folder = incomplete_folder.filter(|p| !p.as_os_str().is_empty());
        let checked = match &incomplete_folder {
            Some(folder) => std::path::absolute(folder)
                .with_context(|| format!("{} is not a valid folder path", folder.display()))
                .map(Some),
            None => Ok(None),
        };
        let sh = self.shared.clone();
        let update = checked.map(|folder| {
            self.update_settings(move |s| {
                s.preallocate = preallocate;
                s.incomplete_folder = folder;
                s.incomplete_ext = incomplete_ext;
                Ok(())
            })
        });
        async move {
            update?.await?;
            for layout in sh.layouts.lock().values() {
                layout.set_incomplete_ext(incomplete_ext);
            }
            Ok(())
        }
    }
}

/// Whether a new download starts in the folder for incomplete downloads. Not when the hash
/// check is skipped (qBittorrent: a torrent added as finished uses its save path), nor when
/// the chosen folder already holds some of its files (adding existing data): those are
/// checked and seeded where they are, and no move on completion would meet them there.
pub(super) fn starts_incomplete(
    skip_check: bool,
    layout: crate::adding::ContentLayout,
    meta: &Metainfo,
    folder: &Path,
) -> bool {
    if skip_check {
        return false;
    }
    let content = crate::adding::content_folder(layout, meta, folder);
    !meta.paths().any(|(rel, _)| {
        disk::both_names(&content.join(rel))
            .iter()
            .any(|p| std::fs::symlink_metadata(p).is_ok())
    })
}

impl Shared {
    /// For a new download while a folder for incomplete downloads is set: puts that folder in
    /// `folder` and returns the chosen one, where it moves when finished.
    pub(super) fn incomplete_target(&self, folder: &mut PathBuf) -> Option<PathBuf> {
        let incomplete = self.store.lock().settings.incomplete_folder.clone()?;
        if path_key(&incomplete).ok()? == path_key(folder).ok()? {
            return None;
        }
        Some(std::mem::replace(folder, incomplete))
    }

    /// The layout a download's storage opens its files with, kept for renames and `.!qB`.
    pub(super) fn disk_layout(&self, seed: &Seed, meta: &Metainfo) -> Arc<DiskLayout> {
        let (preallocate, ext) = {
            let store = self.store.lock();
            (store.settings.preallocate, store.settings.incomplete_ext)
        };
        let layout = DiskLayout::new(&seed.folder, meta, preallocate, ext);
        self.layouts
            .lock()
            .insert(seed.info_hash.clone(), layout.clone());
        layout
    }

    /// Gives every file of the open downloads its name for now, `.!qB` while unfinished, and
    /// closes the complete ones for writing.
    pub(super) fn sync_disk_names(&self, session: Option<&Arc<Session>>) {
        let Some(session) = session else { return };
        let layouts: Vec<(String, Arc<DiskLayout>)> = self
            .layouts
            .lock()
            .iter()
            .map(|(h, l)| (h.clone(), l.clone()))
            .collect();
        for (hash, layout) in layouts {
            let Some(handle) = torrent_handle(Some(session), &hash) else {
                continue;
            };
            let stats = handle.stats();
            if !matches!(
                stats.state,
                TorrentStatsState::Live | TorrentStatsState::Paused
            ) {
                continue;
            }
            for problem in layout.sync_names(&stats.file_progress) {
                tracing::debug!("{problem}");
            }
            let complete = layout.to_settle(&stats.file_progress);
            if !complete.is_empty() {
                // Waits for the disk, so not here with `op_lock` held.
                tokio::task::spawn_blocking(move || layout.settle(&complete));
            }
        }
    }

    async fn set_piece_order(
        &self,
        hash: &str,
        sequential: Option<bool>,
        first_last: Option<bool>,
    ) -> anyhow::Result<()> {
        let _guard = self.op_lock.lock().await;
        ensure!(
            self.seed(hash)?.kind == Kind::Intake,
            "Air only seeds, it has no pieces to download"
        );
        let seed = self.edit_seed(hash, |s| {
            if let Some(on) = sequential {
                s.sequential = on;
            }
            if let Some(on) = first_last {
                s.first_last_pieces = on;
            }
            Ok(())
        })?;
        if let Some(handle) = torrent_handle(self.session(Kind::Intake).as_ref(), hash) {
            handle.set_piece_order(piece_order(&seed));
        }
        self.publish();
        Ok(())
    }

    async fn rename_path(
        &self,
        hash: &str,
        from: Vec<String>,
        new_name: String,
    ) -> anyhow::Result<()> {
        let _guard = self.op_lock.lock().await;
        let seed = self.seed(hash)?;
        ensure!(
            seed.kind == Kind::Intake,
            "Files seeded in Air are never renamed. Air seeds your originals as they are"
        );
        self.ensure_not_moving(hash)?;
        let meta = match self.metainfo(hash) {
            Ok(meta) => meta,
            Err(_) => Arc::new(read_seed_metainfo(&seed)?.1),
        };
        let moved = disk::plan_rename(&meta, &from, &new_name)?;
        if moved.is_empty() {
            return Ok(());
        }
        let mut renamed = (*meta).clone();
        let mut changes = Vec::new();
        for (index, path) in &moved {
            let file = renamed
                .files
                .iter_mut()
                .find(|f| f.index == *index)
                .context("No such file in the torrent")?;
            let old: PathBuf = file.path.iter().collect();
            file.path = path.clone();
            changes.push((*index, old, path.iter().collect::<PathBuf>()));
        }

        // The new names must not be Air's files, nor any file already there.
        self.check_download_paths(&seed.folder, &meta)?;
        self.check_download_paths(&seed.folder, &renamed)?;
        for (_, old, new) in &changes {
            for (from, to) in disk::both_names(&seed.folder.join(old))
                .into_iter()
                .zip(disk::both_names(&seed.folder.join(new)))
            {
                let to_key = path_key(&to)?;
                ensure!(
                    to_key == path_key(&from)? || !to.try_exists()?,
                    "{} already exists. Choose a different name",
                    to.display()
                );
            }
        }

        let layout = self.layouts.lock().get(hash).cloned();
        let folder = seed.folder.clone();
        let rename_one = |index: usize, from: &Path, to: &Path| -> anyhow::Result<()> {
            match &layout {
                Some(layout) => layout.rename(index, to).map(|_| ()),
                None => {
                    // Not open in the session: whichever name it has on disk.
                    for (from, to) in disk::both_names(&folder.join(from))
                        .into_iter()
                        .zip(disk::both_names(&folder.join(to)))
                    {
                        if std::fs::symlink_metadata(&from).is_ok() {
                            disk::rename_file(&from, &to)?;
                        }
                    }
                    Ok(())
                }
            }
        };
        let news: Vec<PathBuf> = changes.iter().map(|c| c.2.clone()).collect();
        let olds: Vec<PathBuf> = changes.iter().map(|c| c.1.clone()).collect();
        let undo = |done: &[&(usize, PathBuf, PathBuf)]| {
            for (index, old, new) in done.iter().rev() {
                if let Err(back) = rename_one(*index, new, old) {
                    tracing::warn!("Could not rename {} back: {back:#}", new.display());
                }
            }
            disk::remove_empty_parents(&folder, &news);
        };
        let mut done: Vec<&(usize, PathBuf, PathBuf)> = Vec::new();
        for change in &changes {
            let (index, old, new) = change;
            if let Err(e) = rename_one(*index, old, new) {
                undo(&done);
                return Err(e);
            }
            done.push(change);
        }
        disk::remove_empty_parents(&folder, &olds);

        // Kept in seeds.json against the .torrent's own names.
        let original = std::fs::read(&seed.torrent_file)
            .ok()
            .and_then(|bytes| Metainfo::parse(&bytes).ok());
        let saved = self.edit_seed(hash, |s| {
            for (index, path) in &moved {
                let own = original.as_ref().and_then(|m| {
                    m.files
                        .iter()
                        .find(|f| f.index == *index)
                        .map(|f| f.path.clone())
                });
                if own.as_ref() == Some(path) {
                    s.renames.remove(index);
                } else {
                    s.renames.insert(*index, path.clone());
                }
            }
            Ok(())
        });
        if let Err(e) = saved {
            // The list keeps the old names, so the files get them back.
            undo(&done);
            return Err(e);
        }
        self.metadata
            .lock()
            .insert(hash.to_owned(), Arc::new(renamed));
        tracing::info!(
            "Renamed {} in \"{}\" to {new_name}",
            from.join("\\"),
            seed.shown_name()
        );
        self.publish();
        Ok(())
    }
}
