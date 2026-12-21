use std::collections::HashMap;
use std::collections::HashSet;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::net::SocketAddrV4;
use std::net::SocketAddrV6;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use anyhow::bail;
use futures::FutureExt;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::stream::FuturesUnordered;
use tokio::sync::futures::Notified;
use tokio::time::Instant;
use tracing::Instrument;
use tracing::debug;
use tracing::debug_span;
use tracing::trace;
use tracing::trace_span;
use url::Url;

use crate::net::TrackerNet;
use crate::tracker_comms_http;
use crate::tracker_comms_udp;
use crate::tracker_comms_udp::UdpTrackerClient;
use librqbit_core::hash_id::Id20;

/// How a session talks to its trackers (qBittorrent's "Advanced" tracker settings). The
/// default is what rqbit always did: every tracker of every tier at once, nothing extra.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackerOptions {
    /// Announce to every tracker of a tier. Off: to the first one that answers, the next only
    /// when it fails.
    pub all_in_tier: bool,
    /// Announce to every tier. Off: only to the first tier that has a working tracker.
    pub all_tiers: bool,
    /// Sent as `ip=` to HTTP trackers and in the IP field to UDP trackers (IPv4 only).
    pub announce_ip: Option<IpAddr>,
    /// When the torrent stops, how long "stopped" announces may take. Zero: none are sent.
    pub stop_timeout: Duration,
}

impl Default for TrackerOptions {
    fn default() -> Self {
        Self {
            all_in_tier: true,
            all_tiers: true,
            announce_ip: None,
            stop_timeout: Duration::ZERO,
        }
    }
}

pub struct TrackerComms {
    info_hash: Id20,
    peer_id: Id20,
    stats: Box<dyn TorrentStatsProvider>,
    force_tracker_interval: Option<Duration>,
    tx: Sender,
    // This MUST be set as trackers don't work with 0 port.
    announce_port: u16,
    net: Arc<dyn TrackerNet>,
    key: u32,
    /// Cuts the wait before the next announce short ("reannounce now").
    reannounce: Option<Arc<tokio::sync::Notify>>,
    opts: TrackerOptions,
    /// Trackers that answered at least once, and what they know: they are told "stopped" when the
    /// torrent stops.
    announced: parking_lot::Mutex<HashMap<Url, Told>>,
}

/// BoltTorrent: what an announce tells the tracker (BEP 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AnnounceEvent {
    Started,
    Completed,
    Stopped,
}

/// BoltTorrent: what a tracker that was told "started" knows.
#[derive(Clone, Copy, Debug)]
struct Told {
    /// The torrent has every piece: it was so at the start, or "completed" was sent.
    completed: bool,
}

impl Told {
    /// The download ended since, and the tracker was not told. Files that were there all along
    /// and had only to be checked were not downloaded.
    fn owes_completed(&self, stats: &TrackerCommsStats) -> bool {
        stats.complete && !self.completed && stats.fetched_bytes > 0
    }
}

/// BoltTorrent: a tracker's answer.
struct Announced {
    interval: Duration,
    /// How soon it allows the next announce at most.
    min_interval: Duration,
    seeders: Option<u32>,
    leechers: Option<u32>,
    peers: Vec<SocketAddr>,
    warning: Option<String>,
}

/// BoltTorrent: when one tracker is asked next.
#[derive(Clone, Copy, Default)]
struct Schedule {
    /// When the next announce is due; None = now.
    due: Option<Instant>,
    /// The tracker asked not to be announced to before.
    not_before: Option<Instant>,
    failures: u32,
    /// The last announce was answered.
    ok: bool,
    /// A UDP tracker's addresses at the last lookup.
    addrs: Option<UdpTrackerResolveResult>,
}

impl Schedule {
    fn is_due(&self, now: Instant) -> bool {
        self.due.is_none_or(|d| d <= now)
    }
}

/// A tracker on this very computer may ask for less.
const MIN_INTERVAL: Duration = Duration::from_secs(60);
const MAX_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// When the tracker names none (libtorrent's default).
const DEFAULT_INTERVAL: Duration = Duration::from_secs(30 * 60);

/// The wait until the next announce for the interval a tracker named: within reason, so a tracker
/// that names none is not asked in a loop and a huge number is not an endless wait.
fn announce_interval(tracker: &Url, secs: u64) -> Duration {
    if secs == 0 {
        return DEFAULT_INTERVAL;
    }
    let local = match tracker.host() {
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    let least = if local { Duration::from_secs(1) } else { MIN_INTERVAL };
    Duration::from_secs(secs).clamp(least, MAX_INTERVAL)
}

/// What happened on the last contact with one tracker.
#[derive(Clone, Debug)]
pub enum TrackerEvent {
    Announced {
        seeders: Option<u32>,
        leechers: Option<u32>,
        peers: usize,
        interval: Duration,
        /// The tracker's "warning message" (BEP 3): the announce worked, with a remark.
        warning: Option<String>,
    },
    Failed(String),
}

#[derive(Default)]
pub enum TrackerCommsStatsState {
    #[default]
    None,
    Initializing,
    Paused,
    Live,
}

#[derive(Default)]
pub struct TrackerCommsStats {
    /// Sent to peers since the trackers were told "started".
    pub uploaded_bytes: u64,
    /// BoltTorrent: downloaded and checked since then; not what was there before.
    pub fetched_bytes: u64,
    /// The wanted bytes that are here.
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    /// BoltTorrent: every piece of the torrent is here.
    pub complete: bool,
    pub torrent_state: TrackerCommsStatsState,
}

impl TrackerCommsStats {
    pub fn get_left_to_download_bytes(&self) -> u64 {
        let total = self.total_bytes;
        let down = self.downloaded_bytes;
        if total >= down {
            return total - down;
        }
        0
    }

    pub fn is_completed(&self) -> bool {
        self.downloaded_bytes >= self.total_bytes
    }
}

pub trait TorrentStatsProvider: Send + Sync {
    fn get(&self) -> TrackerCommsStats;

    /// Called after every announce attempt. The default does nothing.
    fn on_tracker_event(&self, _tracker: &Url, _event: TrackerEvent) {}
}

impl TorrentStatsProvider for () {
    fn get(&self) -> TrackerCommsStats {
        Default::default()
    }
}

type Sender = tokio::sync::mpsc::Sender<SocketAddr>;

enum SupportedTracker {
    Udp(Url),
    Http(Url),
}

impl SupportedTracker {
    fn url(&self) -> &Url {
        match self {
            SupportedTracker::Udp(u) | SupportedTracker::Http(u) => u,
        }
    }
}

impl std::fmt::Debug for SupportedTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self.url(), f)
    }
}

#[derive(Clone, Copy, Debug)]
enum UdpTrackerResolveResult {
    One(SocketAddr),
    Two(SocketAddrV4, SocketAddrV6),
}

