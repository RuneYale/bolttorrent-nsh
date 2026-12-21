//! `app/*`: versions, preferences mapped to BoltTorrent's real settings, the default folder,
//! network interfaces, shutdown.

use std::{collections::HashSet, path::PathBuf, sync::Arc};

use hyper::StatusCode;
use serde_json::{Map, Value, json};

use bolttorrent_core::{
    ContentLayout, EncryptionMode, EngineOptions, Kind, ShareAction, StopCondition, TmmChange,
    TorrentFileAfter,
};

use super::{
    QBT_VERSION, WEBAPI_VERSION,
    api::{ApiResult, Ctx, bad, not_found, quiet_limits, to_kib},
    http::Reply,
    password,
    settings::{DynDnsService, WebUiSettings},
};
use crate::{MailSecurity, RssOptions, log_file::AgeUnit, state::AppState};

pub async fn call(ctx: &mut Ctx<'_>, name: &str) -> ApiResult {
    match name {
        "version" => Ok(Reply::text(StatusCode::OK, QBT_VERSION)),
        "webapiVersion" => Ok(Reply::text(StatusCode::OK, WEBAPI_VERSION)),
        "buildInfo" => Ok(Reply::json(&json!({
            "qt": "",
            "libtorrent": "rqbit 9.1 (BoltTorrent)",
            "boost": "",
            "openssl": "rustls",
            "zlib": "",
            "bitness": if cfg!(target_pointer_width = "64") { 64 } else { 32 },
            "platform": std::env::consts::OS,
            "app": format!("BoltTorrent {}", env!("CARGO_PKG_VERSION")),
        }))),
        "processInfo" => Ok(Reply::json(&json!({ "launch_time": launch_time() }))),
        "shutdown" => {
            tracing::info!("Web UI: {} asked BoltTorrent to quit", ctx.caller.ip);
            let _ = ctx.state.events.send(crate::ServiceEvent::ExitRequested);
            Ok(Reply::ok())
        }
        "preferences" => Ok(Reply::json(&preferences(ctx.state))),
        "setPreferences" => set_preferences(ctx).await,
        "defaultSavePath" => Ok(Reply::text(
            StatusCode::OK,
            ctx.state.settings.lock().download_dir.clone(),
        )),
        "getFreeSpaceAtPath" => {
            let path = ctx.p.text("path").unwrap_or("").to_owned();
            let free = crate::sys::free_space(std::path::Path::new(&path)).unwrap_or(0);
            Ok(Reply::text(StatusCode::OK, free.to_string()))
        }
        "networkInterfaceList" => {
            let list: Vec<Value> = ctx
                .state
                .engine
                .adapters()
                .unwrap_or_default()
                .into_iter()
                .map(|a| json!({ "name": a.name, "value": a.name }))
                .collect();
            Ok(Reply::json(&list))
        }
        "networkInterfaceAddressList" => {
            let iface = ctx.p.text("iface").unwrap_or("");
            let list: Vec<String> = ctx
                .state
                .engine
                .adapters()
                .unwrap_or_default()
                .into_iter()
                .filter(|a| iface.is_empty() || a.name.eq_ignore_ascii_case(iface))
                .filter_map(|a| a.ipv4.map(|ip| ip.to_string()))
                .collect();
            Ok(Reply::json(&list))
        }
        // BoltTorrent does not send cookies when it fetches .torrent links: none are kept
        "cookies" => Ok(Reply::json(&json!([]))),
        "setCookies" => {
            let raw = ctx.p.get("cookies").unwrap_or("[]");
            match serde_json::from_str::<Value>(raw) {
                Ok(Value::Array(_)) => Ok(Reply::ok()),
                _ => Err(bad("Request was not a valid json array of cookie objects")),
            }
        }
        // qBittorrent 5.3: a test message with the saved settings.
        "sendTestEmail" => {
            let services = ctx.services();
            let mail = services.alerts().mail;
            services
                .send_test_mail(mail, None)
                .await
                .map_err(|e| super::api::conflict(format!("{e:#}")))?;
            Ok(Reply::ok())
        }
        _ => Err(not_found("Endpoint does not exist")),
    }
}

fn launch_time() -> u64 {
    static START: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *START.get_or_init(super::qb::unix_now)
}

/// The language the window uses (`lang` in window.json).
fn locale(state: &AppState) -> String {
    let file = state.engine.data_dir().join("window.json");
    std::fs::read(file)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.get("lang").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| "en".to_owned())
}

fn path_text(p: &Option<PathBuf>) -> String {
    p.as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default()
}

fn layout_name(l: ContentLayout) -> &'static str {
    match l {
        ContentLayout::Original => "Original",
        ContentLayout::Subfolder => "Subfolder",
        ContentLayout::NoSubfolder => "NoSubfolder",
    }
}

fn stop_name(s: StopCondition) -> &'static str {
    match s {
        StopCondition::None => "None",
        StopCondition::MetadataReceived => "MetadataReceived",
        StopCondition::FilesChecked => "FilesChecked",
    }
}

fn encryption_number(m: EncryptionMode) -> i64 {
    match m {
        EncryptionMode::Prefer | EncryptionMode::Allow => 0,
        EncryptionMode::Require => 1,
        EncryptionMode::Off => 2,
    }
}

/// qBittorrent's `scheduler_days` from BoltTorrent's list of days (0 = Sunday).
fn scheduler_days(days: &[u8]) -> i64 {
    let mut d = days.to_vec();
    d.sort_unstable();
    d.dedup();
    match d.as_slice() {
        [0, 1, 2, 3, 4, 5, 6] => 0,
        [1, 2, 3, 4, 5] => 1,
        [0, 6] => 2,
        [1] => 3,
        [2] => 4,
        [3] => 5,
        [4] => 6,
        [5] => 7,
        [6] => 8,
        [0] => 9,
        _ => 0,
    }
}

fn days_from(n: i64) -> Vec<u8> {
    match n {
        1 => vec![1, 2, 3, 4, 5],
        2 => vec![0, 6],
        3..=8 => vec![(n - 2) as u8],
        9 => vec![0],
        _ => (0..7).collect(),
    }
}

fn hm(text: &str) -> (i64, i64) {
    let (h, m) = text.split_once(':').unwrap_or(("0", "0"));
    (h.parse().unwrap_or(0), m.parse().unwrap_or(0))
}

/// The proxy of Intake as qBittorrent describes one.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Proxy {
    host: String,
    port: u16,
    user: String,
    pass: String,
    /// `socks5h`: the proxy looks names up, so the provider does not see which trackers are
    /// asked (qBittorrent's "Perform hostname lookup via proxy").
    names: bool,
}

/// What `preferences` shows while there is no proxy.
impl Default for Proxy {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 8080,
            user: String::new(),
            pass: String::new(),
            names: true,
        }
    }
}

impl Proxy {
    fn url(&self) -> String {
        // not "+" for a space: only a form reads it as one
        let enc = |s: &str| {
            url::form_urlencoded::byte_serialize(s.as_bytes())
                .collect::<String>()
                .replace('+', "%20")
        };
        let login = if self.user.is_empty() && self.pass.is_empty() {
            String::new()
        } else {
            format!("{}:{}@", enc(&self.user), enc(&self.pass))
        };
        let scheme = if self.names { "socks5h" } else { "socks5" };
        let host = &self.host;
        if host.contains(':') && !host.starts_with('[') {
            format!("{scheme}://{login}[{host}]:{}", self.port)
        } else {
            format!("{scheme}://{login}{host}:{}", self.port)
        }
    }
}

