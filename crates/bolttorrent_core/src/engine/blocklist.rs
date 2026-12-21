//! The IP blocklist: asked for until its address answers, read again once a day, and kept on
//! disk as it last loaded. BoltTorrent starts with Windows, often before the network is up.
use super::*;

/// The last list that loaded; its first line names where it came from.
const COPY: &str = "blocklist.txt";
const REFRESH: Duration = Duration::from_secs(24 * 60 * 60);

/// The wait after a failed try: 3 seconds at first, an hour at most.
fn retry_in(failures: u32) -> Duration {
    Duration::from_secs(3u64.saturating_pow(failures.max(1)).min(60 * 60))
}

fn header(source: &str) -> String {
    format!("# {source}\n")
}

impl Shared {
    fn blocklist_source(&self) -> Option<String> {
        self.store.lock().settings.blocklist.clone()
    }

    /// Puts the list that loaded last in force, before the first connection is made.
    pub(super) async fn load_blocklist_copy(&self) {
        let Some(source) = self.blocklist_source() else {
            return;
        };
        let Ok(copy) = tokio::fs::read(self.data_dir.join(COPY)).await else {
            return;
        };
        let Some(text) = copy.strip_prefix(header(&source).as_bytes()) else {
            return; // Of another address.
        };
        match IpRanges::load_from_bytes(text).await {
            Ok(list) if !list.is_empty() => self.put_blocklist(&source, Arc::new(list)),
            Ok(_) => {}
            Err(e) => tracing::warn!("The saved copy of the blocklist is damaged: {e:#}"),
        }
    }

    /// Gives a list that has just loaded to the running sessions and keeps it on disk.
    pub(super) fn install_blocklist(&self, source: &str, list: IpRanges) {
        tracing::info!("Blocklist loaded: {} IP ranges", list.len());
        let list = Arc::new(list);
        self.put_blocklist(source, list.clone());
        let path = self.data_dir.join(COPY);
        let header = header(source);
        tokio::task::spawn_blocking(move || {
            let text = header + &list.to_text();
            if let Err(e) = crate::store::write_atomic(&path, text.as_bytes()) {
                tracing::warn!("Could not save a copy of the blocklist: {e:#}");
            }
        });
    }

    fn put_blocklist(&self, source: &str, list: Arc<IpRanges>) {
        *self.blocklist.lock() = Some((source.to_owned(), list));
        self.apply_filters_to_sessions();
        self.publish();
    }

    /// The user wants no list any more.
    pub(super) fn drop_blocklist(&self) {
        *self.blocklist.lock() = None;
        let _ = std::fs::remove_file(self.data_dir.join(COPY));
        self.apply_filters_to_sessions();
    }

    /// Runs as long as the engine.
    pub(super) async fn keep_blocklist(&self) {
        let mut failures = 0;
        let mut wait = Duration::ZERO;
        loop {
            tokio::select! {
                _ = self.shutdown.cancelled() => return,
                // Another address, loaded already when it was saved, or none.
                _ = self.blocklist_changed.notified() => {
                    failures = 0;
                    wait = REFRESH;
                    continue;
                }
                _ = tokio::time::sleep(wait) => {}
            }
            wait = REFRESH;
            let Some(source) = self.blocklist_source() else {
                continue;
            };
            let loaded = tokio::select! {
                _ = self.shutdown.cancelled() => return,
                loaded = fetch_blocklist(&source) => loaded,
            };
            match loaded {
                Ok(list) => {
                    failures = 0;
                    let _options = self.options_lock.lock().await;
                    // Saved options may have named another list while this one loaded.
                    if self.blocklist_source().as_ref() == Some(&source) {
                        self.install_blocklist(&source, list);
                    }
                }
                Err(e) => {
                    failures += 1;
                    wait = retry_in(failures);
                    tracing::warn!("{e:#}. The next try is in {} s", wait.as_secs());
                }
            }
        }
    }
}

/// Loads a blocklist (an http(s) URL is fetched over the regular network with a client of its
/// own, never Air's).
pub(super) async fn fetch_blocklist(source: &str) -> anyhow::Result<IpRanges> {
    let load = async {
        let list = IpRanges::load(source).await?;
        // A page with an error in place of the list, for one.
        ensure!(!list.is_empty(), "there are no IP ranges in it");
        Ok(list)
    };
    tokio::time::timeout(Duration::from_secs(120), load)
        .await
        .map_err(|_| {
            anyhow!(
                "The blocklist at {} did not load within 2 minutes. Check the address",
                sanitize(source)
            )
        })?
        .map_err(|e| {
            anyhow!(
                "Could not load the blocklist from {}: {}. Check the address or the file",
                sanitize(source),
                sanitize(&format!("{e:#}"))
            )
        })
}

#[cfg(test)]
mod tests {
    use super::retry_in;

    #[test]
    fn the_pauses_grow_to_an_hour() {
        let secs: Vec<u64> = (1..10).map(|n| retry_in(n).as_secs()).collect();
        assert_eq!(secs, [3, 9, 27, 81, 243, 729, 2187, 3600, 3600]);
        assert_eq!(retry_in(u32::MAX).as_secs(), 3600);
    }
}
