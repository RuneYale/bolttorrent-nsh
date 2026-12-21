//! Intake's network extras from qBittorrent 5.3: trackers added to new downloads (a list and
//! a list fetched from a URL), NAT-PMP next to UPnP, anonymous mode, the embedded tracker,
//! tracker behaviour from the "Advanced" page, and bans by IP range or CIDR.
//!
//! Everything here is Intake's (or the app's): Air never announces anywhere but through its
//! adapter and gets none of it. The settings live in `seeds.json` (`EngineSettings::net`);
//! the engine side is `engine/extras.rs`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use anyhow::{bail, ensure};
use serde::{Deserialize, Serialize};

use crate::store::TrackerEntry;

/// The settings. Every default keeps what the app did before they existed, except where
/// qBittorrent's own default is what the feature means ("stopped" announces after 5 s, at most
/// 50 HTTP announces at once, HTTPS certificates checked).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetExtras {
    /// "Automatically add these trackers to new downloads".
    pub add_trackers_enabled: bool,
    /// One URL a line; an empty line starts the next tier.
    pub add_trackers: String,
    /// "Automatically append trackers from URL to new downloads".
    pub add_trackers_url_enabled: bool,
    pub add_trackers_url: String,
    /// libtorrent's anonymous mode for Intake: no client name or version to trackers and
    /// peers, a peer id without a client prefix, no LSD, no announce IP.
    pub anonymous: bool,
    /// "Enable embedded tracker".
    pub tracker_enabled: bool,
    pub tracker_port: u16,
    /// "Enable port forwarding for embedded tracker" (UPnP / NAT-PMP, when Intake's port
    /// forwarding is on).
    pub tracker_port_forwarding: bool,
    /// "Always announce to all trackers in a tier". On is what this client always did.
    pub announce_all_in_tier: bool,
    /// "Always announce to all tiers".
    pub announce_all_tiers: bool,
    /// "IP address reported to trackers"; empty: none.
    pub announce_ip: String,
    /// The port reported to Intake's trackers; 0: the listening port.
    pub announce_port: u16,
    /// "Max concurrent HTTP announces".
    pub max_http_announces: u32,
    /// "Stop tracker timeout", seconds; 0: no "stopped" announces.
    pub stop_tracker_timeout_secs: u32,
    /// "Reannounce to all trackers when IP or port changed".
    pub reannounce_on_address_change: bool,
    /// "Validate HTTPS tracker certificate".
    pub validate_https_trackers: bool,
}

impl Default for NetExtras {
    fn default() -> Self {
        Self {
            add_trackers_enabled: false,
            add_trackers: String::new(),
            add_trackers_url_enabled: false,
            add_trackers_url: String::new(),
            anonymous: false,
            tracker_enabled: false,
            tracker_port: 9000,
            tracker_port_forwarding: false,
            announce_all_in_tier: true,
            announce_all_tiers: true,
            announce_ip: String::new(),
            announce_port: 0,
            max_http_announces: 50,
            stop_tracker_timeout_secs: 5,
            reannounce_on_address_change: false,
            validate_https_trackers: true,
        }
    }
}

impl NetExtras {
    /// Checks the values the window lets one type.
    pub fn validate(&self) -> anyhow::Result<()> {
        for (n, url) in tracker_lines(&self.add_trackers) {
            ensure!(
                tracker_url_ok(url),
                "Line {n} is not a tracker address: use http://, https:// or udp:// announce URLs"
            );
        }
        let url = self.add_trackers_url.trim();
        if !url.is_empty() {
            let ok = url::Url::parse(url)
                .is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.has_host());
            ensure!(
                ok,
                "The tracker list address must be an http:// or https:// link"
            );
        }
        ensure!(
            !self.add_trackers_url_enabled || !url.is_empty(),
            "Enter the address of the tracker list"
        );
        ensure!(
            self.tracker_port > 0,
            "The embedded tracker needs a port from 1 to 65535"
        );
        if !self.announce_ip.trim().is_empty() {
            ensure!(
                self.announce_ip.trim().parse::<IpAddr>().is_ok(),
                "\"{}\" is not an IP address",
                self.announce_ip.trim()
            );
        }
        ensure!(
            (1..=1000).contains(&self.max_http_announces),
            "Concurrent HTTP announces: from 1 to 1000"
        );
        ensure!(
            self.stop_tracker_timeout_secs <= 60,
            "Stop tracker timeout: from 0 to 60 seconds"
        );
        Ok(())
    }

    pub fn announce_ip(&self) -> Option<IpAddr> {
        self.announce_ip.trim().parse().ok()
    }

    /// The trackers of the list, in tiers (an empty line ends a tier).
    pub fn tracker_tiers(&self) -> Vec<Vec<String>> {
        parse_tracker_list(&self.add_trackers)
    }
}

