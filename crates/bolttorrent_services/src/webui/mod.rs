//! A Web UI and a WebAPI compatible with qBittorrent 5.3.1 (WebAPI v2.16.2), so that
//! qBittorrent clients work against BoltTorrent: alternative web UIs such as VueTorrent, the
//! "qBittorrent" download client of Sonarr, Radarr and Prowlarr, phone apps.
//!
//! Off by default. It is an app service on the regular network: it never binds to Air's
//! adapter unless the user picks that address himself, and with "all addresses" it refuses
//! connections that came in on Air's adapter. Everything it changes goes through the engine's
//! own calls, so Air's checks apply exactly as in the window.
//!
//! * `settings` — what Settings → Access → Web UI keeps (`webui.json` in the data folder).
//! * `password` — PBKDF2-SHA512 hashes as qBittorrent keeps them; the password itself is
//!   never stored.
//! * `auth` — sessions (SID cookie), bans after failed logins, bypass rules, CSRF, Host
//!   header and reverse-proxy checks.
//! * `http` — the listener (HTTP or HTTPS), headers, static files.
//! * `api*` — the WebAPI endpoints; `qb` maps BoltTorrent's data to qBittorrent's fields.
//! * `dyndns` — DynDNS / No-IP updates.

mod api;
mod api_app;
mod api_extra;
mod api_torrents;
pub(crate) mod auth;
mod bencode;
mod dyndns;
mod form;
mod http;
pub(crate) mod password;
mod qb;
mod search;
mod settings;
#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::state::AppState;

pub use search::{
    Engines, SearchCategory, SearchFuture, SearchProvider, SearchRun, WebSearchPlugin,
    WebSearchResult,
};
pub use settings::{AddressChoice, DynDnsService, WebUiSettings, WebUiStatus, WebUiView};

/// The WebAPI version qBittorrent 5.3.1 reports.
pub const WEBAPI_VERSION: &str = "2.16.2";
/// The application version reported to clients: they enable features by it.
pub const QBT_VERSION: &str = "v5.3.1";

/// What `webui.json` holds.
#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Saved {
    settings: WebUiSettings,
    /// Tags created through the WebAPI (qBittorrent keeps a list of tags apart from torrents).
    tags: Vec<String>,
}

/// The Web UI's state inside the app.
pub struct WebUi {
    pub settings: Mutex<WebUiSettings>,
    pub tags: Mutex<Vec<String>>,
    file: PathBuf,
    /// Settings and tags share a file. Serialize taking their snapshots and committing them.
    writer: Mutex<()>,
    pub(crate) auth: auth::Auth,
    pub(crate) status: Mutex<WebUiStatus>,
    /// The running listener: stopping the token ends it and every connection.
    running: Mutex<Option<http::Running>>,
    /// One start, stop or change of the settings at a time.
    turn: Arc<tokio::sync::Mutex<()>>,
    /// What seldom changes for a torrent (file layout, trackers, pieces), by info hash, with
    /// the engine's mark it was read at (`Engine::info_marks`).
    pub(crate) info: Mutex<HashMap<String, (u64, Arc<qb::StaticInfo>)>>,
    /// When each torrent last moved data, by info hash (qBittorrent's `last_activity`).
    pub(crate) activity: Mutex<HashMap<String, u64>>,
    pub(crate) search: Mutex<Arc<dyn SearchProvider>>,
    pub(crate) searches: Mutex<api_extra::SearchJobs>,
    pub(crate) creator: Arc<Mutex<api_extra::CreatorTasks>>,
    /// Air's addresses, looked up at most every few seconds (`air_addresses`).
    air_cache: Mutex<Option<(std::time::Instant, Vec<IpAddr>)>>,
    /// Air's adapter as last listed for `arrived_on_air`.
    air_link: Mutex<Option<AirLinkCache>>,
}

