//! Download relocation and the completion queue. The network lock is never held across a copy.
use super::*;
pub(super) mod journal;
use std::sync::atomic::AtomicU64;

use journal::{DriveAway, Journal, Stamp};

/// What the name of a file being copied to another drive begins with, until it is whole.
const COPY_PREFIX: &str = ".bolttorrent-";

/// How far a move is, in bytes; 0 of 0 while it waits for its turn.
#[derive(Debug, Default)]
pub(super) struct MoveShare {
    done: AtomicU64,
    total: AtomicU64,
}

impl MoveShare {
    pub fn fraction(&self) -> f32 {
        let done = self.done.load(Ordering::Relaxed);
        let total = self.total.load(Ordering::Relaxed).max(1);
        (done as f64 / total as f64).min(1.0) as f32
    }

    pub fn set(&self, done: u64, total: u64) {
        self.total.store(total, Ordering::Relaxed);
        self.done.store(done, Ordering::Relaxed);
    }
}

impl Shared {
    /// Moves a download's files to `target` (multi-file torrents keep their own folder
    /// inside it) and goes on from there with the saved pieces. Never for Air, never onto a
    /// file Air seeds or another download's, never over an existing file.
    pub(super) async fn move_storage(
        self: &Arc<Self>,
        hash: &str,
        target: PathBuf,
    ) -> anyhow::Result<()> {
        self.move_if_current(hash, target, None).await
    }