async fn udp_tracker_to_socket_addrs(
    host: url::Host<&str>,
    port: u16,
    net: &dyn TrackerNet,
) -> anyhow::Result<UdpTrackerResolveResult> {
    let res = match host {
        url::Host::Domain(name) => {
            // Use the first IPv4 and the first IPv6 addresses only.

            let mut v4: Option<SocketAddrV4> = None;
            let mut v6: Option<SocketAddrV6> = None;
            for ip in net
                .resolve(name.to_owned())
                .await
                .with_context(|| format!("error looking up hostname {name}"))?
            {
                match (v4, v6, SocketAddr::new(ip, port)) {
                    (None, _, SocketAddr::V4(addr)) => v4 = Some(addr),
                    (_, None, SocketAddr::V6(addr)) => v6 = Some(addr),
                    _ => continue,
                }
            }
            let res = match (v4, v6) {
                (Some(v4), Some(v6)) => UdpTrackerResolveResult::Two(v4, v6),
                (Some(v4), None) => UdpTrackerResolveResult::One(v4.into()),
                (None, Some(v6)) => UdpTrackerResolveResult::One(v6.into()),
                _ => anyhow::bail!("zero addresses returned looking up {name}"),
            };
            trace!(?res, "resolved");
            res
        }
        url::Host::Ipv4(addr) => UdpTrackerResolveResult::One((addr, port).into()),
        url::Host::Ipv6(addr) => UdpTrackerResolveResult::One((addr, port).into()),
    };
    Ok(res)
}

/// The trackers in tiers: by the tier given for each URL, then in the order they came; a
/// tracker without a tier gets one of its own after the others.
fn group_tiers(
    trackers: Vec<SupportedTracker>,
    tiers: &HashMap<Url, usize>,
) -> Vec<Vec<SupportedTracker>> {
    let mut keyed: Vec<(usize, usize, SupportedTracker)> = trackers
        .into_iter()
        .enumerate()
        .map(|(i, t)| {
            let tier = tiers
                .get(t.url())
                .copied()
                .unwrap_or(usize::MAX / 2 + i);
            (tier, i, t)
        })
        .collect();
    keyed.sort_by_key(|(tier, i, _)| (*tier, *i));
    let mut out: Vec<Vec<SupportedTracker>> = Vec::new();
    let mut last = None;
    for (tier, _, t) in keyed {
        if last == Some(tier)
            && let Some(group) = out.last_mut()
        {
            group.push(t);
        } else {
            out.push(vec![t]);
        }
        last = Some(tier);
    }
    out
}

/// The wait after an announce that failed `failures` times in a row: 10 s, doubling, up to
/// 10 minutes, with a little jitter.
fn retry_delay(failures: u32) -> Duration {
    let base = Duration::from_secs(10)
        .saturating_mul(1u32 << failures.saturating_sub(1).min(6))
        .min(Duration::from_secs(600));
    base + Duration::from_millis(rand::random_range(0..1000))
}

/// A "reannounce now" signal armed before an announce starts, so one asked for while the
/// request is on its way is not lost.
type Armed<'a> = Option<Pin<Box<Notified<'a>>>>;

/// One torrent (as one peer: peer id and announced port) at one tracker. Two sessions (Air and
/// Intake) never share a key: they listen on different ports.
type StopKey = (Id20, Id20, u16, Url);

/// "Stopped" announces on their way, across the process. A new announce of the same torrent by
/// the same peer to the same tracker waits for it (a pause and resume, a tracker list or web
/// seed change, a magnet that resolved: the old tracker stream ends just before a new one
/// starts), so the tracker never sees "stopped" after the new "started". The entry ends when
/// the announce is answered, fails or runs out of the stop timeout.
static STOPPING: std::sync::LazyLock<
    parking_lot::Mutex<HashMap<StopKey, tokio::sync::watch::Receiver<()>>>,
> = std::sync::LazyLock::new(Default::default);

/// Holds a "stopped" announce's place in [`STOPPING`] while it runs.
struct StopInFlight {
    key: StopKey,
    rx: tokio::sync::watch::Receiver<()>,
    _tx: tokio::sync::watch::Sender<()>,
}

impl StopInFlight {
    fn start(key: StopKey) -> Self {
        let (tx, rx) = tokio::sync::watch::channel(());
        STOPPING.lock().insert(key.clone(), rx.clone());
        Self { key, rx, _tx: tx }
    }
}

impl Drop for StopInFlight {
    fn drop(&mut self) {
        let mut map = STOPPING.lock();
        if map.get(&self.key).is_some_and(|r| r.same_channel(&self.rx)) {
            map.remove(&self.key);
        }
    }
}

/// Waits until a "stopped" announce of this torrent to this tracker, if one is on its way, is
/// done.
async fn wait_for_stopped(key: &StopKey) {
    let pending = STOPPING.lock().get(key).cloned();
    if let Some(mut rx) = pending {
        debug!(tracker = %key.3, "waiting for the \"stopped\" announce before this one");
        // Nothing is ever sent: this ends when the sender is dropped.
        let _ = rx.changed().await;
    }
}

/// Sends "stopped" to the trackers that answered when the torrent's tracker stream ends.
struct StopGuard {
    comms: Arc<TrackerComms>,
    udp: UdpTrackerClient,
}

impl Drop for StopGuard {
    fn drop(&mut self) {
        let timeout = self.comms.opts.stop_timeout;
        if timeout.is_zero() {
            return;
        }
        let announced: Vec<(Url, Told)> = self.comms.announced.lock().drain().collect();
        if announced.is_empty() {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let comms = self.comms.clone();
        let udp = self.udp.clone();
        // Registered before the spawn: a new stream started right after this one ends sees
        // them.
        let in_flight: Vec<StopInFlight> = announced
            .iter()
            .map(|(url, _)| StopInFlight::start(comms.stop_key(url)))
            .collect();
        rt.spawn(async move {
            let all = announced.iter().zip(in_flight).map(|((url, told), guard)| {
                let comms = &comms;
                let udp = &udp;
                async move {
                    comms.send_stopped(url, *told, udp).await;
                    drop(guard);
                }
            });
            if tokio::time::timeout(timeout, futures::future::join_all(all))
                .await
                .is_err()
            {
                debug!("not every tracker answered \"stopped\" within {timeout:?}");
            }
        });
    }
}

impl TrackerComms {
    // TODO: fix too many args
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        info_hash: Id20,
        peer_id: Id20,
        trackers: HashSet<Url>,
        stats: Box<dyn TorrentStatsProvider>,
        force_interval: Option<Duration>,
        announce_port: u16,
        net: Arc<dyn TrackerNet>,
        udp_client: UdpTrackerClient,
        reannounce: Option<Arc<tokio::sync::Notify>>,
        opts: TrackerOptions,
        tiers: HashMap<Url, usize>,
    ) -> Option<BoxStream<'static, SocketAddr>> {
        let mut trackers = trackers
            .into_iter()
            .filter_map(|t| match t.scheme() {
                "http" | "https" => Some(SupportedTracker::Http(t)),
                "udp" => Some(SupportedTracker::Udp(t)),
                _ => {
                    debug!("unsupported tracker URL: {}", t);
                    None
                }
            })
            .collect::<Vec<_>>();
        if trackers.is_empty() {
            debug!(?info_hash, "trackers list is empty");
            return None;
        }
        trackers.sort_by(|a, b| a.url().cmp(b.url()));

