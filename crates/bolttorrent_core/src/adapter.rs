//! Looking at the network adapter. The engine asks once a second whether it is still there.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

#[derive(Debug, Clone, serde::Serialize)]
pub struct AdapterRow {
    pub name: String,
    pub description: String,
    pub ipv4: Option<Ipv4Addr>,
    pub up: bool,
    pub default_route: bool,
    /// Its name or its driver says it is a VPN or a tunnel. A guess: a driver can call itself
    /// anything.
    pub vpn: bool,
    /// The one Air is bound to.
    pub air: bool,
}

/// Whether an adapter's name or its driver's description looks like a VPN or a tunnel.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
fn looks_like_vpn(name: &str, description: &str) -> bool {
    let text = format!("{name}\n{description}").to_ascii_lowercase();
    [
        "tun",
        "tap-",
        "tap adapter",
        "tap0901",
        "vpn",
        "wireguard",
        "sing-box",
        "tailscale",
        "zerotier",
        "nordlynx",
        "mullvad",
        "amnezia",
        "anyconnect",
        "wan miniport",
        "l2tp",
        "ikev2",
        "cloudflare warp",
    ]
    .iter()
    .any(|s| text.contains(s))
}

#[derive(Clone)]
pub(crate) struct IntakeBinding {
    pub adapter: AdapterInfo,
    pub dns: Vec<SocketAddr>,
    /// Every address on the adapter, not only the two in `adapter`.
    pub addresses: Vec<std::net::IpAddr>,
}

impl IntakeBinding {
    /// Whether a session bound as `self` can go on with the adapter as it is `now`. Windows
    /// makes a new temporary IPv6 address every day; while the old one is there too, nothing
    /// has to restart.
    pub fn still_holds(&self, now: &Self) -> bool {
        let (was, is) = (&self.adapter, &now.adapter);
        let v6 = was.ipv6 == is.ipv6
            || was.ipv6.is_some_and(|ip| now.addresses.contains(&ip.into()));
        v6 && (&was.name, was.index, was.ipv4) == (&is.name, is.index, is.ipv4)
            && self.dns == now.dns
    }
}

pub(crate) fn same_adapter(air: &str, intake: &str) -> bool {
    if air.trim().eq_ignore_ascii_case(intake.trim()) {
        return true;
    }
    #[cfg(any(windows, target_os = "macos"))]
    if let Ok(adapters) = librqbit::dualstack::list_adapters() {
        return adapters
            .iter()
            .any(|a| a.is_called(air) && a.is_called(intake));
    }
    false
}

pub(crate) fn adapters(air: &str) -> anyhow::Result<Vec<AdapterRow>> {
    #[cfg(any(windows, target_os = "macos"))]
    {
        use librqbit::dualstack::{ipv4_default_route, list_adapters};
        let adapters = list_adapters()?;
        let default_route = ipv4_default_route(&adapters)?;
        Ok(adapters
            .into_iter()
            // A Mac has about thirty interfaces, most of them its own business (AirDrop, the
            // coprocessor, tunnels of iCloud): only one with an address can be of use.
            .filter(|a| cfg!(windows) || a.up && !a.ipv4.is_empty())
            .map(|a| {
                AdapterRow {
                    vpn: looks_like_vpn(&a.name, &a.description),
                    air: a.is_called(air),
                    name: a.name,
                    description: a.description,
                    ipv4: a.ipv4.first().copied(),
                    up: a.up,
                    default_route: default_route == Some(a.index),
                }
            })
            .collect())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = air;
        anyhow::bail!("Listing network adapters is not available on this system")
    }
}

/// One adapter as the system lists it at this moment: its interface indexes (IPv4 and IPv6) and
/// every unicast address on it, link-local and not-yet-preferred IPv6 addresses included.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdapterAddresses {
    pub indexes: Vec<u32>,
    pub addresses: Vec<std::net::IpAddr>,
}

impl AdapterAddresses {
    /// A connection whose local end is `local` arrived through this adapter: one of its
    /// addresses, or an IPv6 address scoped to its interface (link-local).
    pub fn holds(&self, local: SocketAddr) -> bool {
        let ip = match local.ip() {
            std::net::IpAddr::V6(v6) => v6
                .to_ipv4_mapped()
                .map_or(std::net::IpAddr::V6(v6), std::net::IpAddr::V4),
            v4 => v4,
        };
        if self.addresses.contains(&ip) {
            return true;
        }
        matches!(local, SocketAddr::V6(v6) if v6.scope_id() != 0 && self.indexes.contains(&v6.scope_id()))
    }
}

