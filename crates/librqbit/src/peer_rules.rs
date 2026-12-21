//! BoltTorrent: the rules of peer connections that qBittorrent keeps in its Speed and BitTorrent
//! settings, changed while the session runs.
//!
//! * which peers the rate limits apply to (uTP connections, peers on the local network) and
//!   whether the protocol's own bytes count against them;
//! * upload slots: how many peers get data from us at once, in the whole session and per
//!   torrent (the rest are choked; see [`crate::choker`]);
//! * whether a finished torrent connects out to peers;
//! * how many block requests one peer may have waiting with us.

use std::{
    net::IpAddr,
    num::NonZeroU32,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
};

use tokio::sync::Notify;

use crate::limits::Limits;

/// Bytes of a piece message before its block (length, id, index, begin).
pub const PIECE_HEADER_BYTES: u32 = 13;
/// Bytes of a request message.
pub const REQUEST_BYTES: u32 = 17;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerRulesConfig {
    /// The rate limits apply to uTP connections too (qBittorrent's default).
    pub limit_utp: bool,
    /// The protocol's message headers (of data blocks and requests) count against the limits.
    pub limit_overhead: bool,
    /// The rate limits apply to peers on the local network too (qBittorrent's default).
    pub limit_lan: bool,
    /// Peers unchoked at once across the session. None = every interested peer.
    pub upload_slots: Option<usize>,
    /// Peers unchoked at once per torrent. None = every interested peer.
    pub upload_slots_per_torrent: Option<usize>,
    /// A finished torrent makes outgoing connections (libtorrent's default).
    pub seeding_outgoing: bool,
    /// Block requests one peer may have waiting with us; more are dropped. None = no cap.
    pub max_peer_requests: Option<usize>,
}

impl Default for PeerRulesConfig {
    fn default() -> Self {
        Self {
            limit_utp: true,
            limit_overhead: false,
            limit_lan: true,
            upload_slots: None,
            upload_slots_per_torrent: None,
            seeding_outgoing: true,
            max_peer_requests: None,
        }
    }
}

/// [`PeerRulesConfig`] as the session's tasks read it: each field on its own, without a lock.
#[derive(Debug)]
pub struct PeerRules {
    limit_utp: AtomicBool,
    limit_overhead: AtomicBool,
    limit_lan: AtomicBool,
    /// 0 = no cap.
    upload_slots: AtomicUsize,
    upload_slots_per_torrent: AtomicUsize,
    seeding_outgoing: AtomicBool,
    max_peer_requests: AtomicUsize,
    /// Wakes the choker before its next round: the slots changed or a peer became interested.
    pub(crate) wake_choker: Notify,
}

impl Default for PeerRules {
    fn default() -> Self {
        Self::new(PeerRulesConfig::default())
    }
}

impl PeerRules {
    pub fn new(config: PeerRulesConfig) -> Self {
        let rules = Self {
            limit_utp: AtomicBool::new(true),
            limit_overhead: AtomicBool::new(false),
            limit_lan: AtomicBool::new(true),
            upload_slots: AtomicUsize::new(0),
            upload_slots_per_torrent: AtomicUsize::new(0),
            seeding_outgoing: AtomicBool::new(true),
            max_peer_requests: AtomicUsize::new(0),
            wake_choker: Notify::new(),
        };
        rules.set(config);
        rules
    }

    pub fn set(&self, c: PeerRulesConfig) {
        self.limit_utp.store(c.limit_utp, Relaxed);
        self.limit_overhead.store(c.limit_overhead, Relaxed);
        self.limit_lan.store(c.limit_lan, Relaxed);
        self.upload_slots
            .store(c.upload_slots.unwrap_or(0), Relaxed);
        self.upload_slots_per_torrent
            .store(c.upload_slots_per_torrent.unwrap_or(0), Relaxed);
        self.seeding_outgoing.store(c.seeding_outgoing, Relaxed);
        self.max_peer_requests
            .store(c.max_peer_requests.unwrap_or(0), Relaxed);
        self.wake_choker.notify_one();
    }

