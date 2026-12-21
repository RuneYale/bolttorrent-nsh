//! The GPUI window's adapter to the shared BoltTorrent services.

use std::{
    future::Future,
    path::{Path, PathBuf},
    sync::Arc,
};

use bolttorrent_core as core;
use bolttorrent_services::{self as service, ServiceEvent, Services};
use tokio::{runtime::Handle, sync::broadcast::error::RecvError};

use super::*;
use crate::api::WindowAction;

pub struct LiveBackend {
    services: Services,
    rt: Handle,
    events: async_channel::Receiver<BackendEvent>,
}

impl LiveBackend {
    pub fn new(
        services: Services,
        rt: Handle,
        window: async_channel::Sender<WindowAction>,
    ) -> Arc<Self> {
        let (tx, events) = async_channel::unbounded();
        let source = services.subscribe();
        let live = services.clone();
        rt.spawn(relay(source, tx, window, move |s| snapshot(&live, s)));
        Arc::new(Self {
            services,
            rt,
            events,
        })
    }

    fn call<T, F>(&self, f: impl FnOnce(Services) -> F + Send + 'static) -> Call<T>
    where
        T: Send + 'static,
        F: Future<Output = anyhow::Result<T>> + Send + 'static,
    {
        let services = self.services.clone();
        let task = self.rt.spawn(async move { f(services).await });
        Box::pin(async move { task.await? })
    }
}

/// Passes the services' events on to the window, for as long as either of them lives.
async fn relay(
    mut source: tokio::sync::broadcast::Receiver<ServiceEvent>,
    tx: async_channel::Sender<BackendEvent>,
    window: async_channel::Sender<WindowAction>,
    snapshot_of: impl Fn(&core::Snapshot) -> Snapshot,
) {
    loop {
        let event = tokio::select! {
            _ = tx.closed() => break,
            event = source.recv() => event,
        };
        let update = match event {
            Ok(ServiceEvent::Snapshot(s)) => {
                BackendEvent::Snapshot(Arc::new(snapshot_of(&s)))
            }
            Ok(ServiceEvent::Log(lines)) => {
                BackendEvent::Log(lines.into_iter().map(log_line).collect())
            }
            Ok(ServiceEvent::RssChanged) => BackendEvent::RssChanged,
            Ok(ServiceEvent::AfterDone { action, seconds }) => BackendEvent::AfterDone {
                action: action.into(),
                seconds,
            },
            Ok(ServiceEvent::AfterDoneCancelled) => BackendEvent::AfterDoneCancelled,
            Ok(ServiceEvent::AfterDoneOver) => BackendEvent::AfterDoneOver,
            Ok(ServiceEvent::OpenItems(items)) => BackendEvent::Opened(items),
            Ok(ServiceEvent::DiskGuardPaused { volume }) => {
                BackendEvent::DiskGuardPaused(volume)
            }
            Ok(ServiceEvent::ShowRequested) => {
                let _ = window.try_send(WindowAction::Show);
                continue;
            }
            Ok(ServiceEvent::AppSettingsChanged) => {
                let _ = window.try_send(WindowAction::SettingsChanged);
                continue;
            }
            Ok(ServiceEvent::ExitRequested) => {
                let _ = window.try_send(WindowAction::Exit);
                continue;
            }
            Ok(ServiceEvent::Achievements(list)) => BackendEvent::Achievements(list),
            Ok(ServiceEvent::Update(v)) => BackendEvent::Update(v),
            Err(RecvError::Lagged(n)) => {
                tracing::warn!("The window missed {n} service events");
                continue;
            }
            Err(RecvError::Closed) => break,
        };
        if tx.try_send(update).is_err() {
            break;
        }
    }
}

impl Backend for LiveBackend {
    fn is_demo(&self) -> bool {
        false
    }

    fn update_view(&self) -> UpdateView {
        self.services.update_view()
    }

    fn check_update(&self) -> Call<()> {
        self.services.check_update();
        ready(Ok(()))
    }

    fn download_update(&self) -> Call<()> {
        self.services.download_update();
        ready(Ok(()))
    }

    fn cancel_update(&self) -> Call<()> {
        self.services.cancel_update();
        ready(Ok(()))
    }

    fn install_update(&self, minimized: bool) -> Call<()> {
        self.call(async move |s| {
            s.install_update(service::update::Relaunch { minimized })
                .await
                .map_err(|f| anyhow::anyhow!("{f:?}"))
        })
    }

    fn busy(&self) -> bool {
        self.services.busy()
    }

    fn events(&self) -> async_channel::Receiver<BackendEvent> {
        self.events.clone()
    }

    fn snapshot(&self) -> Call<Snapshot> {
        self.call(async move |s| Ok(snapshot(&s, &s.snapshot())))
    }

    fn history(&self, span: ChartSpan) -> Call<History> {
        self.call(async move |s| Ok(s.history(span)))
    }

    fn window(&self, span: ChartSpan, from_unix: u64, to_unix: u64) -> Call<Vec<WindowShare>> {
        self.call(async move |s| Ok(s.window_shares(span, from_unix, to_unix)))
    }

    fn engine_events(&self) -> Call<Vec<EngineEvent>> {
        self.call(async move |s| Ok(s.events().into_iter().map(Into::into).collect()))
    }

    fn daily(&self) -> Call<DailyHistory> {
        self.call(async move |s| {
            let (days, archive) = s.daily();
            Ok(DailyHistory {
                days: days
                    .into_iter()
                    .map(|(date, d)| DayTotal {
                        date,
                        up: d.up,
                        down: d.down,
                        peak: d.peak.map(|peak| DayPeak {
                            bytes_per_sec: peak.bytes_per_sec,
                            at_unix: peak.at_unix,
                            kind: peak.kind.into(),
                        }),
                        air: d.air,
                        hours: d.hours,
                        peers_max: d.peers_max,
                    })
                    .collect(),
                archive,
            })
        })
    }

    fn files(&self, hash: &str) -> Call<Vec<FileRow>> {
        let hash = hash.to_owned();
        self.call(async move |s| Ok(s.files(&hash)?.into_iter().map(Into::into).collect()))
    }

    fn haves(&self, hash: &str) -> Call<Haves> {
        let hash = hash.to_owned();
        self.call(async move |s| {
            let (bits, pieces) = s.haves(&hash)?;
            Ok(Haves { bits, pieces })
        })
    }

    fn minutes(&self, hash: &str) -> Call<Vec<u64>> {
        let hash = hash.to_owned();
        self.call(async move |s| Ok(s.minutes(&hash)))
    }

    fn upload_days(&self, hash: &str) -> Call<UploadDays> {
        let hash = hash.to_owned();
        self.call(async move |s| Ok(s.upload_days(&hash)))
    }

    fn preview(&self, source: Source, air_folder: Option<String>, kind: Kind) -> Call<Preview> {
        self.call(async move |s| {
            s.preview(source.into(), air_folder.map(PathBuf::from), kind.into())
                .await
                .map(Into::into)
        })
    }

