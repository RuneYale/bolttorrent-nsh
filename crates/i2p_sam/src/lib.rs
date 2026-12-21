//! I2P through a SAM v3 bridge (i2pd or Java I2P), as libtorrent and qBittorrent use it.
//!
//! * `codec`: I2P Base64/Base32, destinations, their hashes and `.b32.i2p` names.
//! * `proto`: SAM lines.
//! * `manager`: one long-lived session with a persistent destination, streams out and in,
//!   name lookups, reconnects.
//! * `addr`: the stand-in `SocketAddr`s that carry I2P peers through the engine.
//! * `fake` (feature `fake`): an in-process SAM bridge and I2P tracker for tests.

pub mod addr;
pub mod codec;
pub mod manager;
pub mod proto;

#[cfg(any(test, feature = "fake"))]
pub mod fake;

pub use codec::{Destination, b32_name, hash_of_b32_name, short_b32};
pub use manager::{SamConfig, SamManager, SamStatus, TunnelOptions};

/// Whether a host name is an I2P one (`….i2p`, `….b32.i2p`).
pub fn is_i2p_host(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    host.len() > 4 && host[host.len() - 4..].eq_ignore_ascii_case(".i2p")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::fake::FakeSamBridge;

    fn config(bridge: &FakeSamBridge, key_file: Option<std::path::PathBuf>) -> SamConfig {
        SamConfig {
            host: "127.0.0.1".into(),
            port: bridge.addr().port(),
            tunnel: TunnelOptions::default(),
            key_file,
        }
    }

    async fn wait_connected(m: &SamManager) -> SamStatus {
        for _ in 0..200 {
            let s = m.status();
            if s.connected {
                return s;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("no SAM session: {:?}", m.status());
    }

    #[test]
    fn i2p_hosts() {
        assert!(is_i2p_host("tracker2.postman.i2p"));
        assert!(is_i2p_host("abc.b32.I2P"));
        assert!(!is_i2p_host("i2p"));
        assert!(!is_i2p_host("example.com"));
        assert!(!is_i2p_host("geti2p.net"));
    }

    #[tokio::test]
    async fn session_key_persists_and_streams_flow() {
        let bridge = FakeSamBridge::start().await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("i2p.key");
        let stop = CancellationToken::new();

        let a = SamManager::start(config(&bridge, Some(key.clone())), stop.child_token());
        let b = SamManager::start(config(&bridge, None), stop.child_token());
        let a_status = wait_connected(&a).await;
        wait_connected(&b).await;
        assert!(key.exists());
        let a_dest = a.our_destination().unwrap();
        assert_eq!(a_status.b32, Some(a_dest.b32()));
        assert_eq!(a_status.version.as_deref(), Some("3.3"));
        assert!(
            bridge
                .session_options()
                .iter()
                .all(|o| o.contains("inbound.quantity=3")
                    && o.contains("outbound.lengthVariance=0")
                    && o.contains("i2cp.leaseSetEncType=4,0"))
        );

        // b connects to a by its b32 name; a accepts and learns b's destination.
        let accepting = tokio::spawn({
            let a = a.clone();
            async move { a.accept().await }
        });
        let to_a = b.lookup(&a_dest.b32()).await.unwrap();
        assert_eq!(to_a, a_dest);
        let mut out = b.connect(&to_a).await.unwrap();
        let (mut inc, from) = accepting.await.unwrap().unwrap();
        assert_eq!(Some(from), b.our_destination());
        out.write_all(b"ping").await.unwrap();
        let mut got = [0u8; 4];
        inc.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"ping");
        inc.write_all(b"pong").await.unwrap();
        out.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"pong");

        // A destination nobody holds.
        let (nobody, _) = fake::generate_destination();
        assert!(b.connect(&nobody).await.is_err());
        assert!(b.lookup(&nobody.b32()).await.is_err());

        // The bridge restarts: the session comes back with the same address.
        bridge.drop_sessions();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let again = wait_connected(&a).await;
        assert_eq!(again.b32, Some(a_dest.b32()));

        // A new manager with the same key file gets the same address too.
        stop.cancel();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let stop2 = CancellationToken::new();
        let a2 = SamManager::start(config(&bridge, Some(key.clone())), stop2.child_token());
        assert_eq!(wait_connected(&a2).await.b32, Some(a_dest.b32()));
        stop2.cancel();
    }

    #[tokio::test]
    async fn no_bridge_is_reported() {
        // A port nothing listens on.
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let stop = CancellationToken::new();
        let m = SamManager::start(
            SamConfig {
                host: "127.0.0.1".into(),
                port,
                tunnel: TunnelOptions::default(),
                key_file: None,
            },
            stop.child_token(),
        );
        for _ in 0..100 {
            if m.status().error.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let s = m.status();
        assert!(!s.connected);
        assert!(s.error.unwrap().contains("SAM bridge"));
        stop.cancel();
    }
}
