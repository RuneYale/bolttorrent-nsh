//! I2P for Intake, as in qBittorrent 5.3 (libtorrent's I2P through a SAM v3 bridge: i2pd or
//! Java I2P with SAM on). Air never uses I2P: its traffic goes only through its adapter.
//!
//! The settings live in `seeds.json` (`EngineSettings::i2p`, every field with a default, so
//! older files load as they were: I2P off). The session side is `librqbit::i2p`; the engine
//! side is `engine/i2p_api.rs`. Our destination's private key is kept in the data folder
//! (`i2p.key`), so the `.b32.i2p` address stays the same across restarts.

use std::path::Path;

use anyhow::ensure;
use serde::{Deserialize, Serialize};

/// The key file in the data folder.
pub const KEY_FILE: &str = "i2p.key";

/// qBittorrent's I2P settings, with its names and defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct I2pSettings {
    /// "Enable I2P (experimental)".
    pub enabled: bool,
    /// The SAM bridge.
    pub sam_host: String,
    pub sam_port: u16,
    /// "Mixed mode": I2P and IP peers for every torrent. Off: a torrent whose trackers are all
    /// `.i2p` uses only I2P peers, the others only IP peers.
    pub mixed_mode: bool,
    /// "I2P Peer Exchange" (qBittorrent 5.3).
    pub pex: bool,
    /// Advanced: tunnels and their length (hops).
    pub inbound_quantity: u8,
    pub outbound_quantity: u8,
    pub inbound_length: u8,
    pub outbound_length: u8,
    /// Advanced (qBittorrent 5.3): random hops added to or taken from the length.
    pub inbound_length_variance: i8,
    pub outbound_length_variance: i8,
}

impl Default for I2pSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            sam_host: "127.0.0.1".to_owned(),
            sam_port: 7656,
            mixed_mode: false,
            pex: true,
            inbound_quantity: 3,
            outbound_quantity: 3,
            inbound_length: 3,
            outbound_length: 3,
            inbound_length_variance: 0,
            outbound_length_variance: 0,
        }
    }
}

/// The ranges qBittorrent allows.
pub const QUANTITY: (u8, u8) = (1, 16);
pub const LENGTH: (u8, u8) = (0, 7);
pub const VARIANCE: (i8, i8) = (-7, 7);

impl I2pSettings {
    /// Checks what can be typed in the window.
    pub fn validate(&self) -> anyhow::Result<()> {
        let host = self.sam_host.trim();
        ensure!(!host.is_empty(), "The SAM host is empty");
        ensure!(
            !host.contains(char::is_whitespace) && !host.contains(['/', '?', '#']),
            "The SAM host must be an address or a name, like 127.0.0.1"
        );
        ensure!(self.sam_port != 0, "The SAM port must be 1 to 65535");
        for q in [self.inbound_quantity, self.outbound_quantity] {
            ensure!(
                (QUANTITY.0..=QUANTITY.1).contains(&q),
                "The number of tunnels must be {} to {}",
                QUANTITY.0,
                QUANTITY.1
            );
        }
        for l in [self.inbound_length, self.outbound_length] {
            ensure!(
                (LENGTH.0..=LENGTH.1).contains(&l),
                "The tunnel length must be {} to {}",
                LENGTH.0,
                LENGTH.1
            );
        }
        for v in [self.inbound_length_variance, self.outbound_length_variance] {
            ensure!(
                (VARIANCE.0..=VARIANCE.1).contains(&v),
                "The length variance must be {} to {}",
                VARIANCE.0,
                VARIANCE.1
            );
        }
        Ok(())
    }

    /// What Intake's session gets; None while I2P is off.
    pub fn session_options(&self, data_dir: &Path) -> Option<librqbit::i2p::I2pOptions> {
        self.enabled.then(|| librqbit::i2p::I2pOptions {
            sam_host: self.sam_host.trim().to_owned(),
            sam_port: self.sam_port,
            tunnel: librqbit::i2p::I2pTunnelOptions {
                inbound_quantity: self.inbound_quantity,
                outbound_quantity: self.outbound_quantity,
                inbound_length: self.inbound_length,
                outbound_length: self.outbound_length,
                inbound_length_variance: self.inbound_length_variance,
                outbound_length_variance: self.outbound_length_variance,
            },
            key_file: Some(data_dir.join(KEY_FILE)),
            mixed_mode: self.mixed_mode,
            pex: self.pex,
        })
    }
}