    fn add(&self, req: AddRequest) -> Call<String> {
        self.call(async move |s| {
            s.add(core::AddRequest {
                source: req.source.into(),
                kind: req.kind.into(),
                folder: req.folder.into(),
                only_files: req.only_files.map(indices),
                start_paused: req.start_paused,
                ratio_limit: req.ratio_limit,
                opts: req.opts,
            })
            .await
        })
    }

    fn set_paused(&self, hashes: Vec<String>, paused: bool) -> Call<Batch> {
        self.call(async move |s| s.set_paused_many(hashes, paused).await)
    }

    fn pause_all(&self, kind: Option<Kind>, paused: bool) -> Call<Batch> {
        self.call(async move |s| s.pause_all(kind.map(Into::into), paused).await)
    }

    fn recheck(&self, hash: &str) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| s.recheck(&hash).await)
    }

    fn recheck_many(&self, hashes: Vec<String>) -> Call<Batch> {
        self.call(async move |s| s.recheck_many(hashes).await)
    }

    fn remove_many(&self, hashes: Vec<String>, delete_files: bool) -> Call<Batch> {
        self.call(async move |s| s.remove_many(hashes, delete_files).await)
    }

    fn set_files(&self, hash: &str, files: Vec<u32>) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| s.set_files(&hash, indices(files)).await)
    }

    fn move_in_queue(&self, hash: &str, pos: u32) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| s.move_in_queue(&hash, pos as usize).await)
    }

    fn set_ratio(&self, hash: &str, ratio: Option<f32>) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| s.set_ratio(&hash, ratio).await)
    }

    fn set_speed_mode(&self, mode: SpeedMode) -> Call<()> {
        self.call(async move |s| s.set_speed_mode(mode.into()).await)
    }

    fn set_max_active(&self, n: u32) -> Call<()> {
        self.call(async move |s| s.set_max_active(n).await)
    }

    fn set_default_ratio(&self, ratio: Option<f32>) -> Call<()> {
        self.call(async move |s| s.set_default_ratio(ratio).await)
    }

    fn peers(&self, hash: &str) -> Call<Vec<PeerDetail>> {
        let hash = hash.to_owned();
        self.call(async move |s| Ok(s.peers(&hash)?.into_iter().map(Into::into).collect()))
    }

    fn session_stats(&self) -> Call<SessionStats> {
        self.call(async move |s| Ok(s.session_stats().into()))
    }

    fn set_limits(&self, upload_kib: Option<u32>, download_kib: Option<u32>) -> Call<()> {
        self.call(async move |s| s.set_limits(upload_kib, download_kib).await)
    }

    fn set_normal_limits(&self, upload_kib: Option<u32>, download_kib: Option<u32>) -> Call<()> {
        self.call(async move |s| s.set_normal_limits(upload_kib, download_kib).await)
    }

    fn set_network(&self, kind: Kind, net: NetworkSettings) -> Call<()> {
        self.call(async move |s| {
            s.set_network(kind.into(), net.dht, net.utp, net.lsd, net.upnp)
                .await
        })
    }

    fn add_peers(&self, hash: &str, peers: Vec<String>) -> Call<u32> {
        let hash = hash.to_owned();
        self.call(async move |s| Ok(s.add_peers(&hash, peers).await?.try_into()?))
    }

    fn save_torrent(&self, hash: &str, to: String) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| {
            let export = s.save_torrent(&hash)?;
            tokio::task::spawn_blocking(move || export.write_to(Path::new(&to))).await?
        })
    }

    fn save_cached_torrent(&self, info_hash: &str, to: String) -> Call<()> {
        let hash = info_hash.to_owned();
        self.call(async move |s| {
            let export = s.save_cached_torrent(&hash)?;
            tokio::task::spawn_blocking(move || export.write_to(Path::new(&to))).await?
        })
    }

    fn create_torrent(&self, req: CreateRequest) -> Call<Created> {
        self.call(async move |s| {
            let piece_length = req.piece_length.map(u32::try_from).transpose()?;
            s.create_torrent(core::CreateRequest {
                path: req.path.into(),
                name: req.name,
                trackers: req.trackers,
                private: req.private,
                piece_length,
                comment: req.comment,
                output: req.output.into(),
                seed: req.seed.map(Into::into),
                format: match req.format {
                    TorrentFormat::V1 => core::TorrentFormat::V1,
                    TorrentFormat::V2 => core::TorrentFormat::V2,
                    TorrentFormat::Hybrid => core::TorrentFormat::Hybrid,
                },
                tracker_tiers: req.tracker_tiers,
                web_seeds: req.web_seeds,
                source: req.source,
                ignore_dotfiles: req.ignore_dotfiles,
                align_files_from: req.align_files_from,
            })
            .await
            .map(Into::into)
        })
    }

    fn create_progress(&self) -> Call<Option<(u64, u64)>> {
        self.call(async move |s| Ok(s.create_progress()))
    }

    fn cancel_create(&self) -> Call<()> {
        self.call(async move |s| {
            s.cancel_create();
            Ok(())
        })
    }

    fn open_in_player(&self, hash: &str, file_index: Option<u32>) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| {
            s.open_in_player(&hash, file_index.map(|i| i as usize))
                .await
        })
    }

    fn logs(&self) -> Call<Vec<LogLine>> {
        self.call(async move |s| Ok(s.logs().into_iter().map(log_line).collect()))
    }

    fn damaged_settings(&self) -> Option<String> {
        let copy = self.services.damaged_settings()?;
        Some(copy.display().to_string())
    }

    fn app_settings(&self) -> Call<AppSettings> {
        self.call(async move |s| Ok(s.app_settings().into()))
    }

    fn set_app_settings(&self, s: AppSettings) -> Call<()> {
        self.call(async move |services| services.set_app_settings(s.into()).await)
    }

    fn edit_app_settings(&self, base: AppSettings, next: AppSettings) -> Call<()> {
        self.call(async move |s| s.change_app_settings(base.into(), next.into()).await)
    }

    fn free_space(&self, path: &str) -> Call<Option<u64>> {
        let path = PathBuf::from(path);
        self.call(async move |s| Ok(s.free_space(path).await))
    }

    fn reveal(&self, path: &str) -> Call<()> {
        let path = PathBuf::from(path);
        self.call(async move |s| s.reveal(path).await)
    }

    fn cancel_after_done(&self) -> Call<()> {
        self.call(async move |s| {
            s.cancel_after_done();
            Ok(())
        })
    }

    fn set_torrent_limits(
        &self,
        hash: &str,
        up_kib: Option<u32>,
        down_kib: Option<u32>,
        peer_limit: Option<u32>,
    ) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| {
            s.set_torrent_limits(&hash, up_kib, down_kib, peer_limit)
                .await
        })
    }

    fn set_file_priority(&self, hash: &str, files: Vec<u32>, priority: Priority) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| {
            s.set_file_priority(&hash, indices(files), priority.into())
                .await
        })
    }

    fn trackers(&self, hash: &str) -> Call<Vec<TrackerRow>> {
        let hash = hash.to_owned();
        self.call(async move |s| Ok(s.trackers(&hash)?.into_iter().map(Into::into).collect()))
    }

    fn add_trackers(&self, hash: &str, urls: Vec<String>) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| s.add_trackers(&hash, urls).await)
    }

    fn remove_tracker(&self, hash: &str, id: u64) -> Call<RemovedTracker> {
        let hash = hash.to_owned();
        self.call(async move |s| s.remove_tracker(&hash, id).await)
    }

    fn restore_tracker(&self, hash: &str, tracker: RemovedTracker) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| s.restore_tracker(&hash, tracker).await)
    }

    fn reannounce(&self, hash: &str) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| s.reannounce(&hash))
    }

    fn move_storage(&self, hash: &str, folder: String) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| s.move_storage(&hash, folder.into()).await)
    }

    fn relocate(&self, hash: &str, folder: String) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| s.relocate(&hash, folder.into()).await)
    }

    fn set_forced(&self, hash: &str, forced: bool) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| s.set_forced(&hash, forced).await)
    }

    fn set_torrent_meta(
        &self,
        hash: &str,
        name: Option<String>,
        category: Option<String>,
        tags: Vec<String>,
    ) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| s.set_torrent_meta(&hash, name, category, tags).await)
    }

    fn set_torrents_meta(&self, edits: Vec<TorrentMeta>) -> Call<Batch> {
        self.call(async move |s| s.set_torrents_meta(edits).await)
    }

    fn torrent_info(&self, hash: &str) -> Call<TorrentInfo> {
        let hash = hash.to_owned();
        self.call(async move |s| s.torrent_info(&hash).map(Into::into))
    }

    fn magnet_link(&self, hash: &str) -> Call<String> {
        let hash = hash.to_owned();
        self.call(async move |s| s.magnet_link(&hash))
    }

    fn set_engine_options(&self, o: EngineOptions) -> Call<()> {
        fn text(s: Option<String>) -> Option<String> {
            s.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
        }
        self.call(async move |s| {
            s.set_engine_options(core::EngineOptions {
                peer_limit_global: o.peer_limit_global,
                peer_limit_default: o.peer_limit_default,
                max_active_seeds: o.max_active_seeds,
                default_seed_time_mins: o.default_seed_time_mins,
                move_completed_to: text(o.move_completed_to).map(PathBuf::from),
                blocklist: text(o.blocklist),
                intake_proxy: text(o.intake_proxy),
            })
            .await
        })
    }

    fn set_categories(&self, categories: Vec<Category>) -> Call<()> {
        self.call(async move |s| s.set_categories(core_categories(categories)).await)
    }

    fn rename_category(&self, from: &str, to: &str) -> Call<()> {
        let (from, to) = (from.to_owned(), to.to_owned());
        self.call(async move |s| s.rename_category(&from, &to).await)
    }

    fn restore_categories(&self, categories: Vec<Category>, filed: Vec<Filed>) -> Call<()> {
        self.call(async move |s| s.restore_categories(core_categories(categories), filed).await)
    }

    fn ban_peer(&self, addr: &str) -> Call<()> {
        let addr = addr.to_owned();
        self.call(async move |s| s.ban_peer(&addr).await)
    }

    fn set_encryption(&self, kind: Kind, mode: Encryption) -> Call<()> {
        self.call(async move |s| s.set_encryption(kind.into(), mode.into()).await)
    }

    fn set_super_seeding(&self, hash: &str, on: bool) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| s.set_super_seeding(&hash, on).await)
    }

    fn set_ports(&self, air: Option<u16>, intake: Option<u16>) -> Call<()> {
        self.call(async move |s| s.set_ports(air.map(i64::from), intake.map(i64::from)).await)
    }

    fn adapters(&self) -> Call<Vec<AdapterInfo>> {
        self.call(async move |s| Ok(s.adapters()?.into_iter().map(Into::into).collect()))
    }

    fn set_air_adapter(&self, name: Option<String>) -> Call<()> {
        self.call(async move |s| s.set_air_adapter(name).await)
    }

    fn set_intake_adapter(&self, name: Option<String>) -> Call<()> {
        self.call(async move |s| s.set_intake_adapter(name).await)
    }

    fn qb_look(&self) -> Call<QbLook> {
        self.call(async move |s| s.qb_look().await)
    }

    fn qb_progress(&self) -> Option<(usize, usize)> {
        self.services.qb_progress()
    }

    fn qb_import(&self, stopped: bool) -> Call<QbImported> {
        self.call(async move |s| s.qb_import(stopped).await)
    }

    fn unban_peer(&self, ip: &str) -> Call<()> {
        let ip = ip.to_owned();
        self.call(async move |s| s.unban_peer(&ip).await)
    }

    fn rss_feeds(&self) -> Call<Vec<RssFeed>> {
        self.call(async move |s| Ok(s.rss_feeds().into_iter().map(Into::into).collect()))
    }

    fn rss_add_feed(&self, url: String, name: Option<String>) -> Call<String> {
        self.call(async move |s| s.rss_add_feed(&url, name))
    }

    fn rss_remove_feed(&self, id: &str) -> Call<()> {
        let id = id.to_owned();
        self.call(async move |s| s.rss_remove_feed(&id))
    }

    fn rss_set_feed(&self, id: &str, name: String, enabled: bool) -> Call<()> {
        let id = id.to_owned();
        self.call(async move |s| s.rss_set_feed(&id, Some(name), enabled))
    }

    fn rss_refresh(&self, id: Option<String>) -> Call<()> {
        self.call(async move |s| s.rss_refresh(id).await)
    }

    fn rss_items(&self, feed_id: Option<String>) -> Call<Vec<RssItem>> {
        self.call(async move |s| {
            Ok(s.rss_items(feed_id.as_deref())
                .into_iter()
                .map(Into::into)
                .collect())
        })
    }

    fn rss_rules(&self) -> Call<Vec<RssRule>> {
        self.call(async move |s| Ok(s.rss_rules()))
    }

    fn rss_set_rules(&self, rules: Vec<RssRule>) -> Call<()> {
        self.call(async move |s| s.rss_set_rules(rules).map(|_| ()))
    }

    fn rss_test_rule(&self, rule: RssRule) -> Call<Vec<String>> {
        self.call(async move |s| s.rss_test_rule(&rule))
    }

    fn indexers(&self) -> Call<Vec<Indexer>> {
        self.call(async move |s| Ok(s.indexers()))
    }

    fn set_indexers(&self, indexers: Vec<Indexer>) -> Call<()> {
        self.call(async move |s| s.set_indexers(indexers))
    }

    fn search(&self, query: String, category: Option<String>) -> Call<SearchResponse> {
        self.call(async move |s| s.search(&query, category.as_deref()).await)
    }

    fn associations(&self) -> Call<Associations> {
        self.call(async move |s| s.associations().map(Into::into))
    }

    fn set_associations(&self, a: Associations) -> Call<()> {
        self.call(async move |s| s.set_associations(a.torrent, a.magnet).map(|_| ()))
    }

    fn achievements(&self) -> Call<Vec<AwardState>> {
        self.call(async move |s| Ok(s.achievements()))
    }

    fn achievements_seen(&self, awards: Vec<Award>) -> Call<()> {
        self.call(async move |s| s.achievements_seen(&awards))
    }

    fn achievements_opened(&self) -> Call<()> {
        self.call(async move |s| {
            s.achievements_opened();
            Ok(())
        })
    }

    fn piece_availability(&self, hash: &str) -> Call<Vec<u32>> {
        let hash = hash.to_owned();
        self.call(async move |s| s.piece_availability(&hash))
    }

    fn web_seeds(&self, hash: &str) -> Call<Vec<HttpSource>> {
        let hash = hash.to_owned();
        self.call(async move |s| s.web_seeds(&hash))
    }

    fn set_web_seeds(&self, hash: &str, urls: Vec<HttpSource>) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| s.set_web_seeds(&hash, urls).await)
    }

    fn net_extras(&self) -> Call<NetExtrasView> {
        self.call(async move |s| Ok(s.net_extras()))
    }

    fn set_net_extras(&self, settings: NetExtras) -> Call<()> {
        self.call(async move |s| s.set_net_extras(settings).await)
    }

    fn i2p(&self) -> Call<I2pView> {
        self.call(async move |s| Ok(s.i2p()))
    }

    fn set_i2p(&self, settings: I2pSettings) -> Call<()> {
        self.call(async move |s| s.set_i2p(settings).await)
    }

    fn set_sequential(&self, hash: &str, on: bool) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| s.set_sequential(&hash, on).await)
    }

    fn set_first_last_pieces(&self, hash: &str, on: bool) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| s.set_first_last_pieces(&hash, on).await)
    }

    fn rename_path(&self, hash: &str, from: Vec<String>, new_name: String) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| s.rename_path(&hash, from, new_name).await)
    }

    fn set_disk_options(
        &self,
        preallocate: bool,
        incomplete_folder: Option<String>,
        incomplete_ext: bool,
    ) -> Call<()> {
        self.call(async move |s| {
            s.set_disk_options(preallocate, incomplete_folder, incomplete_ext)
                .await
        })
    }

    fn would_remove(&self, limits: ShareTry) -> Call<Vec<(String, bool)>> {
        self.call(async move |s| Ok(s.would_remove(&limits)))
    }

    fn keep_at_limit(&self, hashes: Vec<String>) -> Call<()> {
        self.call(async move |s| s.keep_at_limit(hashes).await)
    }

    fn set_share_settings(&self, share: ShareSettings) -> Call<()> {
        self.call(async move |s| s.set_share_settings(share).await)
    }

    fn set_peer_rules(&self, rules: PeerRules) -> Call<()> {
        self.call(async move |s| s.set_peer_rules(rules).await)
    }

    fn set_alt_limits(&self, up_kib: Option<u32>, down_kib: Option<u32>) -> Call<()> {
        self.call(async move |s| s.set_alt_limits(up_kib, down_kib).await)
    }

    fn set_share_limits(&self, hash: &str, limits: SeedLimits) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| s.set_share_limits(&hash, limits).await)
    }

    fn set_adding(&self, adding: AddingSettings) -> Call<()> {
        self.call(async move |s| s.set_adding(adding).await)
    }

    fn set_auto_tmm(&self, hash: &str, on: bool) -> Call<()> {
        let hash = hash.to_owned();
        self.call(async move |s| s.set_auto_tmm(&hash, on).await)
    }

    fn webui(&self) -> Call<WebUiView> {
        self.call(async move |s| Ok(s.webui()))
    }

    fn set_webui(&self, settings: WebUiSettings, password: Option<String>) -> Call<()> {
        self.call(async move |s| s.set_webui(settings, password).await)
    }

    fn pause_session(&self, kind: Option<Kind>, paused: bool) -> Call<usize> {
        let kind = kind.map(core::Kind::from);
        self.call(async move |s| s.pause_session(kind, paused).await)
    }

    fn session_paused(&self, kind: Option<Kind>) -> bool {
        self.services.session_paused(kind.map(core::Kind::from))
    }

    fn moves_running(&self) -> bool {
        self.services.moves_running()
    }

    fn hold_new_moves(&self) {
        self.services.hold_new_moves();
    }

    fn set_engine_behaviour(&self, behaviour: EngineBehaviour) -> Call<()> {
        self.call(async move |s| s.set_engine_behaviour(behaviour).await)
    }

    fn alerts(&self) -> Call<Alerts> {
        self.call(async move |s| Ok(s.alerts()))
    }

    fn set_alerts(&self, alerts: Alerts, password: Option<String>) -> Call<()> {
        self.call(async move |s| s.set_alerts(alerts, password))
    }

    fn send_test_mail(&self, mail: Mail, password: Option<String>) -> Call<String> {
        self.call(async move |s| s.send_test_mail(mail, password).await)
    }

    fn rss_options(&self) -> Call<RssOptions> {
        self.call(async move |s| Ok(s.rss_options()))
    }

    fn set_rss_options(&self, options: RssOptions) -> Call<()> {
        self.call(async move |s| s.rss_set_options(options))
    }

    fn rss_folders(&self) -> Call<Vec<String>> {
        self.call(async move |s| Ok(s.rss_folders()))
    }

    fn rss_feed_op(&self, op: FeedOp) -> Call<()> {
        self.call(async move |s| s.rss_feed_op(op))
    }

    fn rss_rules_to_qb(&self, rules: Vec<RssRule>) -> Call<String> {
        self.call(async move |s| s.rss_rules_to_qb(&rules))
    }

    fn rss_rules_from_qb(&self, json: String) -> Call<Vec<RssRule>> {
        self.call(async move |s| s.rss_rules_from_qb(&json))
    }

    fn search_plugins(&self, fresh_python: bool) -> Call<PluginsView> {
        self.call(async move |s| Ok(s.search_plugins(fresh_python).await))
    }

    fn set_plugin_settings(&self, settings: PluginSettings) -> Call<()> {
        self.call(async move |s| s.set_plugin_settings(settings))
    }

    fn set_plugin_enabled(&self, id: &str, on: bool) -> Call<()> {
        let id = id.to_owned();
        self.call(async move |s| s.set_plugin_enabled(&id, on))
    }

    fn install_plugin(&self, source: String) -> Call<SearchPlugin> {
        self.call(async move |s| s.install_plugin(&source).await)
    }

    fn uninstall_plugin(&self, id: &str) -> Call<()> {
        let id = id.to_owned();
        self.call(async move |s| s.uninstall_plugin(&id).await)
    }

    fn update_plugins(&self) -> Call<Vec<PluginUpdated>> {
        self.call(async move |s| s.update_plugins().await)
    }

    fn plugin_search_start(&self, query: String, category: String) -> Call<u64> {
        self.call(async move |s| s.plugin_search_start(&query, &category, None).await)
    }

    fn plugin_search_poll(&self, job: u64, from: usize) -> Call<PluginSearchPage> {
        self.call(async move |s| s.plugin_search_poll(job, from))
    }

    fn plugin_search_stop(&self, job: u64) -> Call<()> {
        self.call(async move |s| {
            s.plugin_search_stop(job);
            Ok(())
        })
    }

    fn plugin_download(&self, plugin: &str, url: &str) -> Call<String> {
        let (plugin, url) = (plugin.to_owned(), url.to_owned());
        self.call(async move |s| s.plugin_download(&plugin, &url).await)
    }

    fn search_session(&self) -> Call<SearchSession> {
        self.call(async move |s| Ok(s.search_session()))
    }

    fn set_search_session(&self, session: SearchSession) -> Call<()> {
        self.call(async move |s| s.set_search_session(session))
    }
}

