use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    io::Read,
    net::{IpAddr, SocketAddr},
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use crate::{
    ApiError, CreateTorrentOptions, FileInfos, ManagedTorrent, ManagedTorrentShared,
    api::TorrentIdOrHash,
    api_error::WithStatus,
    bitv_factory::{BitVFactory, NonPersistentBitVFactory},
    create_torrent,
    create_torrent_file::CreateTorrentResult,
    dht_utils::{ReadMetainfoResult, read_metainfo_from_peer_receiver},
    ip_ranges::IpRanges,
    limits::{Limits, LimitsConfig},
    listen::{Accept, ListenerOptions},
    merge_streams::merge_streams,
    peer_connection::PeerConnectionOptions,
    read_buf::ReadBuf,
    session_persistence::{SessionPersistenceStore, json::JsonSessionPersistenceStore},
    session_stats::SessionStats,
    spawn_utils::BlockingSpawner,
    storage::{
        BoxStorageFactory, StorageFactoryExt, TorrentStorage, filesystem::FilesystemStorageFactory,
    },
    stream_connect::{
        ConnectionKind, ConnectionOptions, SocksProxyConfig, StreamConnector, StreamConnectorArgs,
    },
    torrent_state::{
        ManagedTorrentHandle, ManagedTorrentLocked, ManagedTorrentOptions, ManagedTorrentState,
        TorrentMetadata, TorrentStateLive, initializing::TorrentStateInitializing,
    },
    type_aliases::{BoxAsyncReadVectored, BoxAsyncWrite, PeerStream},
};
use anyhow::{Context, bail};
use arc_swap::{ArcSwap, ArcSwapOption};
use bencode::bencode_serialize_to_writer;
use buffers::{ByteBuf, ByteBufOwned};
use bytes::Bytes;
use clone_to_owned::CloneToOwned;
use dht::{Dht, DhtBuilder, DhtConfig, DhtPersistenceConfig, Id20, PersistentDht, dht_listen_addr};
use futures::{
    FutureExt, Stream, StreamExt, TryFutureExt,
    future::BoxFuture,
    stream::{BoxStream, FuturesUnordered},
};
use http::StatusCode;
use itertools::Itertools;
use librqbit_core::{
    crate_version,
    directories::get_configuration_directory,
    magnet::Magnet,
    peer_id::generate_azereus_style,
    spawn_utils::spawn_with_cancel,
    torrent_metainfo::{TorrentMetaV1Owned, ValidatedTorrentMetaV1Info},
};
use librqbit_lsd::{LocalServiceDiscovery, LocalServiceDiscoveryOptions};
use librqbit_utp::BindDevice;
use parking_lot::RwLock;
use peer_binary_protocol::Handshake;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::{Instrument, debug, debug_span, error, info, trace, warn};
use tracker_comms::{TrackerComms, UdpTrackerClient};

pub const SUPPORTED_SCHEMES: [&str; 3] = ["http:", "https:", "magnet:"];

pub type TorrentId = usize;

struct ParsedTorrentFile {
    meta: TorrentMetaV1Owned,
    torrent_bytes: Bytes,
}

fn torrent_from_bytes(bytes: Bytes) -> anyhow::Result<ParsedTorrentFile> {
    trace!(
        "all fields in torrent: {:#?}",
        bencode::dyn_from_bytes::<ByteBuf>(&bytes)
    );
    let parsed = librqbit_core::torrent_metainfo::torrent_from_bytes(&bytes)?;
    Ok(ParsedTorrentFile {
        meta: parsed.clone_to_owned(Some(&bytes)),
        torrent_bytes: bytes,
    })
}

#[derive(Default)]
pub struct SessionDatabase {
    torrents: HashMap<TorrentId, ManagedTorrentHandle>,
}

impl SessionDatabase {
    fn add_torrent(&mut self, torrent: ManagedTorrentHandle, id: TorrentId) {
        self.torrents.insert(id, torrent);
    }
}

pub struct Session {
    // Core state and services
    pub(crate) db: RwLock<SessionDatabase>,
    next_id: AtomicUsize,
    pub(crate) bitv_factory: Arc<dyn BitVFactory>,
    spawner: BlockingSpawner,

    // Network
    peer_id: Id20,
    announce_port: Option<u16>,
    listen_addr: Option<SocketAddr>,
    dht: Option<Dht>,
    pub(crate) connector: Arc<StreamConnector>,
    reqwest_client: reqwest::Client,
    tracker_net: Arc<dyn tracker_comms::TrackerNet>,
    #[cfg(any(windows, target_os = "macos"))]
    bound_net: Option<Arc<crate::bound_net::BoundTrackerNet>>,
    udp_tracker_client: UdpTrackerClient,
    disable_trackers: bool,
    /// Seed-only mode: a torrent whose files are not complete never goes live.
    pub(crate) seed_only: bool,
    /// Every socket is bound to a network device: no HTTP that the binding does not cover.
    bound_to_device: bool,

    // Lifecycle management
    cancellation_token: CancellationToken,
    _cancellation_token_drop_guard: DropGuard,

    // Runtime settings
    output_folder: PathBuf,
    peer_opts: PeerConnectionOptions,
    default_storage_factory: Option<BoxStorageFactory>,
    persistence: Option<Arc<dyn SessionPersistenceStore>>,
    trackers: HashSet<url::Url>,

    lsd: Option<LocalServiceDiscovery>,

    // Limits and throttling
    pub(crate) concurrent_initialize_semaphore: Arc<tokio::sync::Semaphore>,
    pub ratelimits: Limits,
    /// Places for connected peers across all torrents of the session, if capped.
    pub(crate) peer_semaphore: Option<Arc<tokio::sync::Semaphore>>,

    /// Replaced at run time with `set_blocklist`.
    blocklist: ArcSwap<IpRanges>,
    /// Single addresses refused next to the blocklist, replaced with `set_banned`.
    banned: RwLock<HashSet<IpAddr>>,
    /// BoltTorrent: addresses refused until the restart because they sent bad data.
    bad_senders: RwLock<HashSet<IpAddr>>,
    pub allowlist: Option<IpRanges>,

    // Monitoring / tracing / logging
    pub(crate) stats: Arc<SessionStats>,
    root_span: Option<tracing::Span>,

    // Feature flags
    #[cfg(feature = "disable-upload")]
    _disable_upload: bool,
    pub ipv4_only: bool,
    pub peer_limit: Option<usize>,
    client_name_and_version: String,
    /// Where the peer stream's addresses came from (trackers, DHT, local discovery).
    peer_sources: crate::peer_sources::PeerSources,

    tracker_options: tracker_comms::TrackerOptions,
    /// Banned ranges (CIDR or from-to), replaced with `set_banned_ranges`.
    banned_ranges: ArcSwap<IpRanges>,
    /// When each banned address was last written to the log, so a peer that keeps knocking
    /// is logged once an hour.
    ban_log: parking_lot::Mutex<HashMap<IpAddr, std::time::Instant>>,
    /// BoltTorrent: rate-limit exemptions, upload slots and request caps, changed at run time.
    pub(crate) peer_rules: Arc<crate::peer_rules::PeerRules>,
    /// BoltTorrent: the SAM session, when I2P is on.
    pub(crate) i2p: Option<Arc<crate::i2p::I2pRuntime>>,
}

/// A 40 character hex string is a v1 info hash. Checking the length alone
/// also matches URLs that happen to be 40 characters long, such as
/// https://nyaa.si/download/1234567.torrent.
fn is_bare_info_hash(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

async fn torrent_from_url(
    reqwest_client: &reqwest::Client,
    url: &str,
) -> anyhow::Result<ParsedTorrentFile> {
    let response = reqwest_client
        .get(url)
        .send()
        .await
        .context("error downloading torrent metadata")?;
    if !response.status().is_success() {
        bail!("GET {} returned {}", url, response.status())
    }
    let b = response
        .bytes()
        .await
        .with_context(|| format!("error reading response body from {url}"))?;
    torrent_from_bytes(b).context("error decoding torrent")
}

fn compute_only_files_regex<ByteBuf: AsRef<[u8]>>(
    torrent: &ValidatedTorrentMetaV1Info<ByteBuf>,
    filename_re: &str,
) -> anyhow::Result<Vec<usize>> {
    let filename_re = regex::Regex::new(filename_re).context("filename regex is incorrect")?;
    let mut only_files = Vec::new();
    for (idx, fd) in torrent.iter_file_details().enumerate() {
        let full_path = fd.filename.to_pathbuf();
        if filename_re.is_match(full_path.to_str().unwrap()) {
            only_files.push(idx);
        }
    }
    if only_files.is_empty() {
        bail!("none of the filenames match the given regex")
    }
    Ok(only_files)
}

fn compute_only_files(
    info: &ValidatedTorrentMetaV1Info<ByteBufOwned>,
    only_files: Option<Vec<usize>>,
    only_files_regex: Option<String>,
    list_only: bool,
) -> anyhow::Result<Option<Vec<usize>>> {
    match (only_files, only_files_regex) {
        (Some(_), Some(_)) => {
            bail!("only_files and only_files_regex are mutually exclusive");
        }
        (Some(only_files), None) => {
            let total_files = info.iter_file_lengths().count();
            for id in only_files.iter().copied() {
                if id >= total_files {
                    bail!("file id {} is out of range", id);
                }
            }
            Ok(Some(only_files))
        }
        (None, Some(filename_re)) => {
            let only_files = compute_only_files_regex(info, &filename_re)?;
            for (idx, fd) in info.iter_file_details().enumerate() {
                if !only_files.contains(&idx) {
                    continue;
                }
                if !list_only {
                    info!(filename=?fd.filename, "will download");
                }
            }
            Ok(Some(only_files))
        }
        (None, None) => Ok(None),
    }
}

/// The web seeds (BEP 19) of a list: http and https URLs with a host, each once.
fn parse_web_seeds<'a>(urls: impl Iterator<Item = &'a str>) -> Vec<url::Url> {
    urls.filter_map(|u| url::Url::parse(u.trim()).ok())
        .filter(|u| matches!(u.scheme(), "http" | "https") && u.has_host())
        .unique()
        .collect()
}

fn merge_two_optional_streams<T>(
    s1: Option<impl Stream<Item = T> + Unpin + Send + 'static>,
    s2: Option<impl Stream<Item = T> + Unpin + Send + 'static>,
) -> Option<BoxStream<'static, T>> {
    match (s1, s2) {
        (Some(s1), None) => Some(Box::pin(s1)),
        (None, Some(s2)) => Some(Box::pin(s2)),
        (Some(s1), Some(s2)) => Some(Box::pin(merge_streams(s1, s2))),
        (None, None) => None,
    }
}

/// Options for adding new torrents to the session.
//
// Serialize/deserialize is for Tauri.
#[derive(Default, Serialize, Deserialize)]
pub struct AddTorrentOptions {
    /// Start in paused state.
    #[serde(default)]
    pub paused: bool,
    /// Never request data for this torrent, even in a downloading session.
    #[serde(default)]
    pub seed_only: bool,
    /// Delay disk verification until unpause when adding in the paused state.
    #[serde(default)]
    pub defer_initial_check: bool,
    /// A regex to only download files matching it.
    pub only_files_regex: Option<String>,
    /// An explicit list of file IDs to download.
    /// To see the file indices, run with "list_only".
    pub only_files: Option<Vec<usize>>,
    /// Allow writing on top of existing files, including when resuming a torrent.
    /// You probably want to set it, however for safety it's not default.
    ///
    /// Even when all the torrent pieces have been written, `overwrite` needs to
    /// be enabled in order to resume/seed the torrent.
    #[serde(default)]
    pub overwrite: bool,
    /// Only list the files in the torrent without starting it.
    #[serde(default)]
    pub list_only: bool,
    /// The output folder for the torrent. If not set, the session's default one will be used.
    pub output_folder: Option<String>,
    /// Sub-folder within session's default output folder. Will error if "output_folder" if also set.
    /// By default, multi-torrent files are downloaded to a sub-folder.
    pub sub_folder: Option<String>,
    /// Peer connection options, timeouts etc. If not set, session's defaults will be used.
    pub peer_opts: Option<PeerConnectionOptions>,

    /// Force a refresh interval for polling trackers.
    pub force_tracker_interval: Option<Duration>,

    #[serde(default)]
    pub disable_trackers: bool,

    #[serde(default)]
    pub ratelimits: LimitsConfig,

    /// Initial peers to start of with.
    pub initial_peers: Option<Vec<SocketAddr>>,

    /// Max concurrent connected peers.
    pub peer_limit: Option<usize>,

    /// This is used to restore the session from serialized state.
    pub preferred_id: Option<usize>,

    #[serde(skip)]
    pub storage_factory: Option<BoxStorageFactory>,

    // Custom trackers
    pub trackers: Option<Vec<String>>,

    /// With `trackers` set: announce only to those, not to the ones in the .torrent file.
    #[serde(default)]
    pub replace_trackers: bool,

    /// Start with super seeding (BEP 16) on. See `ManagedTorrent::set_super_seeding`.
    #[serde(default)]
    pub super_seeding: bool,

    /// These web seeds instead of the .torrent's `url-list` (BEP 19).
    #[serde(default)]
    pub web_seeds: Option<Vec<String>>,
    /// These HTTP seeds instead of the .torrent's `httpseeds` (BEP 17).
    #[serde(default)]
    pub http_seeds: Option<Vec<String>>,
    /// The tier of each of `trackers`, in the same order (a missing one: its own tier).
    #[serde(default)]
    pub tracker_tiers: Option<Vec<usize>>,

