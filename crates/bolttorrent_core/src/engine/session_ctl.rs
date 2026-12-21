//! The pause of the whole session (qBittorrent 5.3), starting paused, Mark-of-the-Web on
//! finished downloads, and the Advanced options the sessions take when they start
//! (`crate::behaviour`).

use std::future::Future;

use librqbit::{ConnectionOptions, PeerConnectionOptions, SessionOptions};

use super::{DHT_BOOTSTRAP, Engine, Shared};
use crate::{
    behaviour::Behaviour,
    store::{EngineSettings, Kind, PauseReason, Seed},
};

/// What the session's pause stops: a torrent that runs or waits in the queue. Paused by hand,
/// at its share limit or by the disk guard, it is not the session's and stays as it is.
pub(crate) fn session_may_stop(seed: &Seed) -> bool {
    matches!(seed.pause_reason, None | Some(PauseReason::Queue))
}

impl Engine {
    /// Pauses (or resumes) the session of `kind`, or of both: every running or queued torrent
    /// stops and remembers it was the session's doing; resuming starts exactly those again.
    /// Returns how many torrents changed.
    pub fn pause_session(
        &self,
        kind: Option<Kind>,
        paused: bool,
    ) -> impl Future<Output = anyhow::Result<usize>> + Send + 'static + use<> {
        let sh = self.shared.clone();
        self.on_rt(async move { sh.pause_session(kind, paused).await })
    }

    /// Whether the session of `kind` (or either) is paused, with or without torrents waiting
    /// for it.
    pub fn session_paused(&self, kind: Option<Kind>) -> bool {
        let store = self.shared.store.lock();
        store
            .paused_sessions
            .iter()
            .any(|k| kind.is_none_or(|x| x == *k))
            || store.seeds.iter().any(|s| {
                kind.is_none_or(|k| s.kind == k) && s.pause_reason == Some(PauseReason::Session)
            })
    }

    /// Saves the list now (before a shutdown that may be cut short).
    pub fn save_now(&self) {
        if let Err(e) = self.shared.store.lock().save() {
            tracing::warn!("Could not save seeds.json: {e:#}");
        }
        if let Err(e) = self.shared.telemetry.lock().save_events() {
            tracing::warn!("Could not save events.json: {e:#}");
        }
        self.shared.save_trend();
    }

    /// Start paused, Mark-of-the-Web, peer timeouts and DHT entry points. Timeouts and entry
    /// points reach a session when it starts next.
    pub fn set_behaviour(
        &self,
        behaviour: Behaviour,
    ) -> impl Future<Output = anyhow::Result<()>> + Send + 'static + use<> {
        self.update_settings(move |settings| {
            settings.behaviour = behaviour.validated()?;
            Ok(())
        })
    }
}

impl Shared {
    async fn pause_session(&self, kind: Option<Kind>, paused: bool) -> anyhow::Result<usize> {
        let _guard = self.op_lock.lock().await;
        let kinds: Vec<Kind> = [Kind::Air, Kind::Intake]
            .into_iter()
            .filter(|k| kind.is_none_or(|x| x == *k))
            .collect();
        for k in &kinds {
            if let Some(session) = self.session(*k) {
                self.collect(*k, &session);
            }
        }
        let changed = {
            let mut store = self.store.lock();
            let before = store.paused_sessions.clone();
            let reasons: Vec<_> = store.seeds.iter().map(|s| s.pause_reason).collect();
            let n = mark_session(&mut store.seeds, kind, paused);
            let flags = set_paused_sessions(&mut store.paused_sessions, kind, paused);
            if (n > 0 || flags)
                && let Err(e) = store.save()
            {
                // A failed resume must not silently start torrents at the next tick.
                store.paused_sessions = before;
                for (seed, reason) in store.seeds.iter_mut().zip(reasons) {
                    seed.set_pause_reason(reason);
                }
                return Err(e);
            }
            n
        };
        for k in kinds {
            let session = self.session(k);
            self.reconcile(k, session.as_ref()).await;
        }
        self.publish();
        tracing::info!(
            "{} the session: {changed} torrents",
            if paused { "Paused" } else { "Resumed" }
        );
        Ok(changed)
    }