/// The adapter called `name` (its name or `{GUID}`) as it is now; None when it is not there or
/// adapters cannot be listed.
pub fn adapter_addresses(name: &str) -> Option<AdapterAddresses> {
    if name.trim().is_empty() {
        return None;
    }
    #[cfg(any(windows, target_os = "macos"))]
    {
        let a = librqbit::dualstack::list_adapters()
            .ok()?
            .into_iter()
            .find(|a| a.is_called(name))?;
        let mut indexes = vec![a.index];
        if a.ipv6_index != 0 && a.ipv6_index != a.index {
            indexes.push(a.ipv6_index);
        }
        Some(AdapterAddresses {
            indexes,
            addresses: a.all_addresses,
        })
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    None
}

pub(crate) fn intake_binding(name: &str) -> anyhow::Result<IntakeBinding> {
    #[cfg(any(windows, target_os = "macos"))]
    {
        let adapter = librqbit::dualstack::list_adapters()?
            .into_iter()
            .find(|a| a.is_called(name))
            .ok_or_else(|| anyhow::anyhow!("Adapter {name:?} not found"))?;
        anyhow::ensure!(adapter.up, "Adapter {name:?} is down");
        let ipv4 = adapter.ipv4.first().copied();
        anyhow::ensure!(ipv4.is_some(), "Adapter {name:?} has no IPv4 address");
        let ipv6 = adapter.ipv6.first().copied();
        let mut dns = adapter.dns_servers;
        dns.retain(|server| !server.ip().is_unspecified() && (server.is_ipv4() || ipv6.is_some()));
        if dns.is_empty() {
            dns = vec![([1, 1, 1, 1], 53).into(), ([8, 8, 8, 8], 53).into()];
        }
        Ok(IntakeBinding {
            adapter: AdapterInfo {
                name: adapter.name,
                index: adapter.index,
                ipv4,
                ipv6,
            },
            dns,
            addresses: adapter.all_addresses,
        })
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    anyhow::bail!("Binding to adapter {name:?} is not available on this system")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterInfo {
    pub name: String,
    pub index: u32,
    pub ipv4: Option<Ipv4Addr>,
    pub ipv6: Option<Ipv6Addr>,
}

impl AdapterInfo {
    /// Whether Air, started on `self`, can go on with the adapter as it is `now`. Its IPv6
    /// address counts only when Air uses IPv6 (`ipv6` of config.toml): it comes a second after
    /// IPv4 on many VPNs, and a temporary one changes every day.
    pub(crate) fn same_for_air(&self, now: &Self, ipv6: bool) -> bool {
        (&self.name, self.index, self.ipv4) == (&now.name, now.index, now.ipv4)
            && (!ipv6 || self.ipv6 == now.ipv6)
    }

    /// Human-readable address list for the UI.
    pub fn addresses(&self) -> String {
        let mut v = Vec::new();
        if let Some(a) = self.ipv4 {
            v.push(a.to_string());
        }
        if let Some(a) = self.ipv6 {
            v.push(a.to_string());
        }
        v.join(", ")
    }
}

/// Tells whether the adapter is usable right now. `Err` carries the reason in plain words.
pub trait AdapterProbe: Send + Sync + 'static {
    fn probe(&self) -> Result<AdapterInfo, String>;

    /// From now on look at the adapter called `name`: the user chose another one for Air.
    fn look_at(&self, name: &str);
}

/// The real thing: asks the system.
pub struct SystemProbe {
    name: parking_lot::RwLock<String>,
}

impl SystemProbe {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: parking_lot::RwLock::new(name.into()),
        }
    }
}

#[cfg(any(windows, target_os = "macos"))]
impl AdapterProbe for SystemProbe {
    fn probe(&self) -> Result<AdapterInfo, String> {
        use librqbit::dualstack::{BindDevice, Error};
        let name = self.name.read().clone();
        match BindDevice::new_from_name(&name) {
            Ok(bd) => Ok(AdapterInfo {
                name: bd.name().to_owned(),
                index: bd.index().get(),
                ipv4: bd.ipv4(),
                ipv6: bd.ipv6(),
            }),
            Err(Error::AdapterNotFound(_)) => Err(format!("Adapter \"{name}\" not found")),
            Err(Error::AdapterDown(_)) => Err(format!("Adapter \"{name}\" is down")),
            Err(Error::AdapterNoAddress(..)) => {
                Err(format!("Adapter \"{name}\" has no IP address"))
            }
            Err(e) => Err(format!("Adapter \"{name}\": {e}")),
        }
    }

