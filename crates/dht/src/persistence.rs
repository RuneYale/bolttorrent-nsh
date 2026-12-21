// TODO: this now stores only the routing table, but we also need AT LEAST the same socket address...

use anyhow::Context;
use futures::FutureExt;
use futures::future::BoxFuture;
use librqbit_core::directories::get_configuration_directory;
use librqbit_core::spawn_utils::spawn;
use librqbit_dualstack_sockets::BindDevice;
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::{BufReader, BufWriter};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

use tracing::{debug_span, error, info, trace, warn};

use crate::peer_store::PeerStore;
use crate::routing_table::RoutingTable;
use crate::{BootstrapResolver, Dht, DhtConfig, DhtState};

/// Configuration for DHT persistence (periodic dump of routing table and peer store).
/// When provided, the DHT state will be serialized to disk periodically.
#[derive(Default)]
pub struct DhtPersistenceConfig {
    /// How often to dump state. Defaults to 60s.
    pub dump_interval: Option<Duration>,
    /// Path to the JSON file. Uses OS-specific default if None.
    pub config_filename: Option<PathBuf>,
}

/// Compute the DHT listen address from the explicit/stored port preferences and
/// the session-level `ipv4_only` flag.
///
/// The bind IP is derived solely from `ipv4_only` (`0.0.0.0` if true, `[::]`
/// otherwise); any persisted IP is intentionally ignored. The port is chosen
/// in priority order: explicit -> stored -> 0 (random).
pub fn dht_listen_addr(port: Option<u16>, stored_port: Option<u16>, ipv4_only: bool) -> SocketAddr {
    let ip: IpAddr = if ipv4_only {
        Ipv4Addr::UNSPECIFIED.into()
    } else {
        Ipv6Addr::UNSPECIFIED.into()
    };
    SocketAddr::new(ip, port.or(stored_port).unwrap_or(0))
}

#[derive(Serialize, Deserialize)]
struct DhtSerialize<Table, PeerStore> {
    addr: SocketAddr,
    table: Table,
    // option for backwards compat
    table_v6: Option<Table>,
    peer_store: Option<PeerStore>,
}

pub struct PersistentDht {
    // config_filename: PathBuf,
}

fn dump_dht(dht: &Dht, filename: &Path, tempfile_name: &Path) -> anyhow::Result<()> {
    let file = OpenOptions::new()
        .truncate(true)
        .create(true)
        .write(true)
        .open(tempfile_name)
        .with_context(|| format!("error opening {tempfile_name:?}"))?;
    let mut file = BufWriter::new(file);
    let error_writing = || format!("error writing {tempfile_name:?}");

    let addr = dht.listen_addr();
    match dht.with_routing_tables(|v4, v6| {
        serde_json::to_writer(
            &mut file,
            &DhtSerialize {
                addr,
                table: v4,
                table_v6: Some(v6),
                peer_store: Some(&dht.peer_store),
            },
        )
    }) {
        Ok(_) => {
            trace!("dumped DHT to {:?}", &tempfile_name);
        }
        Err(e) => {
            return Err(e).with_context(|| {
                format!("error serializing DHT routing table to {tempfile_name:?}")
            });
        }
    }

    // BoltTorrent: what did not reach the disk (it is full, the power went) must not take the
    // place of the good file.
    let file = file
        .into_inner()
        .map_err(|e| e.into_error())
        .with_context(error_writing)?;
    file.sync_all().with_context(error_writing)?;
    drop(file);

    std::fs::rename(tempfile_name, filename)
        .with_context(|| format!("error renaming {tempfile_name:?} to {filename:?}"))
}