fn indices(files: Vec<u32>) -> Vec<usize> {
    files.into_iter().map(|i| i as usize).collect()
}

fn log_line(line: service::LogLine) -> LogLine {
    LogLine {
        at_ms: line.at_ms,
        level: match line.level {
            "ERROR" => LogLevel::Error,
            "WARN" => LogLevel::Warn,
            "DEBUG" => LogLevel::Debug,
            "TRACE" => LogLevel::Trace,
            _ => LogLevel::Info,
        },
        target: line.target,
        text: line.text,
    }
}

fn snapshot(services: &Services, s: &core::Snapshot) -> Snapshot {
    let adapter = services.adapter_name();
    let mut out = convert_snapshot(
        s,
        services.quiet_upload_bps(),
        services.network(),
        &adapter,
        |row| services.content_hint(row),
    );
    out.settings.schedule_now = services.schedule_now();
    (out.settings.air_port_fixed, out.settings.intake_port_fixed) = services.fixed_ports();
    out
}

fn convert_snapshot(
    s: &core::Snapshot,
    quiet_upload_bps: u64,
    (dht, utp): (bool, bool),
    adapter: &str,
    content: impl Fn(&core::TorrentRow) -> &'static str,
) -> Snapshot {
    let link = match &s.link {
        core::Link::Starting { reason } => Link::Starting {
            reason: reason.clone(),
            adapter: adapter.to_owned(),
        },
        core::Link::Waiting { reason } => Link::Waiting {
            reason: reason.clone(),
            adapter: adapter.to_owned(),
        },
        core::Link::Up { adapter, listen } => Link::Up {
            adapter: adapter.name.clone(),
            address: adapter.addresses(),
            listen_port: listen.map(|addr| addr.port()),
        },
    };
    let intake_link = match &s.intake_link {
        core::IntakeLink::Starting { reason } => IntakeLink::Starting {
            reason: reason.clone(),
        },
        core::IntakeLink::Error { reason } => IntakeLink::Error {
            reason: reason.clone(),
        },
        core::IntakeLink::Up { listen_port } => IntakeLink::Up {
            listen_port: *listen_port,
        },
    };
    let settings = &s.settings;
    Snapshot {
        link,
        intake_link,
        air_reach: AirReach {
            incoming: s.air_reach.incoming,
            private_address: s.air_reach.private_address,
            up_since_unix: s.air_reach.up_since_unix,
            hours: s.air_reach.hours,
        },
        torrents: s.torrents.iter().map(|t| torrent(t, content(t))).collect(),
        up_bps: s.total_up_speed_bps,
        down_bps: s.total_down_speed_bps,
        notice: s.notice.clone(),
        settings: EngineSettings {
            quiet_upload_bps,
            schedule_now: None,
            air_port_fixed: None,
            intake_port_fixed: None,
            dht,
            utp,
            max_active_downloads: settings.max_active_downloads,
            default_ratio_limit: settings.default_ratio_limit,
            upload_limit_kib: settings.upload_limit_kib,
            download_limit_kib: settings.download_limit_kib,
            intake_dht: settings.intake_dht,
            intake_utp: settings.intake_utp,
            intake_lsd: settings.intake_lsd,
            intake_upnp: settings.intake_upnp,
            peer_limit_global: settings.peer_limit_global,
            peer_limit_default: settings.peer_limit_default,
            max_active_seeds: settings.max_active_seeds,
            default_seed_time_mins: settings.default_seed_time_mins,
            air_port: settings.air_port,
            intake_port: settings.intake_port,
            air_port_lost: settings.air_port_lost,
            intake_port_lost: settings.intake_port_lost,
            speed_mode: settings.speed_mode.into(),
            move_completed_to: settings
                .move_completed_to
                .as_ref()
                .map(|p| p.display().to_string()),
            categories: settings
                .categories
                .iter()
                .map(|c| Category {
                    name: c.name.clone(),
                    folder: c.folder.as_ref().map(|p| p.display().to_string()),
                })
                .collect(),
            blocklist: settings.blocklist.clone(),
            blocklist_count: s.blocklist_count as u64,
            banned: settings.banned.clone(),
            intake_proxy: settings.intake_proxy.clone(),
            air_encryption: settings.air_encryption.into(),
            intake_encryption: settings.intake_encryption.into(),
            air_adapter: settings.air_adapter.clone(),
            intake_adapter: settings.intake_adapter.clone(),
            preallocate: settings.preallocate,
            incomplete_folder: settings
                .incomplete_folder
                .as_ref()
                .map(|p| p.display().to_string()),
            incomplete_ext: settings.incomplete_ext,
            share: settings.share.clone(),
            rules: settings.rules.clone(),
            alt: settings.alt,
            adding: settings.adding.clone(),
            behaviour: settings.behaviour.clone(),
        },
        sample: s.sample.map(|p| Sample {
            at_unix: p.at_unix,
            up: p.up,
            air_up: p.air_up,
            down: p.down,
            disk: p.disk,
        }),
        events_rev: s.events_rev,
    }
}