    async fn move_if_current(
        self: &Arc<Self>,
        hash: &str,
        target: PathBuf,
        pending: Option<&PendingMove>,
    ) -> anyhow::Result<()> {
        let _in_flight = self.moves_in_flight.read().await;
        ensure!(
            !target.as_os_str().is_empty(),
            "Choose a folder to move the files to"
        );
        let target = std::path::absolute(&target)
            .with_context(|| format!("{} is not a valid folder path", target.display()))?;
        let share = Arc::new(MoveShare::default());
        let (seed, meta, new_folder) = {
            let _guard = self.op_lock.lock().await;
            ensure!(!self.shutdown.is_cancelled(), "Engine stopped");
            let session = self.session(Kind::Intake);
            if let Some(session) = &session {
                // A recheck can invalidate the saved completion while this move waits.
                self.collect(Kind::Intake, session);
            }
            let seed = self.seed(hash)?;
            if let Some(pending) = pending {
                if seed.kind != Kind::Intake
                    || seed.finished_unix != Some(pending.finished_unix)
                    || seed.folder != pending.from
                {
                    return Ok(());
                }
                let global = self.store.lock().settings.move_completed_to.clone();
                let current = global.as_ref().or(seed.final_folder.as_ref());
                if current.map(std::path::absolute).transpose()?.as_ref() != Some(&target)
                    || self.moving.lock().contains_key(hash)
                {
                    return Err(MoveBusy("The move destination is changing".into()).into());
                }
                if let Some(handle) = torrent_handle(session.as_ref(), hash)
                    && matches!(
                        handle.stats().state,
                        TorrentStatsState::Initializing { paused: false }
                    )
                {
                    return Err(MoveBusy("The download is being checked".into()).into());
                }
            }
            ensure!(
                seed.kind == Kind::Intake,
                "Files seeded in Air are never moved: Air seeds your originals where they are"
            );
            self.settle_held_move(hash, true)?;
            self.ensure_not_moving(hash)?;
            let meta = match self.metainfo(hash) {
                Ok(meta) => meta,
                Err(_) => Arc::new(read_seed_metainfo(&seed)?.1),
            };
            let new_folder =
                crate::adding::content_folder(seed.layout.unwrap_or_default(), &meta, &target);
            if path_key(&new_folder)? == path_key(&seed.folder)? {
                if pending.is_some() {
                    return Ok(());
                }
                bail!("The files are already in {}", new_folder.display());
            }
            self.check_download_paths(&seed.folder, &meta)?;
            self.check_download_paths(&new_folder, &meta)?;
            if seed.finished_unix.is_some() {
                // An unplugged drive can look like an empty folder. Do not silently
                // point a completed download at an empty destination or reuse its bits.
                for file in &meta.files {
                    if file.length == 0
                        || seed
                            .only_files
                            .as_ref()
                            .is_some_and(|ids| !ids.contains(&file.index))
                    {
                        continue;
                    }
                    let path = seed.folder.join(file.path.iter().collect::<PathBuf>());
                    ensure!(
                        path.try_exists()?
                            || crate::disk::with_incomplete_ext(&path).try_exists()?,
                        "File not found: {}. Check the source drive before moving",
                        path.display()
                    );
                }
            }
            for (rel, _) in meta.paths() {
                for path in crate::disk::both_names(&new_folder.join(rel)) {
                    ensure!(
                        !path.try_exists()?,
                        "{} already exists. Choose an empty folder, or move that file away first",
                        path.display()
                    );
                }
            }
            if let Some(session) = &session
                && let Some(handle) = torrent_handle(Some(session), hash)
            {
                // Out of the session, its saved pieces kept for the new folder.
                session
                    .forget_keep_fastresume(TorrentIdOrHash::Hash(handle.info_hash()))
                    .await
                    .context("Could not stop the download to move it. Try again")?;
            }
            self.telemetry.lock().observed.remove(hash);
            self.seed_errors.lock().remove(hash);
            // The old layout points at the source, even if the session stopped earlier.
            // A later rename without a session must look in the saved folder instead.
            self.layouts.lock().remove(hash);
            self.moving
                .lock()
                .insert(hash.to_owned(), new_folder.clone());
            self.move_shares.lock().insert(hash.to_owned(), share.clone());
            self.publish();
            (seed, meta, new_folder)
        };

        // A failed rollback keeps both locations reserved until recovery on startup.
        let files: Vec<(PathBuf, u64)> = meta
            .paths()
            .flat_map(|(rel, len)| crate::disk::both_names(&rel).map(|p| (p, len)))
            .collect();
        // Its own folder goes with it once empty; a folder it was put straight into stays.
        let multi_file = crate::adding::own_folder(seed.layout, &meta);
        let name = seed.shown_name().to_owned();
        let source = seed.folder.clone();
        let destination = new_folder.clone();
        let data = self.data_dir.clone();
        let id = hash.to_owned();
        let job = tokio::task::spawn_blocking(move || {
            let mut journal = Journal::begin(&data, &id, &source, &destination, &files)?;
            journal.share = share;
            let result = journal.transfer(&name);
            Ok::<_, anyhow::Error>((journal, files, result))
        })
        .await
        .context("File move worker stopped")
        .and_then(|r| r);

        let mut guard = self.op_lock.lock().await;
        let result = match job {
            Ok((journal, files, transfer)) => {
                let result = transfer.and_then(|()| {
                    self.edit_seed(hash, |s| {
                        s.folder = new_folder.clone();
                        s.final_folder = None;
                        s.move_due = false;
                        Ok(())
                    })
                    .map(|_| ())
                });
                // The saved path decides which side wins, even after a crash. Keep
                // both names reserved until cleanup, without delaying adapter checks.
                drop(guard);
                let done = result.is_ok();
                let clean = tokio::task::spawn_blocking(move || {
                    if done {
                        journal.clear()?;
                        remove_empty_dirs(&seed.folder, &files, multi_file);
                    } else {
                        journal.undo(seed.shown_name())?;
                        journal.clear()?;
                    }
                    Ok::<_, anyhow::Error>(())
                })
                .await
                .context("File recovery worker stopped")
                .and_then(|r| r);
                guard = self.op_lock.lock().await;
                match clean {
                    Ok(()) => result,
                    // The first reason says more than what followed from it.
                    Err(e) => Err(match result {
                        Err(first) => first.context(format!("The files could not be put back ({e:#})")),
                        Ok(()) => e,
                    }),
                }
            }
            Err(e) => Err(e),
        };
        let _guard = guard;
        self.move_shares.lock().remove(hash);
        let result = match result {
            // Nothing may touch either folder until the user decides.
            Err(e)
                if journal::path_of(&self.data_dir, hash)
                    .try_exists()
                    .unwrap_or(true) =>
            {
                let text = format!("{e:#}");
                self.hold_move(hash, e);
                self.publish();
                bail!(text);
            }
            result => result,
        };
        self.moving.lock().remove(hash);
        let session = self.session(Kind::Intake);
        if let (Some(session), Ok(seed)) = (&session, self.seed(hash)) {
            self.attach(session, &seed, Vec::new(), false).await;
        }
        let saved = self.finish_action(Kind::Intake, session.as_ref()).await;
        result.and(saved)
    }

