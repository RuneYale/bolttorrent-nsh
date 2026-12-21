//! Who may use the Web UI: sessions behind the SID cookie, bans after failed sign-ins, the
//! bypass rules, and the checks qBittorrent 5.3 makes on every request (cross-site requests,
//! the Host header, the client's address behind a reverse proxy).

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use aws_lc_rs::rand::SecureRandom as _;
use parking_lot::Mutex;

use super::settings::WebUiSettings;

/// The session cookie's name for programs (qBittorrent 5's default: some look for it by name).
pub const COOKIE: &str = "SID";

/// The session cookie's name for browsers, with the port in it. A browser sends the cookies of
/// a computer to every port of it: with one name for all, BoltTorrent and a qBittorrent on the
/// next port would sign each other out.
pub fn port_cookie(port: u16) -> String {
    format!("QBT_SID_{port}")
}

/// What a sync endpoint remembers for one client: the response id and the data it sent.
#[derive(Default)]
pub struct Memory {
    pub rid: u64,
    pub data: serde_json::Value,
}

/// Most sync endpoints remembered for one session (or for one address let in without one):
/// the list, and the peers of the torrents looked at last. The longest unused goes first.
const MAX_MEMORIES: usize = 24;

pub struct Session {
    pub last_seen: Instant,
    /// "main" for `sync/maindata`, "peers:<hash>" for `sync/torrentPeers`; when it was last
    /// asked for. Each has a lock of its own: comparing a long list holds up nobody else.
    memory: HashMap<String, (Instant, Arc<Mutex<Memory>>)>,
    /// A client that sent Basic credentials: a digest of what it sent and of the stored hash,
    /// so the next request with the same credentials skips the slow PBKDF2 check.
    basic: Option<[u8; 32]>,
}

impl Session {
    fn new() -> Self {
        Self {
            last_seen: Instant::now(),
            memory: HashMap::new(),
            basic: None,
        }
    }

    fn memory(&mut self, key: String) -> Arc<Mutex<Memory>> {
        if self.memory.len() >= MAX_MEMORIES
            && !self.memory.contains_key(&key)
            && let Some(oldest) = self
                .memory
                .iter()
                .min_by_key(|(_, (used, _))| *used)
                .map(|(k, _)| k.clone())
        {
            self.memory.remove(&oldest);
        }
        let entry = self
            .memory
            .entry(key)
            .or_insert_with(|| (Instant::now(), Arc::default()));
        entry.0 = Instant::now();
        entry.1.clone()
    }
}

/// Who a request belongs to. A signed-in browser has a random session id from its cookie; a
/// client that needs no sign-in (bypass rules) or sends Basic credentials is known by its
/// address. The two never mix: no cookie value reaches an address-keyed entry.
///
/// A client known by its address may also carry a cookie. It lets nobody in: it only tells the
/// clients behind one address apart, so that each gets the changes since its own last answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionKey {
    Sid(String),
    Client(IpAddr, Option<String>),
}

#[derive(Default)]
struct Failures {
    /// Failed checks: only a wrong password counts, never a right one or a cancelled check.
    count: u32,
    /// Checks running now; with `count` they never pass the limit, so attempts sent at once
    /// cannot get more guesses than one by one.
    pending: u32,
    banned_until: Option<Instant>,
    /// The last failure: old entries are dropped first when the list is full.
    last: Option<Instant>,
}

impl Failures {
    fn is_empty(&self) -> bool {
        self.count == 0 && self.pending == 0 && self.banned_until.is_none()
    }
}

/// What `try_begin` decided.
enum Begin {
    Go { tracked: bool },
    Wait,
    Banned,
}

/// One sign-in check under way. Dropped before `finish` (the request was cancelled, the
/// connection closed), it leaves nothing counted.
struct Attempt<'a> {
    auth: &'a Auth,
    key: IpAddr,
    tracked: bool,
    max: u32,
    ban_secs: u32,
    done: bool,
}

impl Attempt<'_> {
    /// The check's result: a success forgets the address's failures, a failure counts and
    /// bans it once the limit is reached. True when it is banned now.
    fn finish(mut self, ok: bool) -> bool {
        self.done = true;
        if !self.tracked {
            return false;
        }
        let key = self.key;
        let mut failures = self.auth.failures.lock();
        let Some(f) = failures.get_mut(&key) else {
            drop(failures);
            self.auth.attempt_done.notify_waiters();
            return false;
        };
        f.pending = f.pending.saturating_sub(1);
        let banned = if ok {
            f.count = 0;
            f.banned_until = None;
            f.last = None;
            false
        } else {
            let now = Instant::now();
            f.count += 1;
            f.last = Some(now);
            if f.count >= self.max && f.banned_until.is_none() {
                f.banned_until = Some(now + Duration::from_secs(u64::from(self.ban_secs.max(1))));
                tracing::warn!(
                    "Web UI: {key} is banned for {} s after {} failed sign-ins",
                    self.ban_secs,
                    f.count
                );
            }
            f.banned_until.is_some_and(|until| now < until)
        };
        if f.is_empty() && f.last.is_none() {
            failures.remove(&key);
        }
        drop(failures);
        self.auth.attempt_done.notify_waiters();
        banned
    }
}

impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        if self.done || !self.tracked {
            return;
        }
        let mut failures = self.auth.failures.lock();
        if let Some(f) = failures.get_mut(&self.key) {
            f.pending = f.pending.saturating_sub(1);
            if f.is_empty() && f.last.is_none() {
                failures.remove(&self.key);
            }
        }
        drop(failures);
        self.auth.attempt_done.notify_waiters();
    }
}