fn torrent(t: &core::TorrentRow, content: &str) -> Torrent {
    use core::SeedState;
    let (state, check_fraction) = match t.state {
        SeedState::WaitingAdapter => (StateName::WaitingAdapter, None),
        SeedState::WaitingNetwork => (StateName::WaitingNetwork, None),
        SeedState::Checking { fraction } => (StateName::Checking, Some(fraction)),
        SeedState::Moving { fraction } => (StateName::Moving, Some(fraction)),
        SeedState::Seeding => (StateName::Seeding, None),
        SeedState::Downloading => (StateName::Downloading, None),
        SeedState::Queued => (StateName::Queued, None),
        SeedState::Paused => (StateName::Paused, None),
        SeedState::Done => (StateName::Done, None),
        SeedState::Error => (StateName::Error, None),
    };
    Torrent {
        info_hash: t.info_hash.clone(),
        name: t.name.clone(),
        error: t.error.clone(),
        category: t.category.clone(),
        tags: t.tags.clone(),
        display_name: t.display_name.clone(),
        original_name: t.original_name.clone(),
        total_bytes: t.total_bytes,
        selected_bytes: t.selected_bytes,
        progress_bytes: t.progress_bytes,
        uploaded_bytes: t.uploaded_bytes,
        downloaded_bytes: t.downloaded_bytes,
        eta_secs: t.eta_secs,
        seeders: t.seeders,
        leechers: t.leechers,
        peers_connected: t.peers_connected,
        added_unix: t.added_unix,
        finished: t.finished,
        finished_unix: t.finished_unix,
        queue_pos: t.queue_pos,
        ratio_limit: t.ratio_limit,
        first_copy_unix: t.first_copy_unix,
        up_limit_kib: t.up_limit_kib,
        down_limit_kib: t.down_limit_kib,
        peer_limit: t.peer_limit,
        seed_time_limit_mins: t.seed_time_limit_mins,
        seeding_secs: t.seeding_secs,
        forced: t.forced,
        super_seeding: t.super_seeding,
        web_seeds: t.web_seeds,
        auto_tmm: t.auto_tmm,
        info_hash_v2: t.info_hash_v2.clone(),
        copy_marks: t
            .copy_marks
            .iter()
            .map(|mark| CopyMark {
                copies: mark.copies,
                at_unix: mark.at_unix,
            })
            .collect(),
        up_hours: t.up_hours.clone(),
        availability: t.availability,
        sequential: t.sequential,
        first_last_pieces: t.first_last_pieces,
        final_folder: t.final_folder.as_ref().map(|p| p.display().to_string()),
        share: t.share,
        inactive_limit_mins: t.inactive_limit_mins,
        idle_secs: t.idle_secs,
        stalled_secs: t.stalled_secs,
        running_secs: t.running_secs,
        lone_pieces: t.lone_pieces,
        share_action: t.share_action,
        kind: t.kind.into(),
        state,
        check_fraction,
        up_bps: t.up_speed_bps,
        down_bps: t.down_speed_bps,
        folder: t.folder.display().to_string(),
        peers: t
            .peers
            .iter()
            .map(|p| Peer {
                progress: p.progress,
                up_bps: p.up_bps,
            })
            .collect(),
        trackers: t
            .trackers
            .iter()
            .map(|x| Tracker {
                host: x.host.clone(),
                seeders: x.seeders,
                leechers: x.leechers,
                last_ok_secs: x.last_ok_secs,
                next_announce_secs: x.next_announce_secs,
                error: x.error.clone(),
                contacted: x.contacted,
                warning: x.warning.clone(),
            })
            .collect(),
        pause_reason: t.pause_reason.map(Into::into),
        content: match content {
            "video" => ContentHint::Video,
            "audio" => ContentHint::Audio,
            "image" => ContentHint::Image,
            "archive" => ContentHint::Archive,
            "disk" => ContentHint::Disk,
            "book" => ContentHint::Book,
            "app" => ContentHint::App,
            _ => ContentHint::Other,
        },
    }
}