    /// Keeps a download whose move could be neither finished nor undone out of the session,
    /// with an error that names both folders, and keeps both folders reserved. What the user
    /// does with the download settles it (`settle_held_move`).
    pub(super) fn hold_move(&self, hash: &str, error: anyhow::Error) {
        let Ok(seed) = self.seed(hash) else { return };
        let text = match journal::folders(self, hash) {
            Some([from, to]) => {
                let other = if seed.folder == to { &from } else { &to };
                self.moving.lock().insert(hash.to_owned(), other.clone());
                let moved = format!(
                    "The move from {} to {} was interrupted",
                    from.display(),
                    to.display()
                );
                if let Some(away) = error.downcast_ref::<DriveAway>() {
                    format!("{moved}. {away}. Connect the drive and check again")
                } else {
                    format!(
                        "{moved}. Look at both folders, then check again to go on from {}: {error:#}",
                        seed.folder.display()
                    )
                }
            }
            None => format!(
                "A move of these files was interrupted. Check again to go on from {}: {error:#}",
                seed.folder.display()
            ),
        };
        tracing::warn!("\"{}\": {text}", seed.shown_name());
        self.held_moves.lock().insert(hash.to_owned(), text.clone());
        self.record_fault(&seed, anyhow!(text));
    }

    /// The user checks, moves or removes a download whose move was interrupted: the move is
    /// undone (or finished) now if that is possible, for one whose drive is back. Else it is
    /// forgotten and the files stay where they are; with a drive still away that is refused
    /// when the files are `needed`. Call with `op_lock` held.
    pub(super) fn settle_held_move(&self, hash: &str, needed: bool) -> anyhow::Result<()> {
        if !self.held_moves.lock().contains_key(hash) {
            return Ok(());
        }
        match journal::recover(self, &journal::path_of(&self.data_dir, hash)) {
            Ok(None) => {}
            Ok(Some(work)) => {
                self.held_moves.lock().remove(hash);
                self.seed_errors.lock().remove(hash);
                self.recoveries.lock().push(work);
                return Err(MoveBusy(
                    "The files are being put back after an interrupted move. Try again when that is done"
                        .into(),
                )
                .into());
            }
            Err(e) if needed && e.downcast_ref::<DriveAway>().is_some() => {
                return Err(e.context("Connect the drive of the interrupted move first"));
            }
            Err(e) => {
                tracing::warn!("An interrupted move is given up: {e:#}");
                journal::give_up(self, hash)?;
            }
        }
        self.held_moves.lock().remove(hash);
        self.moving.lock().remove(hash);
        self.seed_errors.lock().remove(hash);
        Ok(())
    }