/// How long a sign-in waits for the checks before it from the same address.
const ATTEMPT_WAIT: Duration = Duration::from_secs(30);

/// How long an address-keyed entry lives without requests when the session timeout is 0
/// ("never"): it only holds sync data, so it must not stay forever.
const CLIENT_IDLE: Duration = Duration::from_secs(3600);
/// Most addresses remembered for failed sign-ins; the oldest go first.
const MAX_FAILURE_ENTRIES: usize = 4096;
/// Most PBKDF2 checks at once (each takes a core for a fraction of a second).
const MAX_VERIFY_AT_ONCE: usize = 2;

pub struct Auth {
    sessions: Mutex<HashMap<String, Session>>,
    /// Bypass and Basic-auth clients by address; never looked up by a cookie.
    clients: Mutex<HashMap<IpAddr, Session>>,
    failures: Mutex<HashMap<IpAddr, Failures>>,
    verify_slots: tokio::sync::Semaphore,
    /// A check ended: attempts waiting for the ones before them look again.
    attempt_done: tokio::sync::Notify,
}

impl Default for Auth {
    fn default() -> Self {
        Self {
            sessions: Mutex::default(),
            clients: Mutex::default(),
            failures: Mutex::default(),
            verify_slots: tokio::sync::Semaphore::new(MAX_VERIFY_AT_ONCE),
            attempt_done: tokio::sync::Notify::new(),
        }
    }
}