impl From<core::Kind> for Kind {
    fn from(value: core::Kind) -> Self {
        match value {
            core::Kind::Air => Self::Air,
            core::Kind::Intake => Self::Intake,
        }
    }
}

impl From<Kind> for core::Kind {
    fn from(value: Kind) -> Self {
        match value {
            Kind::Air => Self::Air,
            Kind::Intake => Self::Intake,
        }
    }
}

impl From<core::SpeedMode> for SpeedMode {
    fn from(value: core::SpeedMode) -> Self {
        match value {
            core::SpeedMode::Full => Self::Full,
            core::SpeedMode::Quiet => Self::Quiet,
        }
    }
}

impl From<SpeedMode> for core::SpeedMode {
    fn from(value: SpeedMode) -> Self {
        match value {
            SpeedMode::Full => Self::Full,
            SpeedMode::Quiet => Self::Quiet,
        }
    }
}

impl From<core::EncryptionMode> for Encryption {
    fn from(value: core::EncryptionMode) -> Self {
        match value {
            core::EncryptionMode::Prefer => Self::Prefer,
            core::EncryptionMode::Require => Self::Require,
            core::EncryptionMode::Allow => Self::Allow,
            core::EncryptionMode::Off => Self::Off,
        }
    }
}

impl From<Encryption> for core::EncryptionMode {
    fn from(value: Encryption) -> Self {
        match value {
            Encryption::Prefer => Self::Prefer,
            Encryption::Require => Self::Require,
            Encryption::Allow => Self::Allow,
            Encryption::Off => Self::Off,
        }
    }
}