fn proxy_of(url: &Option<String>) -> Option<Proxy> {
    use crate::plugins::meta::percent_decode;
    let u = url::Url::parse(url.as_deref()?).ok()?;
    Some(Proxy {
        host: u.host_str()?.to_owned(),
        port: u.port().unwrap_or(1080),
        user: percent_decode(u.username()),
        pass: percent_decode(u.password().unwrap_or("")),
        names: u.scheme() == "socks5h",
    })
}

/// qBittorrent's "no limit" (-1) for downloads at once; the engine always has a number.
const ANY_DOWNLOADS: u32 = 9999;

/// A fraction as it was typed: 1.1, not 1.100000023841858.
fn short(v: f32) -> f64 {
    v.to_string().parse().unwrap_or_else(|_| f64::from(v))
}

/// `app/preferences`: BoltTorrent's settings under qBittorrent's names; the rest qBittorrent's
/// defaults, so clients show a complete page.
pub fn preferences(state: &AppState) -> Map<String, Value> {
    let snap = state.engine.snapshot();
    let s = &snap.settings;
    let app = state.settings.lock().clone();
    let alerts = state.alerts.for_window();
    let rss = state.rss.options();
    let web = state.webui.settings.lock().clone();
    let net = &s.net;
    let ad = &s.adding;
    let log = &app.behaviour.log_file;
    let i2p = state.engine.i2p().settings;
    let kib = |k: Option<u32>| k.map_or(0, |k| i64::from(k) * 1024);
    let (alt_up, alt_down) = quiet_limits(state);
    let proxy_set = proxy_of(&s.intake_proxy);
    let proxy = proxy_set.clone().unwrap_or_default();
    let (from_h, from_m) = hm(&app.schedule.from);
    let (to_h, to_m) = hm(&app.schedule.to);
    // json! has a recursion limit: the object is built in parts
    let obj = |v: Value| match v {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    let mut m = obj(json!({
        "locale": locale(state),
        "performance_warning": false,
        "file_log_enabled": log.enabled,
        "file_log_path": log.dir(state.engine.data_dir()).display().to_string(),
        "file_log_backup_enabled": log.backup,
        "file_log_delete_old": log.delete_old,
        "file_log_max_size": log.backup_kib,
        "file_log_age": log.keep,
        "file_log_age_type": match log.unit {
            AgeUnit::Days => 0,
            AgeUnit::Months => 1,
            AgeUnit::Years => 2,
        },
        "delete_torrent_content_files": false,
    }));
    m.extend(obj(json!({
        // Downloads
        "torrent_content_layout": layout_name(ad.content_layout),
        "create_subfolder_enabled": ad.content_layout != ContentLayout::NoSubfolder,
        "add_to_top_of_queue": ad.add_to_top,
        "add_stopped_enabled": ad.start_paused,
        "start_paused_enabled": ad.start_paused,
        "torrent_stop_condition": stop_name(ad.stop_condition),
        "merge_trackers": ad.merge_trackers,
        "auto_delete_mode": match ad.watch_after {
            TorrentFileAfter::Never => 0,
            TorrentFileAfter::IfAdded => 1,
            TorrentFileAfter::Always => 2,
        },
        "preallocate_all": s.preallocate,
        "incomplete_files_ext": s.incomplete_ext,
        "use_unwanted_folder": false,
        "auto_tmm_enabled": ad.auto_tmm,
        "torrent_changed_tmm_enabled": ad.on_category_change == TmmChange::Relocate,
        "save_path_changed_tmm_enabled": ad.on_save_path_change == TmmChange::Relocate,
        "category_changed_tmm_enabled": ad.on_category_folder_change == TmmChange::Relocate,
        "use_subcategories": false,
        "use_category_paths_in_manual_mode": false,
        "save_path": app.download_dir,
        "temp_path_enabled": s.incomplete_folder.is_some(),
        "temp_path": path_text(&s.incomplete_folder),
        "use_unwanted_folder_enabled": false,
        "export_dir": path_text(&ad.copy_torrents_to),
        "export_dir_fin": path_text(&ad.copy_finished_to),
        "torrent_files_backup_enabled": ad.copy_torrents_to.is_some(),
        "torrent_files_backup_dir": path_text(&ad.copy_torrents_to),
        "torrent_files_finished_backup_dir_enabled": ad.copy_finished_to.is_some(),
        "torrent_files_finished_backup_dir": path_text(&ad.copy_finished_to),
        "remove_torrent_file_backup": false,
        "scan_dirs": ad.watch.iter().map(|w| {
            let target = match &w.save_path {
                Some(p) => json!(p.display().to_string()),
                None => json!(1),
            };
            (w.folder.display().to_string(), target)
        }).collect::<Map<String, Value>>(),
    })));
    m.extend(obj(json!({
        "excluded_file_names_enabled": !ad.excluded_names.is_empty(),
        "excluded_file_names": ad.excluded_names.join("\n"),
        "exclude_files_without_extension": ad.exclude_no_extension,
        "recheck_completed_torrents": ad.recheck_on_completion,
        "mail_notification_enabled": alerts.mail.enabled,
        "mail_notification_sender": alerts.mail.from,
        "mail_notification_email": alerts.mail.to,
        "mail_notification_smtp": alerts.mail.server,
        "mail_notification_ssl_enabled": alerts.mail.security != MailSecurity::None,
        "mail_notification_auth_enabled": alerts.mail.auth,
        "mail_notification_username": alerts.mail.username,
        // never sent back, as in qBittorrent
        "mail_notification_password": "",
        "autorun_on_torrent_added_enabled": alerts.run_on_added.is_some(),
        "autorun_on_torrent_added_program": alerts.run_on_added.clone().unwrap_or_default(),
        "autorun_enabled": app.run_on_done.is_some(),
        "autorun_program": app.run_on_done.clone().unwrap_or_default(),
    })));
    m.extend(obj(json!({
        // Connection
        "listen_port": s.intake_port.map_or(0, i64::from),
        "random_port": false,
        "upnp": s.intake_upnp,
        "upnp_lease_duration": 0,
        "max_connec": s.peer_limit_global.map_or(-1, i64::from),
        "max_connec_per_torrent": s.peer_limit_default.map_or(-1, i64::from),
        "max_uploads": s.rules.upload_slots.map_or(-1, i64::from),
        "max_uploads_per_torrent": s.rules.upload_slots_per_torrent.map_or(-1, i64::from),
        "max_outstanding_block_requests": s.rules.max_peer_requests.map_or(0, i64::from),
        "seeding_outgoing_connections": s.rules.seeding_outgoing,
        "i2p_enabled": i2p.enabled,
        "i2p_address": i2p.sam_host,
        "i2p_port": i2p.sam_port,
        "i2p_mixed_mode": i2p.mixed_mode,
        "i2p_inbound_quantity": i2p.inbound_quantity,
        "i2p_outbound_quantity": i2p.outbound_quantity,
        "i2p_inbound_length": i2p.inbound_length,
        "i2p_outbound_length": i2p.outbound_length,
    })));
    m.extend(obj(json!({
        "proxy_type": if proxy_set.is_some() { "SOCKS5" } else { "None" },
        "proxy_ip": proxy.host,
        "proxy_port": proxy.port,
        "proxy_auth_enabled": !(proxy.user.is_empty() && proxy.pass.is_empty()),
        "proxy_username": proxy.user,
        "proxy_password": proxy.pass,
        "proxy_hostname_lookup": proxy.names,
        "proxy_bittorrent": proxy_set.is_some(),
        "proxy_peer_connections": proxy_set.is_some(),
        "proxy_torrents_only": true,
        "proxy_rss": false,
        "proxy_misc": false,
        "ip_filter_enabled": s.blocklist.is_some(),
        "ip_filter_path": s.blocklist.clone().unwrap_or_default(),
        "ip_filter_trackers": false,
        "banned_IPs": s.banned.join("\n"),
        // Speed
        "dl_limit": kib(s.download_limit_kib),
        "up_limit": kib(s.upload_limit_kib),
        "alt_dl_limit": kib(alt_down),
        "alt_up_limit": kib(alt_up),
        "bittorrent_protocol": if s.intake_utp { 0 } else { 1 },
        "limit_utp_rate": s.rules.limit_utp,
        "limit_tcp_overhead": s.rules.limit_overhead,
        "limit_lan_peers": s.rules.limit_lan,
        "scheduler_enabled": app.schedule.enabled,
        "schedule_from_hour": from_h,
        "schedule_from_min": from_m,
        "schedule_to_hour": to_h,
        "schedule_to_min": to_m,
        "scheduler_days": scheduler_days(&app.schedule.days),
    })));
    m.extend(obj(json!({
        // BitTorrent
        "dht": s.intake_dht,
        "pex": true,
        "lsd": s.intake_lsd,
        "encryption": encryption_number(s.intake_encryption),
        "anonymous_mode": net.anonymous,
        "max_active_checking_torrents": 1,
        "queueing_enabled": true,
        "max_active_downloads": if s.max_active_downloads >= ANY_DOWNLOADS {
            -1
        } else {
            i64::from(s.max_active_downloads)
        },
        "max_active_torrents": s.share.max_active_torrents.map_or(-1, i64::from),
        "max_active_uploads": s.max_active_seeds.map_or(-1, i64::from),
        "dont_count_slow_torrents": s.share.skip_slow,
        "slow_torrent_dl_rate_threshold": s.share.slow_down_kib,
        "slow_torrent_ul_rate_threshold": s.share.slow_up_kib,
        "slow_torrent_inactive_timer": s.share.slow_secs,
    })));
    m.extend(obj(json!({
        "max_ratio_enabled": s.default_ratio_limit.is_some(),
        "max_ratio": s.default_ratio_limit.map_or(-1.0, short),
        "max_seeding_time_enabled": s.default_seed_time_mins.is_some(),
        "max_seeding_time": s.default_seed_time_mins.map_or(-1, i64::from),
        "max_inactive_seeding_time_enabled": s.share.inactive_mins.is_some(),
        "max_inactive_seeding_time": s.share.inactive_mins.map_or(-1, i64::from),
        "max_ratio_act": match s.share.action {
            ShareAction::Stop => 0,
            ShareAction::Remove => 1,
            ShareAction::SuperSeed => 2,
            ShareAction::RemoveWithFiles => 3,
        },
        "share_limits_mode": if s.share.match_all { "MatchAll" } else { "MatchAny" },
        "add_trackers_enabled": net.add_trackers_enabled,
        "add_trackers": net.add_trackers,
        "add_trackers_from_url_enabled": net.add_trackers_url_enabled,
        "add_trackers_url": net.add_trackers_url,
        "add_trackers_url_list": "",
        // RSS
        "rss_refresh_interval": app.rss_refresh_mins,
        "rss_fetch_delay": 2,
        "rss_max_articles_per_feed": rss.max_articles,
        "rss_processing_enabled": rss.fetching,
        "rss_auto_downloading_enabled": rss.auto_download,
        "rss_download_repack_proper_episodes": rss.download_repacks,
        "rss_smart_episode_filters": rss.smart_filters.join("\n"),
    })));
    m.extend(obj(json!({
        // Web UI
        "web_ui_domain_list": web.domains,
        "web_ui_address": web.address,
        "web_ui_port": web.port,
        "web_ui_upnp": web.upnp,
        "web_ui_username": web.username,
        "web_ui_csrf_protection_enabled": web.csrf,
        "web_ui_clickjacking_protection_enabled": web.clickjacking,
        "web_ui_secure_cookie_enabled": web.secure_cookie,
        "web_ui_max_auth_fail_count": web.max_auth_fail,
        "web_ui_ban_duration": web.ban_secs,
        "web_ui_session_timeout": web.session_timeout_secs,
        "web_ui_sessions_count_limit": web.max_sessions,
        "web_ui_host_header_validation_enabled": web.host_validation,
        "bypass_local_auth": web.bypass_local_auth,
        "bypass_auth_subnet_whitelist_enabled": web.bypass_whitelist_enabled,
        "bypass_auth_subnet_whitelist": web.bypass_whitelist,
        "alternative_webui_enabled": web.alt_webui_enabled,
        "alternative_webui_path": web.alt_webui_path,
        "use_https": web.https,
        "web_ui_https_cert_path": web.cert_path,
        "web_ui_https_key_path": web.key_path,
        "web_ui_use_custom_http_headers_enabled": web.custom_headers_enabled,
        "web_ui_custom_http_headers": web.custom_headers,
    })));
    m.extend(obj(json!({
        "web_ui_reverse_proxy_enabled": web.reverse_proxy,
        "web_ui_reverse_proxies_list": web.trusted_proxies,
        "web_ui_api_key": "",
        "dyndns_enabled": web.dyndns_enabled,
        "dyndns_service": if web.dyndns_service == DynDnsService::NoIp { 1 } else { 0 },
        "dyndns_username": web.dyndns_username,
        // write-only: a client can set it but never read it back
        "dyndns_password": "",
        "dyndns_domain": web.dyndns_domain,
    })));
    m.extend(obj(json!({
        // Advanced
        "current_network_interface": s.intake_adapter.clone().unwrap_or_default(),
        "current_interface_name": s.intake_adapter.clone().unwrap_or_default(),
        "current_interface_address": "",
        "announce_ip": net.announce_ip,
        "announce_port": net.announce_port,
        "announce_to_all_tiers": net.announce_all_tiers,
        "announce_to_all_trackers": net.announce_all_in_tier,
        "max_concurrent_http_announces": net.max_http_announces,
        "stop_tracker_timeout": net.stop_tracker_timeout_secs,
        "reannounce_when_address_changed": net.reannounce_on_address_change,
        "validate_https_tracker_certificate": net.validate_https_trackers,
    })));
    m.extend(obj(json!({
        "enable_embedded_tracker": net.tracker_enabled,
        "embedded_tracker_port": net.tracker_port,
        "embedded_tracker_port_forwarding": net.tracker_port_forwarding,
        "resolve_peer_countries": app.resolve_peer_countries,
        "resolve_peer_host_names": app.resolve_peer_hosts,
        "enable_multi_connections_from_same_ip": false,
        "enable_piece_extent_affinity": false,
        "enable_upload_suggestions": false,
        "enable_coalesce_read_write": false,
        "enable_os_cache": true,
        "async_io_threads": 10,
        "hashing_threads": 1,
        "file_pool_size": 100,
        "checking_memory_use": 32,
        "disk_cache": -1,
        "disk_cache_ttl": 60,
        "disk_queue_size": 1048576,
        "disk_io_type": 0,
        "disk_io_read_mode": 1,
        "disk_io_write_mode": 1,
        "outgoing_ports_min": 0,
        "outgoing_ports_max": 0,
        "upload_choking_algorithm": 1,
        "upload_slots_behavior": 0,
        "utp_tcp_mixed_mode": 0,
        "send_buffer_watermark": 500,
        "send_buffer_low_watermark": 10,
        "send_buffer_watermark_factor": 50,
        "socket_backlog_size": 30,
        "save_resume_data_interval": 60,
        "refresh_interval": 1500,
        "status_bar_external_ip": false,
        "confirm_torrent_deletion": true,
        "confirm_torrent_recheck": true,
        "torrent_file_size_limit": 100 * 1024 * 1024,
    })));
    m
}

/// Reads typed values out of the `json` of `setPreferences`.
struct Json<'a> {
    sent: &'a Map<String, Value>,
    /// `preferences` as they are. Many clients send the whole page back to change one thing on
    /// it; a value that says what is there already changes nothing. Some of ours cannot be said
    /// in qBittorrent's terms (a schedule for Monday, Wednesday and Friday, `socks5h`, a limit
    /// nobody set) and would be lost with the first such save.
    now: Map<String, Value>,
    /// The keys asked for: what is left was not understood.
    known: parking_lot::Mutex<HashSet<&'static str>>,
}