/// A session id as `new_sid` makes it: 32 letters and digits. Anything else is never looked up.
pub fn is_sid(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// The address failed sign-ins are counted for: an IPv6 client is counted by its /64 (one
/// host usually owns the whole /64 and could change addresses at will inside it).
pub fn ban_key(ip: IpAddr) -> IpAddr {
    match canonical(ip) {
        IpAddr::V6(v6) => IpAddr::V6((u128::from(v6) & (u128::MAX << 64)).into()),
        v4 => v4,
    }
}

fn digest(parts: &[&str]) -> [u8; 32] {
    let mut ctx = aws_lc_rs::digest::Context::new(&aws_lc_rs::digest::SHA256);
    for p in parts {
        ctx.update(&(p.len() as u64).to_le_bytes());
        ctx.update(p.as_bytes());
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(ctx.finish().as_ref());
    out
}

#[derive(Debug, PartialEq, Eq)]
pub enum LoginError {
    /// Wrong name or password.
    Wrong,
    /// Too many failures from this address.
    Banned,
}

fn new_sid() -> String {
    const ALNUM: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut bytes = [0u8; 32];
    aws_lc_rs::rand::SystemRandom::new()
        .fill(&mut bytes)
        .expect("the system random generator works");
    bytes
        .iter()
        .map(|b| ALNUM[usize::from(*b) % ALNUM.len()] as char)
        .collect()
}

/// 32 random letters and digits.
pub fn random_token() -> String {
    new_sid()
}

fn expired(last: Instant, timeout_secs: u32) -> bool {
    timeout_secs > 0 && last.elapsed() > Duration::from_secs(u64::from(timeout_secs))
}

/// An address-keyed entry is dropped after the session timeout, or after `CLIENT_IDLE` when
/// the timeout is 0.
fn client_expired(last: Instant, timeout_secs: u32) -> bool {
    if timeout_secs == 0 {
        last.elapsed() > CLIENT_IDLE
    } else {
        expired(last, timeout_secs)
    }
}

impl Auth {
    pub fn is_banned(&self, ip: IpAddr) -> bool {
        let key = ban_key(ip);
        let mut failures = self.failures.lock();
        let Some(f) = failures.get_mut(&key) else {
            return false;
        };
        match f.banned_until {
            Some(until) if Instant::now() < until => true,
            Some(_) => {
                failures.remove(&key);
                false
            }
            None => false,
        }
    }

    /// Takes a place for one check under the lock: refused when banned, told to wait when the
    /// failures so far plus the checks running would reach the limit.
    fn try_begin(&self, key: IpAddr, settings: &WebUiSettings) -> Begin {
        let now = Instant::now();
        let mut failures = self.failures.lock();
        if failures.len() >= MAX_FAILURE_ENTRIES && !failures.contains_key(&key) {
            // forget bans that ended and attempts long past, then the oldest entries; an
            // entry with a check running stays (there are never more than connections)
            failures.retain(|_, f| {
                f.pending > 0
                    || match f.banned_until {
                        Some(until) => now < until,
                        None => f.last.is_some_and(|l| {
                            now.duration_since(l)
                                < Duration::from_secs(u64::from(settings.ban_secs.max(60)))
                        }),
                    }
            });
            while failures.len() >= MAX_FAILURE_ENTRIES {
                let Some(oldest) = failures
                    .iter()
                    .filter(|(_, f)| f.pending == 0 && f.banned_until.is_none())
                    .min_by_key(|(_, f)| f.last)
                    .or_else(|| {
                        failures
                            .iter()
                            .filter(|(_, f)| f.pending == 0)
                            .min_by_key(|(_, f)| f.banned_until)
                    })
                    .map(|(k, _)| *k)
                else {
                    break;
                };
                failures.remove(&oldest);
            }
        }
        if settings.max_auth_fail == 0 {
            // nothing is counted; a ban from before still holds until it ends
            return match failures.get(&key).and_then(|f| f.banned_until) {
                Some(until) if now < until => Begin::Banned,
                _ => Begin::Go { tracked: false },
            };
        }
        let f = failures.entry(key).or_default();
        match f.banned_until {
            Some(until) if now < until => return Begin::Banned,
            Some(_) => {
                f.banned_until = None;
                f.count = 0;
            }
            None => {}
        }
        if f.count >= settings.max_auth_fail {
            // the limit was lowered below the failures already counted
            f.banned_until = Some(now + Duration::from_secs(u64::from(settings.ban_secs.max(1))));
            return Begin::Banned;
        }
        if f.count + f.pending >= settings.max_auth_fail {
            return Begin::Wait;
        }
        f.pending += 1;
        Begin::Go { tracked: true }
    }

    /// Starts one sign-in check. Nothing is counted yet: only a failed check counts, so a
    /// right password never does, even sent many times at once. Checks from one address that
    /// could reach the limit together wait for the ones before them.
    async fn begin_attempt(
        &self,
        ip: IpAddr,
        settings: &WebUiSettings,
    ) -> Result<Attempt<'_>, LoginError> {
        let key = ban_key(ip);
        let deadline = tokio::time::Instant::now() + ATTEMPT_WAIT;
        loop {
            // listen before looking, so an end between the two is not missed
            let notified = self.attempt_done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.try_begin(key, settings) {
                Begin::Go { tracked } => {
                    return Ok(Attempt {
                        auth: self,
                        key,
                        tracked,
                        max: settings.max_auth_fail,
                        ban_secs: settings.ban_secs,
                        done: false,
                    });
                }
                Begin::Banned => return Err(LoginError::Banned),
                Begin::Wait => {}
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                // nothing was checked and nothing is counted
                return Err(LoginError::Wrong);
            }
        }
    }

    /// Checks the name and password; never says which of them was wrong. The slow PBKDF2
    /// check runs on a blocking thread, at most `MAX_VERIFY_AT_ONCE` at a time.
    pub async fn check_credentials(
        &self,
        ip: IpAddr,
        settings: &WebUiSettings,
        username: &str,
        password: &str,
    ) -> Result<(), LoginError> {
        let attempt = self.begin_attempt(ip, settings).await?;
        let pass_ok = {
            let _slot = self.verify_slots.acquire().await;
            let (pass, stored) = (password.to_owned(), settings.password_hash.clone());
            // the hash runs even for a wrong name, so timing does not tell names apart
            tokio::task::spawn_blocking(move || super::password::verify(&pass, &stored))
                .await
                .unwrap_or(false)
        };
        let ok = pass_ok && username == settings.username;
        if attempt.finish(ok) {
            Err(LoginError::Banned)
        } else if ok {
            Ok(())
        } else {
            Err(LoginError::Wrong)
        }
    }

    /// Signs in and returns the new session id.
    pub async fn login(
        &self,
        ip: IpAddr,
        settings: &WebUiSettings,
        username: &str,
        password: &str,
    ) -> Result<String, LoginError> {
        self.check_credentials(ip, settings, username, password)
            .await?;
        let sid = new_sid();
        let mut sessions = self.sessions.lock();
        sessions.retain(|_, s| !expired(s.last_seen, settings.session_timeout_secs));
        let limit = settings.max_sessions as usize;
        while limit > 0 && sessions.len() >= limit {
            // the least recently used session makes room (qBittorrent 5.3)
            let Some(oldest) = sessions
                .iter()
                .min_by_key(|(_, s)| s.last_seen)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            sessions.remove(&oldest);
        }
        sessions.insert(sid.clone(), Session::new());
        tracing::info!("Web UI: {ip} signed in");
        Ok(sid)
    }

    /// True for a live session; it counts as used now. Only a value shaped like a session id
    /// is looked up.
    pub fn touch(&self, sid: &str, timeout_secs: u32) -> bool {
        if !is_sid(sid) {
            return false;
        }
        let mut sessions = self.sessions.lock();
        match sessions.get_mut(sid) {
            Some(s) if !expired(s.last_seen, timeout_secs) => {
                s.last_seen = Instant::now();
                true
            }
            Some(_) => {
                sessions.remove(sid);
                false
            }
            None => false,
        }
    }

    /// The entry of a client that needs no sign-in (bypass rules): keyed by its address, so
    /// sync data still works for it. `tab`: the cookie that tells it from others there.
    pub fn touch_bypass(&self, ip: IpAddr, tab: Option<String>, timeout_secs: u32) -> SessionKey {
        let mut clients = self.clients.lock();
        if clients
            .get(&ip)
            .is_some_and(|s| client_expired(s.last_seen, timeout_secs))
        {
            clients.remove(&ip);
        }
        clients
            .entry(ip)
            .and_modify(|s| s.last_seen = Instant::now())
            .or_insert_with(Session::new);
        SessionKey::Client(ip, tab)
    }

    /// Basic credentials: checked with PBKDF2 once, then remembered for this address (as a
    /// digest) until the entry expires, the password changes or other credentials come.
    pub async fn basic(
        &self,
        ip: IpAddr,
        tab: Option<String>,
        settings: &WebUiSettings,
        username: &str,
        password: &str,
    ) -> Result<SessionKey, LoginError> {
        let seen = digest(&[username, password, &settings.username, &settings.password_hash]);
        {
            let mut clients = self.clients.lock();
            if let Some(s) = clients.get_mut(&ip)
                && !client_expired(s.last_seen, settings.session_timeout_secs)
                && s.basic.is_some_and(|d| {
                    aws_lc_rs::constant_time::verify_slices_are_equal(&d, &seen).is_ok()
                })
            {
                s.last_seen = Instant::now();
                return Ok(SessionKey::Client(ip, tab));
            }
        }
        self.check_credentials(ip, settings, username, password)
            .await?;
        let mut clients = self.clients.lock();
        let s = clients.entry(ip).or_insert_with(Session::new);
        s.last_seen = Instant::now();
        s.basic = Some(seen);
        Ok(SessionKey::Client(ip, tab))
    }

    pub fn logout(&self, sid: &str) {
        self.sessions.lock().remove(sid);
    }

    /// Everybody signs in again (new password, restart).
    pub fn clear(&self) {
        self.sessions.lock().clear();
        self.clients.lock().clear();
    }

    /// The bypass rules changed: clients let in by the old ones lose their entries.
    pub fn clear_clients(&self) {
        self.clients.lock().clear();
    }

    pub fn expire(&self, timeout_secs: u32) {
        self.sessions
            .lock()
            .retain(|_, s| !expired(s.last_seen, timeout_secs));
        self.clients
            .lock()
            .retain(|_, s| !client_expired(s.last_seen, timeout_secs));
    }

    #[cfg(test)]
    pub fn session_count(&self) -> usize {
        self.sessions.lock().len()
    }

    /// A client's memory for `key`; an empty one that nobody keeps when it has no session.
    pub fn memory(&self, who: Option<&SessionKey>, key: &str) -> Arc<Mutex<Memory>> {
        match who {
            Some(SessionKey::Sid(sid)) => self
                .sessions
                .lock()
                .get_mut(sid)
                .map(|s| s.memory(key.to_owned())),
            Some(SessionKey::Client(ip, tab)) => {
                let key = match tab {
                    Some(tab) => format!("{tab} {key}"),
                    None => key.to_owned(),
                };
                self.clients.lock().get_mut(ip).map(|s| s.memory(key))
            }
            None => None,
        }
        .unwrap_or_default()
    }
}

// ---- subnets and lists ----------------------------------------------------------------------

/// Items of a list separated by commas, semicolons or new lines.
pub fn split_list(text: &str) -> impl Iterator<Item = &str> {
    text.split([',', ';', '\n', '\r'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// An address with a prefix length (a single address is a /32 or /128).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Subnet {
    addr: IpAddr,
    prefix: u8,
}

impl Subnet {
    pub fn parse(text: &str) -> Option<Self> {
        let (addr, prefix) = match text.trim().split_once('/') {
            Some((a, p)) => (
                a.trim().parse::<IpAddr>().ok()?,
                Some(p.trim().parse().ok()?),
            ),
            None => (text.trim().parse::<IpAddr>().ok()?, None),
        };
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = prefix.unwrap_or(max);
        (prefix <= max).then_some(Self { addr, prefix })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = canonical(ip);
        match (self.addr, ip) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = if self.prefix == 0 {
                    0
                } else {
                    u32::MAX << (32 - u32::from(self.prefix))
                };
                u32::from(net) & mask == u32::from(ip) & mask
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = if self.prefix == 0 {
                    0
                } else {
                    u128::MAX << (128 - u32::from(self.prefix))
                };
                u128::from(net) & mask == u128::from(ip) & mask
            }
            _ => false,
        }
    }
}

/// An IPv4 address mapped into IPv6 (`::ffff:1.2.3.4`, from a dual-stack socket) as IPv4.
pub fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

pub fn in_list(list: &str, ip: IpAddr) -> bool {
    split_list(list)
        .filter_map(Subnet::parse)
        .any(|s| s.contains(ip))
}

/// The client's address. Behind a trusted reverse proxy it comes from `X-Forwarded-For`
/// (the right-most entry that is not a trusted proxy itself); from anyone else that header is
/// ignored, so a client can never pick its own address (qBittorrent 5.3's fix).
pub fn client_ip(peer: IpAddr, forwarded_for: Option<&str>, settings: &WebUiSettings) -> IpAddr {
    let peer = canonical(peer);
    if !settings.reverse_proxy || !in_list(&settings.trusted_proxies, peer) {
        return peer;
    }
    let Some(header) = forwarded_for else {
        return peer;
    };
    // Walk from the right (the hop the trusted proxy added) past the trusted proxies; the
    // first other hop is the client. Everything left of it was written by the client itself
    // and is never read. A hop that is not an address ends the walk at the last known one.
    let mut client = peer;
    for hop in header.split(',').map(str::trim).rev() {
        if hop.is_empty() {
            continue;
        }
        let Some(ip) = hop
            .parse::<IpAddr>()
            .ok()
            .or_else(|| hop.parse::<std::net::SocketAddr>().ok().map(|a| a.ip()))
            .map(canonical)
        else {
            return client;
        };
        client = ip;
        if !in_list(&settings.trusted_proxies, ip) {
            return ip;
        }
    }
    client
}

/// The sign-in is skipped for this client.
pub fn bypassed(ip: IpAddr, settings: &WebUiSettings) -> bool {
    let ip = canonical(ip);
    (settings.bypass_local_auth && ip.is_loopback())
        || (settings.bypass_whitelist_enabled && in_list(&settings.bypass_whitelist, ip))
}

// ---- cross-site requests and the Host header --------------------------------------------------

/// (host, port) of a `Host` header; the port only when it is written.
fn split_host(value: &str) -> Option<(String, Option<u16>)> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let (host, port) = if let Some(rest) = value.strip_prefix('[') {
        let (h, tail) = rest.split_once(']')?;
        let port = match tail {
            "" => None,
            t => Some(t.strip_prefix(':')?.parse().ok()?),
        };
        (h.to_owned(), port)
    } else {
        match value.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => (h.to_owned(), Some(p.parse().ok()?)),
            Some(_) | None => (value.to_owned(), None),
        }
    };
    Some((host.to_ascii_lowercase(), port))
}