impl From<core::PauseReason> for PauseReason {
    fn from(value: core::PauseReason) -> Self {
        match value {
            core::PauseReason::Manual => Self::Manual,
            core::PauseReason::Queue => Self::Queue,
            core::PauseReason::Ratio => Self::Ratio,
            core::PauseReason::DiskGuard => Self::DiskGuard,
            core::PauseReason::Session => Self::Session,
        }
    }
}

impl From<core::FilePriority> for Priority {
    fn from(value: core::FilePriority) -> Self {
        match value {
            core::FilePriority::Skip => Self::Skip,
            core::FilePriority::Normal => Self::Normal,
            core::FilePriority::High => Self::High,
        }
    }
}

impl From<Priority> for core::FilePriority {
    fn from(value: Priority) -> Self {
        match value {
            Priority::Skip => Self::Skip,
            Priority::Normal => Self::Normal,
            Priority::High => Self::High,
        }
    }
}

impl From<service::AfterDone> for AfterDone {
    fn from(value: service::AfterDone) -> Self {
        match value {
            service::AfterDone::Nothing => Self::Nothing,
            service::AfterDone::Sleep => Self::Sleep,
            service::AfterDone::Shutdown => Self::Shutdown,
        }
    }
}

impl From<AfterDone> for service::AfterDone {
    fn from(value: AfterDone) -> Self {
        match value {
            AfterDone::Nothing => Self::Nothing,
            AfterDone::Sleep => Self::Sleep,
            AfterDone::Shutdown => Self::Shutdown,
        }
    }
}

impl From<core::EventKind> for EventKind {
    fn from(value: core::EventKind) -> Self {
        match value {
            core::EventKind::AdapterLost => Self::AdapterLost,
            core::EventKind::AdapterBack => Self::AdapterBack,
            core::EventKind::PortFallback => Self::PortFallback,
            core::EventKind::SessionError => Self::SessionError,
            core::EventKind::TrackerError => Self::TrackerError,
            core::EventKind::CheckDone => Self::CheckDone,
            core::EventKind::DownloadDone => Self::DownloadDone,
            core::EventKind::FirstCopy => Self::FirstCopy,
            core::EventKind::Copies => Self::Copies,
            core::EventKind::Upload => Self::Upload,
            core::EventKind::RatioReached => Self::RatioReached,
            core::EventKind::Added => Self::Added,
            core::EventKind::Removed => Self::Removed,
            core::EventKind::TorrentError => Self::TorrentError,
        }
    }
}

