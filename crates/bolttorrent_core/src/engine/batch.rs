//! Commands on many torrents at once (the picked rows, "Pause all", the Web UI's lists): one
//! change of the list, one save, one look at the queue, and word on every torrent it could not
//! be done to. A command on one torrent is a list of one.

use super::*;

/// What a command on many torrents did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Batch {
    /// The torrents it changed, by info hash.
    pub done: Vec<String>,
    /// Of these, the finished ones that had reached a share limit and now seed without any.
    pub unlimited: Vec<String>,
    /// The torrents it could not be done to, each with the reason.
    pub failed: Vec<(String, String)>,
    /// Of `done`, the removed ones some of whose files could not be deleted, each with what
    /// stays and why ("Removed from the list, but ...").
    pub left: Vec<(String, String)>,
}

impl Batch {
    fn fail(&mut self, hash: &str, error: &anyhow::Error) {
        self.failed.push((hash.to_owned(), format!("{error:#}")));
    }

    /// The answer of a command on one torrent: its failure, if any.
    pub fn one(self) -> anyhow::Result<Self> {
        match self.failed.into_iter().next() {
            Some((_, why)) => Err(anyhow!(why)),
            None => Ok(Self {
                failed: Vec::new(),
                ..self
            }),
        }
    }
}

/// A torrent's name in the list, category and tags, as `set_torrents_meta` takes them.
#[derive(Debug, Clone)]
pub struct TorrentMeta {
    pub hash: String,
    /// None or empty: the torrent's own name.
    pub name: Option<String>,
    pub category: Option<String>,
    pub tags: Vec<String>,
}

/// Which torrents a pause or a resume is for.
#[derive(Debug, Clone)]
enum Which {
    /// One torrent, on purpose.
    One(String),
    Picked(Vec<String>),
    /// "Pause all" and "Resume all" of one network, or of both.
    All(Option<Kind>),
}

impl Engine {
    /// Pauses or resumes one torrent. Resuming a download that stopped at its share limit means
    /// seeding on without one (said in `Batch::unlimited`), unless the limit was raised since;
    /// resuming one in error starts it again from its saved pieces.
    pub fn pause_one(
        &self,
        hash: &str,
        paused: bool,
    ) -> impl Future<Output = anyhow::Result<Batch>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        let which = Which::One(hash.to_owned());
        self.on_rt(async move { sh.pause_many(which, paused).await?.one() })
    }

    /// Pauses or resumes the torrents named. Several at once: the ones done at their share limit
    /// are not paused by hand on top, and are resumed only when none of the others was paused,
    /// so "start these" over a mixed list does not take the limits off the finished ones.
    pub fn set_paused_many(
        &self,
        mut hashes: Vec<String>,
        paused: bool,
    ) -> impl Future<Output = anyhow::Result<Batch>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        self.on_rt(async move {
            let which = match hashes.len() {
                1 => Which::One(hashes.remove(0)),
                _ => Which::Picked(hashes),
            };
            sh.pause_many(which, paused).await
        })
    }

    /// Pauses every torrent that runs or waits (of `kind`, or of both networks), or resumes
    /// every one paused by hand. Those done at their limits or in error stay as they are.
    pub fn pause_all(
        &self,
        kind: Option<Kind>,
        paused: bool,
    ) -> impl Future<Output = anyhow::Result<Batch>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        self.on_rt(async move { sh.pause_many(Which::All(kind), paused).await })
    }

    /// `recheck` for many.
    pub fn recheck_many(
        &self,
        hashes: Vec<String>,
    ) -> impl Future<Output = anyhow::Result<Batch>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        self.on_rt(async move { sh.recheck_many(hashes).await })
    }

    /// `remove` for many. With `delete_files`, a torrent of Air is refused and stays.
    /// `attended`: somebody is at this computer to answer a question of Windows, see
    /// `remove_unattended`.
    pub fn remove_many(
        &self,
        hashes: Vec<String>,
        delete_files: bool,
        attended: bool,
    ) -> impl Future<Output = anyhow::Result<Batch>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        self.on_rt(async move { sh.remove_many(hashes, delete_files, attended).await })
    }

    /// `set_torrent_meta` for many.
    pub fn set_torrents_meta(
        &self,
        edits: Vec<TorrentMeta>,
    ) -> impl Future<Output = anyhow::Result<Batch>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        self.on_rt(async move { sh.set_meta_following(edits).await })
    }
}