        tracing::trace!(?trackers);

        let (tx, mut rx) = tokio::sync::mpsc::channel::<SocketAddr>(16);

        let s = async_stream::stream! {
            use futures::StreamExt;
            let comms = Arc::new(Self {
                info_hash,
                peer_id,
                stats,
                force_tracker_interval: force_interval,
                tx,
                announce_port,
                net,
                key: rand::random(),
                reannounce,
                opts,
                announced: Default::default(),
            });
            let _stop = StopGuard { comms: comms.clone(), udp: udp_client.clone() };
            let mut futures: FuturesUnordered<BoxFuture<'_, anyhow::Result<()>>> =
                FuturesUnordered::new();
            if comms.opts.all_in_tier && comms.opts.all_tiers {
                for tracker in trackers {
                    futures.push(comms.add_tracker(tracker, &udp_client));
                }
            } else {
                let tiers = group_tiers(trackers, &tiers);
                futures.push(comms.run_tiered(tiers, udp_client.clone()).boxed());
            }
            while !(futures.is_empty()) {
                tokio::select! {
                    addr = rx.recv() => {
                        if let Some(addr) = addr {
                            yield addr;
                        }
                    }
                    e = futures.next(), if !futures.is_empty() => {
                        if let Some(Err(e)) = e {
                            debug!("error: {e}");
                        }
                    }
                }
            }
        };