/// What the extras are doing now, for the window.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NetExtrasStatus {
    /// The trackers last fetched from `add_trackers_url`.
    pub url_trackers: usize,
    pub url_fetched_unix: Option<u64>,
    pub url_error: Option<String>,
    pub natpmp_external_ip: Option<String>,
    /// "TCP 51413 → 51413" for each forwarding that holds.
    pub natpmp_mapped: Vec<String>,
    pub natpmp_error: Option<String>,
    /// The embedded tracker's port while it listens.
    pub tracker_listening: Option<u16>,
    pub tracker_torrents: usize,
    pub tracker_peers: usize,
    pub tracker_error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NetExtrasView {
    pub settings: NetExtras,
    pub status: NetExtrasStatus,
}

fn tracker_url_ok(url: &str) -> bool {
    url::Url::parse(url)
        .is_ok_and(|u| matches!(u.scheme(), "http" | "https" | "udp") && u.has_host())
}

/// The numbers (from 1) of the lines of a tracker list that are not tracker addresses.
pub fn bad_tracker_lines(text: &str) -> Vec<usize> {
    tracker_lines(text)
        .filter(|(_, l)| !tracker_url_ok(l))
        .map(|(n, _)| n)
        .collect()
}

/// Whether `text` is an http(s) link (a tracker list's address).
pub fn is_http_link(text: &str) -> bool {
    url::Url::parse(text.trim())
        .is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.has_host())
}

/// The non-empty, non-comment lines with their numbers (from 1).
fn tracker_lines(text: &str) -> impl Iterator<Item = (usize, &str)> {
    text.lines()
        .enumerate()
        .map(|(i, l)| (i + 1, l.trim()))
        .filter(|(_, l)| !l.is_empty() && !l.starts_with('#'))
}

/// A tracker list as qBittorrent takes it: one URL a line, an empty line between tiers,
/// `#` comments. Bad and repeated lines are left out.
pub fn parse_tracker_list(text: &str) -> Vec<Vec<String>> {
    let mut tiers: Vec<Vec<String>> = vec![Vec::new()];
    let mut seen = std::collections::HashSet::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() {
            if tiers.last().is_some_and(|t| !t.is_empty()) {
                tiers.push(Vec::new());
            }
            continue;
        }
        if line.starts_with('#') || !tracker_url_ok(line) || !seen.insert(line.to_owned()) {
            continue;
        }
        if let Some(tier) = tiers.last_mut() {
            tier.push(line.to_owned());
        }
    }
    tiers.retain(|t| !t.is_empty());
    tiers
}

/// `list` with `extra` appended: each extra tier after the last one there, trackers already
/// in it skipped. The second value tells whether anything was added.
pub fn merge_trackers(
    mut list: Vec<TrackerEntry>,
    extra: &[Vec<String>],
) -> (Vec<TrackerEntry>, bool) {
    let mut tier = list.iter().map(|t| t.tier + 1).max().unwrap_or(0);
    let mut added = false;
    for group in extra {
        let mut used = false;
        for url in group {
            if list.iter().any(|t| t.url == *url) {
                continue;
            }
            list.push(TrackerEntry {
                url: url.clone(),
                tier,
            });
            used = true;
            added = true;
        }
        if used {
            tier += 1;
        }
    }
    (list, added)
}

/// A manual ban: one address or a range of them (qBittorrent 5.3 "Allow banning IP range").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BanRule {
    Ip(IpAddr),
    /// From and to, both included, of one family.
    Range(IpAddr, IpAddr),
}