/// An `Origin` or `Referer` URL names one of the `targets` (host, port as written). The ports
/// are compared as they are written, as in qBittorrent: a reverse proxy that ends HTTPS passes
/// `Host: name` on over plain HTTP while the browser says `https://name`, and neither has one.
fn names_one_of(value: &str, targets: &[(String, Option<u16>)]) -> bool {
    let Ok(url) = url::Url::parse(value.trim()) else {
        return false;
    };
    let host = match url.host() {
        Some(url::Host::Domain(d)) => d.to_ascii_lowercase(),
        Some(url::Host::Ipv4(ip)) => ip.to_string(),
        Some(url::Host::Ipv6(ip)) => ip.to_string(),
        None => return false,
    };
    targets.iter().any(|(target, port)| {
        *target == host
            && match (url.port(), port) {
                (None, None) => true,
                (Some(a), Some(b)) => a == *b,
                // "https://name" and "name:443" are one place
                (None, Some(b)) => url.port_or_known_default() == Some(*b),
                (Some(_), None) => false,
            }
    })
}

/// qBittorrent's CSRF protection: a browser request from another site is refused. `Origin`
/// and `Referer`, when sent, must name the same host and port as `Host` (or, behind a trusted
/// reverse proxy, as `X-Forwarded-Host`: `hosts` has all that count); `Sec-Fetch-Site`
/// (5.3) must not say the request came from another site. A client that sends none of them
/// (a program, not a page) passes.
pub fn same_origin(
    hosts: &[&str],
    origin: Option<&str>,
    referer: Option<&str>,
    fetch_site: Option<&str>,
) -> bool {
    if let Some(site) = fetch_site
        && matches!(site.trim(), "cross-site" | "same-site")
    {
        return false;
    }
    let targets: Vec<_> = hosts.iter().filter_map(|h| split_host(h)).collect();
    for value in [origin, referer].into_iter().flatten() {
        if value.trim().is_empty() || value.trim() == "null" {
            if origin.is_some_and(|o| o.trim() == "null") {
                return false;
            }
            continue;
        }
        if !names_one_of(value, &targets) {
            return false;
        }
    }
    true
}