    fn look_at(&self, name: &str) {
        *self.name.write() = name.to_owned();
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
impl AdapterProbe for SystemProbe {
    fn probe(&self) -> Result<AdapterInfo, String> {
        Err("Binding to a network adapter is not available on this system".to_owned())
    }

    fn look_at(&self, name: &str) {
        *self.name.write() = name.to_owned();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, SocketAddrV6};

    #[test]
    fn an_ipv6_address_counts_only_where_it_is_used() {
        let v6 = |last| Some(Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, last));
        let adapter = |ipv6| AdapterInfo {
            name: "TorrentVPN".into(),
            index: 7,
            ipv4: Some(Ipv4Addr::new(10, 0, 0, 2)),
            ipv6,
        };
        let moved = AdapterInfo {
            ipv4: Some(Ipv4Addr::new(10, 0, 0, 3)),
            ..adapter(None)
        };
        for ipv6 in [false, true] {
            assert!(!adapter(None).same_for_air(&moved, ipv6), "IPv4 always counts");
            assert_eq!(adapter(None).same_for_air(&adapter(v6(1)), ipv6), !ipv6);
            assert_eq!(adapter(v6(1)).same_for_air(&adapter(v6(2)), ipv6), !ipv6);
        }

        let binding = |ipv6: Option<Ipv6Addr>, all: &[Option<Ipv6Addr>]| IntakeBinding {
            adapter: adapter(ipv6),
            dns: vec![([1, 1, 1, 1], 53).into()],
            addresses: all.iter().flatten().map(|&ip| IpAddr::V6(ip)).collect(),
        };
        let was = binding(v6(1), &[v6(1)]);
        assert!(was.still_holds(&binding(v6(2), &[v6(2), v6(1)])), "the old one is there too");
        assert!(!was.still_holds(&binding(v6(2), &[v6(2)])), "the old one is gone");
        assert!(!binding(None, &[]).still_holds(&was), "IPv6 came: use it");
        let mut other_dns = was.clone();
        other_dns.dns.clear();
        assert!(!was.still_holds(&other_dns));
    }

    #[test]
    fn vpn_adapters_are_told_from_the_ordinary_ones() {
        for (name, description) in [
            ("TorrentVPN", "sing-tun Tunnel"),
            ("wg0", "WireGuard Tunnel"),
            ("Local Area Connection", "OpenVPN Data Channel Offload"),
            ("Ethernet 3", "TAP-Windows Adapter V9"),
            ("NordLynx", "NordLynx Tunnel"),
            ("ProtonVPN", "ProtonVPN Tunnel"),
            ("Tailscale", "Tailscale Tunnel"),
            ("Work", "WAN Miniport (IKEv2)"),
        ] {
            assert!(looks_like_vpn(name, description), "{name} / {description}");
        }
        for (name, description) in [
            ("Ethernet", "Realtek PCIe 2.5GbE Family Controller"),
            ("Wi-Fi", "Intel(R) Wi-Fi 6E AX210 160MHz"),
            ("vEthernet (WSL)", "Hyper-V Virtual Ethernet Adapter"),
            ("Bluetooth", "Bluetooth Device (Personal Area Network)"),
        ] {
            assert!(!looks_like_vpn(name, description), "{name} / {description}");
        }
    }

    #[test]
    fn every_address_of_an_adapter_is_its_own() {
        let air = AdapterAddresses {
            indexes: vec![7],
            addresses: vec![
                IpAddr::from([10, 8, 0, 2]),
                "fd00::2".parse().unwrap(),
                "2001:db8::77".parse().unwrap(),
            ],
        };
        assert!(air.holds("10.8.0.2:8080".parse().unwrap()));
        assert!(air.holds("[::ffff:10.8.0.2]:8080".parse().unwrap()));
        assert!(air.holds("[2001:db8::77]:8080".parse().unwrap()));
        // a link-local address of its interface, even one not in the list
        let ll = SocketAddrV6::new("fe80::1234".parse().unwrap(), 8080, 0, 7);
        assert!(air.holds(SocketAddr::V6(ll)));
        let other = SocketAddrV6::new("fe80::1234".parse().unwrap(), 8080, 0, 3);
        assert!(!air.holds(SocketAddr::V6(other)));
        assert!(!air.holds("192.168.1.5:8080".parse().unwrap()));
    }
}