impl BanRule {
    /// Reads "1.2.3.4", "1.2.3.4:51413", "[::1]:51413", "10.0.0.0/8", "2001:db8::/32",
    /// "1.2.3.4-1.2.3.200" or "2001:db8::1-2001:db8::ff". A /32 or /128 is one address.
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let t = text.trim();
        let bad = || {
            anyhow::anyhow!(
                "\"{t}\" is not an IP address or range. Use 1.2.3.4, 1.2.3.0/24 or 1.2.3.4-1.2.3.9"
            )
        };
        if let Some((ip, bits)) = t.split_once('/') {
            let ip: IpAddr = ip.trim().parse().map_err(|_| bad())?;
            let bits: u32 = bits.trim().parse().map_err(|_| bad())?;
            // "::ffff:1.2.3.0/120" is the IPv4 block 1.2.3.0/24, as incoming peers are seen.
            if let IpAddr::V6(v6) = ip
                && let Some(v4) = v6.to_ipv4_mapped()
                && (96..=128).contains(&bits)
            {
                return Self::cidr(IpAddr::V4(v4), bits - 96);
            }
            return Self::cidr(ip, bits);
        }
        if let Some((from, to)) = t.split_once('-') {
            let (from, to): (IpAddr, IpAddr) = (
                from.trim().parse().map_err(|_| bad())?,
                to.trim().parse().map_err(|_| bad())?,
            );
            // IPv4-mapped ends ("::ffff:1.2.3.4") are IPv4, as incoming peers are seen.
            let (from, to) = (from.to_canonical(), to.to_canonical());
            ensure!(
                from.is_ipv4() == to.is_ipv4(),
                "Both ends of the range must be IPv4 or both IPv6"
            );
            ensure!(
                from <= to,
                "The range must go from the lower address to the higher one"
            );
            return Ok(if from == to {
                Self::Ip(from)
            } else {
                Self::Range(from, to)
            });
        }
        let ip = t
            .parse::<IpAddr>()
            .or_else(|_| t.parse::<std::net::SocketAddr>().map(|a| a.ip()))
            .map_err(|_| bad())?;
        Ok(Self::Ip(ip.to_canonical()))
    }

    fn cidr(ip: IpAddr, bits: u32) -> anyhow::Result<Self> {
        match ip {
            IpAddr::V4(ip) => {
                if bits > 32 {
                    bail!("An IPv4 prefix is from /0 to /32");
                }
                let mask = if bits == 0 {
                    0
                } else {
                    u32::MAX << (32 - bits)
                };
                let from = ip.to_bits() & mask;
                let to = from | !mask;
                Ok(if bits == 32 {
                    Self::Ip(IpAddr::V4(ip))
                } else {
                    Self::Range(
                        Ipv4Addr::from_bits(from).into(),
                        Ipv4Addr::from_bits(to).into(),
                    )
                })
            }
            IpAddr::V6(ip) => {
                if bits > 128 {
                    bail!("An IPv6 prefix is from /0 to /128");
                }
                let mask = if bits == 0 {
                    0
                } else {
                    u128::MAX << (128 - bits)
                };
                let from = ip.to_bits() & mask;
                let to = from | !mask;
                Ok(if bits == 128 {
                    Self::Ip(IpAddr::V6(ip))
                } else {
                    Self::Range(
                        Ipv6Addr::from_bits(from).into(),
                        Ipv6Addr::from_bits(to).into(),
                    )
                })
            }
        }
    }

    /// The text kept in `seeds.json` and shown in the list: an address, a CIDR when the range
    /// is one, else from-to.
    pub fn to_text(self) -> String {
        match self {
            Self::Ip(ip) => ip.to_string(),
            Self::Range(from, to) => match prefix_len(from, to) {
                Some(bits) => format!("{from}/{bits}"),
                None => format!("{from}-{to}"),
            },
        }
    }

    pub fn contains(self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        match self {
            Self::Ip(a) => a == ip,
            Self::Range(from, to) => from.is_ipv4() == ip.is_ipv4() && from <= ip && ip <= to,
        }
    }
}

/// The prefix length when from-to is exactly one CIDR block.
fn prefix_len(from: IpAddr, to: IpAddr) -> Option<u32> {
    let (from, to, width) = match (from, to) {
        (IpAddr::V4(a), IpAddr::V4(b)) => (u128::from(a.to_bits()), u128::from(b.to_bits()), 32),
        (IpAddr::V6(a), IpAddr::V6(b)) => (a.to_bits(), b.to_bits(), 128),
        _ => return None,
    };
    let span = to.checked_sub(from)?.checked_add(1);
    let host_bits = match span {
        // The whole IPv6 space.
        None => 128,
        Some(span) if span.is_power_of_two() => span.trailing_zeros(),
        Some(_) => return None,
    };
    let aligned = host_bits >= 128 || from & ((1u128 << host_bits) - 1) == 0;
    (aligned && host_bits <= width).then_some(width - host_bits)
}