impl WebUi {
    pub fn load(data_dir: &Path) -> Self {
        let file = data_dir.join("webui.json");
        // a damaged one is set aside and the version before it is read
        let saved: Saved = crate::files::load(&file);
        let mut settings = saved.settings.normalized();
        // an older file kept the DynDNS password in plain text: encrypt it and rewrite the file.
        // When DPAPI fails the password stays as it was, in memory and in the file, and the
        // file is not rewritten: it is tried again when the settings are saved next.
        let mut plain_on_disk = !settings.dyndns_password.is_empty();
        if plain_on_disk && let Err(e) = settings.seal_dyndns_password("") {
            tracing::warn!(
                "Web UI: could not encrypt the saved DynDNS password, it stays as it was: {e:#}"
            );
            plain_on_disk = false;
        }
        let web = Self {
            settings: Mutex::new(settings),
            tags: Mutex::new(saved.tags),
            file,
            writer: Mutex::new(()),
            auth: auth::Auth::default(),
            status: Mutex::new(WebUiStatus::default()),
            running: Mutex::new(None),
            turn: Arc::default(),
            info: Mutex::new(HashMap::new()),
            activity: Mutex::new(HashMap::new()),
            search: Mutex::new(Arc::new(search::BoltTorrent)),
            searches: Mutex::new(Default::default()),
            creator: Arc::new(Mutex::new(Default::default())),
            air_cache: Mutex::new(None),
            air_link: Mutex::new(None),
        };
        if plain_on_disk && let Err(e) = web.save() {
            tracing::warn!("Web UI: could not rewrite webui.json: {e:#}");
        }
        web
    }

    fn save(&self) -> anyhow::Result<()> {
        let _writer = self.writer.lock();
        let settings = self.settings.lock().clone();
        self.write(&settings)
    }

    fn write(&self, settings: &WebUiSettings) -> anyhow::Result<()> {
        let saved = Saved {
            settings: settings.clone(),
            tags: self.tags.lock().clone(),
        };
        if let Some(dir) = self.file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut json = serde_json::to_value(&saved)?;
        if let Some(plain) = saved.settings.dyndns_unsealed() {
            // DPAPI could not encrypt an old file's plain password: it is written back as it
            // was rather than lost
            json["settings"]["dyndns_password"] = serde_json::Value::String(plain.to_owned());
        }
        crate::files::save(&self.file, &json)?;
        // The version before is kept beside it. An old one with the DynDNS password in plain text
        // is not: once the password is encrypted, the copy is made again from the new file.
        let backup = self.file.with_extension("json.bak");
        if saved.settings.dyndns_unsealed().is_none()
            && std::fs::read(&backup)
                .ok()
                .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                .is_some_and(|v| {
                    let plain = v["settings"]["dyndns_password"].as_str();
                    plain.is_some_and(|p| !p.is_empty())
                })
        {
            bolttorrent_core::store::save_json(&backup, &json)?;
        }
        Ok(())
    }

    /// Keeps the settings (the password only as its hash) and restarts the listener when it
    /// has to.
    pub(crate) fn store_settings(&self, next: WebUiSettings) -> anyhow::Result<bool> {
        let mut next = next.normalized();
        next.validate()?;
        let _writer = self.writer.lock();
        let (saved, unsealed) = {
            let cur = self.settings.lock();
            (
                cur.dyndns_password_dpapi.clone(),
                cur.dyndns_unsealed().map(str::to_owned),
            )
        };
        match unsealed {
            // no new password, and the old plain one is not encrypted yet: try again, and
            // keep it as it was when DPAPI still fails
            Some(plain) if next.dyndns_password.is_empty() || next.dyndns_password == plain => {
                next.dyndns_password = plain;
                if let Err(e) = next.seal_dyndns_password(&saved) {
                    tracing::warn!(
                        "Web UI: could not encrypt the saved DynDNS password, it stays as it was: {e:#}"
                    );
                }
            }
            _ => next.seal_dyndns_password(&saved)?,
        }
        self.write(&next)?;
        let mut cur = self.settings.lock();
        let restart = cur.listener_changed(&next);
        let bypass_changed = cur.bypass_changed(&next);
        *cur = next;
        drop(cur);
        if bypass_changed {
            // clients let in by the old rules keep nothing
            self.auth.clear_clients();
        }
        Ok(restart)
    }

    pub(crate) fn save_tags(&self) {
        if let Err(e) = self.save() {
            tracing::warn!("Web UI: could not save the tags: {e:#}");
        }
    }

    /// Replaces the search behind `search/*` (by default the Python plugins and Torznab).
    pub fn set_search_provider(&self, provider: Arc<dyn SearchProvider>) {
        *self.search.lock() = provider;
    }

    /// The addresses of Air's adapter: the Web UI never answers there unless the user picked
    /// one of them himself.
    pub(crate) fn air_addresses(&self, state: &AppState) -> Vec<IpAddr> {
        let mut cache = self.air_cache.lock();
        if let Some((at, ips)) = cache.as_ref()
            && at.elapsed() < Duration::from_secs(5)
        {
            return ips.clone();
        }
        let ips = air_addresses_now(state);
        *cache = Some((std::time::Instant::now(), ips.clone()));
        ips
    }