/// A domain pattern with `*` and `?`, matched against the whole name (5.3 anchors it: a
/// pattern never matches a longer name that merely contains it).
pub fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.trim().to_ascii_lowercase().chars().collect();
    let t: Vec<char> = text.to_ascii_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// The Host header names this server: the address the connection came in on, a loopback
/// name, or one of the server domains.
pub fn host_valid(host: Option<&str>, local: IpAddr, domains: &str) -> bool {
    let Some((name, _)) = host.and_then(split_host) else {
        return false;
    };
    if let Ok(ip) = name.parse::<IpAddr>() {
        let ip = canonical(ip);
        if ip == canonical(local) || ip.is_loopback() {
            return true;
        }
    }
    if name == "localhost" {
        return true;
    }
    split_list(domains).any(|d| wildcard_match(d, &name))
}

/// Names a local network gives its own hosts (mDNS, home routers, RFC 8375, Docker's
/// `host.docker.internal`): no public site can have them, so DNS rebinding cannot use them.
const LAN_SUFFIXES: [&str; 4] = [".local", ".lan", ".home.arpa", ".internal"];

/// This computer's own names, lower case: its host name, its full DNS name, its NetBIOS name
/// and `<host name>.local`.
pub fn own_host_names() -> &'static [String] {
    static NAMES: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(|| {
        let mut names: Vec<String> = Vec::new();
        let mut add = |n: &str| {
            let n = n.trim().trim_end_matches('.').to_ascii_lowercase();
            if !n.is_empty() && !names.contains(&n) {
                names.push(n);
            }
        };
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::SystemInformation::{
                ComputerNameDnsFullyQualified, ComputerNameDnsHostname, ComputerNameNetBIOS,
                GetComputerNameExW,
            };
            for format in [
                ComputerNameDnsHostname,
                ComputerNameDnsFullyQualified,
                ComputerNameNetBIOS,
            ] {
                let mut buf = [0u16; 256];
                let mut len = buf.len() as u32;
                // SAFETY: the buffer and its length in characters are what the call writes to.
                if unsafe { GetComputerNameExW(format, buf.as_mut_ptr(), &mut len) } != 0 {
                    let len = (len as usize).min(buf.len());
                    add(&String::from_utf16_lossy(&buf[..len]));
                }
            }
        }
        for var in ["COMPUTERNAME", "HOSTNAME"] {
            if let Ok(v) = std::env::var(var) {
                add(&v);
            }
        }
        let hosts: Vec<String> = names.iter().filter(|n| !n.contains('.')).cloned().collect();
        for h in hosts {
            let local = format!("{h}.local");
            if !names.contains(&local) {
                names.push(local);
            }
        }
        names
    });
    &NAMES
}