impl PersistentDht {
    pub fn default_persistence_filename() -> anyhow::Result<PathBuf> {
        let dirs = get_configuration_directory("dht")?;
        let path = dirs.cache_dir().join("dht.json");
        Ok(path)
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    pub fn create<'a>(
        persistence_config: DhtPersistenceConfig,
        port: Option<u16>,
        ipv4_only: bool,
        bootstrap_addrs: Option<Vec<String>>,
        cancellation_token: Option<CancellationToken>,
        bind_device: Option<&'a BindDevice>,
        resolver: Option<Arc<dyn BootstrapResolver>>,
    ) -> BoxFuture<'a, anyhow::Result<Dht>> {
        async move {
            let config_filename = match persistence_config.config_filename {
                Some(f) => f,
                None => Self::default_persistence_filename()?,
            };

            info!(
                filename=?config_filename,
                "will store DHT routing table periodically",
            );

            if let Some(parent) = config_filename.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("error creating dir {:?}", parent))?;
            }

            let de = match OpenOptions::new().read(true).open(&config_filename) {
                Ok(dht_json) => {
                    let reader = BufReader::new(dht_json);
                    match serde_json::from_reader::<_, DhtSerialize<RoutingTable, PeerStore>>(
                        reader,
                    ) {
                        Ok(r) => {
                            info!(filename=?config_filename, "loaded DHT routing table from");
                            Some(r)
                        }
                        Err(e) => {
                            warn!(
                                filename=?config_filename,
                                "DHT: cannot deserialize routing table: {:#}",
                                e
                            );
                            None
                        }
                    }
                }
                Err(e) => match e.kind() {
                    std::io::ErrorKind::NotFound => None,
                    _ => {
                        return Err(e)
                            .with_context(|| format!("error reading {config_filename:?}"));
                    }
                },
            };
            let (stored_port, routing_table, table_v6, peer_store) = de
                .map(|de| {
                    (
                        Some(de.addr.port()),
                        Some(de.table),
                        de.table_v6,
                        de.peer_store,
                    )
                })
                .unwrap_or((None, None, None, None));

            let peer_id = routing_table.as_ref().map(|r| r.id());
            // BoltTorrent: the IPv6 half was written and never read.
            let table_v6 = table_v6.filter(|t| !ipv4_only && Some(t.id()) == peer_id);

            let make_config = |listen_addr, routing_table, peer_store| DhtConfig {
                peer_id,
                bootstrap_addrs: bootstrap_addrs.clone(),
                routing_table,
                routing_table_v6: table_v6.clone(),
                listen_addr: Some(listen_addr),
                peer_store,
                cancellation_token: cancellation_token.clone(),
                bind_device,
                resolver: resolver.clone(),
            };
            let listen_addr = dht_listen_addr(port, stored_port, ipv4_only);
            let dht = match DhtState::with_config(make_config(
                listen_addr,
                routing_table.clone(),
                peer_store,
            ))
            .await
            {
                // The remembered port may be taken by now: any port will do then (the stored
                // peers went with the failed attempt; the routing table is kept).
                Err(crate::Error::Bind(e)) if port.is_none() && listen_addr.port() != 0 => {
                    warn!(?listen_addr, "DHT: the remembered port is not available: {e:#}");
                    let listen_addr = dht_listen_addr(None, None, ipv4_only);
                    DhtState::with_config(make_config(listen_addr, routing_table, None)).await?
                }
                result => result?,
            };
            let token = dht.cancellation_token().clone();
            spawn::<anyhow::Error>(debug_span!("dht_persistence"), "dht_persistence", {
                let dht = dht.clone();
                let dump_interval = persistence_config
                    .dump_interval
                    .unwrap_or_else(|| Duration::from_secs(60));
                async move {
                    // BoltTorrent: named after the file itself. Air and Intake keep theirs in
                    // one folder, and with one name for both their tables got mixed up.
                    let tempfile_name = {
                        let mut file_name = config_filename.file_name().unwrap_or_default().to_owned();
                        file_name.push(format!(".tmp.{}", std::process::id()));
                        config_filename.with_file_name(file_name)
                    };
                    let dump = || match dump_dht(&dht, &config_filename, &tempfile_name) {
                        Ok(_) => trace!(filename=?config_filename, "dumped DHT"),
                        Err(e) => {
                            error!(filename=?config_filename, "error dumping DHT: {:#}", e)
                        }
                    };

                    loop {
                        trace!("sleeping for {:?}", &dump_interval);
                        tokio::select! {
                            _ = token.cancelled() => {
                                // The table is kept for the next start even when the DHT is
                                // stopped between two periodic dumps.
                                dump();
                                return Ok(());
                            }
                            _ = tokio::time::sleep(dump_interval) => dump(),
                        }
                    }
                }
            });

            Ok(dht)
        }
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two DHTs that keep their tables in one folder never take each other's.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_tables_in_one_folder_stay_apart() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| dir.path().join(name);
        let start = async |name: &str| {
            let persistence = DhtPersistenceConfig {
                dump_interval: Some(Duration::from_millis(1)),
                config_filename: Some(file(name)),
            };
            PersistentDht::create(persistence, None, true, Some(vec![]), None, None, None)
                .await
                .unwrap()
        };
        let a = start("dht.json").await;
        let b = start("dht-intake.json").await;
        let until = std::time::Instant::now() + Duration::from_millis(1500);
        let mut read = 0;
        while std::time::Instant::now() < until {
            for (dht, name) in [(&a, "dht.json"), (&b, "dht-intake.json")] {
                let Ok(text) = std::fs::read(file(name)) else {
                    continue;
                };
                let kept: DhtSerialize<RoutingTable, PeerStore> =
                    serde_json::from_slice(&text).unwrap();
                assert_eq!(kept.addr.port(), dht.listen_addr().port(), "{name}");
                read += 1;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(read > 10, "{read}");
        a.cancellation_token().cancel();
        b.cancellation_token().cancel();
    }

    #[test]
    fn no_port_no_stored_v6() {
        let addr = dht_listen_addr(None, None, false);
        assert_eq!(addr.ip(), IpAddr::from(Ipv6Addr::UNSPECIFIED));
        assert_eq!(addr.port(), 0);
    }

    #[test]
    fn no_port_no_stored_v4() {
        let addr = dht_listen_addr(None, None, true);
        assert_eq!(addr.ip(), IpAddr::from(Ipv4Addr::UNSPECIFIED));
        assert_eq!(addr.port(), 0);
    }

    #[test]
    fn explicit_port_v6() {
        let addr = dht_listen_addr(Some(6881), None, false);
        assert_eq!(addr.ip(), IpAddr::from(Ipv6Addr::UNSPECIFIED));
        assert_eq!(addr.port(), 6881);
    }

    #[test]
    fn explicit_port_v4() {
        let addr = dht_listen_addr(Some(6881), None, true);
        assert_eq!(addr.ip(), IpAddr::from(Ipv4Addr::UNSPECIFIED));
        assert_eq!(addr.port(), 6881);
    }

    #[test]
    fn stored_port_only_v6() {
        let addr = dht_listen_addr(None, Some(12345), false);
        assert_eq!(addr.ip(), IpAddr::from(Ipv6Addr::UNSPECIFIED));
        assert_eq!(addr.port(), 12345);
    }

    #[test]
    fn stored_port_only_v4() {
        let addr = dht_listen_addr(None, Some(12345), true);
        assert_eq!(addr.ip(), IpAddr::from(Ipv4Addr::UNSPECIFIED));
        assert_eq!(addr.port(), 12345);
    }

    #[test]
    fn explicit_overrides_stored_v6() {
        let addr = dht_listen_addr(Some(6881), Some(12345), false);
        assert_eq!(addr.ip(), IpAddr::from(Ipv6Addr::UNSPECIFIED));
        assert_eq!(addr.port(), 6881);
    }

    #[test]
    fn explicit_overrides_stored_v4() {
        let addr = dht_listen_addr(Some(6881), Some(12345), true);
        assert_eq!(addr.ip(), IpAddr::from(Ipv4Addr::UNSPECIFIED));
        assert_eq!(addr.port(), 6881);
    }
}