impl From<Source> for core::Source {
    fn from(s: Source) -> Self {
        match s {
            Source::File(p) => Self::File(p.into()),
            Source::Magnet(m) => Self::Magnet(m),
            Source::Url(u) => Self::Url(u),
        }
    }
}

impl From<core::Event> for EngineEvent {
    fn from(v: core::Event) -> Self {
        Self {
            at_unix: v.at_unix,
            info_hash: v.info_hash,
            name: v.name,
            text: v.text,
            kind: v.kind.into(),
            scope: v.scope.map(Into::into),
        }
    }
}

impl From<core::FileRow> for FileRow {
    fn from(v: core::FileRow) -> Self {
        Self {
            path: v.path,
            length: v.length,
            have_bytes: v.have_bytes,
            included: v.included,
            index: v.index as u32,
            priority: v.priority.into(),
        }
    }
}

impl From<core::Preview> for Preview {
    fn from(v: core::Preview) -> Self {
        Self {
            info_hash_v2: v.info_hash_v2,
            info_hash: v.info_hash,
            name: v.name,
            total_bytes: v.total_bytes,
            private: v.private,
            tracker_hosts: v.tracker_hosts,
            files: v
                .files
                .into_iter()
                .map(|f| PreviewFile {
                    index: f.index as u32,
                    path: f.path,
                    length: f.length,
                })
                .collect(),
            already: v.already.map(Into::into),
            air: v.air.map(|a| AirCheck {
                folder: a.folder.display().to_string(),
                files_total: a.files_total as u32,
                files_found: a.files_found as u32,
                missing: a.missing,
                wrong_size: a.wrong_size,
            }),
            select_only: v
                .select_only
                .map(|so| so.into_iter().map(|i| i as u32).collect()),
        }
    }
}

impl From<core::PeerDetail> for PeerDetail {
    fn from(v: core::PeerDetail) -> Self {
        // An I2P peer shows its short b32 address, the whole one in the tooltip.
        let i2p_short = core::i2p::short_b32(&v.addr);
        Self {
            addr: v.addr,
            client: v.client,
            conn_kind: v.conn_kind,
            encrypted: v.encrypted,
            state: v.state,
            progress: v.progress,
            downloaded_bytes: v.downloaded_bytes,
            uploaded_bytes: v.uploaded_bytes,
            down_bps: v.down_bps,
            up_bps: v.up_bps,
            flags: v.flags,
            relevance: v.relevance,
            files: v.files,
            contribution: v.contribution,
            country: v.country,
            host: v.host.or(i2p_short),
        }
    }
}

impl From<core::SessionStats> for SessionStats {
    fn from(v: core::SessionStats) -> Self {
        Self {
            uptime_secs: v.uptime_secs,
            downloaded_bytes: v.downloaded_bytes,
            uploaded_bytes: v.uploaded_bytes,
            peers_live: v.peers_live,
            peers_connecting: v.peers_connecting,
            peers_queued: v.peers_queued,
            peers_seen: v.peers_seen,
            peers_dead: v.peers_dead,
            peers_not_needed: v.peers_not_needed,
            blocked_incoming: v.blocked_incoming,
            blocked_outgoing: v.blocked_outgoing,
            tcp: v.tcp.into(),
            utp: v.utp.into(),
            dht: v.dht.map(|d| DhtStats {
                nodes: d.nodes,
                outstanding_requests: d.outstanding_requests,
            }),
            wasted_bytes: v.wasted_bytes,
            requests_answered: v.requests_answered,
            request_latency_ms_total: v.request_latency_ms_total,
            io_queued_jobs: v.io_queued_jobs,
            io_queued_bytes: v.io_queued_bytes,
            io_started_jobs: v.io_started_jobs,
            io_wait_us_total: v.io_wait_us_total,
            announces_in_flight: v.announces_in_flight,
            all_time_up: v.all_time_up,
            all_time_down: v.all_time_down,
        }
    }
}

impl From<core::ConnStat> for ConnStat {
    fn from(v: core::ConnStat) -> Self {
        Self {
            attempts: v.attempts,
            successes: v.successes,
            errors: v.errors,
        }
    }
}

impl From<core::TrackerListRow> for TrackerRow {
    fn from(v: core::TrackerListRow) -> Self {
        Self {
            id: v.id,
            url: v.url,
            tier: v.tier,
        }
    }
}

impl From<core::TorrentInfo> for TorrentInfo {
    fn from(v: core::TorrentInfo) -> Self {
        Self {
            comment: v.comment,
            created_by: v.created_by,
            creation_unix: v.creation_unix,
            pieces: v.pieces,
            private: v.private,
            piece_length: v.piece_length.into(),
            info_hash_v2: v.info_hash_v2,
        }
    }
}

impl From<core::Created> for Created {
    fn from(v: core::Created) -> Self {
        Self {
            info_hash: v.info_hash,
            name: v.name,
            total_bytes: v.total_bytes,
            pieces: v.pieces,
            piece_length: v.piece_length.into(),
            file: v.file.display().to_string(),
            info_hash_v2: v.info_hash_v2,
            seed_error: v.seed_error,
        }
    }
}

impl From<core::AdapterRow> for AdapterInfo {
    fn from(v: core::AdapterRow) -> Self {
        Self {
            name: v.name,
            description: v.description,
            up: v.up,
            default_route: v.default_route,
            vpn: v.vpn,
            air: v.air,
            ipv4: v.ipv4.map(|addr| addr.to_string()),
        }
    }
}

impl From<service::RssFeed> for RssFeed {
    fn from(v: service::RssFeed) -> Self {
        Self {
            id: v.id,
            url: v.url,
            name: v.name,
            enabled: v.enabled,
            last_unix: v.last_unix,
            error: v.error,
            items: v.items as u32,
            folder: v.folder,
            unread: v.unread as u32,
            fails: v.fails,
        }
    }
}

impl From<service::RssItem> for RssItem {
    fn from(v: service::RssItem) -> Self {
        Self {
            id: v.id,
            feed_id: v.feed_id,
            title: v.title,
            link: v.link,
            size: v.size,
            pub_unix: v.pub_unix,
            downloaded: v.downloaded,
            info_url: v.info_url,
            content_links: v.content_links,
            page_link: v.page_link,
            read: v.read,
        }
    }
}

impl From<service::Assoc> for Associations {
    fn from(v: service::Assoc) -> Self {
        Self {
            torrent: v.torrent,
            magnet: v.magnet,
        }
    }
}

impl From<service::Schedule> for Schedule {
    fn from(v: service::Schedule) -> Self {
        Self {
            enabled: v.enabled,
            from: v.from,
            to: v.to,
            days: v.days,
            up_kib: v.up_kib,
            down_kib: v.down_kib,
        }
    }
}

impl From<Schedule> for service::Schedule {
    fn from(v: Schedule) -> Self {
        Self {
            enabled: v.enabled,
            from: v.from,
            to: v.to,
            days: v.days,
            up_kib: v.up_kib,
            down_kib: v.down_kib,
        }
    }
}