    /// Starts the recoveries that copy files between drives. Called every tick.
    pub(super) fn start_recoveries(self: &Arc<Self>) {
        let work = std::mem::take(&mut *self.recoveries.lock());
        if work.is_empty() {
            return;
        }
        for recovery in &work {
            // Shown as a move, which it is.
            self.move_shares
                .lock()
                .insert(recovery.hash().to_owned(), recovery.share());
        }
        let sh = self.clone();
        tokio::spawn(async move {
            for recovery in work {
                sh.run_recovery(recovery).await;
            }
        });
    }

    async fn run_recovery(&self, recovery: journal::Unfinished) {
        let _in_flight = self.moves_in_flight.read().await;
        if self.shutdown.is_cancelled() {
            // Its manifest stays for the next start.
            return;
        }
        let hash = recovery.hash().to_owned();
        let result = tokio::task::spawn_blocking(move || recovery.finish())
            .await
            .context("File recovery worker stopped")
            .and_then(|r| r);
        let _guard = self.op_lock.lock().await;
        self.move_shares.lock().remove(&hash);
        match result {
            Ok(()) => {
                self.moving.lock().remove(&hash);
                let session = self.session(Kind::Intake);
                if let (Some(session), Ok(seed)) = (&session, self.seed(&hash)) {
                    self.attach(session, &seed, Vec::new(), false).await;
                }
                if let Err(e) = self.finish_action(Kind::Intake, session.as_ref()).await {
                    tracing::warn!("{e:#}");
                }
            }
            Err(e) => {
                self.hold_move(&hash, e);
                self.publish();
            }
        }
    }

    /// Moves downloads that just finished to `move_completed_to`: one worker, one download
    /// after another. Called every tick, which also retries the moves put back.
    pub(super) fn start_pending_moves(self: &Arc<Self>) {
        if self.moves_held.load(Ordering::SeqCst)
            || self.pending_moves.lock().is_empty()
            || self.move_worker.swap(true, Ordering::SeqCst)
        {
            return;
        }
        let sh = self.clone();
        tokio::spawn(async move {
            let _flag = WorkerFlag(&sh.move_worker);
            sh.run_pending_moves().await;
        });
    }

    pub(super) async fn run_pending_moves(self: &Arc<Self>) {
        let batch: Vec<PendingMove> = {
            let mut queue = self.pending_moves.lock();
            *self.moving_soon.lock() = queue.iter().map(|p| p.hash.clone()).collect();
            queue.drain(..).collect()
        };
        let mut again = Vec::new();
        for pending in batch {
            if self.shutdown.is_cancelled() || self.moves_held.load(Ordering::SeqCst) {
                // `Seed::move_due` keeps it for the next start.
                return;
            }
            let hash = &pending.hash;
            let turn = Turn(&self.moving_soon, hash.clone());
            let Ok(seed) = self.seed(hash) else { continue };
            if seed.kind != Kind::Intake || seed.finished_unix != Some(pending.finished_unix) {
                self.move_shares.lock().remove(hash);
                continue;
            }
            if self.moving.lock().contains_key(hash) {
                again.push((pending, turn));
                continue;
            }
            // Look up the current setting for each item. A copy ahead of it may have
            // taken minutes, during which the user chose a different destination.
            let global = self.store.lock().settings.move_completed_to.clone();
            let Some(folder) = global.as_ref().or(seed.final_folder.as_ref()) else {
                // The user does not want it moved any more.
                self.forget_move_due(hash);
                self.report_done(&pending);
                continue;
            };
            let (name, old) = (seed.shown_name(), &seed.folder);
            match self
                .move_if_current(hash, folder.clone(), Some(&pending))
                .await
            {
                Ok(()) => {
                    self.move_failures.lock().remove(hash);
                    // There already, when no file had to move.
                    self.forget_move_due(hash);
                    self.report_done(&pending);
                }
                Err(e) if e.downcast_ref::<MoveBusy>().is_some() => {
                    tracing::debug!("Moving \"{name}\" waits for another move: {e:#}");
                    again.push((pending, turn));
                }
                Err(e) => {
                    let failures = {
                        let mut all = self.move_failures.lock();
                        let entry = all.entry(hash.clone()).or_insert((Instant::now(), 0));
                        entry.1 += 1;
                        entry.0 = Instant::now() + move_retry_delay(entry.1);
                        entry.1
                    };
                    let text = format!(
                        "Could not move the finished download \"{name}\" to {}: {e:#}. It stays in {}",
                        folder.display(),
                        old.display()
                    );
                    if failures == 1 {
                        // Said once; later tries (further and further apart) only in the log.
                        tracing::warn!("{text}");
                        if let Ok(seed) = self.seed(hash) {
                            self.event(
                                EventKind::TorrentError,
                                Some(&seed),
                                &format!("Could not move to {}: {e:#}", folder.display()),
                            );
                        }
                    } else {
                        tracing::debug!("{text} (try {failures})");
                    }
                    self.report_done(&pending);
                }
            }
        }
        // Refused only because another move was in flight: tried again on a later tick,
        // still ahead of the downloads that finished since.
        let mut queue = self.pending_moves.lock();
        for (pending, _turn) in again.into_iter().rev() {
            if pending.done_event {
                self.waits_to_move(&pending.hash);
            }
            queue.push_front(pending);
        }
    }