/// What a pause or a resume does to one torrent; None when it stays as it is. `some_held`: one
/// of the torrents meant is plainly paused, not only done at its limit.
fn pause_step(
    seed: &Seed,
    which: &Which,
    paused: bool,
    errored: bool,
    some_held: bool,
) -> Option<Step> {
    let reason = seed.pause_reason;
    let at_limit = reason == Some(PauseReason::Ratio);
    let several = matches!(which, Which::Picked(_));
    if let Which::All(kind) = which {
        if kind.is_some_and(|k| k != seed.kind) {
            return None;
        }
        return if paused {
            (!errored && !at_limit && reason != Some(PauseReason::Manual)).then_some(Step::Pause)
        } else {
            (reason == Some(PauseReason::Manual)).then_some(Step::Resume)
        };
    }
    if paused {
        return (reason != Some(PauseReason::Manual) && !(several && at_limit))
            .then_some(Step::Pause);
    }
    if several && at_limit && some_held {
        return None;
    }
    if errored {
        return Some(Step::TryAgain);
    }
    // One waiting in the queue is told so by the queue; there is nothing to resume.
    (seed.paused && reason != Some(PauseReason::Queue)).then_some(Step::Resume)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Pause,
    Resume,
    /// Resume, and start it again after its error.
    TryAgain,
}

impl Shared {
    async fn pause_many(&self, which: Which, paused: bool) -> anyhow::Result<Batch> {
        let _guard = self.op_lock.lock().await;
        let sessions = self.view.lock().sessions.clone();
        for kind in [Kind::Air, Kind::Intake] {
            if let Some(session) = sessions.get(kind) {
                self.collect(kind, session);
            }
        }
        let mut batch = Batch::default();
        let mut again = Vec::new();
        {
            let mut store = self.store.lock();
            let settings = store.settings.clone();
            let metadata = self.metadata.lock();
            let errored: HashSet<String> = {
                let faults = self.seed_errors.lock();
                let telemetry = self.telemetry.lock();
                let failed = telemetry.observed.iter().filter(|(_, o)| o.errored);
                faults.keys().chain(failed.map(|(h, _)| h)).cloned().collect()
            };
            let wanted: Option<HashSet<&str>> = match &which {
                Which::One(hash) => Some(HashSet::from([hash.as_str()])),
                Which::Picked(hashes) => Some(hashes.iter().map(String::as_str).collect()),
                Which::All(_) => None,
            };
            let is_wanted = |s: &Seed| {
                wanted.as_ref().is_none_or(|w| w.contains(s.info_hash.as_str()))
            };
            if let Some(wanted) = &wanted {
                let known: HashSet<&str> = store
                    .seeds
                    .iter()
                    .filter(|s| is_wanted(s))
                    .map(|s| s.info_hash.as_str())
                    .collect();
                for hash in wanted.iter().filter(|h| !known.contains(*h)) {
                    batch.fail(hash, &anyhow!("Torrent not found in the list"));
                }
            }
            let some_held = store.seeds.iter().any(|s| {
                is_wanted(s)
                    && matches!(
                        s.pause_reason,
                        Some(PauseReason::Manual | PauseReason::DiskGuard | PauseReason::Session)
                    )
            });
            let mut before = Vec::new();
            for (at, seed) in store.seeds.iter_mut().enumerate() {
                if !is_wanted(seed) {
                    continue;
                }
                let failed = errored.contains(&seed.info_hash);
                let Some(step) = pause_step(seed, &which, paused, failed, some_held) else {
                    continue;
                };
                before.push((at, seed.clone()));
                if step == Step::Pause {
                    seed.forced = false;
                    seed.set_pause_reason(Some(PauseReason::Manual));
                } else {
                    if resume_past_limits(seed, &metadata, &settings) {
                        batch.unlimited.push(seed.info_hash.clone());
                    }
                    seed.set_pause_reason(None);
                }
                if step == Step::TryAgain {
                    again.push(seed.clone());
                }
                batch.done.push(seed.info_hash.clone());
            }
            if !before.is_empty()
                && let Err(e) = store.save()
            {
                for (at, seed) in before {
                    store.seeds[at] = seed;
                }
                return Err(e);
            }
        }
        for seed in again {
            if let Some(session) = sessions.get(seed.kind) {
                self.try_again(session, &seed).await;
            }
        }
        self.settle(&sessions).await;
        Ok(batch)
    }