impl<'a> Json<'a> {
    fn new(sent: &'a Map<String, Value>, now: Map<String, Value>) -> Self {
        Self {
            sent,
            now,
            known: parking_lot::Mutex::default(),
        }
    }

    /// Sent, and not what is there already.
    fn changed(&self, k: &'static str) -> bool {
        self.known.lock().insert(k);
        self.differs(k)
    }

    fn differs(&self, k: &str) -> bool {
        let text = |v: &Value| match v {
            Value::String(s) => s.clone(),
            v => v.to_string(),
        };
        match (self.sent.get(k), self.now.get(k)) {
            (None, _) => false,
            (Some(_), None) => true,
            (Some(new), Some(now)) => {
                new != now
                    && text(new) != text(now)
                    && !matches!((new.as_f64(), now.as_f64()), (Some(a), Some(b)) if a == b)
            }
        }
    }

    /// One of them was sent with something new.
    fn any(&self, keys: &[&'static str]) -> bool {
        keys.iter().filter(|k| self.changed(k)).count() > 0
    }

    /// Changes to keys nothing here reads.
    fn not_understood(&self) -> Vec<&str> {
        let known = self.known.lock();
        self.sent
            .keys()
            .map(String::as_str)
            .filter(|k| !known.contains(k) && self.differs(k))
            .collect()
    }

    fn get(&self, k: &'static str) -> Option<&Value> {
        self.known.lock().insert(k);
        self.sent.get(k)
    }
    fn bool(&self, k: &'static str) -> Option<bool> {
        match self.get(k)? {
            Value::Bool(b) => Some(*b),
            Value::Number(n) => n.as_i64().map(|n| n != 0),
            Value::String(s) => match s.as_str() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            },
            _ => None,
        }
    }
    fn i64(&self, k: &'static str) -> Option<i64> {
        match self.get(k)? {
            Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
    fn f64(&self, k: &'static str) -> Option<f64> {
        match self.get(k)? {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse().ok(),
            _ => None,
        }
    }
    fn str(&self, k: &'static str) -> Option<String> {
        match self.get(k)? {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        }
    }
}

fn opt_u32(v: i64) -> Option<u32> {
    (v > 0).then(|| u32::try_from(v).unwrap_or(u32::MAX))
}

fn opt_path(enabled: Option<bool>, path: Option<String>, cur: &Option<PathBuf>) -> Option<PathBuf> {
    match enabled {
        Some(false) => None,
        _ => match path {
            Some(p) if p.trim().is_empty() => None,
            Some(p) => Some(PathBuf::from(p.trim())),
            None => cur.clone(),
        },
    }
}

/// A list given as text, a line each; the one there is when the text is the same.
fn lines(text: &str, cur: &[String]) -> Vec<String> {
    if text == cur.join("\n") {
        return cur.to_vec();
    }
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `app/setPreferences`: each group of keys with something new in it goes to the setting it
/// belongs to through the same call the window uses. Unknown keys are accepted and ignored.
async fn set_preferences(ctx: &mut Ctx<'_>) -> ApiResult {
    let raw = ctx.need("json")?;
    let obj: Map<String, Value> = match serde_json::from_str(raw) {
        Ok(Value::Object(m)) => m,
        _ => return Err(bad("The preferences must be a JSON object")),
    };
    let j = Json::new(&obj, preferences(ctx.state));
    let state = ctx.state.clone();
    let engine = state.engine.clone();
    let services = ctx.services();
    let s = engine.snapshot().settings.clone();

    // ---- what may be refused is looked at before anything is changed
    if j.changed("max_active_downloads") && j.i64("max_active_downloads") == Some(0) {
        return Err(bad(
            "\"Downloads at once\" is at least 1, or -1 for no limit",
        ));
    }
    let web = new_web_settings(&state, &j).await?;

    // ---- the window's settings
    if j.any(&[
        "save_path",
        "autorun_enabled",
        "autorun_program",
        "rss_refresh_interval",
        "scheduler_enabled",
        "schedule_from_hour",
        "schedule_from_min",
        "schedule_to_hour",
        "schedule_to_min",
        "scheduler_days",
        "resolve_peer_countries",
        "resolve_peer_host_names",
        "file_log_enabled",
        "file_log_path",
        "file_log_backup_enabled",
        "file_log_delete_old",
        "file_log_max_size",
        "file_log_age",
        "file_log_age_type",
    ]) {
        services
            .edit_app_settings(|cur| {
                let mut n = cur.clone();
                if let Some(p) = j.str("save_path").filter(|p| !p.trim().is_empty()) {
                    n.download_dir = p.trim().to_owned();
                }
                match (j.bool("autorun_enabled"), j.str("autorun_program")) {
                    (Some(false), _) => n.run_on_done = None,
                    (_, Some(p)) if !p.trim().is_empty() => n.run_on_done = Some(p),
                    (_, Some(_)) => n.run_on_done = None,
                    _ => {}
                }
                if let Some(m) = j.i64("rss_refresh_interval").filter(|&m| m > 0) {
                    n.rss_refresh_mins = u32::try_from(m).unwrap_or(u32::MAX);
                }
                if let Some(on) = j.bool("scheduler_enabled") {
                    n.schedule.enabled = on;
                }
                let (fh, fm) = hm(&cur.schedule.from);
                let (th, tm) = hm(&cur.schedule.to);
                let f = |h: i64, m: i64| format!("{:02}:{:02}", h.clamp(0, 23), m.clamp(0, 59));
                if j.any(&["schedule_from_hour", "schedule_from_min"]) {
                    n.schedule.from = f(
                        j.i64("schedule_from_hour").unwrap_or(fh),
                        j.i64("schedule_from_min").unwrap_or(fm),
                    );
                }
                if j.any(&["schedule_to_hour", "schedule_to_min"]) {
                    n.schedule.to = f(
                        j.i64("schedule_to_hour").unwrap_or(th),
                        j.i64("schedule_to_min").unwrap_or(tm),
                    );
                }
                // days picked one by one in the window read as "every day" here: they stay
                // until another choice comes
                if let Some(d) = j.i64("scheduler_days")
                    && j.changed("scheduler_days")
                {
                    n.schedule.days = days_from(d);
                }
                if let Some(v) = j.bool("resolve_peer_countries") {
                    n.resolve_peer_countries = v;
                }
                if let Some(v) = j.bool("resolve_peer_host_names") {
                    n.resolve_peer_hosts = v;
                }
                let log = &mut n.behaviour.log_file;
                if let Some(v) = j.bool("file_log_enabled") {
                    log.enabled = v;
                }
                if let Some(p) = j.str("file_log_path")
                    && j.changed("file_log_path")
                {
                    let p = p.trim();
                    anyhow::ensure!(
                        p.is_empty() || std::path::Path::new(p).is_absolute(),
                        "Choose a full folder path for the log file, such as {}Logs",
                        bolttorrent_core::EXAMPLE_DIR
                    );
                    log.folder = (!p.is_empty()).then(|| p.to_owned());
                }
                if let Some(v) = j.bool("file_log_backup_enabled") {
                    log.backup = v;
                }
                if let Some(v) = j.bool("file_log_delete_old") {
                    log.delete_old = v;
                }
                let at_least_one = |v: i64| u32::try_from(v.max(1)).unwrap_or(u32::MAX);
                if let Some(v) = j.i64("file_log_max_size") {
                    log.backup_kib = at_least_one(v);
                }
                if let Some(v) = j.i64("file_log_age") {
                    log.keep = at_least_one(v);
                }
                match j.i64("file_log_age_type") {
                    Some(0) => log.unit = AgeUnit::Days,
                    Some(1) => log.unit = AgeUnit::Months,
                    Some(2) => log.unit = AgeUnit::Years,
                    _ => {}
                }
                Ok(n)
            })
            .await
            .map_err(|e| bad(format!("{e:#}")))?;
    }

    // ---- e-mail and the program run when a torrent is added (`alerts`)
    if j.any(&[
        "mail_notification_enabled",
        "mail_notification_sender",
        "mail_notification_email",
        "mail_notification_smtp",
        "mail_notification_ssl_enabled",
        "mail_notification_auth_enabled",
        "mail_notification_username",
        "mail_notification_password",
        "autorun_on_torrent_added_enabled",
        "autorun_on_torrent_added_program",
    ]) {
        let mut a = services.alerts();
        let m = &mut a.mail;
        if let Some(v) = j.bool("mail_notification_enabled") {
            m.enabled = v;
        }
        if let Some(v) = j.str("mail_notification_sender") {
            m.from = v.trim().to_owned();
        }
        if let Some(v) = j.str("mail_notification_email") {
            m.to = v.trim().to_owned();
        }
        if let Some(v) = j.str("mail_notification_smtp") {
            m.server = v.trim().to_owned();
        }
        match j.bool("mail_notification_ssl_enabled") {
            Some(false) => m.security = MailSecurity::None,
            // qBittorrent's one "requires a secure connection" box: TLS on 465, else STARTTLS
            Some(true) if m.security == MailSecurity::None => {
                m.security = if m.server.ends_with(":465") {
                    MailSecurity::Tls
                } else {
                    MailSecurity::StartTls
                };
            }
            _ => {}
        }
        if let Some(v) = j.bool("mail_notification_auth_enabled") {
            m.auth = v;
        }
        if let Some(v) = j.str("mail_notification_username") {
            m.username = v.trim().to_owned();
        }
        // An empty password from a form that never shows it keeps the saved one.
        let password = j
            .str("mail_notification_password")
            .filter(|p| !p.is_empty());
        match (
            j.bool("autorun_on_torrent_added_enabled"),
            j.str("autorun_on_torrent_added_program"),
        ) {
            (Some(false), _) => a.run_on_added = None,
            (_, Some(p)) if !p.trim().is_empty() => a.run_on_added = Some(p.trim().to_owned()),
            (_, Some(_)) => a.run_on_added = None,
            _ => {}
        }
        services.set_alerts(a, password).map_err(err)?;
    }

    // ---- RSS options (the refresh interval is one of the window's settings, above)
    if j.any(&[
        "rss_processing_enabled",
        "rss_max_articles_per_feed",
        "rss_auto_downloading_enabled",
        "rss_download_repack_proper_episodes",
        "rss_smart_episode_filters",
    ]) {
        let cur = services.rss_options();
        let next = RssOptions {
            fetching: j.bool("rss_processing_enabled").unwrap_or(cur.fetching),
            max_articles: j
                .i64("rss_max_articles_per_feed")
                .map_or(cur.max_articles, |n| u32::try_from(n.max(0)).unwrap_or(u32::MAX)),
            auto_download: j
                .bool("rss_auto_downloading_enabled")
                .unwrap_or(cur.auto_download),
            download_repacks: j
                .bool("rss_download_repack_proper_episodes")
                .unwrap_or(cur.download_repacks),
            smart_filters: match j.str("rss_smart_episode_filters") {
                Some(s) => lines(&s, &cur.smart_filters),
                None => cur.smart_filters,
            },
        };
        services.rss_set_options(next).map_err(err)?;
    }

    // ---- speed
    if j.any(&["dl_limit", "up_limit"]) {
        let up = j.i64("up_limit").map_or(s.upload_limit_kib, to_kib);
        let down = j.i64("dl_limit").map_or(s.download_limit_kib, to_kib);
        engine.set_limits(up, down).await.map_err(err)?;
    }
    if j.any(&["alt_dl_limit", "alt_up_limit"]) {
        // a limit that is not set is shown as it acts (`quiet_limits`)
        let pick = |k: &'static str, cur: Option<u32>| match j.i64(k) {
            Some(v) if j.changed(k) => to_kib(v),
            _ => cur,
        };
        let up = pick("alt_up_limit", s.alt.up_kib);
        let down = pick("alt_dl_limit", s.alt.down_kib);
        engine.set_alt_limits(up, down).await.map_err(err)?;
    }

    // ---- adding
    let ad_keys = [
        "torrent_content_layout",
        "create_subfolder_enabled",
        "add_to_top_of_queue",
        "add_stopped_enabled",
        "start_paused_enabled",
        "torrent_stop_condition",
        "merge_trackers",
        "auto_delete_mode",
        "auto_tmm_enabled",
        "torrent_changed_tmm_enabled",
        "save_path_changed_tmm_enabled",
        "category_changed_tmm_enabled",
        "excluded_file_names_enabled",
        "excluded_file_names",
        "exclude_files_without_extension",
        "recheck_completed_torrents",
        "export_dir",
        "export_dir_fin",
        "torrent_files_backup_enabled",
        "torrent_files_backup_dir",
        "torrent_files_finished_backup_dir_enabled",
        "torrent_files_finished_backup_dir",
    ];
    if j.any(&ad_keys) {
        let mut ad = s.adding.clone();
        if let Some(l) = j.str("torrent_content_layout") {
            ad.content_layout = match l.as_str() {
                "Subfolder" => ContentLayout::Subfolder,
                "NoSubfolder" => ContentLayout::NoSubfolder,
                _ => ContentLayout::Original,
            };
        } else if let Some(sub) = j.bool("create_subfolder_enabled") {
            ad.content_layout = if sub {
                ContentLayout::Original
            } else {
                ContentLayout::NoSubfolder
            };
        }
        if let Some(v) = j.bool("add_to_top_of_queue") {
            ad.add_to_top = v;
        }
        if let Some(v) = j
            .bool("add_stopped_enabled")
            .or(j.bool("start_paused_enabled"))
        {
            ad.start_paused = v;
        }
        if let Some(v) = j.str("torrent_stop_condition") {
            ad.stop_condition = match v.as_str() {
                "MetadataReceived" => StopCondition::MetadataReceived,
                "FilesChecked" => StopCondition::FilesChecked,
                _ => StopCondition::None,
            };
        }
        if let Some(v) = j.bool("merge_trackers") {
            ad.merge_trackers = v;
        }
        if let Some(v) = j.i64("auto_delete_mode") {
            ad.watch_after = match v {
                1 => TorrentFileAfter::IfAdded,
                2 => TorrentFileAfter::Always,
                _ => TorrentFileAfter::Never,
            };
        }
        if let Some(v) = j.bool("auto_tmm_enabled") {
            ad.auto_tmm = v;
        }
        let tmm = |on: bool| {
            if on {
                TmmChange::Relocate
            } else {
                TmmChange::Manual
            }
        };
        if let Some(v) = j.bool("torrent_changed_tmm_enabled") {
            ad.on_category_change = tmm(v);
        }
        if let Some(v) = j.bool("save_path_changed_tmm_enabled") {
            ad.on_save_path_change = tmm(v);
        }
        if let Some(v) = j.bool("category_changed_tmm_enabled") {
            ad.on_category_folder_change = tmm(v);
        }
        if j.bool("excluded_file_names_enabled") == Some(false) {
            ad.excluded_names.clear();
        } else if let Some(list) = j.str("excluded_file_names") {
            ad.excluded_names = lines(&list, &ad.excluded_names);
        }
        if let Some(v) = j.bool("exclude_files_without_extension") {
            ad.exclude_no_extension = v;
        }
        if let Some(v) = j.bool("recheck_completed_torrents") {
            ad.recheck_on_completion = v;
        }
        ad.copy_torrents_to = opt_path(
            j.bool("torrent_files_backup_enabled"),
            j.str("torrent_files_backup_dir").or(j.str("export_dir")),
            &ad.copy_torrents_to,
        );
        ad.copy_finished_to = opt_path(
            j.bool("torrent_files_finished_backup_dir_enabled"),
            j.str("torrent_files_finished_backup_dir")
                .or(j.str("export_dir_fin")),
            &ad.copy_finished_to,
        );
        engine.set_adding(ad).await.map_err(err)?;
    }

    // ---- disk
    if j.any(&[
        "preallocate_all",
        "temp_path_enabled",
        "temp_path",
        "incomplete_files_ext",
    ]) {
        let folder = opt_path(
            j.bool("temp_path_enabled"),
            j.str("temp_path"),
            &s.incomplete_folder,
        );
        engine
            .set_disk_options(
                j.bool("preallocate_all").unwrap_or(s.preallocate),
                folder,
                j.bool("incomplete_files_ext").unwrap_or(s.incomplete_ext),
            )
            .await
            .map_err(err)?;
    }

    // ---- Intake's network
    if let Some(port) = j.i64("listen_port")
        && s.intake_port.map(i64::from) != Some(port)
        && port > 0
    {
        // Intake's port alone: Air keeps its port and goes on seeding
        engine.set_intake_port(port).await.map_err(err)?;
    }
    if j.any(&["upnp", "dht", "lsd", "bittorrent_protocol"]) {
        let utp = match j.i64("bittorrent_protocol") {
            Some(0) | Some(2) => true,
            Some(_) => false,
            None => s.intake_utp,
        };
        engine
            .set_network(
                Kind::Intake,
                j.bool("dht").unwrap_or(s.intake_dht),
                utp,
                j.bool("lsd").unwrap_or(s.intake_lsd),
                j.bool("upnp").unwrap_or(s.intake_upnp),
            )
            .await
            .map_err(err)?;
    }
    if let Some(e) = j.i64("encryption") {
        let mode = match e {
            1 => EncryptionMode::Require,
            2 => EncryptionMode::Off,
            _ => EncryptionMode::Prefer,
        };
        if encryption_number(s.intake_encryption) != e {
            engine
                .set_encryption(Kind::Intake, mode)
                .await
                .map_err(err)?;
        }
    }
    if let Some(name) = j.str("current_network_interface") {
        let name = name.trim().to_owned();
        let want = (!name.is_empty()).then_some(name);
        if want != s.intake_adapter {
            engine.set_intake_adapter(want).await.map_err(err)?;
        }
    }

    if j.any(&[
        "i2p_enabled",
        "i2p_address",
        "i2p_port",
        "i2p_mixed_mode",
        "i2p_inbound_quantity",
        "i2p_outbound_quantity",
        "i2p_inbound_length",
        "i2p_outbound_length",
    ]) {
        let mut i = engine.i2p().settings;
        if let Some(v) = j.bool("i2p_enabled") {
            i.enabled = v;
        }
        if let Some(v) = j.str("i2p_address") {
            i.sam_host = v;
        }
        if let Some(v) = j.i64("i2p_port") {
            i.sam_port = u16::try_from(v).map_err(|_| bad("Invalid port"))?;
        }
        if let Some(v) = j.bool("i2p_mixed_mode") {
            i.mixed_mode = v;
        }
        // out of range: the engine says which numbers it takes
        let n = |k, cur: u8| j.i64(k).map_or(cur, |v| u8::try_from(v).unwrap_or(u8::MAX));
        i.inbound_quantity = n("i2p_inbound_quantity", i.inbound_quantity);
        i.outbound_quantity = n("i2p_outbound_quantity", i.outbound_quantity);
        i.inbound_length = n("i2p_inbound_length", i.inbound_length);
        i.outbound_length = n("i2p_outbound_length", i.outbound_length);
        engine.set_i2p(i).await.map_err(err)?;
    }

    // ---- queue and share limits
    if let Some(n) = j.i64("max_active_downloads")
        && j.changed("max_active_downloads")
    {
        let n = u32::try_from(n).map_or(ANY_DOWNLOADS, |n| n.clamp(1, ANY_DOWNLOADS));
        engine.set_max_active(n).await.map_err(err)?;
    }
    if j.any(&["max_ratio_enabled", "max_ratio"]) {
        let enabled = j.bool("max_ratio_enabled").unwrap_or(true);
        let ratio = j.f64("max_ratio");
        let limit = match (enabled, ratio) {
            (false, _) => None,
            (true, Some(r)) if r < 0.0 => None,
            (true, Some(r)) => Some(r as f32),
            (true, None) => s.default_ratio_limit,
        };
        engine.set_default_ratio(limit).await.map_err(err)?;
    }
    let opt_keys = [
        "max_connec",
        "max_connec_per_torrent",
        "max_active_uploads",
        "max_seeding_time_enabled",
        "max_seeding_time",
        "ip_filter_enabled",
        "ip_filter_path",
        "proxy_type",
        "proxy_ip",
        "proxy_port",
        "proxy_auth_enabled",
        "proxy_username",
        "proxy_password",
        "proxy_hostname_lookup",
    ];
    if j.any(&opt_keys) {
        let mut o = EngineOptions {
            peer_limit_global: s.peer_limit_global,
            peer_limit_default: s.peer_limit_default,
            max_active_seeds: s.max_active_seeds,
            default_seed_time_mins: s.default_seed_time_mins,
            move_completed_to: s.move_completed_to.clone(),
            blocklist: s.blocklist.clone(),
            intake_proxy: s.intake_proxy.clone(),
        };
        if let Some(v) = j.i64("max_connec") {
            o.peer_limit_global = opt_u32(v);
        }
        if let Some(v) = j.i64("max_connec_per_torrent") {
            o.peer_limit_default = opt_u32(v);
        }
        if let Some(v) = j.i64("max_active_uploads") {
            o.max_active_seeds = (v >= 0).then(|| u32::try_from(v).unwrap_or(u32::MAX));
        }
        if j.any(&["max_seeding_time_enabled", "max_seeding_time"]) {
            o.default_seed_time_mins = match (
                j.bool("max_seeding_time_enabled").unwrap_or(true),
                j.i64("max_seeding_time"),
            ) {
                (false, _) => None,
                (true, Some(v)) => (v >= 0).then(|| u32::try_from(v).unwrap_or(u32::MAX)),
                (true, None) => s.default_seed_time_mins,
            };
        }
        if j.any(&["ip_filter_enabled", "ip_filter_path"]) {
            o.blocklist = match (j.bool("ip_filter_enabled"), j.str("ip_filter_path")) {
                (Some(false), _) => None,
                (_, Some(p)) if p.trim().is_empty() => None,
                (_, Some(p)) => Some(p.trim().to_owned()),
                (_, None) => s.blocklist.clone(),
            };
        }
        if j.any(&[
            "proxy_type",
            "proxy_ip",
            "proxy_port",
            "proxy_auth_enabled",
            "proxy_username",
            "proxy_password",
            "proxy_hostname_lookup",
        ]) {
            let cur = proxy_of(&s.intake_proxy);
            let kind = j
                .str("proxy_type")
                .unwrap_or_else(|| if cur.is_some() { "SOCKS5" } else { "None" }.to_owned());
            o.intake_proxy = match kind.as_str() {
                "None" | "-1" | "0" => None,
                "SOCKS5" | "2" | "4" => {
                    let mut p = cur.clone().unwrap_or_default();
                    if let Some(host) = j.str("proxy_ip") {
                        p.host = host.trim().to_owned();
                    }
                    if let Some(port) = j.i64("proxy_port") {
                        p.port = u16::try_from(port).map_err(|_| bad("Invalid port"))?;
                    }
                    if let Some(user) = j.str("proxy_username") {
                        p.user = user;
                    }
                    if let Some(pass) = j.str("proxy_password") {
                        p.pass = pass;
                    }
                    if let Some(names) = j.bool("proxy_hostname_lookup") {
                        p.names = names;
                    }
                    if j.bool("proxy_auth_enabled") == Some(false) {
                        p.user.clear();
                        p.pass.clear();
                    }
                    // the same proxy stays as it is written
                    if cur.as_ref() == Some(&p) {
                        s.intake_proxy.clone()
                    } else {
                        Some(p.url())
                    }
                }
                _ => {
                    return Err(bad(
                        "BoltTorrent's proxy for downloads is SOCKS5 only (Settings → Privacy)",
                    ));
                }
            };
        }
        engine.set_engine_options(o).await.map_err(err)?;
    }
    let share_keys = [
        "max_ratio_act",
        "max_inactive_seeding_time_enabled",
        "max_inactive_seeding_time",
        "share_limits_mode",
        "max_active_torrents",
        "dont_count_slow_torrents",
        "slow_torrent_dl_rate_threshold",
        "slow_torrent_ul_rate_threshold",
        "slow_torrent_inactive_timer",
    ];
    if j.any(&share_keys) {
        let mut sh = s.share.clone();
        if let Some(a) = j.i64("max_ratio_act") {
            sh.action = match a {
                1 => ShareAction::Remove,
                2 => ShareAction::SuperSeed,
                3 => ShareAction::RemoveWithFiles,
                _ => ShareAction::Stop,
            };
        }
        if j.any(&[
            "max_inactive_seeding_time_enabled",
            "max_inactive_seeding_time",
        ]) {
            sh.inactive_mins = match (
                j.bool("max_inactive_seeding_time_enabled").unwrap_or(true),
                j.i64("max_inactive_seeding_time"),
            ) {
                (false, _) => None,
                (true, Some(v)) => (v >= 0).then(|| u32::try_from(v).unwrap_or(u32::MAX)),
                (true, None) => sh.inactive_mins,
            };
        }
        if let Some(m) = j.str("share_limits_mode") {
            sh.match_all = m == "MatchAll";
        }
        if let Some(v) = j.i64("max_active_torrents") {
            sh.max_active_torrents = (v >= 0).then(|| u32::try_from(v).unwrap_or(u32::MAX));
        }
        if let Some(v) = j.bool("dont_count_slow_torrents") {
            sh.skip_slow = v;
        }
        let u = |k: &'static str, cur: u32| {
            j.i64(k)
                .map_or(cur, |v| u32::try_from(v.max(0)).unwrap_or(cur))
        };
        sh.slow_down_kib = u("slow_torrent_dl_rate_threshold", sh.slow_down_kib);
        sh.slow_up_kib = u("slow_torrent_ul_rate_threshold", sh.slow_up_kib);
        sh.slow_secs = u("slow_torrent_inactive_timer", sh.slow_secs);
        engine.set_share_settings(sh).await.map_err(err)?;
    }
    let rule_keys = [
        "limit_utp_rate",
        "limit_tcp_overhead",
        "limit_lan_peers",
        "max_uploads",
        "max_uploads_per_torrent",
        "seeding_outgoing_connections",
        "max_outstanding_block_requests",
    ];
    if j.any(&rule_keys) {
        let mut r = s.rules.clone();
        if let Some(v) = j.bool("limit_utp_rate") {
            r.limit_utp = v;
        }
        if let Some(v) = j.bool("limit_tcp_overhead") {
            r.limit_overhead = v;
        }
        if let Some(v) = j.bool("limit_lan_peers") {
            r.limit_lan = v;
        }
        if let Some(v) = j.i64("max_uploads") {
            r.upload_slots = opt_u32(v);
        }
        if let Some(v) = j.i64("max_uploads_per_torrent") {
            r.upload_slots_per_torrent = opt_u32(v);
        }
        if let Some(v) = j.bool("seeding_outgoing_connections") {
            r.seeding_outgoing = v;
        }
        if let Some(v) = j.i64("max_outstanding_block_requests") {
            r.max_peer_requests = opt_u32(v);
        }
        engine.set_peer_rules(r).await.map_err(err)?;
    }
    let net_keys = [
        "add_trackers_enabled",
        "add_trackers",
        "add_trackers_from_url_enabled",
        "add_trackers_url",
        "anonymous_mode",
        "enable_embedded_tracker",
        "embedded_tracker_port",
        "embedded_tracker_port_forwarding",
        "announce_to_all_trackers",
        "announce_to_all_tiers",
        "announce_ip",
        "announce_port",
        "max_concurrent_http_announces",
        "stop_tracker_timeout",
        "reannounce_when_address_changed",
        "validate_https_tracker_certificate",
    ];
    if j.any(&net_keys) {
        let mut n = s.net.clone();
        let b = |k: &'static str, cur: bool| j.bool(k).unwrap_or(cur);
        n.add_trackers_enabled = b("add_trackers_enabled", n.add_trackers_enabled);
        if let Some(v) = j.str("add_trackers") {
            n.add_trackers = v;
        }
        n.add_trackers_url_enabled = b("add_trackers_from_url_enabled", n.add_trackers_url_enabled);
        if let Some(v) = j.str("add_trackers_url") {
            n.add_trackers_url = v;
        }
        n.anonymous = b("anonymous_mode", n.anonymous);
        n.tracker_enabled = b("enable_embedded_tracker", n.tracker_enabled);
        if let Some(v) = j.i64("embedded_tracker_port") {
            n.tracker_port = u16::try_from(v).map_err(|_| bad("Invalid port"))?;
        }
        n.tracker_port_forwarding = b(
            "embedded_tracker_port_forwarding",
            n.tracker_port_forwarding,
        );
        n.announce_all_in_tier = b("announce_to_all_trackers", n.announce_all_in_tier);
        n.announce_all_tiers = b("announce_to_all_tiers", n.announce_all_tiers);
        if let Some(v) = j.str("announce_ip") {
            n.announce_ip = v;
        }
        if let Some(v) = j.i64("announce_port") {
            n.announce_port = u16::try_from(v).map_err(|_| bad("Invalid port"))?;
        }
        if let Some(v) = j.i64("max_concurrent_http_announces") {
            n.max_http_announces = u32::try_from(v.max(1)).unwrap_or(1);
        }
        if let Some(v) = j.i64("stop_tracker_timeout") {
            n.stop_tracker_timeout_secs = u32::try_from(v.max(0)).unwrap_or(0);
        }
        n.reannounce_on_address_change = b(
            "reannounce_when_address_changed",
            n.reannounce_on_address_change,
        );
        n.validate_https_trackers = b(
            "validate_https_tracker_certificate",
            n.validate_https_trackers,
        );
        engine.set_net_extras(n).await.map_err(err)?;
    }
    if let Some(list) = j.str("banned_IPs")
        && j.changed("banned_IPs")
    {
        let want: Vec<String> = list
            .split(['\n', ',', ';'])
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect();
        for ip in s.banned.iter().filter(|b| !want.contains(b)) {
            engine.unban_peer(ip).await.map_err(err)?;
        }
        for ip in want.iter().filter(|w| !s.banned.contains(w)) {
            engine.ban_peer(ip).await.map_err(err)?;
        }
    }

    // ---- the Web UI itself (its listener changes after this answer is sent)
    if let Some(change) = web {
        change.save().map_err(|e| bad(format!("{e:#}")))?;
        change.switch_later(std::time::Duration::from_millis(300));
    }
    let left = j.not_understood();
    if !left.is_empty() {
        tracing::info!(
            "Web UI: BoltTorrent has no setting for these, they were left as they are: {}",
            left.join(", ")
        );
    }
    Ok(Reply::ok())
}

/// The Web UI's own settings among the preferences, checked and with their listener ready; None
/// when there is nothing new.
async fn new_web_settings(
    state: &Arc<AppState>,
    j: &Json<'_>,
) -> Result<Option<super::Change>, super::api::ApiError> {
    let web_keys = [
        "web_ui_domain_list",
        "web_ui_address",
        "web_ui_port",
        "web_ui_upnp",
        "web_ui_username",
        "web_ui_password",
        "web_ui_csrf_protection_enabled",
        "web_ui_clickjacking_protection_enabled",
        "web_ui_secure_cookie_enabled",
        "web_ui_max_auth_fail_count",
        "web_ui_ban_duration",
        "web_ui_session_timeout",
        "web_ui_sessions_count_limit",
        "web_ui_host_header_validation_enabled",
        "bypass_local_auth",
        "bypass_auth_subnet_whitelist_enabled",
        "bypass_auth_subnet_whitelist",
        "alternative_webui_enabled",
        "alternative_webui_path",
        "use_https",
        "web_ui_https_cert_path",
        "web_ui_https_key_path",
        "web_ui_use_custom_http_headers_enabled",
        "web_ui_custom_http_headers",
        "web_ui_reverse_proxy_enabled",
        "web_ui_reverse_proxies_list",
        "dyndns_enabled",
        "dyndns_service",
        "dyndns_username",
        "dyndns_password",
        "dyndns_domain",
    ];
    if !j.any(&web_keys) {
        return Ok(None);
    }
    // the slow hash first, on a blocking thread; the settings are read after it
    let new_hash = match j.str("web_ui_password").filter(|p| !p.is_empty()) {
        Some(p) => {
            password::validate_new(&p).map_err(|e| bad(format!("{e:#}")))?;
            Some(password::hash_blocking(p).await.map_err(err)?)
        }
        None => None,
    };
    super::prepare(state, super::Origin::Api, |w| {
        apply_web(j, w).map_err(|e| anyhow::anyhow!(e.1))?;
        if let Some(h) = new_hash {
            w.password_hash = h;
        }
        Ok(())
    })
    .await
    .map(Some)
    .map_err(|e| bad(format!("{e:#}")))
}

fn err(e: anyhow::Error) -> super::api::ApiError {
    bad(bolttorrent_core::status::sanitize(&format!("{e:#}")))
}

fn apply_web(j: &Json, w: &mut WebUiSettings) -> Result<(), super::api::ApiError> {
    let b = |k: &'static str, cur: bool| j.bool(k).unwrap_or(cur);
    let s = |k: &'static str, cur: &str| j.str(k).unwrap_or_else(|| cur.to_owned());
    let u = |k: &'static str, cur: u32| {
        j.i64(k)
            .map_or(cur, |v| u32::try_from(v.max(0)).unwrap_or(cur))
    };
    w.domains = s("web_ui_domain_list", &w.domains);
    w.address = s("web_ui_address", &w.address);
    if let Some(p) = j.i64("web_ui_port") {
        w.port = u16::try_from(p).map_err(|_| bad("Invalid port"))?;
    }
    w.upnp = b("web_ui_upnp", w.upnp);
    w.username = s("web_ui_username", &w.username);
    w.csrf = b("web_ui_csrf_protection_enabled", w.csrf);
    w.clickjacking = b("web_ui_clickjacking_protection_enabled", w.clickjacking);
    w.secure_cookie = b("web_ui_secure_cookie_enabled", w.secure_cookie);
    w.max_auth_fail = u("web_ui_max_auth_fail_count", w.max_auth_fail);
    w.ban_secs = u("web_ui_ban_duration", w.ban_secs);
    w.session_timeout_secs = u("web_ui_session_timeout", w.session_timeout_secs);
    w.max_sessions = u("web_ui_sessions_count_limit", w.max_sessions);
    w.host_validation = b("web_ui_host_header_validation_enabled", w.host_validation);
    w.bypass_local_auth = b("bypass_local_auth", w.bypass_local_auth);
    w.bypass_whitelist_enabled = b(
        "bypass_auth_subnet_whitelist_enabled",
        w.bypass_whitelist_enabled,
    );
    w.bypass_whitelist = s("bypass_auth_subnet_whitelist", &w.bypass_whitelist);
    w.alt_webui_enabled = b("alternative_webui_enabled", w.alt_webui_enabled);
    w.alt_webui_path = s("alternative_webui_path", &w.alt_webui_path);
    w.https = b("use_https", w.https);
    w.cert_path = s("web_ui_https_cert_path", &w.cert_path);
    w.key_path = s("web_ui_https_key_path", &w.key_path);
    w.custom_headers_enabled = b(
        "web_ui_use_custom_http_headers_enabled",
        w.custom_headers_enabled,
    );
    w.custom_headers = s("web_ui_custom_http_headers", &w.custom_headers);
    w.reverse_proxy = b("web_ui_reverse_proxy_enabled", w.reverse_proxy);
    w.trusted_proxies = s("web_ui_reverse_proxies_list", &w.trusted_proxies);
    w.dyndns_enabled = b("dyndns_enabled", w.dyndns_enabled);
    if let Some(v) = j.i64("dyndns_service") {
        w.dyndns_service = if v == 1 {
            DynDnsService::NoIp
        } else {
            DynDnsService::DynDns
        };
    }
    w.dyndns_username = s("dyndns_username", &w.dyndns_username);
    w.dyndns_password = s("dyndns_password", &w.dyndns_password);
    w.dyndns_domain = s("dyndns_domain", &w.dyndns_domain);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_proxy_survives_the_way_to_a_client_and_back() {
        for url in [
            "socks5h://127.0.0.1:9050",
            "socks5://proxy.lan:1080",
            "socks5h://us%3Aer:p%40s%20s%2B%25@proxy.lan:1080",
            "socks5://[::1]:1080",
        ] {
            let p = proxy_of(&Some(url.into())).unwrap();
            let back = proxy_of(&Some(p.url())).unwrap();
            assert_eq!(back, p, "{url}");
            assert_eq!(p.url(), url);
        }
        let p = proxy_of(&Some("socks5h://us%3Aer:p%40s%20s%2B%25@proxy.lan:1080".into())).unwrap();
        assert_eq!((p.user.as_str(), p.pass.as_str()), ("us:er", "p@s s+%"));
        assert!(p.names);
    }

    #[test]
    fn fractions_are_told_as_they_were_typed() {
        for v in [1.1f32, 0.1, 1.25, 2.0, 1.2345] {
            assert_eq!(short(v) as f32, v);
            assert_eq!(short(v).to_string(), v.to_string());
        }
        assert_eq!(short(1.1), 1.1);
    }

    #[test]
    fn schedule_days_round_trip() {
        for n in 0..=9 {
            assert_eq!(scheduler_days(&days_from(n)), n);
        }
    }
}