    fn forget_move_due(&self, hash: &str) {
        if let Some(seed) = self.store.lock().find_mut(hash) {
            seed.move_due = false;
        }
    }

    /// A download that just finished is not done yet: its files wait for their turn to move.
    pub(super) fn waits_to_move(&self, hash: &str) {
        self.move_shares.lock().entry(hash.to_owned()).or_default();
    }

    /// The "Download complete" event that waited for the move, recorded now that the files are
    /// where they stay (the new folder, or the old one when the move failed).
    fn report_done(&self, pending: &PendingMove) {
        self.move_shares.lock().remove(&pending.hash);
        if !pending.done_event {
            return;
        }
        let Ok(seed) = self.seed(&pending.hash) else {
            return;
        };
        if seed.kind != Kind::Intake || seed.finished_unix != Some(pending.finished_unix) {
            return;
        }
        if let Some(seed) = self.store.lock().find_mut(&pending.hash) {
            seed.done_due = false;
        }
        self.event(EventKind::DownloadDone, Some(&seed), "Download complete");
        self.publish();
    }

    /// Whether a finished download still in the folder for incomplete downloads is queued to
    /// move to its own folder now: at its first look this run, or, after a failed move, once
    /// that move's delay is over (not every tick: a move takes it out of the session).
    pub(super) fn final_move_due(&self, hash: &str, first_look: bool) -> bool {
        let mut failures = self.move_failures.lock();
        match failures.get_mut(hash) {
            None => first_look,
            Some((next, _)) if Instant::now() >= *next => {
                // Queued now; the try sets the next delay.
                *next = Instant::now() + Duration::from_secs(24 * 3600);
                true
            }
            Some(_) => false,
        }
    }
}

/// A download's place in `moving_soon`, given up when its turn is over, however it ends.
struct Turn<'a>(&'a Mutex<HashSet<String>>, String);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.lock().remove(&self.1);
    }
}

struct MoveProgress<'a> {
    name: &'a str,
    total: u64,
    done: u64,
    logged: Instant,
    share: &'a MoveShare,
}

impl MoveProgress<'_> {
    fn report(&mut self, extra: u64) {
        self.share.set(self.done.saturating_add(extra), self.total);
        if self.total > 0 && self.logged.elapsed() >= Duration::from_secs(3) {
            self.logged = Instant::now();
            let done = self.done.saturating_add(extra).min(self.total);
            tracing::info!(
                "Moving \"{}\": {} of {} MiB",
                self.name,
                done / (1024 * 1024),
                self.total / (1024 * 1024)
            );
        }
    }
}