/// What I2P is doing now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct I2pState {
    /// I2P is on and Intake's session runs with it.
    pub active: bool,
    /// The SAM session is up.
    pub connected: bool,
    /// Our address, `….b32.i2p`.
    pub b32: Option<String>,
    /// The SAM version of the bridge.
    pub version: Option<String>,
    /// Why there is no SAM session.
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct I2pView {
    pub settings: I2pSettings,
    pub state: I2pState,
}

/// An I2P peer's address for tables: `….b32.i2p` for its stand-in `IP:port`, else as it is.
pub fn peer_address(addr: &str) -> Option<String> {
    let sock: std::net::SocketAddr = addr.parse().ok()?;
    librqbit::i2p::b32_of(&sock)
}

/// The short form of a `.b32.i2p` address for tables: its first 8 and last 4 letters.
pub fn short_b32(addr: &str) -> Option<String> {
    let base = addr.strip_suffix(".b32.i2p")?;
    (base.len() == 52 && base.is_ascii()).then(|| format!("{}…{}.b32.i2p", &base[..8], &base[48..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_b32_addresses() {
        let full = format!("{}.b32.i2p", "a".repeat(48) + "wxyz");
        assert_eq!(short_b32(&full).unwrap(), "aaaaaaaa…wxyz.b32.i2p");
        assert_eq!(short_b32("tracker.i2p"), None);
        assert_eq!(short_b32("1.2.3.4:5"), None);
    }

    #[test]
    fn defaults_are_qbittorrents_and_old_files_load() {
        let d = I2pSettings::default();
        assert!(!d.enabled && !d.mixed_mode && d.pex);
        assert_eq!((d.sam_host.as_str(), d.sam_port), ("127.0.0.1", 7656));
        assert_eq!(
            (
                d.inbound_quantity,
                d.outbound_quantity,
                d.inbound_length,
                d.outbound_length
            ),
            (3, 3, 3, 3)
        );
        assert_eq!(
            (d.inbound_length_variance, d.outbound_length_variance),
            (0, 0)
        );
        d.validate().unwrap();
        // A file without the section, or with only some keys.
        let partial: I2pSettings = serde_json::from_str(r#"{"enabled":true}"#).unwrap();
        assert!(partial.enabled);
        assert_eq!(partial.sam_port, 7656);
        assert!(d.session_options(Path::new("x")).is_none());
        let opts = partial.session_options(Path::new("data")).unwrap();
        assert_eq!(opts.key_file.unwrap(), Path::new("data").join(KEY_FILE));
        assert_eq!(opts.tunnel.inbound_quantity, 3);
    }

    #[test]
    fn checks_what_is_typed() {
        let ok = I2pSettings::default();
        let bad = [
            I2pSettings {
                sam_host: " ".into(),
                ..ok.clone()
            },
            I2pSettings {
                sam_host: "http://127.0.0.1/".into(),
                ..ok.clone()
            },
            I2pSettings {
                sam_port: 0,
                ..ok.clone()
            },
            I2pSettings {
                inbound_quantity: 0,
                ..ok.clone()
            },
            I2pSettings {
                outbound_quantity: 17,
                ..ok.clone()
            },
            I2pSettings {
                inbound_length: 8,
                ..ok.clone()
            },
            I2pSettings {
                outbound_length_variance: -8,
                ..ok.clone()
            },
        ];
        for b in bad {
            assert!(b.validate().is_err(), "{b:?}");
        }
        I2pSettings {
            sam_host: "router.lan".into(),
            inbound_length: 0,
            inbound_length_variance: -7,
            outbound_length_variance: 7,
            inbound_quantity: 16,
            ..ok
        }
        .validate()
        .unwrap();
    }

    #[test]
    fn i2p_peer_addresses_show_as_b32() {
        assert_eq!(peer_address("1.2.3.4:5"), None);
        assert_eq!(peer_address("nonsense"), None);
    }
}