    /// A connection with this local end came in through Air's adapter. Asked for every
    /// connection: the addresses the engine's link has now, every address the adapter has
    /// (IPv4 and every IPv6 one, link-local by its interface; listed again after a second, or
    /// at once when Air's link changed), and the addresses seen in the last few seconds. It
    /// may block on the adapter list: call it off the async threads.
    pub(crate) fn arrived_on_air(&self, state: &AppState, local: std::net::SocketAddr) -> bool {
        let ip = auth::canonical(local.ip());
        let up = match &state.engine.snapshot().link {
            bolttorrent_core::Link::Up { adapter, .. } => Some(adapter.clone()),
            _ => None,
        };
        if let Some(adapter) = &up
            && (adapter.ipv4.map(IpAddr::V4) == Some(ip) || adapter.ipv6.map(IpAddr::V6) == Some(ip))
        {
            return true;
        }
        let air_name = state.engine.air_adapter();
        let key = AirLinkKey {
            interface: air_name.clone(),
            up: up.map(|a| (a.name, a.index, a.ipv4, a.ipv6)),
        };
        let addrs = {
            // one lookup at a time: connections arriving together wait for it and share it
            let mut cache = self.air_link.lock();
            match cache.as_ref() {
                Some(c) if c.fresh(&key, std::time::Instant::now()) => c.addrs.clone(),
                _ => {
                    let addrs = bolttorrent_core::adapter::adapter_addresses(&air_name);
                    *cache = Some(AirLinkCache {
                        at: std::time::Instant::now(),
                        key,
                        addrs: addrs.clone(),
                    });
                    addrs
                }
            }
        };
        if addrs.is_some_and(|a| a.holds(local)) {
            return true;
        }
        // and what was seen in the last few seconds (also where adapters cannot be listed)
        self.air_addresses(state).contains(&ip)
    }
}

/// What Air's link is: a change of it makes the adapter list be read again at once.
#[derive(Clone, PartialEq, Eq, Debug)]
struct AirLinkKey {
    interface: String,
    up: Option<(String, u32, Option<std::net::Ipv4Addr>, Option<std::net::Ipv6Addr>)>,
}

/// Air's adapter as last listed (`arrived_on_air`).
struct AirLinkCache {
    at: std::time::Instant,
    key: AirLinkKey,
    addrs: Option<bolttorrent_core::adapter::AdapterAddresses>,
}

/// How long the adapter list of Air is used before it is read again.
const AIR_LINK_FRESH: Duration = Duration::from_secs(1);

impl AirLinkCache {
    fn fresh(&self, key: &AirLinkKey, now: std::time::Instant) -> bool {
        self.key == *key && now.saturating_duration_since(self.at) < AIR_LINK_FRESH
    }
}

fn air_addresses_now(state: &AppState) -> Vec<IpAddr> {
    let mut ips = Vec::new();
    if let bolttorrent_core::Link::Up { adapter, .. } = &state.engine.snapshot().link {
        ips.extend(adapter.ipv4.map(IpAddr::V4));
        ips.extend(adapter.ipv6.map(IpAddr::V6));
    }
    let air_name = state.engine.air_adapter().trim().to_owned();
    if let Some(all) = bolttorrent_core::adapter::adapter_addresses(&air_name) {
        for ip in all.addresses {
            if !ips.contains(&ip) {
                ips.push(ip);
            }
        }
    }
    if !air_name.is_empty()
        && let Ok(rows) = state.engine.adapters()
    {
        for row in rows {
            if row.name.eq_ignore_ascii_case(&air_name)
                && let Some(ip) = row.ipv4
                && !ips.contains(&IpAddr::V4(ip))
            {
                ips.push(IpAddr::V4(ip));
            }
        }
    }
    ips
}

/// What the listener has to become, with everything that can fail already done: the
/// certificate is read, the address and the port are taken.
enum Ready {
    /// The listener goes on as it is.
    AsIs,
    Off,
    /// It stays where it is, with this certificate (or without HTTPS).
    Here(http::Tls),
    Elsewhere(http::Bound),
    /// The new certificate and key do not work (yet): it goes on with the ones it has.
    OldCertificate(anyhow::Error),
    Failed(anyhow::Error),
}

/// Where new settings come from.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    /// The window saves every box on its own: of a new certificate and its key, the first one
    /// alone never fits the old other one.
    Window,
    /// The WebAPI sends what belongs together in one call.
    Api,
}

