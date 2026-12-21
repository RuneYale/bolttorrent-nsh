//! Domain operations used by desktop windows.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, anyhow};
use bolttorrent_core::{
    AdapterRow, AddRequest, Batch, Category, ChartSpan, CreateRequest, Created, DailyArchive,
    DayTotals, EncryptionMode, EngineOptions, Event, FilePriority, FileRow, History, Kind,
    PeerDetail, Preview, SessionStats, Snapshot, Source, SpeedMode, TorrentInfo, TorrentMeta,
    TrackerListRow, UploadDays, WindowShare,
};

use crate::{AppSettings, LogLine, Services, automation, sys};

/// A .torrent export selected before the window asks where to write it.
pub struct TorrentExport(Export);

enum Export {
    File(PathBuf),
    Cached(Vec<u8>),
}

impl TorrentExport {
    pub fn write_to(self, path: &Path) -> Result<()> {
        match self.0 {
            Export::File(from) => std::fs::copy(from, path).map(|_| ()),
            Export::Cached(bytes) => std::fs::write(path, bytes),
        }
        .map_err(|e| anyhow!("Could not write {}: {e}", path.display()))
    }
}

impl Services {
    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.state.engine.snapshot()
    }

    pub fn history(&self, span: ChartSpan) -> History {
        self.state.engine.history(span)
    }

    pub fn upload_days(&self, hash: &str) -> UploadDays {
        self.state.engine.upload_days(hash)
    }

    pub fn minutes(&self, hash: &str) -> Vec<u64> {
        self.state.engine.minutes(hash)
    }

    pub fn window_shares(
        &self,
        span: ChartSpan,
        from_unix: u64,
        to_unix: u64,
    ) -> Vec<WindowShare> {
        self.state.engine.window(span, from_unix, to_unix)
    }

    pub fn events(&self) -> Vec<Event> {
        self.state.engine.events()
    }

    pub fn daily(&self) -> (Vec<(String, DayTotals)>, DailyArchive) {
        self.state.engine.daily()
    }

    pub fn files(&self, hash: &str) -> Result<Vec<FileRow>> {
        self.state.engine.files(hash)
    }

    pub fn haves(&self, hash: &str) -> Result<(Vec<u8>, u32)> {
        self.state.engine.haves(hash)
    }

    pub async fn preview(
        &self,
        source: Source,
        air_folder: Option<PathBuf>,
        kind: Kind,
    ) -> Result<Preview> {
        self.state
            .engine
            .preview_for(kind, source, air_folder)
            .await
    }

    pub async fn add(&self, req: AddRequest) -> Result<String> {
        let link = match &req.source {
            Source::Magnet(l) | Source::Url(l) => Some(l.clone()),
            _ => None,
        };
        let added = self.state.engine.add_request(req).await;
        // As a rule does it: an article whose torrent was in the list already is done too.
        let done = match &added {
            Ok(_) => true,
            Err(e) => format!("{e:#}").contains("already in the list"),
        };
        if let Some(link) = link.filter(|_| done) {
            let hash = added.as_ref().ok().map(String::as_str);
            self.state.rss.mark_link_downloaded(&link, hash);
        }
        added
    }

    pub async fn set_paused(&self, hash: &str, paused: bool) -> Result<()> {
        self.state.engine.set_paused(hash, paused).await
    }

    /// Pauses or resumes the torrents named (`Engine::set_paused_many`).
    pub async fn set_paused_many(&self, hashes: Vec<String>, paused: bool) -> Result<Batch> {
        self.state.engine.set_paused_many(hashes, paused).await
    }

    /// "Pause all" and "Resume all" of one network, or of both (`Engine::pause_all`).
    pub async fn pause_all(&self, kind: Option<Kind>, paused: bool) -> Result<Batch> {
        let batch = self.state.engine.pause_all(kind, paused).await?;
        tracing::info!(
            "{} {} torrents",
            if paused { "Paused" } else { "Resumed" },
            batch.done.len()
        );
        Ok(batch)
    }

    /// A notification in the window's own words (nothing in background checks).
    pub fn tell(&self, title: &'static str, text: String) {
        crate::notify::show(&self.state, title, text);
    }

    pub async fn recheck_many(&self, hashes: Vec<String>) -> Result<Batch> {
        self.state.engine.recheck_many(hashes).await
    }

    pub async fn remove_many(&self, hashes: Vec<String>, delete_files: bool) -> Result<Batch> {
        self.state.engine.remove_many(hashes, delete_files, true).await
    }

    pub async fn set_torrents_meta(&self, edits: Vec<TorrentMeta>) -> Result<Batch> {
        self.state.engine.set_torrents_meta(edits).await
    }

    pub async fn recheck(&self, hash: &str) -> Result<()> {
        self.state.engine.recheck(hash).await
    }

    pub async fn remove(&self, hash: &str, delete_files: bool) -> Result<()> {
        self.state.engine.remove(hash, delete_files).await
    }

    pub async fn set_files(&self, hash: &str, files: Vec<usize>) -> Result<()> {
        self.state.engine.set_only_files(hash, files).await
    }

    pub async fn move_in_queue(&self, hash: &str, pos: usize) -> Result<()> {
        self.state.engine.move_in_queue(hash, pos).await
    }

    pub async fn set_ratio(&self, hash: &str, ratio: Option<f32>) -> Result<()> {
        self.state.engine.set_ratio_limit(hash, ratio).await
    }

    pub async fn set_speed_mode(&self, mode: SpeedMode) -> Result<()> {
        self.state.engine.set_speed_mode(mode).await
    }

    pub async fn set_max_active(&self, n: u32) -> Result<()> {
        self.state.engine.set_max_active(n.clamp(1, 10)).await
    }

    pub async fn set_default_ratio(&self, ratio: Option<f32>) -> Result<()> {
        self.state.engine.set_default_ratio(ratio).await
    }

    pub fn peers(&self, hash: &str) -> Result<Vec<PeerDetail>> {
        let mut rows = self.state.engine.peers(hash)?;
        crate::peerinfo::enrich(&self.state, hash, &mut rows);
        Ok(rows)
    }

    /// How many connected peers have each piece; empty while the torrent is not running.
    pub fn piece_availability(&self, hash: &str) -> Result<Vec<u32>> {
        self.state.engine.piece_availability(hash)
    }

    /// The torrent's HTTP sources (web seeds).
    pub fn web_seeds(&self, hash: &str) -> Result<Vec<bolttorrent_core::web_seeds::HttpSource>> {
        self.state.engine.web_seeds(hash)
    }

    pub async fn set_web_seeds(
        &self,
        hash: &str,
        urls: Vec<bolttorrent_core::web_seeds::HttpSource>,
    ) -> Result<()> {
        self.state.engine.set_web_seeds(hash, urls).await
    }

    pub fn session_stats(&self) -> SessionStats {
        self.state.engine.session_stats()
    }

    /// The limits the schedule replaced, while its hours are on.
    pub fn schedule_now(&self) -> Option<crate::schedule::ScheduleNow> {
        let sched = self.state.settings.lock().schedule.clone();
        self.state.schedule.now(&sched)
    }

    /// The limits outside the schedule's hours. While those are on, they wait for their end;
    /// else they act at once.
    pub async fn set_normal_limits(&self, up_kib: Option<u32>, down_kib: Option<u32>) -> Result<()> {
        let set = |k: Option<u32>| k.filter(|&k| k > 0);
        if self.state.schedule.set_normal((set(up_kib), set(down_kib)))? {
            return Ok(());
        }
        self.set_limits(up_kib, down_kib).await
    }

    pub async fn set_limits(
        &self,
        upload_kib: Option<u32>,
        download_kib: Option<u32>,
    ) -> Result<()> {
        self.state.engine.set_limits(upload_kib, download_kib).await
    }

    pub async fn set_ports(&self, air: Option<i64>, intake: Option<i64>) -> Result<()> {
        self.state.engine.set_ports(air, intake).await
    }

    pub fn adapters(&self) -> Result<Vec<AdapterRow>> {
        self.state.engine.adapters()
    }

    pub async fn set_air_adapter(&self, name: Option<String>) -> Result<()> {
        self.state.engine.set_air_adapter(name).await
    }

    pub async fn set_intake_adapter(&self, name: Option<String>) -> Result<()> {
        self.state.engine.set_intake_adapter(name).await
    }

    pub async fn set_network(
        &self,
        kind: Kind,
        dht: bool,
        utp: bool,
        lsd: bool,
        upnp: bool,
    ) -> Result<()> {
        self.state
            .engine
            .set_network(kind, dht, utp, lsd, upnp)
            .await
    }

    pub async fn set_encryption(&self, kind: Kind, mode: EncryptionMode) -> Result<()> {
        self.state.engine.set_encryption(kind, mode).await
    }

    pub async fn set_super_seeding(&self, hash: &str, on: bool) -> Result<()> {
        self.state.engine.set_super_seeding(hash, on).await
    }

    pub async fn create_torrent(&self, req: CreateRequest) -> Result<Created> {
        let created = self.state.engine.create_torrent(req).await?;
        crate::achievements::note_created(&self.state);
        Ok(created)
    }

    pub fn create_progress(&self) -> Option<(u64, u64)> {
        self.state.engine.create_progress()
    }

    /// Stops the torrent being created.
    pub fn cancel_create(&self) {
        self.state.engine.cancel_create()
    }

    pub async fn set_torrent_limits(
        &self,
        hash: &str,
        up_kib: Option<u32>,
        down_kib: Option<u32>,
        peer_limit: Option<u32>,
    ) -> Result<()> {
        self.state
            .engine
            .set_torrent_limits(hash, up_kib, down_kib, peer_limit)
            .await
    }

    pub async fn set_file_priority(
        &self,
        hash: &str,
        indices: Vec<usize>,
        priority: FilePriority,
    ) -> Result<()> {
        self.state
            .engine
            .set_file_priority(hash, indices, priority)
            .await
    }

    pub fn trackers(&self, hash: &str) -> Result<Vec<TrackerListRow>> {
        self.state.engine.trackers(hash)
    }

    pub async fn add_trackers(&self, hash: &str, urls: Vec<String>) -> Result<()> {
        self.state.engine.add_trackers(hash, urls).await
    }

    pub async fn remove_tracker(
        &self,
        hash: &str,
        id: u64,
    ) -> Result<bolttorrent_core::RemovedTracker> {
        self.state.engine.remove_tracker(hash, id).await
    }

    pub async fn restore_tracker(
        &self,
        hash: &str,
        tracker: bolttorrent_core::RemovedTracker,
    ) -> Result<()> {
        self.state.engine.restore_tracker(hash, tracker).await
    }

    pub fn reannounce(&self, hash: &str) -> Result<()> {
        self.state.engine.reannounce(hash)
    }

    pub async fn move_storage(&self, hash: &str, folder: PathBuf) -> Result<()> {
        self.state.engine.move_storage(hash, folder).await
    }

    /// Air: seed from the folder the owner moved the files to.
    pub async fn relocate(&self, hash: &str, folder: PathBuf) -> Result<()> {
        self.state.engine.relocate(hash, folder).await
    }

    pub async fn set_seed_limits(
        &self,
        hash: &str,
        ratio: Option<f32>,
        seed_time_mins: Option<u32>,
    ) -> Result<()> {
        self.state
            .engine
            .set_seed_limits(hash, ratio, seed_time_mins)
            .await
    }

    pub async fn set_forced(&self, hash: &str, forced: bool) -> Result<()> {
        self.state.engine.set_forced(hash, forced).await
    }

    pub async fn set_torrent_meta(
        &self,
        hash: &str,
        name: Option<String>,
        category: Option<String>,
        tags: Vec<String>,
    ) -> Result<()> {
        self.state
            .engine
            .set_torrent_meta(hash, name, category, tags)
            .await
    }

    pub fn torrent_info(&self, hash: &str) -> Result<TorrentInfo> {
        self.state.engine.torrent_info(hash)
    }

    pub fn magnet_link(&self, hash: &str) -> Result<String> {
        self.state.engine.magnet_link(hash)
    }

    pub async fn set_engine_options(&self, opts: EngineOptions) -> Result<()> {
        self.state.engine.set_engine_options(opts).await
    }

    pub async fn set_categories(&self, categories: Vec<Category>) -> Result<()> {
        self.state.engine.set_categories(categories).await
    }

    /// Renames a category for its torrents, the watched folders and the RSS rules.
    pub async fn rename_category(&self, from: &str, to: &str) -> Result<()> {
        self.state.engine.rename_category(from, to).await?;
        self.state.rss.rename_category(from, to.trim())?;
        Ok(())
    }

    pub async fn restore_categories(
        &self,
        categories: Vec<Category>,
        filed: Vec<bolttorrent_core::adding::Filed>,
    ) -> Result<()> {
        self.state.engine.restore_categories(categories, filed).await
    }

    pub async fn ban_peer(&self, addr: &str) -> Result<()> {
        self.state.engine.ban_peer(addr).await
    }

    pub async fn unban_peer(&self, ip: &str) -> Result<()> {
        self.state.engine.unban_peer(ip).await
    }

    /// qBittorrent's adding options (Settings → Downloads).
    pub async fn set_adding(&self, adding: bolttorrent_core::AddingSettings) -> Result<()> {
        self.state.engine.set_adding(adding).await
    }

    /// Automatic torrent management of one download.
    pub async fn set_auto_tmm(&self, hash: &str, on: bool) -> Result<()> {
        self.state.engine.set_auto_tmm(hash, on).await
    }

    pub fn app_settings(&self) -> AppSettings {
        self.state.settings.lock().clone()
    }

    pub async fn set_app_settings(&self, settings: AppSettings) -> Result<()> {
        self.edit_app_settings(|_| Ok(settings)).await
    }

    /// Puts what differs between `base` and `next` into the settings as they are now: a window
    /// that read them earlier changes only what it meant to.
    pub async fn change_app_settings(&self, base: AppSettings, next: AppSettings) -> Result<()> {
        self.edit_app_settings(move |now| Ok(crate::state::merged(now, &base, &next)))
            .await
    }

    /// Updates the latest settings in place, including edits from older clients.
    pub async fn edit_app_settings(
        &self,
        edit: impl FnOnce(&AppSettings) -> Result<AppSettings>,
    ) -> Result<()> {
        let _turn = self.state.settings_lock.lock().await;
        let before = self.app_settings();
        let mut next = edit(&before)?;
        if next.api_port < 1024 {
            next.api_port = before.api_port;
        }
        let retry = next.api_enabled && self.state.api_task.lock().is_none();
        let change_api = before.api_enabled != next.api_enabled
            || (next.api_enabled && before.api_port != next.api_port)
            || retry;
        let listener = if change_api && next.api_enabled {
            match self
                .state
                .rt
                .spawn(crate::server::bind_api(next.api_port))
                .await?
            {
                Ok(listener) => Some(listener),
                // A port already occupied at startup should not block unrelated edits.
                Err(_) if before.api_enabled && before.api_port == next.api_port => None,
                Err(e) => return Err(e),
            }
        } else {
            None
        };
        // Windows integration can fail after the settings themselves have been saved.
        let result = automation::apply_settings(&self.state, |_| Ok(next));
        let saved = self.app_settings();
        if saved.api_enabled != before.api_enabled
            || (saved.api_enabled && saved.api_port != before.api_port)
            || (saved.api_enabled && retry && listener.is_some() && result.is_ok())
        {
            crate::replace_api(&self.state, listener).await;
        }
        if saved.download_dir != before.download_dir {
            crate::sync_save_path(&self.state).await;
        }
        result
    }

    pub async fn free_space(&self, path: PathBuf) -> Option<u64> {
        self.state
            .rt
            .spawn_blocking(move || sys::free_space(&path))
            .await
            .ok()
            .flatten()
    }

    pub async fn reveal(&self, path: PathBuf) -> Result<()> {
        self.state
            .rt
            .spawn_blocking(move || sys::reveal(&path))
            .await??;
        Ok(())
    }

    pub fn cancel_after_done(&self) {
        self.state.cancel_after_done(None);
    }

    pub async fn add_peers(&self, hash: &str, peers: Vec<String>) -> Result<usize> {
        let mut addrs = Vec::new();
        for p in &peers {
            addrs.push(
                p.trim().parse::<std::net::SocketAddr>().map_err(|_| {
                    anyhow!("Invalid address: {p}. Use an address like 1.2.3.4:51413")
                })?,
            );
        }
        self.state.engine.add_peers(hash, addrs).await
    }

    pub fn save_torrent(&self, hash: &str) -> Result<TorrentExport> {
        Ok(TorrentExport(Export::File(
            self.state.engine.torrent_file(hash)?,
        )))
    }

    pub fn save_cached_torrent(&self, info_hash: &str) -> Result<TorrentExport> {
        let bytes =
            self.state.engine.cached_torrent(info_hash).context(
                "The file list for this link is no longer available. Open the link again",
            )?;
        Ok(TorrentExport(Export::Cached(bytes)))
    }

    pub fn stream_url(&self, hash: &str, file_index: usize) -> Result<String> {
        let streams = self.state.streams.lock();
        let s = streams
            .as_ref()
            .context("Player is still starting. Try again in a second")?;
        Ok(s.stream_url(hash, file_index))
    }

    /// Writes a playlist to the temporary files and opens it in the default player.
    pub async fn open_in_player(&self, hash: &str, file_index: Option<usize>) -> Result<()> {
        let streams = self
            .state
            .streams
            .lock()
            .clone()
            .context("Player is still starting. Try again in a second")?;
        let url = |i: usize| streams.stream_url(hash, i);
        let body = match file_index {
            Some(i) => format!("#EXTM3U\n{}\n", url(i)),
            None => crate::server::playlist(&self.state, hash, url)?,
        };
        let file = std::env::temp_dir().join(format!(
            "bolttorrent-{}-{}.m3u8",
            &hash[..8.min(hash.len())],
            file_index.map_or("all".to_owned(), |i| i.to_string())
        ));
        std::fs::write(&file, body).map_err(|e| anyhow!("Could not write playlist: {e}"))?;
        sys::shell_open(&file).map_err(|e| {
            if cfg!(target_os = "macos") {
                anyhow!(
                    "macOS could not find an app for .m3u8 files ({e}). Install a player such as VLC or IINA"
                )
            } else {
                anyhow!(
                    "Windows could not find an app for .m3u8 files ({e}). Install a player such as VLC"
                )
            }
        })
    }

    pub fn logs(&self) -> Vec<LogLine> {
        self.state.logging.buffer.all()
    }
}
