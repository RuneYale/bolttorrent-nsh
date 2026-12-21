//! The Web UI's settings, as qBittorrent's Options → Web UI has them.

use std::net::IpAddr;

use anyhow::{bail, ensure};
use serde::{Deserialize, Serialize};

use crate::state::AppState;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum DynDnsService {
    #[default]
    DynDns,
    NoIp,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct WebUiSettings {
    pub enabled: bool,
    /// "*" (every address but Air's), or one IP address of this computer.
    pub address: String,
    pub port: u16,
    /// Forward the port on the router with UPnP / NAT-PMP (with Intake's port forwarding).
    pub upnp: bool,
    pub https: bool,
    pub cert_path: String,
    pub key_path: String,
    pub username: String,
    /// qBittorrent's `@ByteArray(salt:hash)` without the wrapper: base64 salt, a colon,
    /// base64 PBKDF2-SHA512 hash. Empty: no password yet (nobody can sign in).
    pub password_hash: String,
    /// "Bypass authentication for clients on localhost".
    pub bypass_local_auth: bool,
    /// "Bypass authentication for clients in whitelisted IP subnets".
    pub bypass_whitelist_enabled: bool,
    /// Subnets such as 192.168.1.0/24, separated by commas or new lines.
    pub bypass_whitelist: String,
    /// "Ban client after consecutive failures"; 0: never.
    pub max_auth_fail: u32,
    /// "ban for", seconds.
    pub ban_secs: u32,
    /// "Session timeout", seconds; 0: never.
    pub session_timeout_secs: u32,
    /// Most signed-in sessions; the least recently used goes first. 0: no limit.
    pub max_sessions: u32,
    pub clickjacking: bool,
    pub csrf: bool,
    pub secure_cookie: bool,
    pub host_validation: bool,
    /// "Server domains": names the Host header may carry, `;`-separated, `*` wildcards.
    pub domains: String,
    pub custom_headers_enabled: bool,
    /// One `Name: value` a line.
    pub custom_headers: String,
    /// Take the client's address from `X-Forwarded-For`, but only from these proxies.
    pub reverse_proxy: bool,
    /// Trusted proxies: addresses or subnets, `;` or `,`-separated.
    pub trusted_proxies: String,
    pub alt_webui_enabled: bool,
    /// A folder with a qBittorrent web UI (VueTorrent and others): `public/` and `private/`.
    pub alt_webui_path: String,
    pub dyndns_enabled: bool,
    pub dyndns_service: DynDnsService,
    pub dyndns_domain: String,
    pub dyndns_username: String,
    /// A new DynDNS password on its way in (from the window or the WebAPI); never written to
    /// disk and never sent out. Empty: keep the saved one. An old file's plain password is read
    /// here once and moved into `dyndns_password_dpapi`.
    #[serde(skip_serializing)]
    pub dyndns_password: String,
    /// The DynDNS password encrypted for this Windows user (DPAPI, hex), as the SMTP one.
    pub dyndns_password_dpapi: String,
}

impl Default for WebUiSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            address: "*".to_owned(),
            port: 8080,
            upnp: false,
            https: false,
            cert_path: String::new(),
            key_path: String::new(),
            username: "admin".to_owned(),
            password_hash: String::new(),
            bypass_local_auth: false,
            bypass_whitelist_enabled: false,
            bypass_whitelist: String::new(),
            max_auth_fail: 5,
            ban_secs: 3600,
            session_timeout_secs: 3600,
            max_sessions: 15,
            clickjacking: true,
            csrf: true,
            secure_cookie: true,
            host_validation: true,
            domains: "*".to_owned(),
            custom_headers_enabled: false,
            custom_headers: String::new(),
            reverse_proxy: false,
            trusted_proxies: String::new(),
            alt_webui_enabled: false,
            alt_webui_path: String::new(),
            dyndns_enabled: false,
            dyndns_service: DynDnsService::DynDns,
            dyndns_domain: "changeme.dyndns.org".to_owned(),
            dyndns_username: String::new(),
            dyndns_password: String::new(),
            dyndns_password_dpapi: String::new(),
        }
    }
}

impl WebUiSettings {
    /// Trimmed text fields; an empty address and the addresses that mean "every one"
    /// (`0.0.0.0`, `::`) read as "*".
    pub fn normalized(mut self) -> Self {
        for s in [
            &mut self.address,
            &mut self.cert_path,
            &mut self.key_path,
            &mut self.username,
            &mut self.alt_webui_path,
            &mut self.dyndns_domain,
            &mut self.dyndns_username,
        ] {
            *s = s.trim().to_owned();
        }
        if self.address.is_empty() || every_address(&self.address) {
            self.address = "*".to_owned();
        }
        self
    }