    /// Starts a torrent in error again the way a start of the program does: from the pieces it
    /// is known to have, without reading every byte. Its error comes back when the cause is
    /// still there.
    async fn try_again(&self, session: &Arc<Session>, seed: &Seed) {
        let hash = &seed.info_hash;
        let retry = async {
            let id = Id20::from_str(hash).map_err(|e| anyhow!("{e}"))?;
            if let Some(handle) = session.get(TorrentIdOrHash::Hash(id)) {
                let stats = handle.stats();
                if !matches!(stats.state, TorrentStatsState::Error) {
                    // It could not be paused or resumed: the queue does that again now.
                    return Ok(());
                }
                // Air's files did not match when they were checked: that is what the saved
                // pieces say, so only another check can find them mended.
                if stats.error.is_some_and(|e| e.contains("do not match the torrent")) {
                    session.delete(TorrentIdOrHash::Hash(id), false).await?;
                } else {
                    session
                        .forget_keep_fastresume(TorrentIdOrHash::Hash(id))
                        .await?;
                }
            } else if seed.kind == Kind::Intake {
                // It never got into the session: its files may be another download's.
                let (_, meta) = read_seed_metainfo(seed)?;
                self.check_download_paths(&seed.folder, &meta)?;
            }
            self.seed_errors.lock().remove(hash);
            self.telemetry.lock().observed.remove(hash);
            self.attach(session, seed, Vec::new(), false).await;
            anyhow::Ok(())
        };
        // Before the attempt, so that the same failure is told again.
        self.seed_errors.lock().remove(hash);
        if let Err(e) = retry.await {
            self.record_fault(seed, e);
        }
    }

    /// After a command that has saved its change: the queue decides, the window hears of it.
    async fn settle(&self, sessions: &Sessions) {
        for kind in [Kind::Air, Kind::Intake] {
            let session = sessions.get(kind);
            if let Some(session) = session {
                self.collect(kind, session);
            }
            self.reconcile(kind, session).await;
        }
        self.save_events();
        self.publish();
    }

    async fn recheck_many(&self, hashes: Vec<String>) -> anyhow::Result<Batch> {
        let _guard = self.op_lock.lock().await;
        let mut batch = Batch::default();
        for hash in hashes {
            match self.check_again(&hash).await {
                Ok(_) => batch.done.push(hash),
                Err(e) => batch.fail(&hash, &e),
            }
        }
        let sessions = self.view.lock().sessions.clone();
        self.settle(&sessions).await;
        self.save().await?;
        Ok(batch)
    }

    async fn remove_many(
        &self,
        hashes: Vec<String>,
        delete_files: bool,
        attended: bool,
    ) -> anyhow::Result<Batch> {
        // As in `remove`: closing the program waits for the files, which go without the lock.
        let _in_flight = self.moves_in_flight.read().await;
        let (mut batch, deletions) = self.take_off(hashes, delete_files, attended).await?;
        for deletion in deletions {
            let hash = deletion.seed.info_hash.clone();
            if let Err(e) = self.delete_content(Some(deletion)).await {
                batch.left.push((hash, format!("{e:#}")));
            }
        }
        Ok(batch)
    }

