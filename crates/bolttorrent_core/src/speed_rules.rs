//! qBittorrent's rate-limit rules and connection extras (Settings > Speed and BitTorrent), and
//! the alternative speed limits of the Quiet mode.
//!
//! The rules live in our rqbit fork (`librqbit::peer_rules`): the sessions take them when they
//! start and whenever they change, without a restart.

use serde::{Deserialize, Serialize};

use crate::store::{EngineSettings, Kind, SpeedMode};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PeerRules {
    /// "Apply rate limit to µTP protocol".
    pub limit_utp: bool,
    /// "Apply rate limit to transport overhead": message headers count against the limits.
    pub limit_overhead: bool,
    /// "Apply rate limit to peers on LAN" (Intake only: Air's limits always apply).
    pub limit_lan: bool,
    /// "Global maximum number of upload slots". None = every interested peer.
    pub upload_slots: Option<u32>,
    /// "Maximum number of upload slots per torrent".
    pub upload_slots_per_torrent: Option<u32>,
    /// A finished download connects out to peers (Intake; Air always does: it would have
    /// almost no peers otherwise behind its adapter).
    pub seeding_outgoing: bool,
    /// "Maximum outstanding requests to a single peer": block requests a peer may have
    /// waiting with us. None = no cap.
    pub max_peer_requests: Option<u32>,
}

impl Default for PeerRules {
    fn default() -> Self {
        // BoltTorrent's behaviour so far, which is also qBittorrent's for the three toggles.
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

impl PeerRules {
    pub fn validated(self) -> anyhow::Result<Self> {
        for (n, what) in [
            (self.upload_slots, "upload slots"),
            (self.upload_slots_per_torrent, "upload slots per torrent"),
            (self.max_peer_requests, "requests from a peer"),
        ] {
            anyhow::ensure!(
                n != Some(0),
                "The number of {what} must be at least 1. Leave it empty for no limit"
            );
        }
        Ok(self)
    }

    /// The rules a session gets.
    pub(crate) fn for_session(&self, kind: Kind) -> librqbit::PeerRulesConfig {
        let n = |v: Option<u32>| v.map(|v| v as usize);
        librqbit::PeerRulesConfig {
            limit_utp: self.limit_utp,
            limit_overhead: self.limit_overhead,
            // Air's peers come in through a local reverse proxy or the tunnel and look local:
            // the LAN exemption would free all of Air from its limits.
            limit_lan: self.limit_lan || kind == Kind::Air,
            upload_slots: n(self.upload_slots),
            upload_slots_per_torrent: n(self.upload_slots_per_torrent),
            seeding_outgoing: self.seeding_outgoing || kind == Kind::Air,
            max_peer_requests: n(self.max_peer_requests),
        }
    }
}

/// The Quiet mode's own limits (qBittorrent's alternative speed limits), KiB/s.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AltSpeed {
    /// Upload in the Quiet mode. None = `quiet_upload_kib` of config.toml (as before), never
    /// more than the Full mode's limit.
    pub up_kib: Option<u32>,
    /// Download in the Quiet mode. None = the same as in the Full mode.
    pub down_kib: Option<u32>,
}

/// The download limit in effect, KiB/s.
pub(crate) fn download_kib(settings: &EngineSettings) -> Option<u32> {
    match (settings.speed_mode, settings.alt.down_kib) {
        (SpeedMode::Quiet, Some(k)) => Some(k),
        _ => settings.download_limit_kib,
    }
}

/// The upload limit of the Quiet mode, KiB/s; `quiet_upload_kib` from config.toml.
pub(crate) fn quiet_upload_kib(settings: &EngineSettings, quiet_upload_kib: u32) -> u32 {
    match settings.alt.up_kib {
        Some(k) => k,
        None => settings
            .upload_limit_kib
            .filter(|&k| k > 0)
            .map_or(quiet_upload_kib, |full| full.min(quiet_upload_kib)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_mode_takes_its_own_limits_or_the_old_ones() {
        let mut s = EngineSettings {
            upload_limit_kib: Some(500),
            download_limit_kib: Some(2000),
            ..EngineSettings::default()
        };
        assert_eq!(quiet_upload_kib(&s, 64), 64);
        assert_eq!(download_kib(&s), Some(2000));
        s.speed_mode = SpeedMode::Quiet;
        assert_eq!(download_kib(&s), Some(2000), "unset: as in the Full mode");
        s.alt = AltSpeed {
            up_kib: Some(800),
            down_kib: Some(100),
        };
        assert_eq!(quiet_upload_kib(&s, 64), 800);
        assert_eq!(download_kib(&s), Some(100));
        s.speed_mode = SpeedMode::Full;
        assert_eq!(download_kib(&s), Some(2000));
        s.upload_limit_kib = Some(32);
        s.alt.up_kib = None;
        assert_eq!(quiet_upload_kib(&s, 64), 32, "never above the Full mode's");
    }

    #[test]
    fn rules_default_to_the_old_behaviour_and_air_always_connects_out() {
        let r: PeerRules = serde_json::from_str("{}").unwrap();
        assert_eq!(r, PeerRules::default());
        assert_eq!(
            r.for_session(Kind::Intake),
            librqbit::PeerRulesConfig::default()
        );
        let off = PeerRules {
            seeding_outgoing: false,
            upload_slots: Some(8),
            ..PeerRules::default()
        };
        assert!(!off.for_session(Kind::Intake).seeding_outgoing);
        assert!(off.for_session(Kind::Air).seeding_outgoing);
        assert_eq!(off.for_session(Kind::Air).upload_slots, Some(8));
        let lan_free = PeerRules {
            limit_lan: false,
            ..PeerRules::default()
        };
        assert!(!lan_free.for_session(Kind::Intake).limit_lan);
        assert!(
            lan_free.for_session(Kind::Air).limit_lan,
            "Air's peers look local: its limits always apply"
        );
        assert!(
            PeerRules {
                max_peer_requests: Some(0),
                ..PeerRules::default()
            }
            .validated()
            .is_err()
        );
    }
}