    /// How pieces are picked from the start. See `ManagedTorrent::set_piece_order`.
    #[serde(skip)]
    pub piece_order: crate::file_info::PieceOrder,
}

pub struct ListOnlyResponse {
    pub info_hash: Id20,
    pub info: ValidatedTorrentMetaV1Info<ByteBufOwned>,
    pub only_files: Option<Vec<usize>>,
    pub output_folder: PathBuf,
    pub seen_peers: Vec<SocketAddr>,
    pub torrent_bytes: Bytes,
}

#[allow(clippy::large_enum_variant)]
pub enum AddTorrentResponse {
    AlreadyManaged(TorrentId, ManagedTorrentHandle),
    ListOnly(ListOnlyResponse),
    Added(TorrentId, ManagedTorrentHandle),
}

impl AddTorrentResponse {
    pub fn into_handle(self) -> Option<ManagedTorrentHandle> {
        match self {
            Self::AlreadyManaged(_, handle) => Some(handle),
            Self::ListOnly(_) => None,
            Self::Added(_, handle) => Some(handle),
        }
    }
}

pub fn read_local_file_including_stdin(filename: &str) -> anyhow::Result<Vec<u8>> {
    let mut buf = Vec::new();
    if filename == "-" {
        std::io::stdin()
            .read_to_end(&mut buf)
            .context("error reading stdin")?;
    } else {
        std::fs::File::open(filename)
            .context("error opening")?
            .read_to_end(&mut buf)
            .context("error reading")?;
    }
    Ok(buf)
}

pub enum AddTorrent<'a> {
    Url(Cow<'a, str>),
    TorrentFileBytes(Bytes),
}

impl<'a> AddTorrent<'a> {
    // Don't call this from HTTP API.
    #[inline(never)]
    pub fn from_cli_argument(path: &'a str) -> anyhow::Result<Self> {
        if SUPPORTED_SCHEMES.iter().any(|s| path.starts_with(s)) {
            return Ok(Self::Url(Cow::Borrowed(path)));
        }
        if path.len() == 40 && !Path::new(path).exists() && Magnet::parse(path).is_ok() {
            return Ok(Self::Url(Cow::Borrowed(path)));
        }
        Self::from_local_filename(path)
    }

    pub fn from_url(url: impl Into<Cow<'a, str>>) -> Self {
        Self::Url(url.into())
    }

    pub fn from_bytes(bytes: impl Into<Bytes>) -> Self {
        Self::TorrentFileBytes(bytes.into())
    }

    // Don't call this from HTTP API.
    #[inline(never)]
    pub fn from_local_filename(filename: &str) -> anyhow::Result<Self> {
        let file = read_local_file_including_stdin(filename)
            .with_context(|| format!("error reading local file {filename:?}"))?;
        Ok(Self::TorrentFileBytes(file.into()))
    }

    pub fn into_bytes(self) -> Bytes {
        match self {
            Self::Url(s) => s.into_owned().into_bytes().into(),
            Self::TorrentFileBytes(b) => b,
        }
    }
}

pub enum SessionPersistenceConfig {
    /// The filename for persistence. By default uses an OS-specific folder.
    Json { folder: Option<PathBuf> },
    #[cfg(feature = "postgres")]
    Postgres { connection_string: String },
}

impl SessionPersistenceConfig {
    pub fn default_json_persistence_folder() -> anyhow::Result<PathBuf> {
        let dir = get_configuration_directory("session")?;
        Ok(dir.data_dir().to_owned())
    }
}

/// Configuration for the DHT subsystem.
/// Set to `None` in `SessionOptions::dht` to disable DHT entirely.
pub struct DhtSessionConfig {
    /// Bootstrap nodes (host:port or ip:port). Uses built-in defaults if None.
    pub bootstrap_addrs: Option<Vec<String>>,
    /// The DHT listen port. Priority: this explicit port -> persisted port
    /// (when persistence is enabled) -> random. The bind IP is derived from
    /// `SessionOptions::ipv4_only` (`0.0.0.0` if true, `[::]` otherwise).
    /// Use `SessionOptions::bind_device_name` to scope the bind to a specific
    /// network interface.
    pub port: Option<u16>,
    /// Persistence behavior. If None, persistence is disabled.
    pub persistence: Option<DhtPersistenceConfig>,
}

impl Default for DhtSessionConfig {
    fn default() -> Self {
        Self {
            bootstrap_addrs: None,
            port: None,
            persistence: Some(DhtPersistenceConfig::default()),
        }
    }
}

pub struct SessionOptions {
    /// DHT configuration. Set to None to disable DHT entirely.
    /// Defaults to DHT enabled with persistence.
    pub dht: Option<DhtSessionConfig>,

    /// What network device to bind to for DHT, BT-UDP, BT-TCP, trackers and LSD.
    /// On OSX will use IP(V6)_BOUND_IF, on Linux will use SO_BINDTODEVICE.
    pub bind_device_name: Option<String>,

    /// Disable tracker communication
    pub disable_trackers: bool,

    /// Enable fastresume, to restore state quickly after restart.
    pub fastresume: bool,

    /// Turn on to dump session contents into a file periodically, so that on next start
    /// all remembered torrents will continue where they left off.
    pub persistence: Option<SessionPersistenceConfig>,
    /// Let the caller add persisted torrents explicitly. Fastresume data remains available.
    pub disable_persistence_restore: bool,

    /// The peer ID to use. If not specified, a random one will be generated.
    pub peer_id: Option<Id20>,

    /// Options for listening on TCP and/or uTP for incoming connections.
    pub listen: Option<ListenerOptions>,
    /// Options for connecting to peers (for outgiong connections).
    pub connect: Option<ConnectionOptions>,

    pub default_storage_factory: Option<BoxStorageFactory>,

    pub cancellation_token: Option<CancellationToken>,

    /// how many concurrent torrent initializations can happen
    pub concurrent_init_limit: Option<usize>,

    /// How many blocking threads does the tokio runtime have.
    /// Will limit blocking work to that number to avoid starving the runtime.
    pub runtime_worker_threads: Option<usize>,

    /// the root span to use. If not set will be None.
    pub root_span: Option<tracing::Span>,

    pub ratelimits: LimitsConfig,
    /// If supplied, use this session's upload bucket across multiple sessions.
    pub shared_upload_limit: Option<Arc<Limits>>,

    pub blocklist_url: Option<String>,
    pub allowlist_url: Option<String>,

    // The list of tracker URLs to always use for each torrent.
    pub trackers: HashSet<url::Url>,

    /// Default peer limit per torrent.
    pub peer_limit: Option<usize>,

    /// Most peers connected at once across all torrents of the session. None = no cap
    /// beyond each torrent's own.
    pub max_connected_peers: Option<usize>,

    #[cfg(feature = "disable-upload")]
    pub disable_upload: bool,

    /// Disable LSD multicast
    pub disable_local_service_discovery: bool,

    /// Force IPv4 only.
    pub ipv4_only: bool,

    /// Seed-only mode: never download. After the initial check a torrent whose files are
    /// not complete goes to the error state instead of starting to download.
    pub seed_only: bool,

    /// DNS servers used for tracker hostnames when `bind_device_name` is set. The queries are
    /// sent through the bound adapter. Defaults to 1.1.1.1 when empty.
    pub dns_servers: Vec<std::net::SocketAddr>,

    /// Override the client name and version used in User-Agent headers and
    /// peer extended handshakes. Defaults to "rqbit X.Y.Z".
    pub client_name_and_version: Option<String>,

    /// Protocol encryption (MSE) for incoming and outgoing peer connections.
    pub encryption: crate::mse::EncryptionMode,

    /// Tiers, announce IP and "stopped" announces. The default is rqbit's own behaviour.
    pub tracker_options: tracker_comms::TrackerOptions,
    /// Most HTTP announces running at once. None = no limit.
    pub max_concurrent_http_announces: Option<usize>,
    /// Accept HTTPS trackers whose certificate does not check out.
    pub accept_invalid_tracker_certs: bool,
    /// BoltTorrent: the peer connection rules at start; `Session::set_peer_rules` changes them.
    pub peer_rules: crate::peer_rules::PeerRulesConfig,
    /// BoltTorrent: I2P peers and trackers through a SAM bridge. None = off (`.i2p` trackers
    /// are then not asked at all).
    pub i2p: Option<crate::i2p::I2pOptions>,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            dht: Some(DhtSessionConfig::default()),
            bind_device_name: None,
            disable_trackers: false,
            fastresume: false,
            persistence: None,
            disable_persistence_restore: false,
            peer_id: None,
            listen: None,
            connect: None,
            default_storage_factory: None,
            cancellation_token: None,
            concurrent_init_limit: None,
            runtime_worker_threads: None,
            root_span: None,
            ratelimits: LimitsConfig::default(),
            shared_upload_limit: None,
            blocklist_url: None,
            allowlist_url: None,
            trackers: HashSet::new(),
            peer_limit: None,
            max_connected_peers: None,
            #[cfg(feature = "disable-upload")]
            disable_upload: false,
            disable_local_service_discovery: false,
            ipv4_only: false,
            seed_only: false,
            dns_servers: Vec::new(),
            client_name_and_version: None,
            encryption: Default::default(),
            tracker_options: Default::default(),
            max_concurrent_http_announces: None,
            accept_invalid_tracker_certs: false,
            peer_rules: Default::default(),
            i2p: None,
        }
    }
}

fn torrent_file_from_info_bytes(
    info_bytes: &[u8],
    trackers: &[url::Url],
    web_seeds: &[url::Url],
) -> anyhow::Result<Bytes> {
    #[derive(Serialize)]
    struct Tmp<'a> {
        announce: &'a str,
        #[serde(rename = "announce-list")]
        announce_list: &'a [&'a [url::Url]],
        info: bencode::raw_value::RawValue<&'a [u8]>,
        /// A magnet link's `ws=` web seeds, kept in the .torrent made from it.
        #[serde(rename = "url-list", skip_serializing_if = "<[url::Url]>::is_empty")]
        url_list: &'a [url::Url],
    }

    let mut w = Vec::new();
    let v = Tmp {
        info: bencode::raw_value::RawValue(info_bytes),
        announce: trackers.first().map(|s| s.as_str()).unwrap_or(""),
        announce_list: &[trackers],
        url_list: web_seeds,
    };
    bencode_serialize_to_writer(&v, &mut w)?;
    Ok(w.into())
}

pub(crate) struct CheckedIncomingConnection {
    pub kind: ConnectionKind,
    pub addr: SocketAddr,
    pub reader: BoxAsyncReadVectored,
    pub writer: BoxAsyncWrite,
    pub read_buf: ReadBuf,
    pub handshake: Handshake,
    /// The payload is RC4-encrypted (MSE).
    pub encrypted: bool,
}

struct InternalAddResult {
    info_hash: Id20,
    metadata: Option<TorrentMetadata>,
    trackers: Vec<url::Url>,
    web_seeds: Vec<url::Url>,
    magnet_has_trackers: bool,
    name: Option<String>,
    /// BEP 17 HTTP seeds.
    http_seeds: Vec<url::Url>,
    /// The tier of each tracker, where it is known.
    tracker_tiers: HashMap<url::Url, usize>,
}

/// Whether the tracker URL is one the session can talk to: http, https or udp. WebTorrent
/// trackers (`ws://`, `wss://`) speak WebRTC, which this client has not.
fn is_supported_tracker(url: &url::Url) -> bool {
    matches!(url.scheme(), "http" | "https" | "udp") && url.has_host()
}

/// A WebTorrent tracker (`ws://`, `wss://`), as a magnet link writes it.
fn is_webtorrent_tracker(t: &str) -> bool {
    let t = t.trim().to_ascii_lowercase();
    t.starts_with("ws://") || t.starts_with("wss://")
}

/// http(s) URLs from a list of strings, each once.
fn http_urls<'a>(list: impl IntoIterator<Item = &'a str>) -> Vec<url::Url> {
    list.into_iter()
        .filter_map(|u| url::Url::parse(u.trim()).ok())
        .filter(|u| matches!(u.scheme(), "http" | "https") && u.has_host())
        .unique()
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PeerDiscovery {
    Public,
    MagnetTrackers,
    Private,
}

impl PeerDiscovery {
    fn for_torrent(private: bool) -> Self {
        if private { Self::Private } else { Self::Public }
    }
}

/// BoltTorrent: the start of a session's HTTP client. On Windows it checks certificates with the
/// same library as `bound_net` (vendor/schannel). The other one lets Windows look up revocation
/// and missing issuers by itself, at addresses the server's certificate names: past the proxy and
/// past the adapter, so a tracker could learn the address they hide.
pub(crate) fn http_client_builder() -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder();
    #[cfg(windows)]
    let builder = builder.tls_backend_native();
    // macOS asks around in the same way when it is the one to check: the roots it trusts are
    // read once and the check is ours (`tls_roots`).
    #[cfg(target_os = "macos")]
    let builder = builder.tls_certs_only(crate::tls_roots::for_reqwest());
    builder
}