    /// Takes the torrents off the list, with `op_lock` held. Their files are left to
    /// `delete_content`.
    pub(super) async fn take_off(
        &self,
        hashes: Vec<String>,
        delete_files: bool,
        attended: bool,
    ) -> anyhow::Result<(Batch, Vec<placing::Deletion>)> {
        let _guard = self.op_lock.lock().await;
        ensure!(!self.shutdown.is_cancelled(), "Engine stopped");
        let sessions = self.view.lock().sessions.clone();
        for kind in [Kind::Air, Kind::Intake] {
            if let Some(session) = sessions.get(kind) {
                self.collect(kind, session);
            }
        }
        let mut batch = Batch::default();
        let mut going: HashMap<String, Option<placing::Deletion>> = HashMap::new();
        for hash in hashes {
            match self.removal_of(&hash, delete_files, attended) {
                Ok(deletion) => {
                    going.insert(hash, deletion);
                }
                Err(e) => batch.fail(&hash, &e),
            }
        }
        let mut deletions = Vec::new();
        if going.is_empty() {
            return Ok((batch, deletions));
        }
        let gone: Vec<Seed> = {
            let mut store = self.store.lock();
            let all = std::mem::take(&mut store.seeds);
            let (gone, kept) = all
                .iter()
                .cloned()
                .partition(|s: &Seed| going.contains_key(&s.info_hash));
            store.seeds = kept;
            if let Err(e) = store.save() {
                store.seeds = all;
                return Err(e);
            }
            gone
        };
        for seed in gone {
            let deletion = going.remove(&seed.info_hash).flatten();
            let session = sessions.get(seed.kind);
            self.after_removal(&seed, session, deletion.as_ref()).await;
            deletions.extend(deletion);
            batch.done.push(seed.info_hash);
        }
        self.settle(&sessions).await;
        Ok((batch, deletions))
    }

    /// The names, categories and tags in one change of the list. `Vec<(hash, old category)>`:
    /// the torrents that have another category now.
    pub(super) async fn set_meta_many(
        &self,
        edits: Vec<TorrentMeta>,
    ) -> anyhow::Result<(Batch, Vec<(String, Option<String>)>)> {
        let _guard = self.op_lock.lock().await;
        let mut batch = Batch::default();
        let mut moved = Vec::new();
        {
            let mut store = self.store.lock();
            let categories: HashSet<String> = {
                let list = &store.settings.categories;
                list.iter().map(|c| c.name.clone()).collect()
            };
            let places: HashMap<String, usize> = {
                let seeds = store.seeds.iter().enumerate();
                seeds.map(|(at, s)| (s.info_hash.clone(), at)).collect()
            };
            let mut before = Vec::new();
            for edit in edits {
                let category = edit
                    .category
                    .map(|c| c.trim().to_owned())
                    .filter(|c| !c.is_empty());
                if let Some(category) = category.as_ref().filter(|c| !categories.contains(*c)) {
                    let e = anyhow!("There is no category \"{category}\". Add it in Settings first");
                    batch.fail(&edit.hash, &e);
                    continue;
                }
                let Some(&at) = places.get(&edit.hash) else {
                    batch.fail(&edit.hash, &anyhow!("Torrent not found in the list"));
                    continue;
                };
                let mut tags: Vec<String> = Vec::new();
                for tag in edit.tags.iter().map(|t| t.trim()).filter(|t| !t.is_empty()) {
                    if !tags.iter().any(|t| t == tag) {
                        tags.push(tag.to_owned());
                    }
                }
                let seed = &mut store.seeds[at];
                before.push((at, seed.clone()));
                if seed.category != category {
                    moved.push((edit.hash.clone(), seed.category.clone()));
                }
                seed.display_name = edit
                    .name
                    .as_deref()
                    .map(str::trim)
                    .filter(|n| !n.is_empty() && *n != seed.name)
                    .map(str::to_owned);
                seed.category = category;
                seed.tags = tags;
                batch.done.push(edit.hash);
            }
            if !before.is_empty()
                && let Err(e) = store.save()
            {
                for (at, seed) in before.into_iter().rev() {
                    store.seeds[at] = seed;
                }
                return Err(e);
            }
        }
        self.publish();
        Ok((batch, moved))
    }
}