    /// The Advanced options for a session of `kind` that is about to start.
    pub(super) fn apply_behaviour(
        &self,
        kind: Kind,
        opts: &mut SessionOptions,
        settings: &EngineSettings,
    ) {
        let b = &settings.behaviour;
        let (connect, rw) = b.timeouts(kind, &self.cfg);
        if connect.is_some() || rw.is_some() {
            let conn = opts.connect.get_or_insert_with(ConnectionOptions::default);
            let peer = conn
                .peer_opts
                .get_or_insert_with(PeerConnectionOptions::default);
            peer.connect_timeout = connect.or(peer.connect_timeout);
            peer.read_write_timeout = rw.or(peer.read_write_timeout);
        }
        if let Some(dht) = &mut opts.dht {
            dht.bootstrap_addrs = Some(if b.dht_bootstrap.is_empty() {
                // Air always named its own; Intake keeps the library's unless told otherwise.
                match kind {
                    Kind::Air => DHT_BOOTSTRAP.iter().map(|&a| a.to_owned()).collect(),
                    Kind::Intake => match dht.bootstrap_addrs.take() {
                        Some(a) => a,
                        None => return,
                    },
                }
            } else {
                b.dht_bootstrap.clone()
            });
        }
    }

    /// A download just got every chosen piece: its files get their Mark-of-the-Web at the end
    /// of this tick, once their final names are on disk. Called with the store locked.
    pub(super) fn motw_due(&self, seed: &Seed) {
        if seed.kind == Kind::Intake {
            self.motw.lock().push(seed.info_hash.clone());
        }
    }

    /// Writes the marks that are due, off the engine's thread.
    pub(super) fn run_motw(&self) {
        let due = std::mem::take(&mut *self.motw.lock());
        for hash in due {
            // Written once the files are where they stay: the mark changes a file, and one that
            // changes while it is moved fails the move. In the order a move goes through these.
            let waits = self.pending_moves.lock().iter().any(|p| p.hash == hash)
                || self.moving_soon.lock().contains(&hash)
                || self.moving.lock().contains_key(&hash);
            if waits {
                self.motw.lock().push(hash);
                continue;
            }
            let (Ok(seed), Ok(meta)) = (self.seed(&hash), self.metainfo(&hash)) else {
                continue;
            };
            if seed.kind != Kind::Intake {
                continue;
            }
            let files: Vec<std::path::PathBuf> = meta
                .paths()
                .flat_map(|(rel, _)| crate::disk::both_names(&seed.folder.join(rel)))
                .collect();
            tokio::task::spawn_blocking(move || {
                let mut marked = 0;
                for f in files.iter().filter(|f| f.is_file()) {
                    match crate::behaviour::mark_of_the_web(f, None) {
                        Ok(()) => marked += 1,
                        Err(e) => {
                            tracing::debug!("No Mark-of-the-Web on {}: {e}", f.display())
                        }
                    }
                }
                tracing::debug!("Mark-of-the-Web on {marked} files of {hash}");
            });
        }
    }

    /// At startup with "start paused": the torrents that would run wait for the session.
    pub(super) fn start_paused(seeds: &mut [Seed], settings: &EngineSettings) {
        if settings.behaviour.start_paused {
            mark_session(seeds, None, true);
        }
    }

    /// A torrent added while its network's session is paused waits for it, as the ones the
    /// pause stopped (it starts with them on resume). Called with the store locked.
    pub(super) fn added_while_session_paused(paused_sessions: &[Kind], seed: &mut Seed) {
        if paused_sessions.contains(&seed.kind) && session_may_stop(seed) {
            seed.set_pause_reason(Some(PauseReason::Session));
        }
    }
}

/// Notes the session of `kind` (or both) as paused or not. Returns whether it changed.
pub(crate) fn set_paused_sessions(list: &mut Vec<Kind>, kind: Option<Kind>, paused: bool) -> bool {
    let before = list.clone();
    for k in [Kind::Air, Kind::Intake] {
        if kind.is_some_and(|x| x != k) {
            continue;
        }
        if paused && !list.contains(&k) {
            list.push(k);
        } else if !paused {
            list.retain(|x| *x != k);
        }
    }
    *list != before
}