/// Whether a client the bypass rules let in without a password may use them with this Host
/// header. A page on another site whose name was pointed at this computer (DNS rebinding)
/// must not, so the Host must name this computer or the local network:
///
/// * the localhost bypass (a loopback client): an IP address, `localhost`, this computer's
///   own names, or a server domain written out in full;
/// * a whitelisted subnet: also any single-label name (`nas`, a Docker service name) and
///   names under `.local`, `.lan`, `.home.arpa` and `.internal` (`host.docker.internal`).
///
/// A wildcard domain (the default `*` included) never counts here; other dotted names are
/// refused. Signed-in clients are checked as qBittorrent does (`host_valid`).
pub fn bypass_allows(ip: IpAddr, host: Option<&str>, settings: &WebUiSettings) -> bool {
    let ip = canonical(ip);
    let Some((name, _)) = host.and_then(split_host) else {
        return false;
    };
    let name = name.trim_end_matches('.');
    if name.is_empty() {
        return false;
    }
    let this_computer = name.parse::<IpAddr>().is_ok()
        || name == "localhost"
        || own_host_names().iter().any(|n| n == name)
        || split_list(&settings.domains)
            .filter(|d| !d.contains(['*', '?']))
            .any(|d| d.trim_end_matches('.').eq_ignore_ascii_case(name));
    if settings.bypass_local_auth && ip.is_loopback() && this_computer {
        return true;
    }
    let local_network = this_computer
        || !name.contains('.')
        || LAN_SUFFIXES
            .iter()
            .any(|s| name.len() > s.len() && name.ends_with(s));
    settings.bypass_whitelist_enabled && in_list(&settings.bypass_whitelist, ip) && local_network
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bypass_needs_a_host_naming_this_computer() {
        let local = WebUiSettings {
            bypass_local_auth: true,
            domains: "*".into(),
            ..Default::default()
        };
        let lo = ip("127.0.0.1");
        let ok = |host: &str, s: &WebUiSettings, from: IpAddr| bypass_allows(from, Some(host), s);
        assert!(ok("127.0.0.1:8080", &local, lo));
        assert!(ok("[::1]:8080", &local, ip("::1")));
        assert!(ok("localhost:8080", &local, lo));
        assert!(ok("192.168.1.10", &local, lo));
        // this computer's own names
        for name in own_host_names() {
            assert!(ok(&format!("{name}:8080"), &local, lo), "{name}");
            assert!(ok(&name.to_ascii_uppercase(), &local, lo), "{name}");
        }
        // the default "*" and other wildcards never let a rebinding name in
        assert!(!ok("evil.example:8080", &local, lo));
        let wild = WebUiSettings {
            domains: "*.example.org".into(),
            ..local.clone()
        };
        assert!(!ok("a.example.org", &wild, lo));
        assert!(!bypass_allows(lo, None, &local));
        // the localhost bypass stays strict: no LAN names
        assert!(!ok("nas", &local, lo) || own_host_names().iter().any(|n| n == "nas"));
        assert!(!ok("printer.lan", &local, lo));
        // a domain written out in full does
        let listed = WebUiSettings {
            domains: "x;seed.example.org".into(),
            ..local.clone()
        };
        assert!(ok("Seed.Example.org:8080", &listed, lo));
        // not a loopback client: the localhost bypass does not apply at all
        assert!(!ok("127.0.0.1", &local, ip("192.168.1.20")));
    }

    #[test]
    fn a_whitelisted_subnet_accepts_local_network_names() {
        let s = WebUiSettings {
            bypass_whitelist_enabled: true,
            bypass_whitelist: "192.168.1.0/24".into(),
            domains: "*".into(),
            ..Default::default()
        };
        let lan = ip("192.168.1.20");
        let ok = |host: &str| bypass_allows(lan, Some(host), &s);
        for good in [
            "192.168.1.10:8080",
            "[fd00::1]:8080",
            "nas:8080",
            "qbittorrent",
            "nas.local",
            "pc.lan:8080",
            "pc.home.arpa",
            "host.docker.internal:8080",
            "bolttorrent.internal.",
            "localhost",
        ] {
            assert!(ok(good), "{good}");
        }
        for bad in [
            "evil.example",
            "evil.example:8080",
            ".local",
            "nas.local.evil.com",
            "internal.example.org",
        ] {
            assert!(!ok(bad), "{bad}");
        }
        assert!(!bypass_allows(lan, None, &s));
        // a listed domain written out in full
        let listed = WebUiSettings {
            domains: "seed.example.org".into(),
            ..s.clone()
        };
        assert!(bypass_allows(lan, Some("seed.example.org"), &listed));
        // outside the subnet: no bypass whatever the name
        assert!(!bypass_allows(ip("203.0.113.5"), Some("nas"), &s));
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn subnets() {
        let s = Subnet::parse("192.168.1.0/24").unwrap();
        assert!(s.contains(ip("192.168.1.77")));
        assert!(!s.contains(ip("192.168.2.1")));
        assert!(s.contains(ip("::ffff:192.168.1.9")));
        assert!(Subnet::parse("10.0.0.1").unwrap().contains(ip("10.0.0.1")));
        assert!(!Subnet::parse("10.0.0.1").unwrap().contains(ip("10.0.0.2")));
        assert!(Subnet::parse("fd00::/8").unwrap().contains(ip("fd12::1")));
        assert!(Subnet::parse("0.0.0.0/0").unwrap().contains(ip("8.8.8.8")));
        assert!(Subnet::parse("10.0.0.0/33").is_none());
        assert!(Subnet::parse("nonsense").is_none());
    }

    #[test]
    fn forwarded_for_only_from_trusted_proxies() {
        let mut s = WebUiSettings {
            reverse_proxy: true,
            trusted_proxies: "10.0.0.5".into(),
            ..Default::default()
        };
        // from the proxy: the right-most address that is not the proxy
        assert_eq!(
            client_ip(ip("10.0.0.5"), Some("1.1.1.1, 203.0.113.9"), &s),
            ip("203.0.113.9")
        );
        assert_eq!(
            client_ip(ip("10.0.0.5"), Some("203.0.113.9, 10.0.0.5"), &s),
            ip("203.0.113.9")
        );
        // a hop that is not an address: nothing left of it is believed
        assert_eq!(
            client_ip(ip("10.0.0.5"), Some("127.0.0.1, unknown"), &s),
            ip("10.0.0.5")
        );
        // several header lines joined in order: still the right-most hop
        assert_eq!(
            client_ip(ip("10.0.0.5"), Some("127.0.0.1,203.0.113.9"), &s),
            ip("203.0.113.9")
        );
        // from anyone else the header is ignored
        assert_eq!(
            client_ip(ip("198.51.100.1"), Some("127.0.0.1"), &s),
            ip("198.51.100.1")
        );
        s.reverse_proxy = false;
        assert_eq!(
            client_ip(ip("10.0.0.5"), Some("127.0.0.1"), &s),
            ip("10.0.0.5")
        );
    }

    #[test]
    fn cross_site_requests() {
        let h = &["localhost:8080"][..];
        assert!(same_origin(h, None, None, None));
        assert!(same_origin(
            h,
            Some("http://localhost:8080"),
            Some("http://localhost:8080/index.html"),
            Some("same-origin")
        ));
        assert!(!same_origin(h, Some("http://evil.example"), None, None));
        assert!(!same_origin(h, None, Some("http://localhost:8081/"), None));
        assert!(!same_origin(h, None, None, Some("cross-site")));
        assert!(!same_origin(h, Some("null"), None, None));
        assert!(!same_origin(&[], Some("http://localhost:8080"), None, None));
        // ports as they are written: HTTPS here, or ended by a proxy that passes plain HTTP on
        let qb = &["qb.example.com"][..];
        assert!(same_origin(qb, Some("https://qb.example.com"), Some("https://qb.example.com/"), None));
        assert!(same_origin(qb, Some("http://qb.example.com"), None, None));
        assert!(same_origin(&["qb.example.com:443"], Some("https://qb.example.com"), None, None));
        assert!(!same_origin(qb, Some("https://evil.example.com"), None, None));
        assert!(!same_origin(qb, Some("https://qb.example.com:8443"), None, None));
        assert!(!same_origin(&["qb.example.com:80"], Some("https://qb.example.com"), None, None));
        // the name a trusted proxy says the browser asked for
        let proxied = &["127.0.0.1:8080", "qb.example.com"][..];
        assert!(same_origin(proxied, Some("https://qb.example.com"), None, None));
        assert!(!same_origin(proxied, Some("https://evil.example"), None, None));
    }

    #[test]
    fn host_header() {
        let local = ip("192.168.1.10");
        assert!(host_valid(Some("192.168.1.10:8080"), local, ""));
        assert!(host_valid(Some("localhost:8080"), local, ""));
        assert!(host_valid(Some("[::1]:8080"), local, ""));
        assert!(!host_valid(Some("evil.example:8080"), local, ""));
        assert!(host_valid(Some("evil.example:8080"), local, "*"));
        assert!(host_valid(
            Some("seed.example.org"),
            local,
            "*.example.org;other"
        ));
        // anchored: a pattern never matches a longer name that contains it
        assert!(!host_valid(
            Some("seed.example.org.evil.com"),
            local,
            "*.example.org"
        ));
        assert!(!host_valid(Some("myexample.org"), local, "example.org"));
        assert!(!host_valid(None, local, "*"));
    }

    #[tokio::test]
    async fn bans_after_failures_and_sessions_expire() {
        let auth = Auth::default();
        let settings = WebUiSettings {
            password_hash: super::super::password::hash("rightpass"),
            max_auth_fail: 2,
            ban_secs: 60,
            max_sessions: 2,
            ..Default::default()
        };
        let a = ip("203.0.113.1");
        assert_eq!(
            auth.login(a, &settings, "admin", "wrong").await,
            Err(LoginError::Wrong)
        );
        assert_eq!(
            auth.login(a, &settings, "admin", "wrong").await,
            Err(LoginError::Banned)
        );
        // banned: even the right password is refused
        assert_eq!(
            auth.login(a, &settings, "admin", "rightpass").await,
            Err(LoginError::Banned)
        );
        let b = ip("203.0.113.2");
        let s1 = auth.login(b, &settings, "admin", "rightpass").await.unwrap();
        let s2 = auth.login(b, &settings, "admin", "rightpass").await.unwrap();
        assert!(auth.touch(&s1, 3600) && auth.touch(&s2, 3600));
        // the limit pushes out the least recently used one
        let s3 = auth.login(b, &settings, "admin", "rightpass").await.unwrap();
        assert!(!auth.touch(&s1, 3600));
        assert!(auth.touch(&s3, 3600));
        assert_eq!(auth.session_count(), 2);
        auth.logout(&s3);
        assert_eq!(auth.session_count(), 1);
        assert!(!auth.touch(&s3, 3600));
        assert_eq!(new_sid().len(), 32);
        assert!(is_sid(&new_sid()));
    }

    #[test]
    fn bypass_entries_are_never_reached_by_a_cookie() {
        let auth = Auth::default();
        let local = ip("127.0.0.1");
        assert_eq!(
            auth.touch_bypass(local, None, 3600),
            SessionKey::Client(local, None)
        );
        for forged in ["bypass:127.0.0.1", "127.0.0.1", "bypass:::1", ""] {
            assert!(!auth.touch(forged, 3600), "{forged}");
        }
        // nor does the cookie that only tells two bypassed clients apart sign anybody in
        let tab = new_sid();
        auth.touch_bypass(local, Some(tab.clone()), 3600);
        assert!(!auth.touch(&tab, 3600));
        // a lost bypass entry does not live forever with "no timeout"
        assert!(!client_expired(Instant::now(), 0));
        auth.clear_clients();
        assert!(auth.clients.lock().is_empty());
    }

    #[test]
    fn clients_behind_one_address_have_memories_of_their_own() {
        let auth = Auth::default();
        let home = ip("192.168.1.2");
        let one = auth.touch_bypass(home, Some("a".repeat(32)), 3600);
        let two = auth.touch_bypass(home, Some("b".repeat(32)), 3600);
        let none = auth.touch_bypass(home, None, 3600);
        for (who, rid) in [(&one, 1), (&two, 2), (&none, 3)] {
            auth.memory(Some(who), "main").lock().rid = rid;
        }
        for (who, rid) in [(&one, 1), (&two, 2), (&none, 3)] {
            assert_eq!(auth.memory(Some(who), "main").lock().rid, rid);
        }
        // a client that comes with a new cookie every time keeps no more than the limit
        for i in 0..100 {
            let who = auth.touch_bypass(home, Some(format!("{i:032}")), 3600);
            auth.memory(Some(&who), "main").lock().rid = 9;
        }
        assert_eq!(auth.clients.lock()[&home].memory.len(), MAX_MEMORIES);
        assert_eq!(auth.memory(Some(&one), "main").lock().rid, 0, "the oldest went");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn attempts_at_once_cannot_pass_the_limit() {
        let auth = std::sync::Arc::new(Auth::default());
        let settings = WebUiSettings {
            password_hash: super::super::password::hash("rightpass"),
            max_auth_fail: 3,
            ban_secs: 60,
            ..Default::default()
        };
        let mut tasks = Vec::new();
        for i in 0..12u16 {
            let (auth, settings) = (auth.clone(), settings.clone());
            // one IPv6 host trying many addresses of its own /64
            let addr = ip(&format!("2001:db8:1:2::{:x}", i + 1));
            tasks.push(tokio::spawn(async move {
                auth.check_credentials(addr, &settings, "admin", "wrong").await
            }));
        }
        let mut wrong = 0;
        for t in tasks {
            if t.await.unwrap() == Err(LoginError::Wrong) {
                wrong += 1;
            }
        }
        // only max_auth_fail - 1 answers say "wrong"; every other one is refused unchecked
        assert!(wrong <= 2, "{wrong} attempts were checked");
        assert!(auth.is_banned(ip("2001:db8:1:2::ffff")));
        assert!(!auth.is_banned(ip("2001:db8:1:3::1")));
        assert_eq!(ban_key(ip("::ffff:10.0.0.1")), ip("10.0.0.1"));
    }

    #[test]
    fn the_failure_list_stays_bounded() {
        let auth = Auth::default();
        let settings = WebUiSettings {
            max_auth_fail: 5,
            ..Default::default()
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        for i in 0..(MAX_FAILURE_ENTRIES as u32 + 500) {
            let addr = IpAddr::V4(std::net::Ipv4Addr::from(0x0a00_0000 + i));
            let attempt = rt.block_on(auth.begin_attempt(addr, &settings)).unwrap();
            assert!(!attempt.finish(false));
        }
        assert!(auth.failures.lock().len() <= MAX_FAILURE_ENTRIES);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_right_password_never_counts() {
        let auth = std::sync::Arc::new(Auth::default());
        let settings = WebUiSettings {
            password_hash: super::super::password::hash("rightpass"),
            max_auth_fail: 2,
            ban_secs: 60,
            ..Default::default()
        };
        let a = ip("203.0.113.40");
        // many first requests at once with the right password: none is refused, no ban
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let (auth, settings) = (auth.clone(), settings.clone());
            tasks.push(tokio::spawn(async move {
                auth.check_credentials(a, &settings, "admin", "rightpass").await
            }));
        }
        for t in tasks {
            assert_eq!(t.await.unwrap(), Ok(()));
        }
        assert!(!auth.is_banned(a));
        assert!(auth.failures.lock().is_empty());
        // one failure, then the right password: the failure is forgotten
        assert_eq!(
            auth.check_credentials(a, &settings, "admin", "wrong").await,
            Err(LoginError::Wrong)
        );
        assert_eq!(
            auth.check_credentials(a, &settings, "admin", "rightpass").await,
            Ok(())
        );
        assert_eq!(
            auth.check_credentials(a, &settings, "admin", "wrong").await,
            Err(LoginError::Wrong)
        );
        assert!(!auth.is_banned(a));
    }

    #[tokio::test]
    async fn a_cancelled_check_counts_nothing() {
        let auth = Auth::default();
        let settings = WebUiSettings {
            max_auth_fail: 1,
            ..Default::default()
        };
        let a = ip("203.0.113.41");
        // a check that never ends (the request went away): its place is given back
        for _ in 0..5 {
            let attempt = auth.begin_attempt(a, &settings).await.unwrap();
            drop(attempt);
        }
        assert!(auth.failures.lock().is_empty());
        assert!(!auth.is_banned(a));
        // a check cancelled while it waits for the slow hash
        let slots = auth.verify_slots.acquire_many(MAX_VERIFY_AT_ONCE as u32).await.unwrap();
        let check = auth.check_credentials(a, &settings, "admin", "wrong");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), check)
                .await
                .is_err()
        );
        drop(slots);
        assert!(auth.failures.lock().is_empty());
        // and the next real failure is the first
        let attempt = auth.begin_attempt(a, &settings).await.unwrap();
        assert!(attempt.finish(false));
        assert!(auth.is_banned(a));
    }
}