fn core_categories(list: Vec<Category>) -> Vec<core::Category> {
    list.into_iter()
        .map(|c| core::Category {
            name: c.name,
            folder: c
                .folder
                .map(|f| f.trim().to_owned())
                .filter(|f| !f.is_empty())
                .map(PathBuf::from),
        })
        .collect()
}

impl From<service::AppSettings> for AppSettings {
    fn from(v: service::AppSettings) -> Self {
        Self {
            download_dir: v.download_dir,
            interface: v.interface,
            config_path: v.config_path,
            data_dir: v.data_dir,
            watch_enabled: v.watch_enabled,
            watch_dir: v.watch_dir,
            api_enabled: v.api_enabled,
            api_port: v.api_port,
            log_level: v.log_level,
            tray: v.tray,
            start_minimized: v.start_minimized,
            start_with_windows: v.start_with_windows,
            notify_done: v.notify_done,
            keep_awake: v.keep_awake,
            disk_guard: v.disk_guard,
            disk_guard_min_gb: v.disk_guard_min_gb,
            run_on_done: v.run_on_done,
            watch_dirs: v.watch_dirs,
            rss_refresh_mins: v.rss_refresh_mins,
            notify_adapter: v.notify_adapter,
            resolve_peer_countries: v.resolve_peer_countries,
            resolve_peer_hosts: v.resolve_peer_hosts,
            eta_seconds: v.eta_seconds,
            behaviour: v.behaviour,
            theme: ThemePref::parse(&v.theme).unwrap_or_default(),
            after_done: v.after_done.into(),
            schedule: v.schedule.into(),
        }
    }
}

impl From<AppSettings> for service::AppSettings {
    fn from(v: AppSettings) -> Self {
        Self {
            download_dir: v.download_dir,
            interface: v.interface,
            config_path: v.config_path,
            data_dir: v.data_dir,
            watch_enabled: v.watch_enabled,
            watch_dir: v.watch_dir,
            api_enabled: v.api_enabled,
            api_port: v.api_port,
            log_level: v.log_level,
            tray: v.tray,
            start_minimized: v.start_minimized,
            start_with_windows: v.start_with_windows,
            notify_done: v.notify_done,
            keep_awake: v.keep_awake,
            disk_guard: v.disk_guard,
            disk_guard_min_gb: v.disk_guard_min_gb,
            run_on_done: v.run_on_done,
            watch_dirs: v.watch_dirs,
            rss_refresh_mins: v.rss_refresh_mins,
            notify_adapter: v.notify_adapter,
            resolve_peer_countries: v.resolve_peer_countries,
            resolve_peer_hosts: v.resolve_peer_hosts,
            eta_seconds: v.eta_seconds,
            behaviour: v.behaviour,
            theme: v.theme.as_str().to_owned(),
            after_done: v.after_done.into(),
            schedule: v.schedule.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_a_core_snapshot() {
        let mut source = core::Snapshot::empty("Adapter not ready");
        source.link = core::Link::Up {
            adapter: core::AdapterInfo {
                name: "Loopback".into(),
                index: 1,
                ipv4: Some(std::net::Ipv4Addr::LOCALHOST),
                ipv6: None,
            },
            listen: Some("127.0.0.1:51413".parse().unwrap()),
        };
        source.settings.speed_mode = core::SpeedMode::Quiet;
        source.settings.intake_encryption = core::EncryptionMode::Require;
        source.blocklist_count = 7;
        let mut up_hours = vec![0; 24];
        up_hours[23] = 37;
        source.torrents.push(core::TorrentRow {
            name: "Shown name".into(),
            kind: core::Kind::Intake,
            state: core::SeedState::Checking { fraction: 0.25 },
            pause_reason: Some(core::PauseReason::Queue),
            up_speed_bps: 1024,
            copy_marks: vec![core::store::CopyMark {
                copies: 2,
                at_unix: None,
            }],
            up_hours: up_hours.clone(),
            stalled_secs: 7200,
            running_secs: 400,
            lone_pieces: Some(3),
            ..Default::default()
        });
        source.air_reach.hours[23] = Some(AirHour {
            incoming: 4,
            up_secs: 60,
        });

        let converted = convert_snapshot(&source, 2048, (true, false), "WireGuard", |_| "video");
        assert_eq!(
            converted.link,
            Link::Up {
                adapter: "Loopback".into(),
                address: "127.0.0.1".into(),
                listen_port: Some(51413),
            }
        );
        // Gone or looked for, the adapter keeps the name config.toml gives it (audit 5: the
        // window used to write "TorrentVPN" whatever the adapter was called).
        let gone = core::Snapshot::empty("Adapter \"WireGuard\" not found");
        let waiting = convert_snapshot(&gone, 0, (true, false), "WireGuard", |_| "video");
        assert!(matches!(waiting.link, Link::Waiting { .. }));
        assert_eq!(waiting.link.adapter(), "WireGuard");
        assert!(converted.settings.dht && !converted.settings.utp);
        assert_eq!(converted.settings.quiet_upload_bps, 2048);
        assert_eq!(converted.settings.speed_mode, SpeedMode::Quiet);
        assert_eq!(converted.settings.intake_encryption, Encryption::Require);
        assert_eq!(converted.settings.blocklist_count, 7);
        let torrent = &converted.torrents[0];
        assert_eq!(torrent.name, "Shown name");
        assert_eq!(torrent.kind, Kind::Intake);
        assert_eq!(torrent.state, StateName::Checking);
        assert_eq!(torrent.check_fraction, Some(0.25));
        assert_eq!(torrent.pause_reason, Some(PauseReason::Queue));
        assert_eq!(torrent.up_bps, 1024);
        assert_eq!(torrent.content, ContentHint::Video);
        assert_eq!(
            torrent.copy_marks,
            [CopyMark {
                copies: 2,
                at_unix: None
            }]
        );
        assert_eq!(torrent.up_hours, up_hours);
        assert_eq!(
            (torrent.stalled_secs, torrent.running_secs, torrent.lone_pieces),
            (7200, 400, Some(3))
        );
        assert_eq!(converted.air_reach.hours, source.air_reach.hours);
    }

    /// The web interface asks to quit: the window is told, and goes on hearing from the engine
    /// for as long as it is open.
    #[test]
    fn an_outside_request_to_quit_does_not_deafen_the_window() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let (services, source) = tokio::sync::broadcast::channel(8);
            let (tx, events) = async_channel::unbounded();
            let (window, actions) = async_channel::unbounded();
            assert!(services.send(ServiceEvent::ExitRequested).is_ok());
            assert!(services.send(ServiceEvent::RssChanged).is_ok());
            drop(services);
            relay(source, tx, window, |_| unreachable!()).await;
            assert_eq!(actions.recv().await.unwrap(), WindowAction::Exit);
            assert!(matches!(events.recv().await, Ok(BackendEvent::RssChanged)));
        });
    }
}