async fn get_ready(web: &WebUi, settings: &WebUiSettings) -> Ready {
    if !settings.enabled {
        return Ready::Off;
    }
    let tls = match http::Tls::load(settings) {
        Ok(tls) => tls,
        Err(e) => return Ready::Failed(e),
    };
    if web.running.lock().as_ref().is_some_and(|r| r.is_at(settings)) {
        return Ready::Here(tls);
    }
    match http::bind(settings, tls).await {
        Ok(bound) => Ready::Elsewhere(bound),
        Err(e) => Ready::Failed(e),
    }
}

/// New settings on their way in: checked, with the listener they need ready. Nothing is saved
/// and nothing has changed until `save` and `switch`; dropped, it leaves everything as it was.
pub(crate) struct Change {
    state: Arc<AppState>,
    next: WebUiSettings,
    ready: Ready,
    /// Everybody signs in again (a new address, password or certificate).
    sign_out: bool,
    _turn: tokio::sync::OwnedMutexGuard<()>,
}

/// Lays an edit over the settings and gets what they need ready. Refused when the listener
/// would not work with them, so a mistyped port or certificate sent from afar does not shut the
/// Web UI off for good: it goes on as it was. Only one that does not work now anyway takes any
/// settings, and keeps trying (`upkeep`).
pub(crate) async fn prepare(
    state: &Arc<AppState>,
    from: Origin,
    edit: impl FnOnce(&mut WebUiSettings) -> anyhow::Result<()>,
) -> anyhow::Result<Change> {
    let web = &state.webui;
    let turn = web.turn.clone().lock_owned().await;
    let cur = web.settings.lock().clone();
    let mut next = cur.clone();
    edit(&mut next)?;
    let next = next.normalized();
    next.validate()?;
    let ready = if cur.listener_changed(&next) {
        let same_files = WebUiSettings {
            cert_path: cur.cert_path.clone(),
            key_path: cur.key_path.clone(),
            ..next.clone()
        };
        let running = web.running.lock().is_some();
        match get_ready(web, &next).await {
            Ready::Failed(e)
                if running && from == Origin::Window && !cur.listener_changed(&same_files) =>
            {
                Ready::OldCertificate(e)
            }
            Ready::Failed(e) if running || !cur.enabled => return Err(e),
            ready => ready,
        }
    } else {
        Ready::AsIs
    };
    let same_port_forwarding = WebUiSettings {
        upnp: cur.upnp,
        ..next.clone()
    };
    Ok(Change {
        state: state.clone(),
        sign_out: cur.listener_changed(&same_port_forwarding),
        next,
        ready,
        _turn: turn,
    })
}

impl Change {
    pub(crate) fn save(&self) -> anyhow::Result<()> {
        self.state.webui.store_settings(self.next.clone())?;
        Ok(())
    }

    /// Puts the listener in place. What went wrong is kept in the status for Settings.
    pub(crate) async fn switch(self) {
        let web = &self.state.webui;
        match self.ready {
            Ready::AsIs => return,
            Ready::OldCertificate(e) => {
                web.status.lock().error = Some(format!("{e:#}"));
                return;
            }
            Ready::Here(tls) => {
                if let Some(running) = web.running.lock().as_mut() {
                    running.set_tls(tls);
                    if self.sign_out {
                        web.auth.clear();
                        running.hang_up();
                    }
                }
                web.status.lock().error = None;
            }
            ready => {
                let old = web.running.lock().take();
                if let Some(old) = old {
                    old.stop().await;
                    // a new address, port or password: everybody signs in again
                    web.auth.clear();
                }
                web.status.lock().listening.clear();
                match ready {
                    Ready::Elsewhere(bound) => {
                        let running = http::serve_on(&self.state, bound);
                        let addrs = running.addresses();
                        tracing::info!(
                            "Web UI: listening on {}",
                            addrs
                                .iter()
                                .map(ToString::to_string)
                                .collect::<Vec<_>>()
                                .join(", ")
                        );
                        *web.running.lock() = Some(running);
                        let mut st = web.status.lock();
                        st.listening = addrs;
                        st.error = None;
                    }
                    Ready::Failed(e) => {
                        let text = format!("{e:#}");
                        let mut st = web.status.lock();
                        // told once, not at every new attempt
                        if st.error.as_ref() != Some(&text) {
                            tracing::warn!("Web UI: could not start: {text}");
                        }
                        st.error = Some(text);
                    }
                    _ => web.status.lock().error = None,
                }
            }
        }
        let forward = self.next.upnp && web.running.lock().is_some();
        self.state
            .engine
            .set_app_ports(if forward { vec![self.next.port] } else { Vec::new() });
    }

