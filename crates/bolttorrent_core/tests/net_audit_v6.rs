//! Air with `ipv6 = true` on an adapter that has both kinds of address: the DHT and the UDP
//! tracker client have a socket on each of the two, and none outside the adapter.
//!
//! The only test in this file on purpose, like `net_audit.rs`: the socket table is the whole
//! process's.
#![cfg(any(windows, target_os = "macos"))]

mod common;

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use bolttorrent_core::{AdapterProbe, DnsServer, Engine, SeedState};
use common::*;
use tokio::runtime::Handle;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn both_addresses_of_the_adapter_are_used_and_no_other() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let dns = FakeDns::start().await;
    let mut cfg = test_config(tmp.path());
    cfg.dns = vec![DnsServer(dns.addr)];
    cfg.dht = true;
    cfg.ipv6 = true;
    let probe = FakeProbe::new(&cfg.interface, true);
    if probe.probe().unwrap().ipv6.is_none() {
        println!("no IPv6 on this computer, nothing to test");
        return;
    }
    // A UDP tracker on IPv4: rqbit's IPv6-only socket could not send to it.
    let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let tracker_addr = udp.local_addr().unwrap().to_string();
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 200];
        while udp.recv_from(&mut buf).await.is_ok() {
            count.fetch_add(1, Ordering::SeqCst);
        }
    });
    let http = FakeTracker::start().await;
    let tor = make_single(tmp.path(), 1, &http).await;
    let engine = Engine::start(cfg, probe.clone(), Handle::current()).unwrap();
    wait_link(&engine).await;
    engine.add(&tor.torrent_file, tmp.path()).await.unwrap();
    wait_until("seeding", 20, || {
        row(&engine, &tor.hash).state == SeedState::Seeding
    })
    .await;
    engine
        .add_trackers(&tor.hash, vec![format!("udp://{tracker_addr}/announce")])
        .await
        .unwrap();
    wait_until("the IPv4 UDP tracker is asked", 10, || {
        asked.load(Ordering::SeqCst) > 0
    })
    .await;

    let dht = engine.session_stats().dht.expect("DHT is on").port;
    let intake = intake_port(&engine);
    let table = socket_table();
    println!("{}", table.join("\n"));
    for line in &table {
        let host = local_host_of(line);
        let intakes = matches!(host, "::" | "0.0.0.0")
            && line.starts_with("TCP Listen")
            && local_addr_of(line).ends_with(&format!(":{intake}"));
        // Intake's own UDP tracker client is not bound to an adapter.
        let intake_udp = line.starts_with("UDP") && host == "::";
        assert!(
            intakes || intake_udp || matches!(host, "127.0.0.1" | "::1") || host == DNS_HOST,
            "a socket outside the adapter: {line}"
        );
    }
    let wildcard_udp = table
        .iter()
        .filter(|l| l.starts_with("UDP") && local_host_of(l) == "::");
    assert!(wildcard_udp.count() <= 1, "only Intake's: {table:?}");
    for host in ["127.0.0.1", "::1"] {
        assert!(
            table.contains(&format!("UDP {host}:{dht}")),
            "the DHT has no socket on {host}: {table:?}"
        );
    }
    engine.shutdown().await;
}