/// Resuming a torrent that stopped at its share limit means seeding on without any, if it is
/// still over one. A limit raised since then stays: there is seeding to do up to it.
pub(super) fn resume_past_limits(
    seed: &mut Seed,
    metadata: &HashMap<String, Arc<Metainfo>>,
    settings: &EngineSettings,
) -> bool {
    let over = seed.pause_reason == Some(PauseReason::Ratio)
        && seed_limit_reached(seed, selected_seed_bytes(seed, metadata), settings);
    if over {
        seed.clear_share_limits();
    }
    over
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed(reason: Option<PauseReason>) -> Seed {
        let mut seed = Seed {
            info_hash: "a".into(),
            kind: Kind::Intake,
            ..Seed::default()
        };
        seed.set_pause_reason(reason);
        seed
    }

    /// Who is touched by each command, by what stopped the torrent.
    #[test]
    fn each_command_takes_its_own_torrents() {
        use PauseReason::*;
        use Step::*;
        let one = Which::One("a".into());
        let picked = Which::Picked(vec!["a".into(), "b".into()]);
        let all = Which::All(None);
        // (why it stands, errored) → one, several with one paused by hand, several without, all
        let rows = [
            (None, false, [Some(Pause), Some(Pause), Some(Pause)], [None, None, None, None]),
            (Some(Queue), false, [Some(Pause), Some(Pause), Some(Pause)], [None, None, None, None]),
            (
                Some(Manual),
                false,
                [None, None, None],
                [Some(Resume), Some(Resume), Some(Resume), Some(Resume)],
            ),
            (
                Some(DiskGuard),
                false,
                [Some(Pause), Some(Pause), Some(Pause)],
                [Some(Resume), Some(Resume), Some(Resume), None],
            ),
            // Done at its limit: only on purpose.
            (
                Some(Ratio),
                false,
                [Some(Pause), None, None],
                [Some(Resume), None, Some(Resume), None],
            ),
            // In error: "all" leaves it alone, starting it tries again.
            (
                None,
                true,
                [Some(Pause), Some(Pause), None],
                [Some(TryAgain), Some(TryAgain), Some(TryAgain), None],
            ),
        ];
        for (reason, errored, pause, resume) in rows {
            let s = seed(reason);
            let step = |which, paused, held| pause_step(&s, which, paused, errored, held);
            let what = format!("{reason:?}, errored {errored}");
            assert_eq!([step(&one, true, false), step(&picked, true, true), step(&all, true, true)], pause, "pause, {what}");
            assert_eq!(
                [
                    step(&one, false, false),
                    step(&picked, false, true),
                    step(&picked, false, false),
                    step(&all, false, true)
                ],
                resume,
                "resume, {what}"
            );
        }
        let air = Which::All(Some(Kind::Air));
        assert_eq!(pause_step(&seed(None), &air, true, false, false), None);
    }

    #[test]
    fn a_limit_raised_since_the_stop_is_kept() {
        let mut settings = EngineSettings {
            default_ratio_limit: Some(2.0),
            ..EngineSettings::default()
        };
        let stopped = || {
            let mut s = seed(Some(PauseReason::Ratio));
            s.total_bytes = 100;
            s.uploaded_total = 210;
            s.share.ratio_global = true;
            s
        };
        let none = HashMap::new();
        let mut s = stopped();
        assert!(resume_past_limits(&mut s, &none, &settings));
        assert!(!s.share.ratio_global && s.ratio_limit.is_none(), "no limit at all");

        settings.default_ratio_limit = Some(5.0);
        let mut s = stopped();
        assert!(!resume_past_limits(&mut s, &none, &settings));
        assert!(s.share.ratio_global, "it seeds up to the new limit");
        // Running: there is nothing to take off.
        let mut s = stopped();
        s.set_pause_reason(None);
        settings.default_ratio_limit = Some(1.0);
        assert!(!resume_past_limits(&mut s, &none, &settings));
        assert!(s.share.ratio_global);
    }
}