    /// Switches after `delay`: the WebAPI call that asked for it gets its answer first. A plain
    /// function with a boxed future: the listener's own future type contains the call that asks
    /// for this, so it cannot be awaited there.
    pub(crate) fn switch_later(self, delay: Duration) {
        let rt = self.state.rt.clone();
        let fut: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> =
            Box::pin(async move {
                tokio::time::sleep(delay).await;
                self.switch().await;
            });
        rt.spawn(fut);
    }
}

/// Turns the Web UI on or off to match its settings. Errors are kept in the status for Settings.
pub(crate) async fn sync(state: &Arc<AppState>) {
    let web = &state.webui;
    let turn = web.turn.clone().lock_owned().await;
    let next = web.settings.lock().clone();
    let ready = get_ready(web, &next).await;
    Change {
        state: state.clone(),
        next,
        ready,
        sign_out: false,
        _turn: turn,
    }
    .switch()
    .await;
}

/// How often the Web UI looks after itself (`upkeep`).
const UPKEEP_EVERY: Duration = Duration::from_secs(15);

/// Forgets old sessions; tries again while the Web UI is on but does not listen (Wi-Fi gets its
/// address after BoltTorrent started with Windows, another program gives the port back); takes
/// a renewed certificate.
async fn upkeep(state: &Arc<AppState>) {
    let web = &state.webui;
    let settings = web.settings.lock().clone();
    web.auth.expire(settings.session_timeout_secs);
    if !settings.enabled {
        return;
    }
    if web.running.lock().is_none() {
        sync(state).await;
        return;
    }
    // the settings change right now: the new ones read the files themselves
    let Ok(_turn) = web.turn.try_lock() else {
        return;
    };
    let settings = web.settings.lock().clone();
    let mut running = web.running.lock();
    let Some(running) = running.as_mut() else {
        return;
    };
    if !running.certificate_changed(&settings) {
        return;
    }
    match http::Tls::load(&settings) {
        Ok(tls) => {
            running.set_tls(tls);
            web.status.lock().error = None;
            tracing::info!("Web UI: the certificate was renewed, {}", settings.cert_path);
        }
        // the two files are written one after the other: it is tried again when they change
        Err(e) => {
            web.status.lock().error = Some(format!("{e:#}"));
            tracing::warn!(
                "Web UI: the certificate files changed, but the old certificate stays in use: {e:#}"
            );
        }
    }
}

/// Background work of the Web UI: Dynamic DNS and `upkeep`.
pub(crate) fn start_jobs(state: &Arc<AppState>) {
    state.rt.spawn(dyndns::run(state.clone()));
    let st = state.clone();
    state.rt.spawn(async move {
        loop {
            tokio::time::sleep(UPKEEP_EVERY).await;
            upkeep(&st).await;
        }
    });
}

impl crate::Services {
    /// The Web UI's settings (the password hash left out) and what it is doing.
    pub fn webui(&self) -> WebUiView {
        let web = &self.state.webui;
        let settings = web.settings.lock().clone();
        let status = web.status.lock().clone();
        let addresses = settings::address_choices(&self.state, &web.air_addresses(&self.state));
        WebUiView::new(settings, status, addresses)
    }

    /// Saves the Web UI's settings. `password`: a new password to keep (as its hash only);
    /// None keeps the current one. A new address, port or certificate is tried first: while
    /// the Web UI works, one that would not is refused and it goes on as it was.
    pub async fn set_webui(
        &self,
        mut settings: WebUiSettings,
        password: Option<String>,
    ) -> anyhow::Result<()> {
        let new_hash = match password {
            Some(p) => {
                password::validate_new(&p)?;
                Some(password::hash_blocking(p).await?)
            }
            None => None,
        };
        let state = self.state.clone();
        self.state
            .rt
            .spawn(async move {
                let change = prepare(&state, Origin::Window, |cur| {
                    settings.password_hash = new_hash.unwrap_or_else(|| cur.password_hash.clone());
                    *cur = settings;
                    Ok(())
                })
                .await?;
                change.save()?;
                change.switch().await;
                anyhow::Ok(())
            })
            .await?
    }

    /// Replaces what the Web UI's `search/*` searches with.
    pub fn set_webui_search(&self, provider: Arc<dyn SearchProvider>) {
        self.state.webui.set_search_provider(provider);
    }
}