/// The bookkeeping of the session's pause: pausing marks the torrents that run or wait in
/// the queue as the session's; resuming clears exactly those marks. Returns how many changed.
pub(crate) fn mark_session(seeds: &mut [Seed], kind: Option<Kind>, paused: bool) -> usize {
    let mut n = 0;
    for seed in seeds
        .iter_mut()
        .filter(|s| kind.is_none_or(|k| s.kind == k))
    {
        if paused && session_may_stop(seed) {
            seed.set_pause_reason(Some(PauseReason::Session));
            n += 1;
        } else if !paused && seed.pause_reason == Some(PauseReason::Session) {
            // Back to the queue's judgement: it runs, or waits for its place again.
            seed.set_pause_reason(None);
            n += 1;
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed(hash: &str, kind: Kind, reason: Option<PauseReason>) -> Seed {
        let mut s: Seed = serde_json::from_value(serde_json::json!({
            "info_hash": hash,
            "name": hash,
            "torrent_file": "x.torrent",
            "folder": "C:\\x",
            "total_bytes": 1,
            "added_unix": 0,
            "uploaded_total": 0,
            "paused": false,
        }))
        .expect("a minimal seed");
        s.kind = kind;
        s.set_pause_reason(reason);
        s
    }

    #[test]
    fn resuming_the_session_restores_only_what_ran() {
        let mut seeds = vec![
            seed("running", Kind::Intake, None),
            seed("queued", Kind::Intake, Some(PauseReason::Queue)),
            seed("manual", Kind::Intake, Some(PauseReason::Manual)),
            seed("ratio", Kind::Intake, Some(PauseReason::Ratio)),
            seed("disk", Kind::Intake, Some(PauseReason::DiskGuard)),
            seed("air", Kind::Air, None),
        ];
        assert_eq!(mark_session(&mut seeds, Some(Kind::Intake), true), 2);
        let reason = |seeds: &[Seed], h: &str| {
            seeds
                .iter()
                .find(|s| s.info_hash == h)
                .and_then(|s| s.pause_reason)
        };
        assert_eq!(reason(&seeds, "running"), Some(PauseReason::Session));
        assert_eq!(reason(&seeds, "queued"), Some(PauseReason::Session));
        assert_eq!(reason(&seeds, "manual"), Some(PauseReason::Manual));
        assert_eq!(reason(&seeds, "air"), None, "only the tab asked for");
        assert!(
            seeds
                .iter()
                .find(|s| s.info_hash == "running")
                .unwrap()
                .paused
        );
        // Pausing again changes nothing; resuming gives back exactly the two.
        assert_eq!(mark_session(&mut seeds, Some(Kind::Intake), true), 0);
        assert_eq!(mark_session(&mut seeds, None, false), 2);
        assert_eq!(reason(&seeds, "running"), None);
        assert_eq!(reason(&seeds, "queued"), None);
        assert_eq!(reason(&seeds, "manual"), Some(PauseReason::Manual));
        assert_eq!(reason(&seeds, "ratio"), Some(PauseReason::Ratio));
        assert_eq!(reason(&seeds, "disk"), Some(PauseReason::DiskGuard));
    }

    #[test]
    fn starting_paused_stops_both_networks() {
        let mut seeds = vec![
            seed("a", Kind::Air, None),
            seed("i", Kind::Intake, None),
            seed("m", Kind::Intake, Some(PauseReason::Manual)),
        ];
        let mut settings = EngineSettings::default();
        Shared::start_paused(&mut seeds, &settings);
        assert!(
            seeds
                .iter()
                .all(|s| s.pause_reason != Some(PauseReason::Session))
        );
        settings.behaviour.start_paused = true;
        Shared::start_paused(&mut seeds, &settings);
        assert_eq!(seeds[0].pause_reason, Some(PauseReason::Session));
        assert_eq!(seeds[1].pause_reason, Some(PauseReason::Session));
        assert_eq!(seeds[2].pause_reason, Some(PauseReason::Manual));
    }
}