    pub fn validate(&self) -> anyhow::Result<()> {
        ensure!(self.port >= 1024, "Choose a port from 1024 to 65535");
        if self.address != "*" {
            self.address
                .parse::<IpAddr>()
                .map_err(|_| anyhow::anyhow!("\"{}\" is not an IP address", self.address))?;
        }
        ensure!(!self.username.is_empty(), "Enter a user name");
        ensure!(
            self.username.len() >= 3,
            "The user name must be at least 3 characters long"
        );
        if self.https && self.enabled {
            ensure!(
                !self.cert_path.is_empty() && !self.key_path.is_empty(),
                "Choose the certificate and the key files for HTTPS"
            );
        }
        if self.alt_webui_enabled && self.enabled {
            ensure!(
                !self.alt_webui_path.is_empty(),
                "Choose the folder of the alternative Web UI"
            );
            ensure!(
                std::path::Path::new(&self.alt_webui_path).is_dir(),
                "Folder not found: {}",
                self.alt_webui_path
            );
        }
        if self.bypass_whitelist_enabled {
            for s in super::auth::split_list(&self.bypass_whitelist) {
                if super::auth::Subnet::parse(s).is_none() {
                    bail!("\"{s}\" is not a subnet such as 192.168.1.0/24");
                }
            }
        }
        if self.reverse_proxy {
            for s in super::auth::split_list(&self.trusted_proxies) {
                if super::auth::Subnet::parse(s).is_none() {
                    bail!("\"{s}\" is not an address or a subnet of a proxy");
                }
            }
        }
        if self.custom_headers_enabled {
            for line in self.custom_headers.lines().filter(|l| !l.trim().is_empty()) {
                let ok = line.split_once(':').is_some_and(|(k, _)| {
                    let k = k.trim();
                    !k.is_empty() && http::HeaderName::from_bytes(k.as_bytes()).is_ok()
                });
                ensure!(ok, "\"{line}\" is not a header such as X-Name: value");
            }
        }
        Ok(())
    }

    /// The listener has something to do for this change.
    pub fn listener_changed(&self, next: &Self) -> bool {
        self.enabled != next.enabled
            || self.address != next.address
            || self.port != next.port
            || self.upnp != next.upnp
            || self.https != next.https
            || self.cert_path != next.cert_path
            || self.key_path != next.key_path
            // a new password signs everybody out
            || self.password_hash != next.password_hash
            || self.username != next.username
    }

    /// A password typed in `dyndns_password` is encrypted into `dyndns_password_dpapi`; an empty
    /// one keeps `saved` (the encrypted password kept so far).
    pub fn seal_dyndns_password(&mut self, saved: &str) -> anyhow::Result<()> {
        if self.dyndns_password.is_empty() {
            self.dyndns_password_dpapi = saved.to_owned();
        } else {
            #[cfg(test)]
            anyhow::ensure!(
                !tests_dpapi::FAILS.get(),
                "DPAPI is not available (test)"
            );
            self.dyndns_password_dpapi = crate::dpapi::protect(&self.dyndns_password)?;
            self.dyndns_password.clear();
        }
        Ok(())
    }

    /// The DynDNS password to send to the service. An old file's plain password that DPAPI
    /// could not encrypt yet is still in `dyndns_password`.
    pub fn dyndns_password_plain(&self) -> anyhow::Result<String> {
        if self.dyndns_password_dpapi.is_empty() {
            return Ok(self.dyndns_password.clone());
        }
        crate::dpapi::unprotect(&self.dyndns_password_dpapi)
    }

    /// An old file's plain DynDNS password that DPAPI could not encrypt: it is kept as it was
    /// (in memory and in the file) until it can be.
    pub(crate) fn dyndns_unsealed(&self) -> Option<&str> {
        (self.dyndns_password_dpapi.is_empty() && !self.dyndns_password.is_empty())
            .then_some(self.dyndns_password.as_str())
    }

    /// Who is let in without a password (or by Basic credentials) changed.
    pub fn bypass_changed(&self, next: &Self) -> bool {
        self.bypass_local_auth != next.bypass_local_auth
            || self.bypass_whitelist_enabled != next.bypass_whitelist_enabled
            || self.bypass_whitelist != next.bypass_whitelist
            || self.reverse_proxy != next.reverse_proxy
            || self.trusted_proxies != next.trusted_proxies
            || self.domains != next.domains
            || self.password_hash != next.password_hash
            || self.username != next.username
    }

    pub fn custom_header_pairs(&self) -> Vec<(String, String)> {
        if !self.custom_headers_enabled {
            return Vec::new();
        }
        self.custom_headers
            .lines()
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
            .filter(|(k, _)| !k.is_empty())
            .collect()
    }