impl Session {
    /// Create a new session with default options.
    /// The passed in folder will be used as a default unless overridden per torrent.
    /// It will run a DHT server/client, a TCP listener and .
    #[inline(never)]
    pub fn new(default_output_folder: PathBuf) -> BoxFuture<'static, anyhow::Result<Arc<Self>>> {
        Self::new_with_opts(default_output_folder, SessionOptions::default())
    }

    pub fn cancellation_token(&self) -> &CancellationToken {
        &self.cancellation_token
    }

    pub fn client_name_and_version(&self) -> &str {
        &self.client_name_and_version
    }

    /// Create a new session with options.
    #[inline(never)]
    pub fn new_with_opts(
        default_output_folder: PathBuf,
        mut opts: SessionOptions,
    ) -> BoxFuture<'static, anyhow::Result<Arc<Self>>> {
        async move {
            let peer_id = opts
                .peer_id
                .unwrap_or_else(|| generate_azereus_style(*b"rQ", crate_version!()));
            let token = opts.cancellation_token.take().unwrap_or_default();
            // BoltTorrent: the SAM session (its own plain sockets to the bridge, never the
            // session's bound ones).
            let i2p = opts
                .i2p
                .take()
                .map(|o| crate::i2p::I2pRuntime::start(o, token.child_token(), peer_id));

            #[cfg(feature = "disable-upload")]
            if opts.disable_upload {
                warn!("uploading disabled");
            }

            let bind_device = match opts.bind_device_name.as_ref() {
                Some(name) => Some(
                    BindDevice::new_from_name(name)
                        .with_context(|| format!("error creating bind device {name}"))?,
                ),
                None => None,
            };

            let listen_result = if let Some(listen_opts) = opts.listen.take() {
                Some(
                    listen_opts
                        .start(
                            opts.root_span.as_ref().and_then(|s| s.id()),
                            token.child_token(),
                            bind_device.as_ref(),
                        )
                        .await
                        .context("error starting listeners")?,
                )
            } else {
                None
            };

            let peer_opts = opts
                .connect
                .as_ref()
                .and_then(|p| p.peer_opts)
                .unwrap_or_default();

            async fn persistence_factory(
                opts: &SessionOptions,
                spawner: BlockingSpawner,
            ) -> anyhow::Result<(
                Option<Arc<dyn SessionPersistenceStore>>,
                Arc<dyn BitVFactory>,
            )> {
                macro_rules! make_result {
                    ($store:expr) => {
                        if opts.fastresume {
                            Ok((Some($store.clone()), $store))
                        } else {
                            Ok((Some($store), Arc::new(NonPersistentBitVFactory {})))
                        }
                    };
                }

                match &opts.persistence {
                    Some(SessionPersistenceConfig::Json { folder }) => {
                        let folder = match folder.as_ref() {
                            Some(f) => f.clone(),
                            None => SessionPersistenceConfig::default_json_persistence_folder()?,
                        };

                        let s = Arc::new(
                            JsonSessionPersistenceStore::new(
                                folder,
                                spawner,
                                !opts.disable_persistence_restore,
                            )
                            .await
                            .context("error initializing JsonSessionPersistenceStore")?,
                        );

                        make_result!(s)
                    }
                    #[cfg(feature = "postgres")]
                    Some(SessionPersistenceConfig::Postgres { connection_string }) => {
                        use crate::session_persistence::postgres::PostgresSessionStorage;
                        let p = Arc::new(PostgresSessionStorage::new(connection_string).await?);
                        make_result!(p)
                    }
                    None => Ok((None, Arc::new(NonPersistentBitVFactory {}))),
                }
            }

            const DEFAULT_BLOCKING_THREADS_IF_NOT_SET: usize = 8;
            let spawner = BlockingSpawner::new(
                opts.runtime_worker_threads
                    .unwrap_or(DEFAULT_BLOCKING_THREADS_IF_NOT_SET),
            );

            let (persistence, bitv_factory) = persistence_factory(&opts, spawner.clone())
                .await
                .context("error initializing session persistence store")?;

            let proxy_url = opts.connect.as_ref().and_then(|s| s.proxy_url.as_ref());
            let proxy_config = match proxy_url {
                Some(pu) => Some(
                    SocksProxyConfig::parse(pu)
                        .with_context(|| format!("error parsing proxy url {pu}"))?,
                ),
                None => None,
            };

            let client_name_and_version = opts
                .client_name_and_version
                .unwrap_or_else(|| crate::client_name_and_version().to_owned());

            let make_client = |insecure_tls: bool| -> anyhow::Result<reqwest::Client> {
                let builder = if let Some(proxy_url) = proxy_url {
                    let proxy = reqwest::Proxy::all(proxy_url)
                        .context("error creating socks5 proxy for HTTP")?;
                    http_client_builder().proxy(proxy)
                } else {
                    #[allow(unused_mut)]
                    let mut b = http_client_builder();
                    #[cfg(not(any(windows, target_os = "macos")))]
                    if let Some(bd) = opts.bind_device_name.as_ref() {
                        b = b.interface(bd);
                    }
                    // Defence in depth: the general HTTP client (not used for trackers in
                    // bound mode) still leaves with the adapter's address only.
                    #[cfg(any(windows, target_os = "macos"))]
                    if let Some(bd) = bind_device.as_ref()
                        && let Some(ip) = bd.ipv4()
                    {
                        b = b.local_address(std::net::IpAddr::V4(ip));
                        #[cfg(target_os = "macos")]
                        {
                            b = b.interface(bd.system_name());
                        }
                    }
                    b
                };

                // An empty name (anonymous mode) sends no User-Agent at all.
                let builder = if client_name_and_version.is_empty() {
                    builder
                } else {
                    builder.user_agent(&client_name_and_version)
                };
                builder
                    .danger_accept_invalid_certs(insecure_tls)
                    .build()
                    .context("error building HTTP(S) client")
            };
            let reqwest_client = make_client(false)?;
            let tracker_client = if opts.accept_invalid_tracker_certs {
                make_client(true)?
            } else {
                reqwest_client.clone()
            };

            #[cfg(any(windows, target_os = "macos"))]
            let bound_net = bind_device.as_ref().map(|bd| {
                let mut dns = opts.dns_servers.clone();
                if dns.is_empty() {
                    dns.push(std::net::SocketAddr::from(([1, 1, 1, 1], 53)));
                }
                crate::bound_net::BoundTrackerNet::new_with_tracker_tls(
                    bd.clone(),
                    dns,
                    client_name_and_version.clone(),
                    proxy_config.clone(),
                    opts.accept_invalid_tracker_certs,
                )
            });
            #[cfg(any(windows, target_os = "macos"))]
            let tracker_net: Arc<dyn tracker_comms::TrackerNet> = match bound_net.as_ref() {
                Some(net) => net.clone(),
                None => Arc::new(tracker_comms::SystemTrackerNet::new(tracker_client)),
            };
            #[cfg(not(any(windows, target_os = "macos")))]
            let tracker_net: Arc<dyn tracker_comms::TrackerNet> =
                Arc::new(tracker_comms::SystemTrackerNet::new(tracker_client));
            let tracker_net: Arc<dyn tracker_comms::TrackerNet> =
                match opts.max_concurrent_http_announces {
                    Some(limit) => Arc::new(tracker_comms::LimitedTrackerNet::new(
                        tracker_net,
                        limit,
                    )),
                    None => tracker_net,
                };
            // BoltTorrent: `.i2p` trackers over SAM, and never through DNS.
            let tracker_net: Arc<dyn tracker_comms::TrackerNet> =
                Arc::new(crate::i2p::I2pTrackerNet {
                    inner: tracker_net,
                    i2p: i2p.clone(),
                });

            // Bound to an adapter, the DHT resolves its bootstrap names through the adapter's
            // DNS client too, never through the system resolver.
            #[cfg(any(windows, target_os = "macos"))]
            let dht_resolver = bound_net
                .clone()
                .map(|net| net as Arc<dyn dht::BootstrapResolver>);
            #[cfg(not(any(windows, target_os = "macos")))]
            let dht_resolver: Option<Arc<dyn dht::BootstrapResolver>> = None;

            // A DHT that cannot start is not worth losing the trackers and the peers for: the
            // session goes on without it (`get_dht()` tells), as it does without uTP.
            let dht = if let Some(dht_config) = opts.dht.take() {
                let dht = if let Some(persistence_config) = dht_config.persistence {
                    PersistentDht::create(
                        persistence_config,
                        dht_config.port,
                        opts.ipv4_only,
                        dht_config.bootstrap_addrs,
                        Some(token.clone()),
                        bind_device.as_ref(),
                        dht_resolver.clone(),
                    )
                    .await
                    .context("error initializing persistent DHT")
                } else {
                    let listen_addr = dht_listen_addr(dht_config.port, None, opts.ipv4_only);
                    DhtBuilder::with_config(DhtConfig {
                        bootstrap_addrs: dht_config.bootstrap_addrs,
                        cancellation_token: Some(token.child_token()),
                        bind_device: bind_device.as_ref(),
                        listen_addr: Some(listen_addr),
                        resolver: dht_resolver.clone(),
                        ..Default::default()
                    })
                    .await
                    .context("error initializing DHT")
                };
                dht.inspect_err(|e| error!("DHT is off for this session: {e:#}"))
                    .ok()
            } else {
                None
            };

            let stream_connector = Arc::new(
                StreamConnector::new(StreamConnectorArgs {
                    enable_tcp: opts.connect.as_ref().map(|c| c.enable_tcp).unwrap_or(true),
                    socks_proxy_config: proxy_config,
                    #[cfg(any(windows, target_os = "macos"))]
                    bound_net: bound_net.clone(),
                    utp_socket: listen_result.as_ref().and_then(|l| l.utp_socket.clone()),
                    bind_device: bind_device.clone(),
                    ipv4_only: opts.ipv4_only,
                    encryption: opts.encryption,
                    i2p: i2p.clone(),
                })
                .await
                .context("error creating stream connector")?,
            );

            let blocklist = if let Some(blocklist_url) = opts.blocklist_url {
                info!(url = blocklist_url, "loading p2p blocklist");
                let bl = IpRanges::load_from_url(&reqwest_client, &blocklist_url)
                    .await
                    .with_context(|| format!("error reading blocklist from {blocklist_url}"))?;
                info!(len = bl.len(), "loaded blocklist");
                bl
            } else {
                IpRanges::default()
            };

            let allowlist = if let Some(allowlist_url) = opts.allowlist_url {
                info!(url = allowlist_url, "loading p2p allowlist");
                let al = IpRanges::load_from_url(&reqwest_client, &allowlist_url)
                    .await
                    .with_context(|| format!("error reading allowlist from {allowlist_url}"))?;
                info!(len = al.len(), "loaded allowlist");
                Some(al)
            } else {
                None
            };

            let udp_tracker_client =
                UdpTrackerClient::new(token.clone(), bind_device.as_ref(), opts.ipv4_only)
                    .await
                    .context("error creating UDP tracker client")?;

            let lsd = {
                if opts.disable_local_service_discovery {
                    None
                } else {
                    LocalServiceDiscovery::new(LocalServiceDiscoveryOptions {
                        cancel_token: token.clone(),
                        bind_device: bind_device.as_ref(),
                        ..Default::default()
                    })
                    .await
                    .inspect_err(|e| warn!("error starting local service discovery: {e:#}"))
                    .ok()
                }
            };

            let session = Arc::new(Self {
                persistence,
                bitv_factory,
                peer_id,
                dht,
                peer_opts,
                spawner: spawner.clone(),
                output_folder: default_output_folder,
                next_id: AtomicUsize::new(0),
                db: RwLock::new(Default::default()),
                _cancellation_token_drop_guard: token.clone().drop_guard(),
                cancellation_token: token,
                announce_port: listen_result.as_ref().and_then(|l| l.announce_port),
                listen_addr: listen_result.as_ref().map(|l| l.addr),
                default_storage_factory: opts.default_storage_factory,
                reqwest_client,
                tracker_net,
                #[cfg(any(windows, target_os = "macos"))]
                bound_net,
                seed_only: opts.seed_only,
                bound_to_device: bind_device.is_some(),
                connector: stream_connector,
                root_span: opts.root_span,
                stats: Arc::new(SessionStats::new()),
                concurrent_initialize_semaphore: Arc::new(tokio::sync::Semaphore::new(
                    opts.concurrent_init_limit.unwrap_or(3),
                )),
                udp_tracker_client,
                ratelimits: match opts.shared_upload_limit {
                    Some(limits) => limits.share_upload(opts.ratelimits.download_bps),
                    None => Limits::new(opts.ratelimits),
                },
                ipv4_only: opts.ipv4_only,
                trackers: opts.trackers,
                disable_trackers: opts.disable_trackers,
                peer_limit: opts.peer_limit,
                peer_semaphore: opts
                    .max_connected_peers
                    .map(|n| Arc::new(tokio::sync::Semaphore::new(n))),
                client_name_and_version,

                #[cfg(feature = "disable-upload")]
                _disable_upload: opts.disable_upload,
                blocklist: ArcSwap::from_pointee(blocklist),
                banned: RwLock::new(HashSet::new()),
                bad_senders: Default::default(),
                allowlist,
                lsd,
                peer_sources: Default::default(),
                tracker_options: opts.tracker_options,
                banned_ranges: ArcSwap::from_pointee(IpRanges::default()),
                ban_log: Default::default(),
                peer_rules: Arc::new(crate::peer_rules::PeerRules::new(opts.peer_rules)),
                i2p,
            });

            if let Some(rt) = session.i2p.clone() {
                let acceptor =
                    crate::i2p::I2pAcceptor::start(&rt, session.cancellation_token.child_token());
                session.spawn(
                    debug_span!(parent: session.rs(), "i2p_listen"),
                    "i2p_listen",
                    {
                        let this = session.clone();
                        async move {
                            this.task_listener(
                                acceptor,
                                crate::listen::DEFAULT_MAX_PENDING_INCOMING_HANDSHAKE_CHECKS,
                            )
                            .await
                        }
                    },
                );
            }

            session.spawn(debug_span!(parent: session.rs(), "choker"), "choker", {
                let weak = Arc::downgrade(&session);
                crate::choker::run(weak, session.peer_rules.clone())
            });

            if let Some(mut listen) = listen_result {
                if let Some(tcp) = listen.tcp_socket.take() {
                    let max_pending_incoming_handshake_checks =
                        listen.max_pending_incoming_handshake_checks;
                    session.spawn(
                        debug_span!(parent: session.rs(), "tcp_listen", addr = ?listen.addr),
                        "tcp_listen",
                        {
                            let this = session.clone();
                            async move {
                                this.task_listener(tcp, max_pending_incoming_handshake_checks)
                                    .await
                            }
                        },
                    );
                }
                if let Some(utp) = listen.utp_socket.take() {
                    let max_pending_incoming_handshake_checks =
                        listen.max_pending_incoming_handshake_checks;
                    session.spawn(
                        debug_span!(parent: session.rs(), "utp_listen", addr = ?listen.addr),
                        "utp_listen",
                        {
                            let this = session.clone();
                            async move {
                                this.task_listener(utp, max_pending_incoming_handshake_checks)
                                    .await
                            }
                        },
                    );
                }
                // The router maps the port we really listen on; a different port reported to
                // trackers (`announce_port`) is for a forwarding made elsewhere (libtorrent).
                if listen.enable_upnp_port_forwarding {
                    let listen_port = listen.addr.port();
                    info!(port = listen_port, "starting UPnP port forwarder");
                    let bind_device = bind_device.clone();
                    #[cfg(any(windows, target_os = "macos"))]
                    let http = session
                        .bound_net
                        .clone()
                        .map(|net| net as Arc<dyn librqbit_upnp::UpnpHttp>);
                    #[cfg(not(any(windows, target_os = "macos")))]
                    let http = None;
                    session.spawn(
                        debug_span!(parent: session.rs(), "upnp_forward", port = listen_port),
                        "upnp_forward",
                        Self::task_upnp_port_forwarder(listen_port, bind_device, http),
                    );
                }
            }

            if !opts.disable_persistence_restore
                && let Some(persistence) = session.persistence.as_ref()
            {
                info!("will use {persistence:?} for session persistence");

                let mut ps = persistence.stream_all().await?;
                let mut added_all = false;
                let mut futs = FuturesUnordered::new();

                while !added_all || !futs.is_empty() {
                    // NOTE: this closure exists purely to workaround rustfmt screwing up when inlining it.
                    let add_torrent_span = |info_hash: &Id20| -> tracing::Span {
                        debug_span!(parent: session.rs(), "add_torrent", info_hash=?info_hash)
                    };
                    tokio::select! {
                        Some(res) = futs.next(), if !futs.is_empty() => {
                            if let Err(e) = res {
                                error!("error adding torrent to session: {e:#}");
                            }
                        }
                        st = ps.next(), if !added_all => {
                            match st {
                                Some(st) => {
                                    let (id, st) = st?;
                                    let span = add_torrent_span(st.info_hash());
                                    let (add_torrent, mut opts) = st.into_add_torrent()?;
                                    opts.preferred_id = Some(id);
                                    let fut = session.add_torrent(add_torrent, Some(opts));
                                    let fut = fut.instrument(span);
                                    futs.push(fut);
                                },
                                None => added_all = true
                            };
                        }
                    };
                }
            }

            session.start_speed_estimator_updater();

            Ok(session)
        }
        .boxed()
    }

    async fn check_incoming_connection(
        self: Arc<Self>,
        addr: SocketAddr,
        kind: ConnectionKind,
        mut reader: BoxAsyncReadVectored,
        writer: BoxAsyncWrite,
    ) -> anyhow::Result<(Arc<TorrentStateLive>, CheckedIncomingConnection)> {
        let rwtimeout = self
            .peer_opts
            .read_write_timeout
            .unwrap_or_else(|| Duration::from_secs(10));

        let incoming_ip = addr.ip();
        if self.is_blocked(incoming_ip) {
            self.log_ban(incoming_ip, "incoming connection refused");
            self.stats
                .counters
                .blocked_incoming
                .fetch_add(1, Ordering::Relaxed);
            bail!("Incoming ip {incoming_ip} is in blocklist");
        }
        let over_i2p = matches!(kind, ConnectionKind::I2p);
        if !over_i2p && self.allowlist.as_ref().is_some_and(|l| !l.has(incoming_ip)) {
            self.stats
                .counters
                .blocked_incoming
                .fetch_add(1, Ordering::Relaxed);
            bail!("Incoming ip {incoming_ip} is not in allowlist");
        }

        // A plain handshake starts with "\x13BitTorrent protocol"; anything else is taken
        // for the start of an MSE handshake.
        let mode = self.connector.encryption();
        let first = crate::mse::read_first_bytes(&mut reader, rwtimeout).await?;
        let (mut reader, writer, mse_hash, encrypted) =
            if crate::mse::looks_like_plain_handshake(&first) {
                // Over I2P there is no MSE (the stream is encrypted end to end).
                if !mode.accepts_plain() && !over_i2p {
                    bail!("refusing a plain connection: encryption is required");
                }
                let reader: BoxAsyncReadVectored =
                    Box::new(crate::mse::CipherReader::with_prefix(reader, first));
                (reader, writer, None, false)
            } else {
                if !mode.accepts_mse() {
                    bail!("refusing an encrypted connection: encryption is off");
                }
                let accepted = tokio::time::timeout(
                    rwtimeout,
                    crate::mse::respond(
                        reader,
                        writer,
                        first,
                        |req2| self.find_torrent_by_req2(req2),
                        |provide| mode.select(provide),
                    ),
                )
                .await
                .context("timeout in the encryption handshake")?
                .context("encryption handshake failed")?;
                let est = accepted.established;
                (est.reader, est.writer, Some(accepted.info_hash), est.rc4)
            };

        let mut read_buf = ReadBuf::new();
        let h = read_buf
            .read_handshake(&mut reader, rwtimeout)
            .await
            .context("error reading handshake")?;
        trace!("received handshake from {addr}: {:?}", h);

        if h.peer_id == self.peer_id || self.i2p.as_ref().is_some_and(|rt| h.peer_id == rt.peer_id)
        {
            bail!("seems like we are connecting to ourselves, ignoring");
        }
        if mse_hash.is_some_and(|hash| hash != h.info_hash) {
            bail!("the handshake is for another torrent than the encryption handshake");
        }

        let (id, torrent) = self
            .db
            .read()
            .torrents
            .iter()
            .find(|(_, t)| t.info_hash() == h.info_hash || t.alt_info_hash() == Some(h.info_hash))
            .map(|(id, t)| (*id, t.clone()))
            .with_context(|| format!("didn't find a matching torrent {:?}", h.info_hash))?;

        // BoltTorrent: an I2P torrent without mixed mode takes only I2P peers, the others none.
        if !self.peer_net_of(&torrent).allows(&addr) {
            bail!("torrent {id} does not take peers from this network ({kind})");
        }

        let live = torrent
            .live_wait_initializing(Duration::from_secs(5))
            .await
            .with_context(|| format!("torrent {id} is not live, ignoring connection"))?;

        Ok((
            live,
            CheckedIncomingConnection {
                addr,
                reader,
                writer,
                kind,
                handshake: h,
                read_buf,
                encrypted,
            },
        ))
    }

    /// The torrent whose HASH('req2', info hash) an MSE handshake carries.
    fn find_torrent_by_req2(&self, req2: &[u8; 20]) -> Option<Id20> {
        self.db
            .read()
            .torrents
            .values()
            .flat_map(|t| [Some(t.info_hash()), t.alt_info_hash()])
            .flatten()
            .find(|hash| crate::mse::req2_hash(hash) == *req2)
    }

    async fn task_listener<A: Accept>(
        self: Arc<Self>,
        l: A,
        max_pending_incoming_handshake_checks: usize,
    ) -> anyhow::Result<()> {
        let mut futs = FuturesUnordered::new();
        let session = Arc::downgrade(&self);
        drop(self);
        // BoltTorrent: after a failed `accept`, when to call it again: the handshakes under way
        // go on meanwhile. 100 ms at first, so one connection reset too early is no outage.
        const ACCEPT_PAUSE: Duration = Duration::from_millis(100);
        let mut accept_at = tokio::time::Instant::now();
        let mut pause = ACCEPT_PAUSE;

        loop {
            let accept = async {
                tokio::time::sleep_until(accept_at).await;
                l.accept().await
            };
            tokio::select! {
                r = accept, if futs.len() < max_pending_incoming_handshake_checks => {
                    match r {
                        Ok((addr, (read, write))) => {
                            pause = ACCEPT_PAUSE;
                            trace!("accepted connection from {addr}");
                            let session = session.upgrade().context("session is dead")?;
                            session.stats.counters.incoming.fetch_add(1, Ordering::Relaxed);
                            let span = debug_span!(parent: session.rs(), "incoming", addr=%addr);
                            futs.push(
                                session.check_incoming_connection(addr, A::KIND, Box::new(read), Box::new(write))
                                    .map_err(|e| {
                                        debug!("error checking incoming connection: {e:#}");
                                        e
                                    })
                                    .instrument(span)
                            );
                        }
                        Err(e) => {
                            warn!("error accepting: {e:#}");
                            // Whatever is the reason, ensure we are not stuck trying to
                            // accept indefinitely.
                            accept_at = tokio::time::Instant::now() + pause;
                            pause = (pause * 2).min(Duration::from_secs(10));
                        }
                    }
                },
                // BoltTorrent: matched also when the check failed. With `Some(Ok(..))` here a
                // failed one held up the others until the next connection came in.
                Some(r) = futs.next(), if !futs.is_empty() => if let Ok((live, checked)) = r {
                    let (addr, kind) = (checked.addr, checked.kind);
                    if let Err(e) = live.add_incoming_peer(checked) {
                        warn!(?addr, ?kind, "error handing over incoming connection: {e:#}");
                    }
                },
                else => continue,
            }
        }
    }

    async fn task_upnp_port_forwarder(
        port: u16,
        bind_device: Option<BindDevice>,
        http: Option<Arc<dyn librqbit_upnp::UpnpHttp>>,
    ) -> anyhow::Result<()> {
        let mut pf = librqbit_upnp::UpnpPortForwarder::new(vec![port], None, bind_device)?;
        if let Some(http) = http {
            pf = pf.with_http(http);
        }
        pf.run_forever().await
    }

    pub fn get_dht(&self) -> Option<&Dht> {
        self.dht.as_ref()
    }

    fn merge_peer_opts(&self, other: Option<PeerConnectionOptions>) -> PeerConnectionOptions {
        let other = match other {
            Some(o) => o,
            None => self.peer_opts,
        };
        PeerConnectionOptions {
            connect_timeout: other.connect_timeout.or(self.peer_opts.connect_timeout),
            read_write_timeout: other
                .read_write_timeout
                .or(self.peer_opts.read_write_timeout),
            keep_alive_interval: other
                .keep_alive_interval
                .or(self.peer_opts.keep_alive_interval),
            max_request_window: other
                .max_request_window
                .or(self.peer_opts.max_request_window),
        }
    }

    /// Spawn a task in the context of the session.
    #[track_caller]
    pub fn spawn(
        &self,
        span: tracing::Span,
        name: impl Into<Cow<'static, str>>,
        fut: impl std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
    ) {
        spawn_with_cancel(span, name, self.cancellation_token.clone(), fut);
    }

    pub(crate) fn rs(&self) -> Option<tracing::Id> {
        self.root_span.as_ref().and_then(|s| s.id())
    }

    /// Stop the session and all managed tasks.
    pub async fn stop(&self) {
        let torrents = self
            .db
            .read()
            .torrents
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for torrent in torrents {
            if let Err(e) = torrent.pause() {
                debug!("error pausing torrent: {e:#}");
            }
        }
        self.cancellation_token.cancel();
        let saved = tokio::time::timeout(Duration::from_secs(10), self.bitv_factory.finish_flushing());
        // this sucks, but hopefully will be enough
        let (saved, ()) = tokio::join!(saved, tokio::time::sleep(Duration::from_secs(1)));
        if saved.is_err() {
            warn!("the disk is too slow: pieces downloaded last may be downloaded again");
        }
    }

    /// Run a callback given the currently managed torrents.
    pub fn with_torrents<R>(
        &self,
        callback: impl Fn(&mut dyn Iterator<Item = (TorrentId, &ManagedTorrentHandle)>) -> R,
    ) -> R {
        callback(&mut self.db.read().torrents.iter().map(|(id, t)| (*id, t)))
    }

    /// Add a torrent to the session.
    #[inline(never)]
    pub fn add_torrent<'a>(
        self: &'a Arc<Self>,
        add: AddTorrent<'a>,
        opts: Option<AddTorrentOptions>,
    ) -> BoxFuture<'a, anyhow::Result<AddTorrentResponse>> {
        async move {
            let mut opts = opts.unwrap_or_default();
            let add_res = match add {
                AddTorrent::Url(magnet)
                    if magnet.starts_with("magnet:") || is_bare_info_hash(&magnet) =>
                {
                    let magnet = Magnet::parse(&magnet)
                        .context("provided path is not a valid magnet URL")?;
                    // BEP 52: a magnet with only a v2 hash (`btmh`) is known by it truncated
                    // to 20 bytes; a hybrid one by its v1 hash.
                    let info_hash = magnet
                        .as_id20()
                        .or_else(|| magnet.as_id32().map(|h| h.truncate_for_dht()))
                        .context("magnet link has no info hash")?;
                    if let Some(so) = magnet.get_select_only() {
                        // Only overwrite opts.only_files if user didn't specify
                        if opts.only_files.is_none() {
                            opts.only_files = Some(so);
                        }
                    }
                    // `x.pe`: peers the link names are asked first.
                    if !magnet.peer_addrs.is_empty() {
                        opts.initial_peers
                            .get_or_insert_with(Vec::new)
                            .extend(magnet.peer_addrs.iter().copied());
                    }

                    // A magnet that names a tracker is resolved through its trackers only (it
                    // may be private). WebTorrent trackers don't count: a magnet with only
                    // those is a public one, and DHT can be asked instead.
                    let named_trackers = magnet.trackers.iter().any(|t| !is_webtorrent_tracker(t));
                    let mut trackers: Vec<url::Url> = magnet
                        .trackers
                        .iter()
                        .filter_map(|t| url::Url::parse(t).ok())
                        .unique()
                        .collect();
                    let before = trackers.len();
                    trackers.retain(is_supported_tracker);
                    if trackers.len() < before {
                        info!(
                            skipped = before - trackers.len(),
                            "magnet link: WebTorrent (ws/wss) and unknown trackers left out"
                        );
                    }
                    let tracker_tiers = trackers
                        .iter()
                        .enumerate()
                        .map(|(i, t)| (t.clone(), i))
                        .collect();

                    InternalAddResult {
                        info_hash,
                        magnet_has_trackers: named_trackers,
                        trackers,
                        metadata: None,
                        web_seeds: http_urls(magnet.web_seeds.iter().map(String::as_str)),
                        name: magnet.name,
                        http_seeds: Vec::new(),
                        tracker_tiers,
                    }
                }
                other => {
                    let torrent = match other {
                        AddTorrent::Url(url)
                            if url.starts_with("http://") || url.starts_with("https://") =>
                        {
                            #[cfg(any(windows, target_os = "macos"))]
                            let bound = self.bound_net.is_some();
                            #[cfg(not(any(windows, target_os = "macos")))]
                            let bound = false;
                            if bound {
                                let bytes =
                                    self.fetch_torrent_url(&url, 10 * 1024 * 1024, 5).await?;
                                torrent_from_bytes(bytes).context("error decoding torrent")?
                            } else {
                                torrent_from_url(&self.reqwest_client, &url).await?
                            }
                        }
                        AddTorrent::Url(url) => {
                            bail!(
                                "unsupported URL {:?}. Supporting magnet:, http:, and https",
                                url
                            )
                        }
                        AddTorrent::TorrentFileBytes(bytes) => {
                            torrent_from_bytes(bytes).context("error decoding torrent")?
                        }
                    };

                    let mut trackers = torrent
                        .meta
                        .iter_announce()
                        .unique()
                        .filter_map(|tracker| match std::str::from_utf8(tracker.as_ref()) {
                            Ok(url) => Some(url.to_owned()),
                            Err(_) => {
                                warn!("cannot parse tracker url as utf-8, ignoring");
                                None
                            }
                        })
                        .collect::<Vec<_>>();
                    // Tiers as in the file: each list of `announce-list` is a tier, and
                    // `announce` alone is the first one.
                    let mut tracker_tiers: HashMap<url::Url, usize> = HashMap::new();
                    let file_tiers: Vec<Vec<&[u8]>> = if torrent.meta.announce_list.is_empty() {
                        torrent
                            .meta
                            .announce
                            .iter()
                            .map(|a| vec![a.as_ref()])
                            .collect()
                    } else {
                        torrent
                            .meta
                            .announce_list
                            .iter()
                            .map(|tier| tier.iter().map(|t| t.as_ref()).collect())
                            .collect()
                    };
                    for (tier, list) in file_tiers.iter().enumerate() {
                        for url in list {
                            if let Some(url) = std::str::from_utf8(url)
                                .ok()
                                .and_then(|u| url::Url::parse(u).ok())
                            {
                                tracker_tiers.entry(url).or_insert(tier);
                            }
                        }
                    }
                    if let Some(custom_trackers) = opts.trackers.clone() {
                        let first_custom_tier = if opts.replace_trackers {
                            trackers.clear();
                            tracker_tiers.clear();
                            0
                        } else {
                            file_tiers.len()
                        };
                        let given = opts.tracker_tiers.clone().unwrap_or_default();
                        for (i, t) in custom_trackers.iter().enumerate() {
                            if let Ok(url) = url::Url::parse(t) {
                                let tier = given.get(i).copied().unwrap_or(i);
                                tracker_tiers.insert(url, first_custom_tier + tier);
                            }
                        }
                        trackers.extend(custom_trackers);
                    }
                    let http_seeds = http_urls(
                        torrent
                            .meta
                            .httpseeds
                            .iter()
                            .filter_map(|u| std::str::from_utf8(u.as_ref()).ok()),
                    );

                    let web_seeds = parse_web_seeds(
                        torrent
                            .meta
                            .url_list
                            .iter()
                            .filter_map(|u| std::str::from_utf8(u.as_ref()).ok()),
                    );

                    let mut info = torrent.meta.info.data.validate()?;
                    info.attach_piece_layers(torrent.meta.piece_layers.as_ref())?;
                    InternalAddResult {
                        info_hash: torrent.meta.info_hash,
                        web_seeds,
                        metadata: Some(TorrentMetadata::new(
                            info,
                            torrent.torrent_bytes,
                            torrent.meta.info.raw_bytes.0,
                        )?),
                        trackers: trackers
                            .iter()
                            .filter_map(|t| url::Url::parse(t).ok())
                            .collect(),
                        magnet_has_trackers: false,
                        name: None,
                        http_seeds,
                        tracker_tiers,
                    }
                }
            };

            self.add_torrent_internal(add_res, opts).await
        }
        .instrument(debug_span!(parent: self.rs(), "add_torrent"))
        .boxed()
    }

    fn get_default_subfolder_for_torrent(
        &self,
        info: &ValidatedTorrentMetaV1Info<ByteBufOwned>,
        magnet_name: Option<&str>,
    ) -> anyhow::Result<Option<PathBuf>> {
        let files = info
            .iter_file_details()
            .map(|fd| Ok((fd.filename.to_pathbuf(), fd.len)))
            .collect::<anyhow::Result<Vec<(PathBuf, u64)>>>()?;
        if files.len() < 2 {
            return Ok(None);
        }

        fn check_valid(pb: &Path) -> anyhow::Result<()> {
            if pb.components().any(|x| !matches!(x, Component::Normal(_))) {
                bail!("path traversal in torrent name detected")
            }
            Ok(())
        }

        if let Some(name) = info.name()
            && !name.is_empty()
        {
            let pb = PathBuf::from(name.as_ref());
            check_valid(&pb)?;
            return Ok(Some(pb));
        };
        if let Some(name) = magnet_name {
            let pb = PathBuf::from(name);
            check_valid(&pb)?;
            return Ok(Some(pb));
        }
        // Let the subfolder name be the longest filename
        let longest = files
            .iter()
            .max_by_key(|(_, l)| l)
            .unwrap()
            .0
            .file_stem()
            .context("can't determine longest filename")?;
        Ok::<_, anyhow::Error>(Some(PathBuf::from(longest)))
    }

    async fn add_torrent_internal(
        self: &Arc<Self>,
        add_res: InternalAddResult,
        mut opts: AddTorrentOptions,
    ) -> anyhow::Result<AddTorrentResponse> {
        let InternalAddResult {
            info_hash,
            metadata,
            trackers,
            web_seeds,
            magnet_has_trackers,
            name,
            http_seeds,
            tracker_tiers,
        } = add_res;
        let web_seeds = match opts.web_seeds.take() {
            Some(list) => parse_web_seeds(list.iter().map(String::as_str)),
            None => web_seeds,
        };
        let http_seeds = match opts.http_seeds.take() {
            Some(list) => parse_web_seeds(list.iter().map(String::as_str)),
            None => http_seeds,
        };

        let start = !opts.paused && !opts.list_only;
        let reannounce = Arc::new(Notify::new());
        let make_peer_rx = |discovery, peers, alt_info_hash| {
            self.make_peer_rx(
                info_hash,
                trackers.clone(),
                start,
                opts.force_tracker_interval,
                peers,
                discovery,
                reannounce.clone(),
                tracker_tiers.clone(),
                alt_info_hash,
            )
        };

        let mut seen_peers = Vec::new();

        let (metadata, peer_rx) = {
            match metadata {
                // BEP 52: a v2 .torrent without (all) its piece layers gets them from peers
                // first, the way a magnet gets its info dict.
                Some(metadata) if crate::v2_layers::needs_piece_layers(&metadata) => {
                    let private = metadata.info.info().private;
                    let alt = metadata.alt_info_hash();
                    let peer_rx = make_peer_rx(
                        PeerDiscovery::for_torrent(private),
                        opts.initial_peers.clone().unwrap_or_default(),
                        alt,
                    )
                    .context("no peer discovery source available to fetch the v2 piece layers")?;
                    let fetched = self
                        .fetch_piece_layers(info_hash, metadata, peer_rx, opts.peer_opts)
                        .await?;
                    if !private {
                        seen_peers = fetched.seen_peers;
                    }
                    let peer_rx = start.then(|| {
                        merge_streams(
                            fetched.peer_rx,
                            futures::stream::iter(std::mem::take(&mut seen_peers)),
                        )
                        .boxed()
                    });
                    (fetched.metadata, peer_rx)
                }
                Some(metadata) => {
                    let discovery = PeerDiscovery::for_torrent(metadata.info.info().private);
                    let peer_rx = if start {
                        make_peer_rx(
                            discovery,
                            opts.initial_peers.clone().unwrap_or_default(),
                            metadata.alt_info_hash(),
                        )
                    } else {
                        None
                    };
                    (metadata, peer_rx)
                }
                None => {
                    // A magnet with trackers might be private. Use only its own trackers
                    // until the metadata tells us whether public discovery is allowed.
                    let discovery = if magnet_has_trackers {
                        PeerDiscovery::MagnetTrackers
                    } else {
                        PeerDiscovery::Public
                    };
                    let peer_rx =
                        make_peer_rx(discovery, opts.initial_peers.clone().unwrap_or_default(), None)
                            .context("no peer discovery source available to resolve the magnet")?;
                    let resolved_magnet = self
                        .resolve_magnet(info_hash, peer_rx, &trackers, &web_seeds, opts.peer_opts)
                        .await?;

                    let private = resolved_magnet.metadata.info.info().private;
                    if !private {
                        seen_peers = resolved_magnet.seen_peers;
                    }
                    let peer_rx = if !start {
                        None
                    } else if private {
                        drop(resolved_magnet.peer_rx);
                        make_peer_rx(
                            PeerDiscovery::Private,
                            Vec::new(),
                            resolved_magnet.metadata.alt_info_hash(),
                        )
                    } else if magnet_has_trackers {
                        drop(resolved_magnet.peer_rx);
                        let mut initial_peers = opts.initial_peers.clone().unwrap_or_default();
                        initial_peers.extend(seen_peers.iter().copied());
                        make_peer_rx(
                            PeerDiscovery::Public,
                            initial_peers,
                            resolved_magnet.metadata.alt_info_hash(),
                        )
                    } else {
                        Some(
                            merge_streams(
                                resolved_magnet.peer_rx,
                                futures::stream::iter(std::mem::take(&mut seen_peers)),
                            )
                            .boxed(),
                        )
                    };
                    (resolved_magnet.metadata, peer_rx)
                }
            }
        };

        trace!("Torrent metadata: {:#?}", &metadata.info.info());

        let only_files = compute_only_files(
            &metadata.info,
            opts.only_files,
            opts.only_files_regex,
            opts.list_only,
        )?;

        let output_folder = match (opts.output_folder, opts.sub_folder) {
            (None, None) => self.output_folder.join(
                self.get_default_subfolder_for_torrent(&metadata.info, name.as_deref())?
                    .unwrap_or_default(),
            ),
            (Some(o), None) => PathBuf::from(o),
            (Some(_), Some(_)) => {
                bail!("you can't provide both output_folder and sub_folder")
            }
            (None, Some(s)) => self.output_folder.join(s),
        };

        if opts.list_only {
            return Ok(AddTorrentResponse::ListOnly(ListOnlyResponse {
                info_hash,
                info: metadata.info,
                only_files,
                output_folder,
                seen_peers,
                torrent_bytes: metadata.torrent_bytes,
            }));
        }

        let storage_factory = opts
            .storage_factory
            .take()
            .or_else(|| self.default_storage_factory.as_ref().map(|f| f.clone_box()))
            .unwrap_or_else(|| FilesystemStorageFactory::default().boxed());

        let id = if let Some(id) = opts.preferred_id {
            id
        } else if let Some(p) = self.persistence.as_ref() {
            p.next_id().await?
        } else {
            self.next_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        };

        let _permit = self.spawner.semaphore().acquire_owned().await?;

        let (managed_torrent, metadata) = {
            let mut g = self.db.write();
            if let Some((id, handle)) = g.torrents.iter().find_map(|(eid, t)| {
                if t.info_hash() == info_hash || *eid == id {
                    Some((*eid, t.clone()))
                } else {
                    None
                }
            }) {
                return Ok(AddTorrentResponse::AlreadyManaged(id, handle));
            }

            let span = debug_span!(parent: self.rs(), "torrent", id);
            let peer_opts = self.merge_peer_opts(opts.peer_opts);
            let metadata = Arc::new(metadata);
            let minfo = Arc::new(ManagedTorrentShared {
                id,
                span,
                info_hash,
                trackers: RwLock::new(trackers.into_iter().collect()),
                ratelimits: Limits::new(opts.ratelimits),
                peer_limit: AtomicUsize::new(opts.peer_limit.or(self.peer_limit).unwrap_or(0)),
                reannounce,
                high_priority_files: RwLock::new(Vec::new()),
                spawner: self.spawner.clone(),
                peer_id: self.peer_id,
                storage_factory,
                options: ManagedTorrentOptions {
                    seed_only: opts.seed_only,
                    force_tracker_interval: opts.force_tracker_interval,
                    peer_connect_timeout: peer_opts.connect_timeout,
                    peer_read_write_timeout: peer_opts.read_write_timeout,
                    peer_max_request_window: peer_opts.max_request_window,
                    allow_overwrite: opts.overwrite,
                    output_folder,
                    initial_peers: if metadata.info.info().private {
                        Vec::new()
                    } else {
                        opts.initial_peers.unwrap_or_default()
                    },
                    #[cfg(feature = "disable-upload")]
                    _disable_upload: self._disable_upload,
                },
                connector: self.connector.clone(),
                session: Arc::downgrade(self),
                tracker_status: Default::default(),
                tracker_failures: Default::default(),
                traffic: Default::default(),
                last_hns: Default::default(),
                super_seeding: std::sync::atomic::AtomicBool::new(opts.super_seeding),
                web_seeds: parking_lot::RwLock::new(web_seeds),
                piece_order: std::sync::atomic::AtomicU8::new(opts.piece_order.to_bits()),
                magnet_name: name,
                client_name_and_version: self.client_name_and_version.clone(),
                http_seeds: parking_lot::RwLock::new(http_seeds),
                tracker_tiers: RwLock::new(tracker_tiers),
            });

            let initializing = Arc::new(TorrentStateInitializing::new(
                minfo.clone(),
                metadata.clone(),
                only_files.clone(),
                self.spawner
                    .block_in_place(|| minfo.storage_factory.create_and_init(&minfo, &metadata))?,
                false,
            ));
            let handle = Arc::new(ManagedTorrent {
                locked: RwLock::new(ManagedTorrentLocked {
                    paused: opts.paused,
                    state: ManagedTorrentState::Initializing(initializing),
                    only_files,
                }),
                state_change_notify: Notify::new(),
                shared: minfo,
                metadata: ArcSwapOption::new(Some(metadata.clone())),
            });

            g.add_torrent(handle.clone(), id);
            (handle, metadata)
        };

        if let Some(p) = self.persistence.as_ref()
            && let Err(e) = p.store(id, &managed_torrent).await
        {
            self.db.write().torrents.remove(&id);
            return Err(e);
        }

        let _e = managed_torrent.shared.span.clone().entered();

        if !(opts.paused && opts.defer_initial_check) {
            managed_torrent
                .start(peer_rx, opts.paused)
                .context("error starting torrent")?;
        }

        if let Some(name) = metadata.info.name() {
            info!(?name, "added torrent");
        }

        Ok(AddTorrentResponse::Added(id, managed_torrent))
    }

    pub fn get(&self, id: TorrentIdOrHash) -> Option<ManagedTorrentHandle> {
        match id {
            TorrentIdOrHash::Id(id) => self.db.read().torrents.get(&id).cloned(),
            TorrentIdOrHash::Hash(id) => self.db.read().torrents.iter().find_map(|(_, v)| {
                if v.info_hash() == id {
                    Some(v.clone())
                } else {
                    None
                }
            }),
        }
    }

    pub async fn delete(&self, id: TorrentIdOrHash, delete_files: bool) -> anyhow::Result<()> {
        self.remove_torrent(id, delete_files, false).await
    }

    /// Takes the torrent out of the session like `delete` without its files, but keeps its
    /// fastresume data: added again (also with another output folder holding the same
    /// files), it starts from the saved pieces instead of a full check.
    pub async fn forget_keep_fastresume(&self, id: TorrentIdOrHash) -> anyhow::Result<()> {
        self.remove_torrent(id, false, true).await
    }

    async fn remove_torrent(
        &self,
        id: TorrentIdOrHash,
        delete_files: bool,
        keep_fastresume: bool,
    ) -> anyhow::Result<()> {
        let id = match id {
            TorrentIdOrHash::Id(id) => id,
            TorrentIdOrHash::Hash(h) => self
                .db
                .read()
                .torrents
                .values()
                .find_map(|v| {
                    if v.info_hash() == h {
                        Some(v.id())
                    } else {
                        None
                    }
                })
                .context("no such torrent in db")?,
        };
        let removed = self
            .db
            .write()
            .torrents
            .remove(&id)
            .with_context(|| format!("torrent with id {id} did not exist"))?;
        self.peer_sources.forget(removed.info_hash());

        if let Err(e) = removed.pause() {
            debug!("error pausing torrent before deletion: {e:#}")
        }

        let metadata = removed.metadata.load_full().expect("TODO");

        let storage = removed
            .with_state_mut(|s| match s.take() {
                ManagedTorrentState::Initializing(p) => p.files.take().ok(),
                ManagedTorrentState::Paused(p) => Some(p.files),
                ManagedTorrentState::Live(l) => l
                    .pause()
                    // inspect_err not available in 1.75
                    .map_err(|e| {
                        warn!(?id, "error pausing torrent: {e:#}");
                        e
                    })
                    .ok()
                    .map(|p| p.files),
                _ => None,
            })
            .map(Ok)
            .unwrap_or_else(|| {
                removed
                    .shared
                    .storage_factory
                    .create(removed.shared(), &metadata)
            });

        if let Some(p) = self.persistence.as_ref() {
            let result = if keep_fastresume {
                p.forget(id).await
            } else {
                p.delete(id).await
            };
            if let Err(e) = result {
                error!(
                    ?id,
                    "error deleting torrent from persistence database: {e:#}"
                );
            } else {
                debug!(?id, "deleted torrent from persistence database")
            }
        }

        match (storage, delete_files) {
            (Err(e), true) => return Err(e).context("torrent deleted, but could not delete files"),
            (Ok(storage), true) => {
                debug!("will delete files");
                remove_files_and_dirs(&metadata.file_infos, &storage);
                if removed.shared().options.output_folder != self.output_folder
                    && let Err(e) = storage.remove_directory_if_empty(Path::new(""))
                {
                    warn!(
                        ?id,
                        "error removing {:?}: {e:#}",
                        removed.shared().options.output_folder
                    )
                }
            }
            (_, false) => {
                debug!("not deleting files")
            }
        };

        info!(id, "deleted torrent");
        Ok(())
    }

    /// Where the session's peer stream named this peer of the torrent (a mask of the peer
    /// sources).
    pub(crate) fn peer_sources_of(&self, info_hash: Id20, addr: SocketAddr) -> u8 {
        self.peer_sources.of(info_hash, addr)
    }

    /// Queued and running disk jobs (the statistics' I/O queue).
    pub fn io_stats(&self) -> crate::spawn_utils::IoStats {
        self.spawner.io_stats()
    }

    pub fn make_peer_rx_managed_torrent(
        self: &Arc<Self>,
        t: &Arc<ManagedTorrent>,
        announce: bool,
    ) -> Option<PeerStream> {
        let is_private = t.with_metadata(|m| m.info.info().private).unwrap_or(false);
        let trackers = t.shared().trackers.read().iter().cloned().collect();
        self.make_peer_rx(
            t.info_hash(),
            trackers,
            announce,
            t.shared().options.force_tracker_interval,
            t.shared().options.initial_peers.clone(),
            PeerDiscovery::for_torrent(is_private),
            t.shared().reannounce.clone(),
            t.shared().tracker_tiers.read().clone(),
            t.alt_info_hash(),
        )
    }

    // Get a peer stream from both DHT and trackers.
    #[allow(clippy::too_many_arguments)]
    fn make_peer_rx(
        self: &Arc<Self>,
        info_hash: Id20,
        mut trackers: Vec<url::Url>,
        announce: bool,
        force_tracker_interval: Option<Duration>,
        initial_peers: Vec<SocketAddr>,
        discovery: PeerDiscovery,
        reannounce: Arc<Notify>,
        tracker_tiers: HashMap<url::Url, usize>,
        alt_info_hash: Option<Id20>,
    ) -> Option<PeerStream> {
        // BoltTorrent: an I2P torrent without mixed mode has no DHT, LSD or IP trackers; an IP
        // torrent then asks no I2P tracker. Every peer below is checked against it.
        let net = self.peer_net_for(trackers.iter());
        trackers.retain(|t| {
            if crate::i2p::is_i2p_tracker(t) {
                net.i2p()
            } else {
                net.ip()
            }
        });
        let public = discovery == PeerDiscovery::Public && net.ip();
        let dht_rx = if public {
            self.dht.as_ref().map(|dht| {
                dht.get_peers(info_hash, if announce { self.announce_port } else { None })
            })
        } else {
            None
        };
        // BEP 52: a hybrid torrent also joins its v2 swarm on the DHT (the v2 hash truncated
        // to 20 bytes), as libtorrent does. Trackers are announced with the v1 hash only.
        let dht_rx = match (public, alt_info_hash, self.dht.as_ref()) {
            (true, Some(alt), Some(dht)) => merge_two_optional_streams(
                dht_rx,
                Some(dht.get_peers(alt, if announce { self.announce_port } else { None })),
            ),
            _ => dht_rx.map(|s| s.boxed()),
        };

        // Local peers reach the port we listen on, not the one reported to trackers.
        let lsd_rx = if public {
            self.lsd.as_ref().map(|lsd| {
                let port = self.listen_addr.map(|a| a.port()).or(self.announce_port);
                lsd.announce(info_hash, if announce { port } else { None })
            })
        } else {
            None
        };

        if self.disable_trackers {
            trackers.clear();
        }

        // Unlike upstream, all trackers listed in the torrent are used, also for private
        // torrents: a release on a private tracker lists mirrors of the same tracker.
        if public && !self.disable_trackers {
            trackers.extend(self.trackers.iter().cloned());
        }
        trackers.sort();

        let tracker_rx_stats = PeerRxTorrentInfo::new(info_hash, self.clone());
        let tracker_rx = TrackerComms::start(
            info_hash,
            self.peer_id,
            trackers.into_iter().collect(),
            Box::new(tracker_rx_stats),
            force_tracker_interval,
            self.announce_port().unwrap_or(4240),
            self.tracker_net.clone(),
            self.udp_tracker_client.clone(),
            Some(reannounce),
            self.tracker_options.clone(),
            tracker_tiers,
        );

        // Peers given with the torrent (a magnet's `x.pe`, peers found while its metadata was
        // fetched) are used unless the torrent is private.
        let initial_peers_rx = if discovery == PeerDiscovery::Private || initial_peers.is_empty() {
            None
        } else {
            Some(futures::stream::iter(initial_peers))
        };
        let initial_peers_rx =
            initial_peers_rx.map(|s| s.filter(move |a| std::future::ready(net.allows(a))));
        // Each source notes its peers on the way (the peer list's flags).
        let tag = |source: u8| {
            let session = Arc::downgrade(self);
            move |addr: &SocketAddr| {
                if let Some(s) = session.upgrade() {
                    s.peer_sources.note(info_hash, *addr, source);
                }
            }
        };
        use crate::torrent_state::live::peer::{
            PEER_SOURCE_DHT, PEER_SOURCE_LSD, PEER_SOURCE_TRACKER,
        };
        let dht_rx = dht_rx.map(|s| s.inspect(tag(PEER_SOURCE_DHT)));
        let tracker_rx = tracker_rx.map(|s| {
            s.filter(move |a| std::future::ready(net.allows(a)))
                .inspect(tag(PEER_SOURCE_TRACKER))
        });
        let lsd_rx = lsd_rx.map(|s| s.inspect(tag(PEER_SOURCE_LSD)));
        merge_two_optional_streams(
            merge_two_optional_streams(
                merge_two_optional_streams(dht_rx, tracker_rx),
                initial_peers_rx,
            ),
            lsd_rx,
        )
    }

    async fn try_update_persistence_metadata(&self, handle: &ManagedTorrentHandle) {
        if let Some(p) = self.persistence.as_ref()
            && let Err(e) = p.update_metadata(handle.id(), handle).await
        {
            warn!(storage=?p, error=?e, "error updating metadata")
        }
    }

    pub async fn pause(&self, handle: &ManagedTorrentHandle) -> anyhow::Result<()> {
        handle.pause()?;
        self.try_update_persistence_metadata(handle).await;
        Ok(())
    }

    pub async fn unpause(self: &Arc<Self>, handle: &ManagedTorrentHandle) -> anyhow::Result<()> {
        let peer_rx = self.make_peer_rx_managed_torrent(handle, true);
        handle.start(peer_rx, false)?;
        self.try_update_persistence_metadata(handle).await;
        Ok(())
    }

    pub async fn update_only_files(
        self: &Arc<Self>,
        handle: &ManagedTorrentHandle,
        only_files: &HashSet<usize>,
    ) -> anyhow::Result<()> {
        handle.update_only_files(only_files)?;
        self.try_update_persistence_metadata(handle).await;
        Ok(())
    }

    /// Replaces the trackers of a torrent. A live torrent pauses and resumes (no check of
    /// the files) so that it announces to the new list right away.
    pub async fn update_trackers(
        self: &Arc<Self>,
        handle: &ManagedTorrentHandle,
        trackers: impl IntoIterator<Item = url::Url>,
    ) -> anyhow::Result<()> {
        let tiered = trackers.into_iter().enumerate().map(|(i, t)| (t, i)).collect();
        self.update_trackers_tiered(handle, tiered).await
    }

    /// `update_trackers` with the tier of each tracker.
    pub async fn update_trackers_tiered(
        self: &Arc<Self>,
        handle: &ManagedTorrentHandle,
        trackers: Vec<(url::Url, usize)>,
    ) -> anyhow::Result<()> {
        *handle.shared.tracker_tiers.write() = trackers.iter().cloned().collect();
        *handle.shared.trackers.write() = trackers.into_iter().map(|(t, _)| t).collect();
        if handle.live().is_some() {
            self.pause(handle).await?;
            self.unpause(handle).await?;
        } else {
            self.try_update_persistence_metadata(handle).await;
        }
        Ok(())
    }

    /// Replaces the torrent's web seeds; a running torrent restarts to use them.
    pub async fn update_web_seeds(
        self: &Arc<Self>,
        handle: &ManagedTorrentHandle,
        web_seeds: Vec<String>,
        http_seeds: Vec<String>,
    ) -> anyhow::Result<()> {
        *handle.shared.web_seeds.write() = parse_web_seeds(web_seeds.iter().map(String::as_str));
        *handle.shared.http_seeds.write() =
            parse_web_seeds(http_seeds.iter().map(String::as_str));
        if handle.live().is_some() {
            self.pause(handle).await?;
            self.unpause(handle).await?;
        }
        Ok(())
    }

    /// Whether connections to and from this address are refused: it is in the blocklist or
    /// banned.
    pub fn is_blocked(&self, ip: IpAddr) -> bool {
        if self.bad_senders.read().contains(&ip.to_canonical()) {
            return true;
        }
        // BoltTorrent: an I2P peer's stand-in is no IP address; only a ban by hand applies.
        if crate::i2p::is_i2p_ip(&ip) {
            return self.banned.read().contains(&ip);
        }
        self.blocklist.load().has(ip) || self.is_banned(ip)
    }

    /// BoltTorrent: the SAM session's state and our I2P address; None with I2P off.
    pub fn i2p_status(&self) -> Option<crate::i2p::I2pStatus> {
        self.i2p.as_ref().map(|rt| rt.sam.status())
    }

    /// BoltTorrent: which peers a list of trackers' torrent may use (`i2p::peer_net`).
    pub fn peer_net_for<'a>(
        &self,
        trackers: impl IntoIterator<Item = &'a url::Url>,
    ) -> crate::i2p::PeerNet {
        crate::i2p::peer_net(self.i2p.as_ref().map(|rt| rt.mixed), trackers)
    }

    /// BoltTorrent: which peers the torrent may use.
    pub fn peer_net_of(&self, torrent: &ManagedTorrentHandle) -> crate::i2p::PeerNet {
        let trackers = torrent.shared().trackers.read();
        self.peer_net_for(trackers.iter())
    }

    /// BoltTorrent: whether I2P PEX runs (I2P on and its PEX not turned off).
    pub(crate) fn i2p_pex(&self) -> bool {
        self.i2p.as_ref().is_some_and(|rt| rt.pex)
    }

    /// Banned by hand: the address itself or a banned range holding it.
    pub fn is_banned(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        self.banned.read().contains(&ip) || self.banned_ranges.load().has(ip)
    }

    /// Replaces the banned ranges at run time and disconnects those peers.
    pub fn set_banned_ranges(&self, ranges: Arc<IpRanges>) {
        self.banned_ranges.store(ranges);
        self.disconnect_blocked_peers();
    }

    /// Writes a refused banned peer to the log (qBittorrent 5.3 logs every ban alert), each
    /// address at most once an hour. Peers refused by the blocklist are not logged: a big list
    /// would fill the log.
    pub(crate) fn log_ban(&self, ip: IpAddr, what: &str) {
        if !self.is_banned(ip) {
            return;
        }
        let now = std::time::Instant::now();
        {
            let mut log = self.ban_log.lock();
            if log
                .get(&ip)
                .is_some_and(|at| now.duration_since(*at) < Duration::from_secs(3600))
            {
                return;
            }
            if log.len() > 4096 {
                log.retain(|_, at| now.duration_since(*at) < Duration::from_secs(3600));
            }
            log.insert(ip, now);
        }
        info!("Banned peer {ip}: {what}");
    }

    /// Ranges in the blocklist.
    pub fn blocklist_len(&self) -> usize {
        self.blocklist.load().len()
    }

    /// Replaces the blocklist at run time and disconnects the peers it refuses.
    pub fn set_blocklist(&self, list: Arc<IpRanges>) {
        self.blocklist.store(list);
        self.disconnect_blocked_peers();
    }

    /// BoltTorrent: refuses a peer that keeps sending bad data, until the restart or until the
    /// user lifts a ban.
    pub(crate) fn refuse_bad_sender(&self, ip: IpAddr) {
        if !self.bad_senders.write().insert(ip.to_canonical()) {
            return;
        }
        warn!(peer = %ip, "this peer keeps sending bad data: refused until the restart");
        self.disconnect_blocked_peers();
    }

    /// Replaces the banned addresses at run time and disconnects those peers.
    pub fn set_banned(&self, ips: impl IntoIterator<Item = IpAddr>) {
        *self.banned.write() = ips.into_iter().collect();
        self.disconnect_blocked_peers();
    }

    fn disconnect_blocked_peers(&self) {
        let torrents: Vec<_> = self.db.read().torrents.values().cloned().collect();
        for torrent in torrents {
            if let Some(live) = torrent.live() {
                live.disconnect_peers_where(|ip| self.is_blocked(ip));
            }
        }
    }

    /// BoltTorrent: changes the peer connection rules at once (no restart).
    pub fn set_peer_rules(&self, rules: crate::peer_rules::PeerRulesConfig) {
        let old_cap = self.peer_rules.max_peer_requests();
        let old_outgoing = self.peer_rules.seeding_outgoing();
        self.peer_rules.set(rules);
        // "Seeding outgoing connections" turned back on: the peers held back meanwhile are
        // connected to now.
        if !old_outgoing && self.peer_rules.seeding_outgoing() {
            for t in self.db.read().torrents.values() {
                if let Some(live) = t.live() {
                    live.reconnect_held_back_peers();
                }
            }
        }
        // A new request cap is told to the connected peers at once (BEP 10 lets a handshake be
        // sent again). When the cap is lifted, the peers keep the last one until they
        // reconnect: nothing is dropped any more, they only ask for less at once.
        let new_cap = self.peer_rules.max_peer_requests();
        if new_cap != old_cap && new_cap > 0 {
            for t in self.db.read().torrents.values() {
                if let Some(live) = t.live() {
                    live.readvertise_extended_handshake();
                }
            }
        }
    }

    pub fn peer_rules(&self) -> crate::peer_rules::PeerRulesConfig {
        self.peer_rules.get()
    }

    pub async fn clear_fastresume(&self, hash: Id20) -> anyhow::Result<()> {
        self.bitv_factory.clear(TorrentIdOrHash::Hash(hash)).await
    }

    /// Saves "every piece verified" as a torrent's piece data before it is added (BoltTorrent's
    /// "skip hash check"). Its first check then reads only a sample of the pieces, as for any
    /// saved data, and falls back to the full check when the sample does not match. Without
    /// persistence it does nothing.
    pub async fn assume_complete(&self, hash: Id20, pieces: u32) -> anyhow::Result<()> {
        let pieces = pieces as usize;
        let mut bits = crate::type_aliases::BF::from_boxed_slice(
            vec![0xffu8; pieces.div_ceil(8)].into_boxed_slice(),
        );
        bits[pieces..].fill(false);
        self.bitv_factory
            .store_initial_check(TorrentIdOrHash::Hash(hash), bits)
            .await?;
        Ok(())
    }

    /// The HTTP client for web seeds: the session's own, on the regular network (through
    /// the session's proxy if it has one). None in a session bound to a network device: its
    /// HTTP client resolves names through the system and would leave the device's route.
    pub(crate) fn web_seed_client(&self) -> Option<reqwest::Client> {
        (!self.bound_to_device).then(|| self.reqwest_client.clone())
    }

    pub fn listen_addr(&self) -> Option<SocketAddr> {
        self.listen_addr
    }

    pub fn announce_port(&self) -> Option<u16> {
        self.announce_port
    }

    async fn resolve_magnet(
        self: &Arc<Self>,
        info_hash: Id20,
        peer_rx: PeerStream,
        trackers: &[url::Url],
        web_seeds: &[url::Url],
        peer_opts: Option<PeerConnectionOptions>,
    ) -> anyhow::Result<ResolveMagnetResult> {
        match read_metainfo_from_peer_receiver(
            self.peer_id,
            info_hash,
            None,
            Default::default(),
            peer_rx,
            Some(self.merge_peer_opts(peer_opts)),
            self.connector.clone(),
            self.client_name_and_version.clone(),
        )
        .await
        {
            ReadMetainfoResult::Found {
                info,
                info_bytes,
                piece_layers,
                rx,
                seen,
            } => {
                trace!(?info, "received result from DHT");
                let info = info.validate()?;
                let mut metadata = TorrentMetadata::new(
                    info,
                    torrent_file_from_info_bytes(info_bytes.as_ref(), trackers, web_seeds)?,
                    info_bytes.0,
                )?;
                // BEP 52: the layers a pure v2 torrent needs came with the info dict.
                if !piece_layers.is_empty() {
                    crate::v2_layers::apply_piece_layers(&mut metadata, piece_layers)?;
                }
                Ok(ResolveMagnetResult {
                    metadata,
                    peer_rx: rx,
                    seen_peers: {
                        let seen = seen.into_iter().collect_vec();
                        for peer in &seen {
                            trace!(?peer, "seen")
                        }
                        seen
                    },
                })
            }
            ReadMetainfoResult::ChannelClosed { .. } => {
                bail!("input address stream exhausted, no way to discover torrent metainfo")
            }
        }
    }

    /// BEP 52: gets the piece layers a v2 torrent lacks from its peers (hash requests),
    /// checks them against the files' roots and puts them into the metadata and its
    /// .torrent bytes.
    async fn fetch_piece_layers(
        self: &Arc<Self>,
        info_hash: Id20,
        mut metadata: TorrentMetadata,
        peer_rx: PeerStream,
        peer_opts: Option<PeerConnectionOptions>,
    ) -> anyhow::Result<ResolveMagnetResult> {
        use clone_to_owned::CloneToOwned;
        let raw = bencode::from_bytes::<librqbit_core::torrent_metainfo::TorrentMetaV1Info<ByteBuf>>(
            &metadata.info_bytes,
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .clone_to_owned(Some(&metadata.info_bytes));
        let known = (raw, ByteBufOwned(metadata.info_bytes.clone()));
        match read_metainfo_from_peer_receiver(
            self.peer_id,
            info_hash,
            Some(known),
            Default::default(),
            peer_rx,
            Some(self.merge_peer_opts(peer_opts)),
            self.connector.clone(),
            self.client_name_and_version.clone(),
        )
        .await
        {
            ReadMetainfoResult::Found {
                piece_layers,
                rx,
                seen,
                ..
            } => {
                crate::v2_layers::apply_piece_layers(&mut metadata, piece_layers)?;
                anyhow::ensure!(
                    !crate::v2_layers::needs_piece_layers(&metadata),
                    "the peers did not send all piece layers"
                );
                Ok(ResolveMagnetResult {
                    metadata,
                    peer_rx: rx,
                    seen_peers: seen.into_iter().collect(),
                })
            }
            ReadMetainfoResult::ChannelClosed { .. } => {
                bail!("no peer sent the v2 piece layers of this torrent")
            }
        }
    }

    /// The HTTP client the session's own UPnP uses: bound to its adapter (None when the
    /// session is not bound). For another UPnP forwarder of the same network.
    pub fn upnp_http(&self) -> Option<Arc<dyn librqbit_upnp::UpnpHttp>> {
        #[cfg(any(windows, target_os = "macos"))]
        {
            self.bound_net
                .clone()
                .map(|net| net as Arc<dyn librqbit_upnp::UpnpHttp>)
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        None
    }

    /// Downloads a .torrent file over HTTP(S). In a session bound to an adapter the request
    /// and its DNS lookups go through the adapter only. The body size and the number of
    /// redirects are limited.
    pub async fn fetch_torrent_url(
        &self,
        url: &str,
        max_bytes: usize,
        max_redirects: usize,
    ) -> anyhow::Result<Bytes> {
        let url = url::Url::parse(url.trim()).context("invalid URL")?;
        match url.scheme() {
            "http" | "https" => {}
            other => bail!("unsupported URL scheme {other:?}"),
        }
        #[cfg(any(windows, target_os = "macos"))]
        if let Some(net) = self.bound_net.as_ref() {
            let response = net.get_limited(url, max_bytes, max_redirects).await?;
            if !(200..300).contains(&response.status) {
                bail!("the server answered with HTTP status {}", response.status);
            }
            return Ok(response.body.into());
        }
        let mut response = self
            .reqwest_client
            .get(url)
            .send()
            .await
            .context("error downloading the .torrent file")?;
        if !response.status().is_success() {
            bail!("the server answered with HTTP status {}", response.status());
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len() + chunk.len() > max_bytes {
                bail!("the file is larger than {max_bytes} bytes");
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body.into())
    }

    pub async fn create_and_serve_torrent(
        self: &Arc<Self>,
        path: &Path,
        opts: CreateTorrentOptions<'_>,
    ) -> Result<(CreateTorrentResult, ManagedTorrentHandle), ApiError> {
        if !path.exists() {
            return Err(ApiError::from((
                StatusCode::BAD_REQUEST,
                "path doesn't exist",
            )));
        }

        let torrent = create_torrent(path, opts, &self.spawner)
            .await
            .with_status(StatusCode::BAD_REQUEST)?;

        let bytes = torrent.as_bytes()?;

        let handle = self
            .add_torrent(
                AddTorrent::TorrentFileBytes(bytes.clone()),
                Some(AddTorrentOptions {
                    paused: false,
                    overwrite: true,
                    output_folder: Some(
                        torrent
                            .output_folder
                            .to_str()
                            .context("invalid utf-8")?
                            .to_owned(),
                    ),
                    ..Default::default()
                }),
            )
            .await?
            .into_handle()
            .context("error adding to session")?;

        Ok((torrent, handle))
    }
}

pub(crate) struct ResolveMagnetResult {
    pub metadata: TorrentMetadata,
    pub peer_rx: PeerStream,
    pub seen_peers: Vec<SocketAddr>,
}

fn remove_files_and_dirs(infos: &FileInfos, files: &dyn TorrentStorage) {
    let mut all_dirs = HashSet::new();
    for (id, fi) in infos.iter().enumerate() {
        if fi.attrs.padding {
            continue;
        }
        let mut fname = &*fi.relative_filename;
        if let Err(e) = files.remove_file(id, fname) {
            warn!(?fi.relative_filename, error=?e, "could not delete file");
        } else {
            debug!(?fi.relative_filename, "deleted the file")
        }
        while let Some(parent) = fname.parent() {
            if parent != Path::new("") {
                all_dirs.insert(parent);
            }
            fname = parent;
        }
    }

    let all_dirs = {
        let mut v = all_dirs.into_iter().collect::<Vec<_>>();
        v.sort_unstable_by_key(|p| std::cmp::Reverse(p.as_os_str().len()));
        v
    };
    for dir in all_dirs {
        if let Err(e) = files.remove_directory_if_empty(dir) {
            warn!("error removing {dir:?}: {e:#}");
        } else {
            debug!("removed {dir:?}")
        }
    }
}

// Ad adapter for converting stats into the format that tracker_comms accepts.
struct PeerRxTorrentInfo {
    info_hash: Id20,
    session: Arc<Session>,
    /// BoltTorrent: (sent, downloaded) when this stream began: trackers are told what came after
    /// their "started" (BEP 3).
    before: (u64, u64),
    /// BoltTorrent: the torrent, kept for the numbers of the "stopped" announce: that one goes
    /// out when the torrent is paused or gone already (rqbit said "uploaded 0" then).
    torrent: parking_lot::Mutex<Option<Arc<crate::torrent_state::ManagedTorrentShared>>>,
}

impl PeerRxTorrentInfo {
    fn new(info_hash: Id20, session: Arc<Session>) -> Self {
        let this = Self {
            info_hash,
            session,
            before: (0, 0),
            torrent: Default::default(),
        };
        let before = this.find().map(|mt| Self::moved(&mt.shared));
        Self {
            before: before.unwrap_or_default(),
            ..this
        }
    }

    /// Sent to peers, and downloaded and checked, in this run of the program.
    fn moved(shared: &crate::torrent_state::ManagedTorrentShared) -> (u64, u64) {
        (
            shared.traffic.up.load(Ordering::Relaxed),
            shared.traffic.disk.load(Ordering::Relaxed),
        )
    }

    /// The torrent, while it is in the session (not another one added later with its hash).
    fn find(&self) -> Option<Arc<ManagedTorrent>> {
        let mt = self.session.with_torrents(|torrents| {
            for (_, mt) in torrents {
                if mt.info_hash() == self.info_hash {
                    return Some(mt.clone());
                }
            }
            None
        })?;
        let mut known = self.torrent.lock();
        match known.as_ref() {
            Some(shared) if !Arc::ptr_eq(shared, &mt.shared) => return None,
            Some(_) => {}
            None => *known = Some(mt.shared.clone()),
        }
        drop(known);
        Some(mt)
    }
}

impl tracker_comms::TorrentStatsProvider for PeerRxTorrentInfo {
    fn on_tracker_event(&self, tracker: &url::Url, event: tracker_comms::TrackerEvent) {
        if let Some(mt) = self.find() {
            mt.shared.record_tracker_event(tracker, event);
        }
    }

    fn get(&self) -> tracker_comms::TrackerCommsStats {
        use crate::torrent_state::stats::TorrentStatsState as TS;
        use tracker_comms::TrackerCommsStatsState as S;

        let mt = self.find();
        let Some(shared) = self.torrent.lock().clone() else {
            // A magnet whose metadata is being looked for: the size is not known, only that
            // nothing is here yet ("left 0" would make us a seed). As libtorrent does.
            return tracker_comms::TrackerCommsStats {
                total_bytes: u64::from(librqbit_core::constants::CHUNK_SIZE),
                ..Default::default()
            };
        };
        let moved = Self::moved(&shared);
        let mut result = tracker_comms::TrackerCommsStats {
            uploaded_bytes: moved.0.saturating_sub(self.before.0),
            fetched_bytes: moved.1.saturating_sub(self.before.1),
            ..Default::default()
        };
        if let Some(mt) = &mt {
            let stats = mt.stats();
            result.downloaded_bytes = stats.progress_bytes;
            result.total_bytes = stats.total_bytes;
            result.torrent_state = match stats.state {
                TS::Initializing { .. } => S::Initializing,
                TS::Live => S::Live,
                TS::Paused => S::Paused,
                TS::Error => S::None,
            };
        }
        let now = mt.as_ref().and_then(|mt| {
            let size = mt.with_metadata(|m| m.info.lengths().total_length()).ok()?;
            Some((mt.have_needed_selected()?, size))
        });
        if let Some((hns, size)) = now.or_else(|| *shared.last_hns.lock()) {
            result.downloaded_bytes = hns.progress();
            result.total_bytes = hns.total();
            // A file left out is not wanted, but the torrent is not complete without it.
            result.complete = hns.have_bytes >= size;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::SocketAddr,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use buffers::ByteBuf;
    use itertools::Itertools;
    use librqbit_core::torrent_metainfo::{TorrentMetaV1, torrent_from_bytes};
    use peer_binary_protocol::{
        Handshake, Message,
        extended::{
            ExtendedMessage, PeerExtendedMessageIds,
            handshake::ExtendedHandshake,
            ut_metadata::{UtMetadata, UtMetadataData},
        },
    };
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, UdpSocket},
        time::timeout,
    };
    use tracing::instrument::WithSubscriber;
    use tracing_subscriber::{Layer, Registry, prelude::*};

    use super::{
        AddTorrent, AddTorrentOptions, AddTorrentResponse, DhtSessionConfig, Id20, Session,
        SessionOptions, is_bare_info_hash, torrent_file_from_info_bytes,
    };
    use crate::{CreateTorrentOptions, create_torrent, spawn_utils::BlockingSpawner};

    #[tokio::test(flavor = "multi_thread")]
    async fn private_magnet_uses_only_its_tracker_and_discards_resolution_peers() {
        struct CountDhtLookups(Arc<AtomicUsize>);

        impl<S: tracing::Subscriber> Layer<S> for CountDhtLookups {
            fn on_new_span(
                &self,
                attrs: &tracing::span::Attributes<'_>,
                _: &tracing::Id,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                if attrs.metadata().name() == "get_peers" {
                    self.0.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let payload = tmp.path().join("payload.bin");
        std::fs::write(&payload, b"private payload").unwrap();
        let tracker = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = peer.local_addr().unwrap().port();
        let url = format!("http://{}/announce", tracker.local_addr().unwrap());
        let torrent = create_torrent(
            &payload,
            CreateTorrentOptions {
                private: true,
                trackers: vec![url],
                ..Default::default()
            },
            &BlockingSpawner::new(1),
        )
        .await
        .unwrap();
        let hash = torrent.info_hash();
        let magnet = torrent.as_magnet().to_string();
        let info_bytes = torrent.meta.info.raw_bytes.0;

        let tracker_task = tokio::spawn(async move {
            let (mut stream, _) = tracker.accept().await.unwrap();
            let mut request = tokio::io::BufReader::new(&mut stream);
            let mut line = String::new();
            loop {
                line.clear();
                assert_ne!(request.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            let mut body = b"d8:intervali60e5:peers6:\x7f\x00\x00\x01".to_vec();
            body.extend_from_slice(&port.to_be_bytes());
            body.push(b'e');
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(header.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
        });
        let peer_task = tokio::spawn(async move {
            let (mut stream, _) = peer.accept().await.unwrap();
            let mut handshake = [0; 68];
            stream.read_exact(&mut handshake).await.unwrap();
            assert_eq!(
                Handshake::deserialize(&handshake).unwrap().0.info_hash,
                hash
            );
            let size =
                Handshake::new(hash, Id20::new([1; 20])).serialize_unchecked_len(&mut handshake);
            stream.write_all(&handshake[..size]).await.unwrap();
            let mut ext = ExtendedHandshake::new();
            let size = u32::try_from(info_bytes.len()).unwrap();
            ext.metadata_size = Some(size);
            let mut frame = [0; 1024];
            let len = Message::Extended(ExtendedMessage::Handshake(ext))
                .serialize(&mut frame, &PeerExtendedMessageIds::my)
                .unwrap();
            stream.write_all(&frame[..len]).await.unwrap();
            // Extension handshake, unchoke, interested and the metadata request.
            for _ in 0..4 {
                let len = usize::try_from(stream.read_u32().await.unwrap()).unwrap();
                stream.read_exact(&mut frame[..len]).await.unwrap();
            }
            let data = UtMetadata::Data(UtMetadataData::from_bytes(
                0,
                size,
                ByteBuf::from(info_bytes.as_ref()),
            ));
            let len = Message::Extended(ExtendedMessage::UtMetadata(data))
                .serialize(&mut frame, &PeerExtendedMessageIds::my)
                .unwrap();
            stream.write_all(&frame[..len]).await.unwrap();
            tokio::io::copy(&mut stream, &mut tokio::io::sink())
                .await
                .unwrap();
        });

        let bootstrap = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let session = Session::new_with_opts(
            tmp.path().to_owned(),
            SessionOptions {
                dht: Some(DhtSessionConfig {
                    bootstrap_addrs: Some(vec![bootstrap.local_addr().unwrap().to_string()]),
                    persistence: None,
                    port: None,
                }),
                disable_local_service_discovery: true,
                ipv4_only: true,
                // The fake peer above speaks the plain protocol only and accepts once.
                encryption: crate::EncryptionMode::Off,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(session.get_dht().is_some());
        let lookups = Arc::new(AtomicUsize::new(0));
        let subscriber =
            tracing::Dispatch::new(Registry::default().with(CountDhtLookups(lookups.clone())));
        let test = async {
            let opts = AddTorrentOptions {
                list_only: true,
                ..Default::default()
            };
            let resolved = session
                .add_torrent(AddTorrent::from_url(magnet), Some(opts))
                .await
                .unwrap();
            let AddTorrentResponse::ListOnly(resolved) = resolved else {
                panic!("expected private magnet metadata");
            };
            assert!(resolved.info.info().private);
            assert!(resolved.seen_peers.is_empty());

            let opts = AddTorrentOptions {
                initial_peers: Some(vec![SocketAddr::from(([127, 0, 0, 1], port))]),
                overwrite: true,
                ..Default::default()
            };
            let added = session
                .add_torrent(AddTorrent::from_bytes(resolved.torrent_bytes), Some(opts))
                .await
                .unwrap();
            let AddTorrentResponse::Added(_, private) = added else {
                panic!("expected started private torrent");
            };
            private.wait_until_initialized().await.unwrap();
            assert!(private.shared().options.initial_peers.is_empty());
        }
        .with_subscriber(subscriber.clone());
        timeout(Duration::from_secs(10), test).await.unwrap();
        assert_eq!(lookups.load(Ordering::Relaxed), 0);
        tracing::dispatcher::with_default(&subscriber, || {
            drop(session.get_dht().unwrap().get_peers(hash, None));
        });
        assert!(lookups.load(Ordering::Relaxed) > 0);
        tracker_task.await.unwrap();
        peer_task.await.unwrap();
        session.stop().await;
    }

    #[test]
    fn test_is_bare_info_hash() {
        assert!(is_bare_info_hash(
            "08ada5a7a6183aae1e09d831df6748d566095a10"
        ));
        assert!(is_bare_info_hash(
            "08ADA5A7A6183AAE1E09D831DF6748D566095A10"
        ));
        // 40 characters, but a URL.
        assert!(!is_bare_info_hash(
            "https://nyaa.si/download/2164312.torrent"
        ));
        assert!(!is_bare_info_hash(
            "08ada5a7a6183aae1e09d831df6748d566095a1"
        ));
    }

    #[test]
    fn test_torrent_file_from_info_and_bytes() {
        fn get_trackers(info: &TorrentMetaV1<ByteBuf>) -> Vec<url::Url> {
            info.iter_announce()
                .filter_map(|t| std::str::from_utf8(t.as_ref()).ok().map(|t| t.to_owned()))
                .filter_map(|t| t.parse().ok())
                .collect_vec()
        }

        let orig_full_torrent =
            include_bytes!("../resources/ubuntu-21.04-desktop-amd64.iso.torrent");
        let parsed = torrent_from_bytes(&orig_full_torrent[..]).unwrap();
        let parsed_trackers = get_trackers(&parsed);

        let generated_torrent =
            torrent_file_from_info_bytes(parsed.info.raw_bytes.as_ref(), &parsed_trackers, &[])
                .unwrap();
        let generated_parsed = torrent_from_bytes(generated_torrent.as_ref()).unwrap();
        assert_eq!(parsed.info_hash, generated_parsed.info_hash);
        assert_eq!(parsed.info, generated_parsed.info);
        assert_eq!(parsed_trackers, get_trackers(&generated_parsed));
    }
}