    pub fn get(&self) -> PeerRulesConfig {
        let cap = |a: &AtomicUsize| Some(a.load(Relaxed)).filter(|&n| n > 0);
        PeerRulesConfig {
            limit_utp: self.limit_utp.load(Relaxed),
            limit_overhead: self.limit_overhead.load(Relaxed),
            limit_lan: self.limit_lan.load(Relaxed),
            upload_slots: cap(&self.upload_slots),
            upload_slots_per_torrent: cap(&self.upload_slots_per_torrent),
            seeding_outgoing: self.seeding_outgoing.load(Relaxed),
            max_peer_requests: cap(&self.max_peer_requests),
        }
    }

    /// The rate limits do not apply to this peer.
    pub(crate) fn unlimited(&self, ip: IpAddr, utp: bool) -> bool {
        (!self.limit_lan.load(Relaxed) && is_lan(ip)) || (utp && !self.limit_utp.load(Relaxed))
    }

    pub(crate) fn count_overhead(&self) -> bool {
        self.limit_overhead.load(Relaxed)
    }

    /// (session, per torrent) slot caps; 0 = no cap.
    pub(crate) fn upload_slots(&self) -> (usize, usize) {
        (
            self.upload_slots.load(Relaxed),
            self.upload_slots_per_torrent.load(Relaxed),
        )
    }

    pub(crate) fn slots_limited(&self) -> bool {
        let (session, torrent) = self.upload_slots();
        session > 0 || torrent > 0
    }

    pub(crate) fn seeding_outgoing(&self) -> bool {
        self.seeding_outgoing.load(Relaxed)
    }

    /// 0 = no cap.
    pub(crate) fn max_peer_requests(&self) -> usize {
        self.max_peer_requests.load(Relaxed)
    }
}

/// A peer on the local network: private, loopback, link-local or unique-local addresses
/// (libtorrent's "local peers").
pub fn is_lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => a.is_private() || a.is_loopback() || a.is_link_local(),
        IpAddr::V6(a) => match a.to_ipv4_mapped() {
            Some(v4) => is_lan(IpAddr::V4(v4)),
            None => a.is_loopback() || a.is_unique_local() || a.is_unicast_link_local(),
        },
    }
}

/// Takes `bytes` of protocol overhead from the torrent's and the session's limit.
pub(crate) async fn charge(torrent: &Limits, session: Option<&Limits>, bytes: u32, up: bool) {
    let Some(n) = NonZeroU32::new(bytes) else {
        return;
    };
    for limits in std::iter::once(torrent).chain(session) {
        let r = if up {
            limits.prepare_for_upload(n).await
        } else {
            limits.prepare_for_download(n).await
        };
        if let Err(e) = r {
            tracing::debug!("could not count protocol overhead: {e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_addresses() {
        for ip in [
            "192.168.1.5",
            "10.0.0.1",
            "172.16.4.4",
            "127.0.0.1",
            "169.254.3.3",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:192.168.0.1",
        ] {
            assert!(is_lan(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "100.64.0.1", "2001:db8::1", "::ffff:1.1.1.1"] {
            assert!(!is_lan(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn rules_round_trip_and_exempt_peers() {
        let rules = PeerRules::default();
        assert_eq!(rules.get(), PeerRulesConfig::default());
        let lan: IpAddr = "192.168.1.2".parse().unwrap();
        let wan: IpAddr = "8.8.8.8".parse().unwrap();
        assert!(!rules.unlimited(lan, true), "by default every peer is limited");
        let c = PeerRulesConfig {
            limit_utp: false,
            limit_lan: false,
            upload_slots: Some(4),
            max_peer_requests: Some(250),
            ..Default::default()
        };
        rules.set(c);
        assert_eq!(rules.get(), c);
        assert!(rules.unlimited(lan, false));
        assert!(rules.unlimited(wan, true));
        assert!(!rules.unlimited(wan, false));
        assert!(rules.slots_limited());
        assert_eq!(rules.upload_slots(), (4, 0));
        assert_eq!(rules.max_peer_requests(), 250);
    }
}