    /// The address a browser on this computer uses.
    pub fn local_url(&self) -> String {
        let scheme = if self.https { "https" } else { "http" };
        let host = match self.address.parse::<IpAddr>() {
            Ok(ip) if ip.is_unspecified() => "127.0.0.1".to_owned(),
            Ok(IpAddr::V6(ip)) => format!("[{ip}]"),
            Ok(ip) => ip.to_string(),
            Err(_) => "127.0.0.1".to_owned(),
        };
        format!("{scheme}://{host}:{}/", self.port)
    }
}

/// "*", and what listens on every address all the same: `0.0.0.0` and `::`. Air's adapter is
/// among them, so the listener turns away what comes in there.
pub fn every_address(address: &str) -> bool {
    address == "*"
        || address
            .parse::<IpAddr>()
            .is_ok_and(|ip| super::auth::canonical(ip).is_unspecified())
}

/// What the Web UI is doing now.
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct WebUiStatus {
    /// Addresses it listens on.
    pub listening: Vec<std::net::SocketAddr>,
    /// Why it could not start; while it listens: why the new certificate is not in use and the
    /// old one goes on.
    pub error: Option<String>,
    /// The last Dynamic DNS update: when, the address sent, and an error.
    pub dyndns_unix: Option<u64>,
    pub dyndns_ip: Option<String>,
    pub dyndns_error: Option<String>,
}

/// An address the Web UI can listen on.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct AddressChoice {
    pub address: String,
    /// The adapter's name.
    pub adapter: String,
    /// It is Air's adapter: listening there is allowed only when picked on purpose.
    pub air: bool,
}

/// Settings and status for the window (the password hash is never sent).
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct WebUiView {
    pub settings: WebUiSettings,
    pub has_password: bool,
    /// A DynDNS password is saved (it is never sent to the window).
    pub has_dyndns_password: bool,
    pub status: WebUiStatus,
    pub addresses: Vec<AddressChoice>,
    /// The address to open in a browser on this computer.
    pub url: String,
    /// It listens beyond this computer without HTTPS: passwords and cookies go in plain text.
    pub plain_on_network: bool,
}

impl WebUiView {
    pub fn new(
        mut settings: WebUiSettings,
        status: WebUiStatus,
        addresses: Vec<AddressChoice>,
    ) -> Self {
        let has_password = !settings.password_hash.is_empty();
        settings.password_hash.clear();
        let has_dyndns_password =
            !settings.dyndns_password_dpapi.is_empty() || settings.dyndns_unsealed().is_some();
        settings.dyndns_password.clear();
        settings.dyndns_password_dpapi.clear();
        let local_only = settings
            .address
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
        Self {
            url: settings.local_url(),
            plain_on_network: settings.enabled && !settings.https && !local_only,
            settings,
            has_password,
            has_dyndns_password,
            status,
            addresses,
        }
    }
}

/// "*", the loopback addresses and every adapter's IPv4 address, Air's marked.
pub(crate) fn address_choices(state: &AppState, air: &[IpAddr]) -> Vec<AddressChoice> {
    let mut out = vec![
        AddressChoice {
            address: "*".to_owned(),
            adapter: String::new(),
            air: false,
        },
        AddressChoice {
            address: "127.0.0.1".to_owned(),
            adapter: "Loopback".to_owned(),
            air: false,
        },
        AddressChoice {
            address: "::1".to_owned(),
            adapter: "Loopback".to_owned(),
            air: false,
        },
    ];
    let air_name = state.engine.air_adapter().trim().to_owned();
    if let Ok(rows) = state.engine.adapters() {
        for row in rows {
            let Some(ip) = row.ipv4 else { continue };
            let is_air = air.contains(&IpAddr::V4(ip))
                || (!air_name.is_empty() && row.name.eq_ignore_ascii_case(&air_name));
            out.push(AddressChoice {
                address: ip.to_string(),
                adapter: row.name,
                air: is_air,
            });
        }
    }
    for ip in air {
        if !out.iter().any(|c| c.address == ip.to_string()) {
            out.push(AddressChoice {
                address: ip.to_string(),
                adapter: air_name.clone(),
                air: true,
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_way_to_write_all_addresses_is_a_star() {
        for address in ["", "*", " 0.0.0.0 ", "::", "0:0:0:0:0:0:0:0", "::ffff:0.0.0.0"] {
            let s = WebUiSettings {
                address: address.into(),
                ..Default::default()
            }
            .normalized();
            assert_eq!(s.address, "*", "{address:?}");
        }
        for address in ["127.0.0.1", "::1", "192.168.1.5"] {
            let s = WebUiSettings {
                address: address.into(),
                ..Default::default()
            }
            .normalized();
            assert_eq!(s.address, address);
            assert!(!every_address(address));
        }
    }
}

/// Lets a test make DPAPI fail on its own thread.
#[cfg(test)]
pub(crate) mod tests_dpapi {
    thread_local! {
        pub static FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
}