        Some(s.boxed())
    }

    fn add_tracker<'a>(
        &'a self,
        url: SupportedTracker,
        client: &UdpTrackerClient,
    ) -> BoxFuture<'a, anyhow::Result<()>> {
        let info_hash = self.info_hash;
        let span =
            debug_span!(parent: None, "tracker", tracker = %url.url(), info_hash = ?info_hash);
        self.task_single_tracker_monitor(url, client.clone())
            .instrument(span)
            .boxed()
    }

    fn stop_key(&self, tracker: &Url) -> StopKey {
        (
            self.info_hash,
            self.peer_id,
            self.announce_port,
            tracker.clone(),
        )
    }

    /// Arms the "reannounce now" signal: a call to `reannounce` from now on ends the wait.
    fn arm(&self) -> Armed<'_> {
        let mut armed = self.reannounce.as_ref().map(|n| Box::pin(n.notified()));
        if let Some(n) = armed.as_mut() {
            n.as_mut().enable();
        }
        armed
    }

    /// Waits `duration`, or less if a reannounce was asked for since `armed` was armed. True
    /// when the wait ended for a reannounce.
    async fn wait(&self, duration: Duration, armed: Armed<'_>) -> bool {
        match armed {
            Some(now) => {
                tokio::select! {
                    _ = tokio::time::sleep(duration) => false,
                    _ = now => {
                        debug!("announcing now, as asked");
                        true
                    }
                }
            }
            None => {
                tokio::time::sleep(duration).await;
                false
            }
        }
    }

    /// What to tell a tracker now: "started" first; "completed" once, when the download was
    /// finished since (BEP 3); otherwise nothing.
    fn next_event(&self, tracker: &Url, stats: &TrackerCommsStats) -> Option<AnnounceEvent> {
        match self.announced.lock().get(tracker) {
            None => Some(AnnounceEvent::Started),
            Some(told) if told.owes_completed(stats) => Some(AnnounceEvent::Completed),
            Some(_) => None,
        }
    }

    /// "Reannounce now" came for a tracker that may not be asked before `not_before`: when to
    /// announce. The end of the download is told at once.
    fn due_when_asked(&self, tracker: &Url, not_before: Option<Instant>) -> Option<Instant> {
        let now = Instant::now();
        let floor = not_before.filter(|t| *t > now)?;
        let finished =
            self.next_event(tracker, &self.stats.get()) == Some(AnnounceEvent::Completed);
        (!finished).then_some(floor)
    }

    async fn task_single_tracker_monitor(
        &self,
        tracker: SupportedTracker,
        client: UdpTrackerClient,
    ) -> anyhow::Result<()> {
        trace!(?tracker, "starting monitor");
        let mut s = Schedule::default();
        loop {
            // Armed before the request: "reannounce now" also ends a wait after a failure,
            // which used to sit out up to 10 minutes of back-off.
            let mut armed = self.arm();
            s.due = Some(self.announce_once(&tracker, &client, &mut s).await);
            while let Some(due) = s.due {
                let wait = due.saturating_duration_since(Instant::now());
                debug!("sleeping for {:?} after calling tracker", wait);
                if !self.wait(wait, armed).await {
                    break;
                }
                armed = self.arm();
                s.due = self
                    .due_when_asked(tracker.url(), s.not_before)
                    .map(|floor| floor.min(due));
            }
        }
    }

    /// One announce to one tracker, without retries. Returns when the next one is due: after the
    /// interval it asked for, or after the tracker's own back-off when it failed.
    async fn announce_once(
        &self,
        tracker: &SupportedTracker,
        client: &UdpTrackerClient,
        s: &mut Schedule,
    ) -> Instant {
        let url = tracker.url();
        wait_for_stopped(&self.stop_key(url)).await;
        let stats = self.stats.get();
        let event = self.next_event(url, &stats);
        if event == Some(AnnounceEvent::Completed) {
            self.set_completed(url, true);
        }
        let result = self
            .request(tracker, client, event, &stats, &mut s.addrs)
            .await;
        match result {
            Ok(a) => {
                s.ok = true;
                s.failures = 0;
                if event == Some(AnnounceEvent::Started) {
                    let told = Told {
                        completed: stats.complete,
                    };
                    self.announced.lock().insert(url.clone(), told);
                }
                let interval = self.force_tracker_interval.unwrap_or(a.interval);
                self.stats.on_tracker_event(
                    url,
                    TrackerEvent::Announced {
                        seeders: a.seeders,
                        leechers: a.leechers,
                        peers: a.peers.len(),
                        interval,
                        warning: a.warning,
                    },
                );
                for peer in a.peers {
                    // Closed: the stream is over, and this future with it.
                    let _ = self.tx.send(peer).await;
                }
                let now = Instant::now();
                s.not_before = Some(now + a.min_interval.min(interval));
                now + interval
            }
            Err(err) => {
                if event == Some(AnnounceEvent::Completed) {
                    self.set_completed(url, false);
                }
                s.ok = false;
                s.failures = s.failures.saturating_add(1);
                s.not_before = None;
                let retry_in = retry_delay(s.failures);
                debug!(?retry_in, "error calling tracker: {err:#}");
                self.stats
                    .on_tracker_event(url, TrackerEvent::Failed(format!("{err:#}")));
                Instant::now() + retry_in
            }
        }
    }

    fn set_completed(&self, tracker: &Url, completed: bool) {
        if let Some(told) = self.announced.lock().get_mut(tracker) {
            told.completed = completed;
        }
    }

    /// Sends one announce and reads the answer. `addrs`: the UDP tracker's addresses at the last
    /// lookup, used while its name does not resolve.
    async fn request(
        &self,
        tracker: &SupportedTracker,
        client: &UdpTrackerClient,
        event: Option<AnnounceEvent>,
        stats: &TrackerCommsStats,
        addrs: &mut Option<UdpTrackerResolveResult>,
    ) -> anyhow::Result<Announced> {
        let _in_flight = crate::AnnounceInFlight::start();
        match tracker {
            SupportedTracker::Http(url) => self.request_http(url, event, stats).await,
            SupportedTracker::Udp(url) => {
                let host = url.host().context("missing host")?;
                let port = url.port().context("missing port")?;
                let resolved = udp_tracker_to_socket_addrs(host, port, self.net.as_ref())
                    .instrument(trace_span!("resolve"))
                    .await;
                let found = match (resolved, *addrs) {
                    (Ok(found), _) | (Err(_), Some(found)) => found,
                    (Err(err), None) => return Err(err),
                };
                *addrs = Some(found);
                let mut a = self.request_udp(found, client, event, stats).await?;
                a.interval = announce_interval(url, a.interval.as_secs());
                Ok(a)
            }
        }
    }

    async fn request_http(
        &self,
        tracker_url: &Url,
        event: Option<AnnounceEvent>,
        stats: &TrackerCommsStats,
    ) -> anyhow::Result<Announced> {
        let request = tracker_comms_http::TrackerRequest {
            info_hash: &self.info_hash,
            peer_id: &self.peer_id,
            port: self.announce_port,
            uploaded: stats.uploaded_bytes,
            downloaded: stats.fetched_bytes,
            left: stats.get_left_to_download_bytes(),
            compact: true,
            no_peer_id: false,
            event: event.map(|e| match e {
                AnnounceEvent::Started => tracker_comms_http::TrackerRequestEvent::Started,
                AnnounceEvent::Completed => tracker_comms_http::TrackerRequestEvent::Completed,
                AnnounceEvent::Stopped => tracker_comms_http::TrackerRequestEvent::Stopped,
            }),
            ip: self.opts.announce_ip,
            numwant: None,
            key: Some(self.key),
            trackerid: None,
        };

        let mut url = tracker_url.clone();

        let mut queries = request.as_querystring();
        if let Some(url_query) = url.query() {
            queries.push_str(&format!("&{}", url_query));
        }
        url.set_query(Some(&queries));

        let response = self.net.http_get(url).await?;
        if !(200..300).contains(&response.status) {
            anyhow::bail!("tracker responded with HTTP {}", response.status);
        }
        let bytes = response.body;
        if let Ok((error, _)) =
            bencode::from_bytes_with_rest::<tracker_comms_http::TrackerError>(&bytes)
        {
            anyhow::bail!(
                "tracker returned failure. Failure reason: {}",
                error.failure_reason
            )
        };
        let response = bencode::from_bytes_with_rest::<tracker_comms_http::TrackerResponse>(&bytes)
            .map_err(|e| {
                tracing::trace!("error deserializing TrackerResponse: {e:#}");
                e.into_kind()
            })?
            .0;

        Ok(Announced {
            interval: announce_interval(tracker_url, response.interval),
            min_interval: Duration::from_secs(
                response.min_interval.unwrap_or(0).min(MAX_INTERVAL.as_secs()),
            ),
            seeders: response.complete.map(|v| v.min(u32::MAX as u64) as u32),
            leechers: response.incomplete.map(|v| v.min(u32::MAX as u64) as u32),
            peers: response.iter_peers().collect(),
            warning: response
                .warning_message
                .as_ref()
                .map(|w| String::from_utf8_lossy(w.0).trim().to_owned())
                .filter(|w| !w.is_empty()),
        })
    }

    /// One UDP announce to the tracker's addresses (both families at once when it has both and
    /// we do). It worked if one of them answered.
    async fn request_udp(
        &self,
        addrs: UdpTrackerResolveResult,
        client: &UdpTrackerClient,
        event: Option<AnnounceEvent>,
        stats: &TrackerCommsStats,
    ) -> anyhow::Result<Announced> {
        let one = async |addr: SocketAddr| {
            if !client.can_send_to(&addr) {
                let kind = if addr.is_ipv6() { "IPv6" } else { "IPv4" };
                bail!("the tracker at {addr} is unreachable: there is no {kind} here");
            }
            self.request_udp_addr(addr, client, event, stats)
                .instrument(trace_span!("udp request", ?addr))
                .await
                .inspect_err(|e| debug!(?addr, "error reading announce response: {e:#}"))
        };
        match addrs {
            UdpTrackerResolveResult::One(addr) => one(addr).await,
            UdpTrackerResolveResult::Two(v4, v6) => {
                match tokio::join!(one(v4.into()), one(v6.into())) {
                    (Ok(mut a), Ok(b)) => {
                        a.interval = a.interval.min(b.interval);
                        a.seeders = a.seeders.max(b.seeders);
                        a.leechers = a.leechers.max(b.leechers);
                        a.peers.extend(b.peers);
                        Ok(a)
                    }
                    (Ok(a), Err(_)) | (Err(_), Ok(a)) => Ok(a),
                    (Err(e4), Err(_)) => Err(e4),
                }
            }
        }
    }

    async fn request_udp_addr(
        &self,
        addr: SocketAddr,
        client: &UdpTrackerClient,
        event: Option<AnnounceEvent>,
        stats: &TrackerCommsStats,
    ) -> anyhow::Result<Announced> {
        use tracker_comms_udp::*;

        let request = AnnounceFields {
            info_hash: self.info_hash,
            peer_id: self.peer_id,
            downloaded: stats.fetched_bytes,
            left: stats.get_left_to_download_bytes(),
            uploaded: stats.uploaded_bytes,
            event: match event {
                None => EVENT_NONE,
                Some(AnnounceEvent::Started) => EVENT_STARTED,
                Some(AnnounceEvent::Completed) => EVENT_COMPLETED,
                Some(AnnounceEvent::Stopped) => EVENT_STOPPED,
            },
            key: self.key,
            port: self.announce_port,
            ip: match self.opts.announce_ip {
                Some(IpAddr::V4(ip)) if addr.is_ipv4() => ip.to_bits(),
                _ => 0,
            },
        };
        let response = client.announce(addr, request).await?;
        trace!(len = response.addrs.len(), "received announce response");
        Ok(Announced {
            interval: Duration::from_secs(response.interval.into()),
            min_interval: Duration::ZERO,
            seeders: Some(response.seeders),
            leechers: Some(response.leechers),
            peers: response.addrs,
            warning: None,
        })
    }

    /// Tiers as libtorrent has them when "announce to all trackers in a tier" or "to all
    /// tiers" is off: within a tier the first tracker that answers is used until it fails,
    /// then the next; without "all tiers", only the first tier with a working tracker.
    ///
    /// Each tracker keeps its own schedule: the next announce comes after the interval it
    /// asked for, or after its own back-off when it failed, never at another tracker's pace.
    async fn run_tiered(
        &self,
        tiers: Vec<Vec<SupportedTracker>>,
        client: UdpTrackerClient,
    ) -> anyhow::Result<()> {
        let mut schedules: Vec<Vec<Schedule>> = tiers
            .iter()
            .map(|t| vec![Schedule::default(); t.len()])
            .collect();
        let mut working = vec![0usize; tiers.len()];
        loop {
            let armed = self.arm();
            let now = Instant::now();
            for (ti, tier) in tiers.iter().enumerate() {
                let sched = &mut schedules[ti];
                if self.opts.all_in_tier {
                    let due = tier.iter().zip(sched.iter_mut()).filter(|(_, s)| s.is_due(now));
                    futures::future::join_all(due.map(|(tracker, s)| {
                        let client = &client;
                        async move {
                            s.due = Some(self.announce_once(tracker, client, s).await);
                        }
                    }))
                    .await;
                } else {
                    let n = tier.len();
                    for k in 0..n {
                        let idx = (working[ti] + k) % n;
                        if !sched[idx].is_due(now) {
                            if sched[idx].ok {
                                // The working tracker, not due yet.
                                break;
                            }
                            // Backing off: the next one in the tier, if it is due.
                            continue;
                        }
                        let s = &mut sched[idx];
                        s.due = Some(self.announce_once(&tier[idx], &client, s).await);
                        if s.ok {
                            working[ti] = idx;
                            break;
                        }
                    }
                }
                if !self.opts.all_tiers && sched.iter().any(|s| s.ok) {
                    break;
                }
            }
            // The next wake-up: the earliest tracker due among those the next pass may call.
            let now = Instant::now();
            let mut wake: Option<Instant> = None;
            for (ti, sched) in schedules.iter().enumerate() {
                let tier_ok = sched.iter().any(|s| s.ok);
                for (i, s) in sched.iter().enumerate() {
                    if !self.opts.all_in_tier && tier_ok && i != working[ti] {
                        continue;
                    }
                    let due = s.due.unwrap_or(now);
                    wake = Some(wake.map_or(due, |w| w.min(due)));
                }
                if !self.opts.all_tiers && tier_ok {
                    break;
                }
            }
            let wait = wake
                .unwrap_or(now + Duration::from_secs(60))
                .saturating_duration_since(now);
            if self.wait(wait, armed).await {
                // "Reannounce now": every tracker is due, or will be as soon as it allows.
                for (tracker, s) in tiers.iter().flatten().zip(schedules.iter_mut().flatten()) {
                    s.due = self.due_when_asked(tracker.url(), s.not_before);
                }
            }
        }
    }

    /// Tells one tracker the torrent stopped, and before that that it was finished if the
    /// tracker does not know (the end of the download may be what ended the stream).
    async fn send_stopped(&self, url: &Url, told: Told, client: &UdpTrackerClient) {
        let tracker = match url.scheme() {
            "http" | "https" => SupportedTracker::Http(url.clone()),
            _ => SupportedTracker::Udp(url.clone()),
        };
        let stats = self.stats.get();
        let completed = told
            .owes_completed(&stats)
            .then_some(AnnounceEvent::Completed);
        let mut addrs = None;
        for event in completed.into_iter().chain([AnnounceEvent::Stopped]) {
            let result = self
                .request(&tracker, client, Some(event), &stats, &mut addrs)
                .await;
            match result {
                Ok(_) => debug!(tracker = %url.host_str().unwrap_or_default(), ?event, "told the tracker"),
                Err(e) => debug!(tracker = %url.host_str().unwrap_or_default(), ?event, "announce failed: {e:#}"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{HashMap, HashSet},
        net::IpAddr,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use futures::{StreamExt, future::BoxFuture};
    use librqbit_core::hash_id::Id20;
    use parking_lot::Mutex;
    use tokio_util::sync::CancellationToken;
    use url::Url;

    use super::{
        SupportedTracker, TorrentStatsProvider, TrackerComms, TrackerCommsStats, TrackerEvent,
        TrackerOptions, announce_interval, group_tiers,
    };
    use crate::{HttpResponse, TrackerNet, UdpTrackerClient};

    /// Answers announces from a script: the URLs that fail, everything else with an
    /// interval of an hour and one peer.
    struct FakeNet {
        failing: Mutex<HashSet<String>>,
        asked: Arc<Mutex<Vec<String>>>,
        calls: AtomicUsize,
        /// A "stopped" announce reaches the tracker (is put in `asked`) this late.
        stop_delay: Mutex<Duration>,
        /// The interval a host answers with, seconds (an hour when not given).
        intervals: Mutex<HashMap<String, u64>>,
        /// The "min interval" every host answers with.
        min_interval: Mutex<Option<u64>>,
    }

    /// A torrent whose numbers a test sets, with what was heard of its trackers.
    #[derive(Clone, Default)]
    struct FakeTorrent {
        sent: Arc<AtomicUsize>,
        fetched: Arc<AtomicUsize>,
        complete: Arc<std::sync::atomic::AtomicBool>,
        errors: Arc<Mutex<Vec<String>>>,
        answers: Arc<AtomicUsize>,
    }

    impl TorrentStatsProvider for FakeTorrent {
        fn get(&self) -> TrackerCommsStats {
            let complete = self.complete.load(Ordering::SeqCst);
            TrackerCommsStats {
                uploaded_bytes: self.sent.load(Ordering::SeqCst) as u64,
                fetched_bytes: self.fetched.load(Ordering::SeqCst) as u64,
                downloaded_bytes: if complete { 1000 } else { 400 },
                total_bytes: 1000,
                complete,
                ..Default::default()
            }
        }

        fn on_tracker_event(&self, _tracker: &Url, event: TrackerEvent) {
            match event {
                TrackerEvent::Announced { .. } => {
                    self.answers.fetch_add(1, Ordering::SeqCst);
                }
                TrackerEvent::Failed(e) => self.errors.lock().push(e),
            }
        }
    }

    impl FakeNet {
        fn new(failing: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                failing: Mutex::new(failing.iter().map(|s| s.to_string()).collect()),
                asked: Arc::new(Mutex::new(Vec::new())),
                calls: AtomicUsize::new(0),
                stop_delay: Mutex::new(Duration::ZERO),
                intervals: Mutex::new(HashMap::new()),
                min_interval: Mutex::new(None),
            })
        }

        fn asked(&self) -> Vec<String> {
            self.asked.lock().clone()
        }
    }

    impl TrackerNet for FakeNet {
        fn http_get(&self, url: Url) -> BoxFuture<'static, anyhow::Result<HttpResponse>> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let host = url.host_str().unwrap_or_default().to_owned();
            let query = url.query().unwrap_or_default().to_owned();
            let asked = format!("{host}?{query}");
            let delay = if query.contains("event=stopped") {
                *self.stop_delay.lock()
            } else {
                Duration::ZERO
            };
            let late = (!delay.is_zero()).then(|| (self.asked.clone(), asked.clone()));
            if late.is_none() {
                self.asked.lock().push(asked);
            }
            let fail = self.failing.lock().contains(&host);
            let interval = self.intervals.lock().get(&host).copied().unwrap_or(3600);
            let min = self.min_interval.lock();
            let min = min.map_or(String::new(), |m| format!("12:min intervali{m}e"));
            Box::pin(async move {
                if let Some((log, asked)) = late {
                    tokio::time::sleep(delay).await;
                    log.lock().push(asked);
                }
                if fail {
                    anyhow::bail!("down");
                }
                Ok(HttpResponse {
                    status: 200,
                    body: [
                        format!("d8:intervali{interval}e{min}").as_bytes(),
                        b"5:peers6:\x7f\x00\x00\x01\x1a\xe1e".as_slice(),
                    ]
                    .concat(),
                })
            })
        }

        fn resolve(&self, host: String) -> BoxFuture<'static, anyhow::Result<Vec<IpAddr>>> {
            Box::pin(async move {
                let ip = host.parse().map_err(|_| anyhow::anyhow!("no DNS in this test"))?;
                Ok(vec![ip])
            })
        }
    }

    fn urls(list: &[&str]) -> HashSet<Url> {
        list.iter()
            .map(|h| Url::parse(&format!("http://{h}/announce")).unwrap())
            .collect()
    }

    async fn udp() -> UdpTrackerClient {
        UdpTrackerClient::new(CancellationToken::new(), None, true)
            .await
            .unwrap()
    }

    fn start(
        net: Arc<FakeNet>,
        trackers: &[&str],
        tiers: &[(&str, usize)],
        opts: TrackerOptions,
        reannounce: Option<Arc<tokio::sync::Notify>>,
        udp: UdpTrackerClient,
    ) -> futures::stream::BoxStream<'static, std::net::SocketAddr> {
        let tiers: HashMap<Url, usize> = tiers
            .iter()
            .map(|(h, t)| (Url::parse(&format!("http://{h}/announce")).unwrap(), *t))
            .collect();
        start_for(Box::new(()), net, urls(trackers), tiers, opts, reannounce, udp)
    }

    fn start_for(
        torrent: Box<dyn TorrentStatsProvider>,
        net: Arc<FakeNet>,
        trackers: HashSet<Url>,
        tiers: HashMap<Url, usize>,
        opts: TrackerOptions,
        reannounce: Option<Arc<tokio::sync::Notify>>,
        udp: UdpTrackerClient,
    ) -> futures::stream::BoxStream<'static, std::net::SocketAddr> {
        TrackerComms::start(
            Id20::new([7; 20]),
            Id20::new([8; 20]),
            trackers,
            torrent,
            None,
            6881,
            net,
            udp,
            reannounce,
            opts,
            tiers,
        )
        .unwrap()
    }

    #[test]
    fn tiers_follow_the_given_order_and_unknown_trackers_come_last() {
        let t = |h: &str| SupportedTracker::Http(Url::parse(&format!("http://{h}/a")).unwrap());
        let tiers: HashMap<Url, usize> = [("b", 0), ("a", 1), ("c", 0)]
            .iter()
            .map(|(h, n)| (Url::parse(&format!("http://{h}/a")).unwrap(), *n))
            .collect();
        let grouped = group_tiers(vec![t("a"), t("b"), t("c"), t("z")], &tiers);
        let hosts: Vec<Vec<&str>> = grouped
            .iter()
            .map(|g| g.iter().map(|t| t.url().host_str().unwrap()).collect())
            .collect();
        assert_eq!(hosts, vec![vec!["b", "c"], vec!["a"], vec!["z"]]);
    }

    #[tokio::test]
    async fn one_tracker_per_tier_and_first_tier_only() {
        let net = FakeNet::new(&["a1"]);
        let mut rx = start(
            net.clone(),
            &["a1", "a2", "a3", "b1"],
            &[("a1", 0), ("a2", 0), ("a3", 0), ("b1", 1)],
            TrackerOptions {
                all_in_tier: false,
                all_tiers: false,
                ..Default::default()
            },
            None,
            udp().await,
        );
        let peer = tokio::time::timeout(Duration::from_secs(5), rx.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(peer.port(), 6881);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let hosts: Vec<String> = net
            .asked()
            .iter()
            .map(|a| a.split('?').next().unwrap().to_owned())
            .collect();
        // a1 failed, a2 answered: a3 and the second tier are left alone.
        assert_eq!(hosts, vec!["a1", "a2"]);
        assert!(net.asked()[1].contains("event=started"));
    }

    #[tokio::test]
    async fn every_tier_when_asked_and_announce_ip() {
        let net = FakeNet::new(&[]);
        let mut rx = start(
            net.clone(),
            &["a1", "a2", "b1"],
            &[("a1", 0), ("a2", 0), ("b1", 1)],
            TrackerOptions {
                all_in_tier: false,
                all_tiers: true,
                announce_ip: Some("203.0.113.7".parse().unwrap()),
                ..Default::default()
            },
            None,
            udp().await,
        );
        for _ in 0..2 {
            tokio::time::timeout(Duration::from_secs(5), rx.next())
                .await
                .unwrap()
                .unwrap();
        }
        let asked = net.asked();
        let hosts: Vec<&str> = asked.iter().map(|a| a.split('?').next().unwrap()).collect();
        assert_eq!(hosts, vec!["a1", "b1"]);
        assert!(asked.iter().all(|a| a.contains("&ip=203.0.113.7")));
    }

    /// Trackers announced together keep their own schedules: one that asks for an hour is not
    /// called at another one's one-minute pace, and one that fails waits for its own back-off.
    #[tokio::test(start_paused = true)]
    async fn each_tracker_keeps_its_own_interval() {
        let net = FakeNet::new(&["down"]);
        net.intervals.lock().insert("fast".into(), 60);
        let mut rx = start(
            net.clone(),
            &["fast", "slow", "down"],
            &[("fast", 0), ("slow", 0), ("down", 0)],
            TrackerOptions {
                all_in_tier: true,
                all_tiers: false,
                ..Default::default()
            },
            None,
            udp().await,
        );
        let poll = tokio::spawn(async move { while rx.next().await.is_some() {} });
        tokio::time::sleep(Duration::from_secs(130)).await;
        poll.abort();
        let count = |h: &str| {
            net.asked()
                .iter()
                .filter(|a| a.split('?').next() == Some(h))
                .count()
        };
        assert_eq!(count("fast"), 3, "{:?}", net.asked());
        assert_eq!(count("slow"), 1, "{:?}", net.asked());
        // At once, after 10 s, 20 s and 40 s more (and a bit of jitter each time).
        assert_eq!(count("down"), 4, "{:?}", net.asked());
    }

    #[test]
    fn intervals_are_kept_within_reason() {
        let secs_at = |url: &str, v| announce_interval(&Url::parse(url).unwrap(), v).as_secs();
        let secs = |v| secs_at("http://t.test/announce", v);
        assert_eq!(secs(0), 1800);
        assert_eq!(secs(1), 60);
        assert_eq!(secs(1800), 1800);
        assert_eq!(secs(u64::MAX), 86400);
        assert_eq!(secs_at("http://127.0.0.1/announce", 2), 2);
        assert_eq!(secs_at("udp://[::1]:80", 2), 2);
        assert_eq!(secs_at("udp://1.2.3.4:80", 2), 60);
    }

    /// The events of one tracker's announces, with the bytes it was told of.
    fn told(net: &FakeNet) -> Vec<String> {
        net.asked()
            .iter()
            .map(|a| {
                let field = |name: &str| {
                    let q = a.split_once('?').unwrap().1;
                    let v = q.split('&').find_map(|p| p.strip_prefix(name));
                    v.unwrap_or("-").to_owned()
                };
                let (event, up) = (field("event="), field("uploaded="));
                format!("{event} {up} {} {}", field("downloaded="), field("left="))
            })
            .collect()
    }

    /// "started" once, "completed" once and as soon as the download ends, and true numbers,
    /// also in "stopped". With tiers and without.
    #[tokio::test(start_paused = true)]
    async fn a_tracker_hears_each_event_once() {
        for tiers in [true, false] {
            let net = FakeNet::new(&[]);
            let torrent = FakeTorrent::default();
            let now = Arc::new(tokio::sync::Notify::new());
            let opts = TrackerOptions {
                all_in_tier: !tiers,
                stop_timeout: Duration::from_secs(2),
                ..Default::default()
            };
            let mut rx = start_for(
                Box::new(torrent.clone()),
                net.clone(),
                urls(&["ev"]),
                HashMap::new(),
                opts,
                Some(now.clone()),
                udp().await,
            );
            let poll = tokio::spawn(async move { while rx.next().await.is_some() {} });
            let soon = || tokio::time::sleep(Duration::from_secs(1));
            soon().await;
            torrent.sent.store(50, Ordering::SeqCst);
            torrent.fetched.store(600, Ordering::SeqCst);
            torrent.complete.store(true, Ordering::SeqCst);
            now.notify_waiters();
            soon().await;
            now.notify_waiters();
            soon().await;
            tokio::time::sleep(Duration::from_secs(3600)).await;
            torrent.sent.store(70, Ordering::SeqCst);
            poll.abort();
            soon().await;
            assert_eq!(
                told(&net),
                vec![
                    "started 0 0 600",
                    "completed 50 600 0",
                    "- 50 600 0",
                    "- 50 600 0",
                    "stopped 70 600 0"
                ],
                "tiers: {tiers}"
            );
        }
    }

    /// A torrent that was complete at the start, or turned out to be when its files were
    /// checked, was not downloaded: no "completed". One that ends together with its stream is
    /// told both.
    #[tokio::test(start_paused = true)]
    async fn completed_is_said_only_of_a_download() {
        for (complete_at_start, fetched) in [(true, 0), (false, 0), (false, 600)] {
            let net = FakeNet::new(&[]);
            let torrent = FakeTorrent::default();
            torrent.complete.store(complete_at_start, Ordering::SeqCst);
            let mut rx = start_for(
                Box::new(torrent.clone()),
                net.clone(),
                urls(&["seed"]),
                HashMap::new(),
                TrackerOptions {
                    stop_timeout: Duration::from_secs(2),
                    ..Default::default()
                },
                None,
                udp().await,
            );
            let poll = tokio::spawn(async move { while rx.next().await.is_some() {} });
            tokio::time::sleep(Duration::from_secs(1)).await;
            torrent.fetched.store(fetched, Ordering::SeqCst);
            torrent.complete.store(true, Ordering::SeqCst);
            poll.abort();
            tokio::time::sleep(Duration::from_secs(1)).await;
            let events: Vec<String> = told(&net)
                .iter()
                .map(|t| t.split(' ').next().unwrap().to_owned())
                .collect();
            if fetched == 0 {
                assert_eq!(events, vec!["started", "stopped"]);
            } else {
                assert_eq!(events, vec!["started", "completed", "stopped"]);
            }
        }
    }

    /// "Announce again" waits until the tracker allows it, the end of the download does not.
    #[tokio::test(start_paused = true)]
    async fn the_min_interval_holds_back_announces_by_hand() {
        for tiers in [true, false] {
            let net = FakeNet::new(&[]);
            *net.min_interval.lock() = Some(300);
            net.intervals.lock().insert("min".into(), 1800);
            let torrent = FakeTorrent::default();
            let now = Arc::new(tokio::sync::Notify::new());
            let mut rx = start_for(
                Box::new(torrent.clone()),
                net.clone(),
                urls(&["min"]),
                HashMap::new(),
                TrackerOptions {
                    all_in_tier: !tiers,
                    ..Default::default()
                },
                Some(now.clone()),
                udp().await,
            );
            let poll = tokio::spawn(async move { while rx.next().await.is_some() {} });
            let after = |secs| tokio::time::sleep(Duration::from_secs(secs));
            after(10).await;
            now.notify_waiters();
            after(100).await;
            assert_eq!(net.asked().len(), 1, "sooner than the tracker allows");
            after(200).await;
            assert_eq!(net.asked().len(), 2, "as soon as it allows");
            after(1700).await;
            assert_eq!(net.asked().len(), 2, "the interval, not the least one");
            after(100).await;
            assert_eq!(net.asked().len(), 3);
            now.notify_waiters();
            after(1).await;
            torrent.fetched.store(600, Ordering::SeqCst);
            torrent.complete.store(true, Ordering::SeqCst);
            now.notify_waiters();
            after(1).await;
            assert_eq!(net.asked().len(), 4, "completed");
            assert!(net.asked()[3].contains("event=completed"));
            poll.abort();
        }
    }

    /// A UDP tracker that ignores the first `deaf` packets; the events it was told.
    async fn udp_tracker(deaf: usize) -> (std::net::SocketAddr, Arc<Mutex<Vec<u32>>>) {
        let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = sock.local_addr().unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        let log = events.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 200];
            for n in 0.. {
                let (len, from) = sock.recv_from(&mut buf).await.unwrap();
                if n < deaf {
                    continue;
                }
                let action = buf[8..12].to_vec();
                let mut answer = [&action[..], &buf[12..16]].concat();
                if action == [0, 0, 0, 0] {
                    answer.extend_from_slice(&[9; 8]);
                } else {
                    assert_eq!(len, 98);
                    log.lock().push(u32::from_be_bytes(buf[80..84].try_into().unwrap()));
                    for v in [1800u32, 2, 3] {
                        answer.extend_from_slice(&v.to_be_bytes());
                    }
                    answer.extend_from_slice(&[127, 0, 0, 1, 1, 1]);
                }
                sock.send_to(&answer, from).await.unwrap();
            }
        });
        (addr, events)
    }

    /// One lost packet does not cost an announce, and the events of UDP trackers are the same
    /// as of the others.
    #[tokio::test]
    async fn a_udp_tracker_gets_the_request_again_and_each_event_once() {
        let (addr, events) = udp_tracker(1).await;
        let torrent = FakeTorrent::default();
        let now = Arc::new(tokio::sync::Notify::new());
        let mut rx = start_for(
            Box::new(torrent.clone()),
            FakeNet::new(&[]),
            HashSet::from([Url::parse(&format!("udp://{addr}")).unwrap()]),
            HashMap::new(),
            TrackerOptions {
                stop_timeout: Duration::from_secs(2),
                ..Default::default()
            },
            Some(now.clone()),
            udp().await,
        );
        let peer = tokio::time::timeout(Duration::from_secs(9), rx.next()).await;
        assert_eq!(peer.expect("the lost packet was not sent again").unwrap().port(), 257);
        let poll = tokio::spawn(async move { while rx.next().await.is_some() {} });
        let soon = || tokio::time::sleep(Duration::from_millis(300));
        soon().await;
        torrent.fetched.store(600, Ordering::SeqCst);
        torrent.complete.store(true, Ordering::SeqCst);
        now.notify_waiters();
        soon().await;
        now.notify_waiters();
        soon().await;
        poll.abort();
        soon().await;
        use crate::tracker_comms_udp::*;
        assert_eq!(
            *events.lock(),
            vec![EVENT_STARTED, EVENT_COMPLETED, EVENT_NONE, EVENT_STOPPED]
        );
        assert!(torrent.errors.lock().is_empty());
        assert_eq!(torrent.answers.load(Ordering::SeqCst), 3);
    }

    /// A UDP tracker whose name does not resolve shows an error, and is tried again.
    #[tokio::test(start_paused = true)]
    async fn a_udp_tracker_without_an_address_shows_an_error() {
        let torrent = FakeTorrent::default();
        let mut rx = start_for(
            Box::new(torrent.clone()),
            FakeNet::new(&[]),
            HashSet::from([Url::parse("udp://nowhere.test:80").unwrap()]),
            HashMap::new(),
            TrackerOptions::default(),
            None,
            udp().await,
        );
        let poll = tokio::spawn(async move { while rx.next().await.is_some() {} });
        tokio::time::sleep(Duration::from_secs(20)).await;
        poll.abort();
        let errors = torrent.errors.lock();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].contains("nowhere.test"), "{errors:?}");
    }

    #[tokio::test]
    async fn reannounce_cuts_a_failed_trackers_back_off_short() {
        let net = FakeNet::new(&["t"]);
        let now = Arc::new(tokio::sync::Notify::new());
        let mut rx = start(
            net.clone(),
            &["t"],
            &[],
            TrackerOptions::default(),
            Some(now.clone()),
            udp().await,
        );
        let poll = tokio::spawn(async move { while rx.next().await.is_some() {} });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(net.calls.load(Ordering::SeqCst), 1);
        // The tracker is back; without the fix the next try came only after the back-off.
        net.failing.lock().clear();
        now.notify_waiters();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(net.calls.load(Ordering::SeqCst), 2);
        poll.abort();
    }

    #[tokio::test]
    async fn stopped_goes_to_trackers_that_answered() {
        let net = FakeNet::new(&[]);
        let mut rx = start(
            net.clone(),
            &["t"],
            &[],
            TrackerOptions {
                stop_timeout: Duration::from_secs(2),
                ..Default::default()
            },
            None,
            udp().await,
        );
        tokio::time::timeout(Duration::from_secs(5), rx.next())
            .await
            .unwrap()
            .unwrap();
        drop(rx);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let asked = net.asked();
        assert_eq!(asked.len(), 2, "{asked:?}");
        assert!(asked[1].contains("event=stopped"));
    }

    /// A torrent restarted at once (pause and resume, a changed tracker list): its new
    /// "started" reaches the tracker after the old stream's "stopped", not before it.
    #[tokio::test]
    async fn a_new_start_waits_for_the_stopped_announce() {
        let net = FakeNet::new(&[]);
        *net.stop_delay.lock() = Duration::from_millis(400);
        let opts = TrackerOptions {
            stop_timeout: Duration::from_secs(2),
            ..Default::default()
        };
        let mut rx = start(net.clone(), &["seq"], &[], opts.clone(), None, udp().await);
        tokio::time::timeout(Duration::from_secs(5), rx.next())
            .await
            .unwrap()
            .unwrap();
        drop(rx);
        let mut rx = start(net.clone(), &["seq"], &[], opts, None, udp().await);
        tokio::time::timeout(Duration::from_secs(5), rx.next())
            .await
            .unwrap()
            .unwrap();
        let asked = net.asked();
        let events: Vec<&str> = asked
            .iter()
            .map(|a| {
                if a.contains("event=started") {
                    "started"
                } else if a.contains("event=stopped") {
                    "stopped"
                } else {
                    "other"
                }
            })
            .collect();
        assert_eq!(events, vec!["started", "stopped", "started"]);
    }
}