fn move_file(
    src: &Path,
    dst: &Path,
    progress: &mut MoveProgress,
    proof: Option<&Path>,
) -> anyhow::Result<()> {
    if let Some(dir) = dst.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("Could not create {}", dir.display()))?;
    }
    match crate::disk::rename_noreplace(src, dst) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            bail!("{} already exists", dst.display());
        }
        Err(e) => {
            return Err(e).with_context(|| format!("Could not move {}", src.display()));
        }
    }
    copy_to_volume(src, dst, progress, proof)
}

/// Write to our own file until the copy is complete. A failed open or a concurrent
/// creation of the destination must never cause us to unlink somebody else's file.
fn copy_to_volume(
    src: &Path,
    dst: &Path,
    progress: &mut MoveProgress,
    proof: Option<&Path>,
) -> anyhow::Result<()> {
    let mut copy = || -> std::io::Result<Stamp> {
        let mut input = std::fs::File::open(src)?;
        let original = Stamp::read(&input)?;
        let size = input.metadata()?.len();
        let mut output = tempfile::Builder::new()
            .prefix(COPY_PREFIX)
            .tempfile_in(dst.parent().ok_or(std::io::ErrorKind::InvalidInput)?)?;
        // The parts of an unfinished or skipped file that were never written take no room on
        // the other drive either.
        let sparse = crate::disk::is_sparse(&input.metadata()?);
        #[cfg(windows)]
        if sparse {
            librqbit::storage::filesystem::mark_file_sparse(output.as_file());
        }
        let mut buf = vec![0u8; 1024 * 1024];
        let mut copied = 0u64;
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            if sparse && buf[..n].iter().all(|b| *b == 0) {
                std::io::Seek::seek(&mut output, std::io::SeekFrom::Current(n as i64))?;
            } else {
                output.write_all(&buf[..n])?;
            }
            copied += n as u64;
            progress.report(copied);
        }
        if copied != size || input.metadata()?.len() != size {
            return Err(std::io::Error::other("Source size changed during the move"));
        }
        if sparse {
            output.as_file().set_len(size)?;
        }
        crate::behaviour::copy_zone_identifier(src, output.path());
        if let Ok(modified) = input.metadata().and_then(|m| m.modified()) {
            let _ = output.as_file().set_modified(modified);
        }
        output.as_file().sync_all()?;
        let tmp = output.into_temp_path();
        if let Some(proof) = proof {
            let stamp = Stamp::read(&std::fs::File::open(&tmp)?)?;
            crate::store::save_json(proof, &stamp).map_err(std::io::Error::other)?;
        }
        tmp.persist_noclobber(dst).map_err(|e| e.error)?;
        Ok(original)
    };
    let original =
        copy().with_context(|| format!("Could not copy {} to {}", src.display(), dst.display()))?;
    ensure!(
        Stamp::at(src)?.is_some_and(|now| now.unchanged(&original)),
        "Source changed during copy: {}",
        src.display()
    );
    if let Err(e) = std::fs::remove_file(src) {
        // Keep both copies. The destination may already have been replaced.
        return Err(e)
            .with_context(|| format!("Could not delete {} after copying it", src.display()));
    }
    Ok(())
}

/// Removes the folders of a torrent under `root` that are empty now, and `root` itself for a
/// multi-file torrent.
fn remove_empty_dirs(root: &Path, files: &[(PathBuf, u64)], multi_file: bool) {
    let mut dirs: Vec<PathBuf> = files
        .iter()
        .flat_map(|(rel, _)| {
            rel.ancestors()
                .skip(1)
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| root.join(p))
                .collect::<Vec<_>>()
        })
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    if multi_file {
        dirs.push(root.to_owned());
    }
    for dir in dirs {
        // Fails on a folder that still holds something: it stays.
        let _ = std::fs::remove_dir(dir);
    }
}

#[cfg(test)]
#[path = "storage_tests.rs"]
mod storage_tests;

#[cfg(test)]
mod recovery_tests;