/// The single addresses and the ranges of a ban list; lines that do not read are skipped.
pub fn split_bans(list: &[String]) -> (Vec<IpAddr>, librqbit::IpRanges) {
    let mut ips = Vec::new();
    let mut v4 = Vec::new();
    let mut v6 = Vec::new();
    for rule in list.iter().filter_map(|t| BanRule::parse(t).ok()) {
        match rule {
            BanRule::Ip(ip) => ips.push(ip),
            // The ranges are half-open (up to the address after `b`). The top address has
            // none after it: the range goes up to it and the address itself is banned alone.
            BanRule::Range(IpAddr::V4(a), IpAddr::V4(b)) => match b.to_bits().checked_add(1) {
                Some(end) => v4.push(a..Ipv4Addr::from_bits(end)),
                None => {
                    v4.push(a..b);
                    ips.push(IpAddr::V4(b));
                }
            },
            BanRule::Range(IpAddr::V6(a), IpAddr::V6(b)) => match b.to_bits().checked_add(1) {
                Some(end) => v6.push(a..Ipv6Addr::from_bits(end)),
                None => {
                    v6.push(a..b);
                    ips.push(IpAddr::V6(b));
                }
            },
            BanRule::Range(..) => {}
        }
    }
    (ips, librqbit::IpRanges::new(v4, v6))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ban_rules_read_ips_cidrs_and_ranges() {
        let p = |s: &str| BanRule::parse(s).unwrap();
        assert_eq!(p("1.2.3.4"), BanRule::Ip("1.2.3.4".parse().unwrap()));
        assert_eq!(
            p(" 1.2.3.4:51413 "),
            BanRule::Ip("1.2.3.4".parse().unwrap())
        );
        assert_eq!(
            p("[::ffff:1.2.3.4]:80"),
            BanRule::Ip("1.2.3.4".parse().unwrap())
        );
        assert_eq!(p("10.1.2.3/8").to_text(), "10.0.0.0/8");
        assert_eq!(p("1.2.3.4/32"), BanRule::Ip("1.2.3.4".parse().unwrap()));
        assert_eq!(
            p("2001:db8::1/128"),
            BanRule::Ip("2001:db8::1".parse().unwrap())
        );
        assert_eq!(p("2001:db8::/32").to_text(), "2001:db8::/32");
        assert_eq!(p("1.2.3.0-1.2.3.255").to_text(), "1.2.3.0/24");
        assert_eq!(p("1.2.3.4-1.2.3.9").to_text(), "1.2.3.4-1.2.3.9");
        assert_eq!(
            p("2001:db8::1-2001:db8::ff").to_text(),
            "2001:db8::1-2001:db8::ff"
        );
        assert_eq!(p("0.0.0.0/0").to_text(), "0.0.0.0/0");
        assert_eq!(p("::/0").to_text(), "::/0");
        assert_eq!(
            p("5.5.5.5-5.5.5.5"),
            BanRule::Ip("5.5.5.5".parse().unwrap())
        );

        for bad in [
            "",
            "1.2.3",
            "1.2.3.4/33",
            "::/129",
            "1.2.3.9-1.2.3.4",
            "1.2.3.4-::1",
            "a-b",
        ] {
            assert!(BanRule::parse(bad).is_err(), "{bad}");
        }

        let r = p("192.168.0.0/16");
        assert!(r.contains("192.168.44.1".parse().unwrap()));
        assert!(r.contains("::ffff:192.168.1.1".parse().unwrap()));
        assert!(!r.contains("192.169.0.1".parse().unwrap()));
        assert!(!r.contains("::1".parse().unwrap()));
    }

    #[test]
    fn ban_list_splits_into_ips_and_ranges() {
        let list: Vec<String> = [
            "1.1.1.1",
            "10.0.0.0/8",
            "255.255.255.0/24",
            "2001:db8::/48",
            "junk",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let (ips, ranges) = split_bans(&list);
        // The top address of a range has no address after it: banned on its own.
        assert_eq!(
            ips,
            ["1.1.1.1", "255.255.255.255"].map(|s| s.parse::<IpAddr>().unwrap())
        );
        assert_eq!(ranges.len(), 3);
        let banned = |ip: &str| {
            let ip: IpAddr = ip.parse().unwrap();
            ips.contains(&ip) || ranges.has(ip)
        };
        for inside in [
            "10.255.255.255",
            "10.0.0.0",
            "255.255.255.254",
            "255.255.255.255",
            "2001:db8:0:ffff::1",
        ] {
            assert!(banned(inside), "{inside}");
        }
        for outside in ["11.0.0.0", "9.255.255.255", "2001:db8:1::1"] {
            assert!(!banned(outside), "{outside}");
        }
        let (ips, ranges) = split_bans(&["ffff::/16".to_owned()]);
        assert!(ips.contains(&IpAddr::V6(Ipv6Addr::from_bits(u128::MAX))));
        assert!(ranges.has("ffff::1".parse().unwrap()));
    }

    #[test]
    fn ipv4_mapped_ranges_are_ipv4() {
        let p = |s: &str| BanRule::parse(s).unwrap();
        assert_eq!(p("::ffff:1.2.3.0/120").to_text(), "1.2.3.0/24");
        assert_eq!(p("::ffff:1.2.3.4/128"), p("1.2.3.4"));
        assert_eq!(p("::ffff:1.2.3.4-::ffff:1.2.3.9").to_text(), "1.2.3.4-1.2.3.9");
        assert_eq!(p("::ffff:1.2.3.4-1.2.3.9").to_text(), "1.2.3.4-1.2.3.9");
        let (_, ranges) = split_bans(&["::ffff:10.0.0.0-::ffff:10.0.0.9".to_owned()]);
        assert!(ranges.has("10.0.0.5".parse().unwrap()), "an IPv4 peer is in it");
        // A prefix shorter than the mapped block stays IPv6.
        assert!(p("::ffff:0.0.0.0/95").to_text().contains(':'));
    }

    #[test]
    fn tracker_list_tiers_and_merge() {
        let text = "udp://a:1/announce\nhttp://b/announce\n\n# comment\n\nhttps://c/x\nnot a url\nudp://a:1/announce\n";
        let tiers = parse_tracker_list(text);
        assert_eq!(
            tiers,
            vec![
                vec![
                    "udp://a:1/announce".to_owned(),
                    "http://b/announce".to_owned()
                ],
                vec!["https://c/x".to_owned()]
            ]
        );

        let own = vec![
            TrackerEntry {
                url: "http://b/announce".into(),
                tier: 0,
            },
            TrackerEntry {
                url: "http://own/announce".into(),
                tier: 1,
            },
        ];
        let (merged, added) = merge_trackers(own.clone(), &tiers);
        assert!(added);
        let got: Vec<(&str, u32)> = merged.iter().map(|t| (t.url.as_str(), t.tier)).collect();
        assert_eq!(
            got,
            vec![
                ("http://b/announce", 0),
                ("http://own/announce", 1),
                ("udp://a:1/announce", 2),
                ("https://c/x", 3)
            ]
        );
        let (same, added) = merge_trackers(merged.clone(), &tiers);
        assert!(!added);
        assert_eq!(same, merged);
        assert_eq!(merge_trackers(Vec::new(), &[]).0, Vec::new());
    }

    #[test]
    fn settings_check_what_is_typed() {
        let mut s = NetExtras::default();
        s.validate().unwrap();
        s.add_trackers = "udp://ok:1/a\nnope".into();
        assert!(s.validate().unwrap_err().to_string().contains("Line 2"));
        s.add_trackers.clear();
        s.add_trackers_url_enabled = true;
        assert!(s.validate().is_err());
        s.add_trackers_url = "https://lists.example/trackers.txt".into();
        s.validate().unwrap();
        s.announce_ip = "300.1.1.1".into();
        assert!(s.validate().is_err());
        s.announce_ip = "203.0.113.4".into();
        assert_eq!(s.announce_ip(), Some("203.0.113.4".parse().unwrap()));
        // An old seeds.json without the block reads as the defaults.
        let old: NetExtras = serde_json::from_str("{}").unwrap();
        assert_eq!(old, NetExtras::default());
    }
}
