//! Air sockets stay on the adapter's address with DHT and uTP enabled, and close when
//! it disappears. Intake keeps listening on all interfaces.
//!
//! The only test in this file on purpose: tests of one file share a process, and the socket
//! table checked here is the whole process's.
#![cfg(any(windows, target_os = "macos"))]

mod common;

use std::{num::NonZeroU32, sync::atomic::Ordering, time::Duration};

use common::*;
use librqbit::{
    AddTorrent, AddTorrentOptions, ListenerMode, Session, SessionOptions, limits::LimitsConfig,
};
use bolttorrent_core::{DnsServer, Engine, Kind, Link, SeedState, SessionStats};
use tokio::runtime::Handle;

fn listen_addr(engine: &Engine) -> std::net::SocketAddr {
    match engine.snapshot().link.clone() {
        Link::Up {
            listen: Some(listen),
            ..
        } => listen,
        other => panic!("the engine is not listening: {other:?}"),
    }
}

/// TCP states of sockets that are still open on our side.
fn is_open(line: &str) -> bool {
    if line.starts_with("UDP") {
        return true;
    }
    let state = line.split_whitespace().nth(1).unwrap_or("");
    !matches!(
        state,
        "TimeWait" | "FinWait1" | "FinWait2" | "Closing" | "LastAck" | "Closed"
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dht_and_utp_stay_on_the_adapter_and_close_with_it() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let dns = FakeDns::start().await;
    let tracker = FakeTracker::start().await;
    let tor = make_single(tmp.path(), 1, &tracker).await;
    let mut cfg = test_config(tmp.path());
    cfg.dns = vec![DnsServer(dns.addr)];
    cfg.dht = true;
    cfg.utp = true;
    cfg.peer_connect_timeout_secs = Some(5);
    cfg.peer_read_write_timeout_secs = Some(30);
    let probe = FakeProbe::new(&cfg.interface, false);
    let engine = Engine::start(cfg.clone(), probe.clone(), Handle::current()).unwrap();
    wait_until("Intake up without Air", 10, || {
        engine.snapshot().intake_link.is_up()
    })
    .await;
    let port = intake_port(&engine);
    let intake_sockets: Vec<_> = socket_table()
        .into_iter()
        .filter(|line| matches!(local_host_of(line), "::" | "0.0.0.0"))
        .collect();
    assert!(
        intake_sockets.iter().any(|line| {
            line.starts_with("TCP Listen") && local_addr_of(line).ends_with(&format!(":{port}"))
        }),
        "Intake should listen on a wildcard address: {intake_sockets:?}"
    );
    probe.up.store(true, Ordering::SeqCst);
    wait_link(&engine).await;
    assert_eq!(engine.network(), (true, true));
    let listen = listen_addr(&engine);

    // Bootstrap names are resolved by our DNS client with the configured server (the fake one
    // answers 127.0.0.1, so the DHT's queries stay on the machine).
    wait_until(
        "DHT bootstrap names asked from the configured DNS",
        15,
        || dns.asked("router.bittorrent.com") && dns.asked("dht.transmissionbt.com"),
    )
    .await;
    let dht = engine.session_stats().dht.expect("DHT is on");
    assert_ne!(dht.port, 0);

    // A client that speaks uTP only downloads from the engine.
    engine.add(&tor.torrent_file, tmp.path()).await.unwrap();
    wait_until("seeding", 20, || {
        row(&engine, &tor.hash).state == SeedState::Seeding
    })
    .await;
    let client = Session::new_with_opts(
        tmp.path().join("client"),
        SessionOptions {
            ratelimits: LimitsConfig {
                download_bps: NonZeroU32::new(128 * 1024),
                ..Default::default()
            },
            ..bound_peer_options(ListenerMode::UtpOnly, false)
        },
    )
    .await
    .unwrap();
    let handle = client
        .add_torrent(
            AddTorrent::from_bytes(std::fs::read(&tor.torrent_file).unwrap()),
            Some(AddTorrentOptions {
                initial_peers: Some(vec![listen]),
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    wait_until("the uTP client is listed", 30, || {
        engine
            .peers(&tor.hash)
            .unwrap()
            .iter()
            .any(|p| p.state == "live" && p.conn_kind.as_deref() == Some("utp"))
    })
    .await;

    let table = socket_table();
    println!("--- sockets while up ---\n{}", table.join("\n"));
    assert!(!table.is_empty(), "could not read the socket table");
    for line in &table {
        if intake_sockets.contains(line) {
            continue;
        }
        let host = local_host_of(line);
        assert!(
            host == "127.0.0.1" || host == DNS_HOST,
            "a socket outside the adapter (or a wildcard): {line}"
        );
    }
    let has = |kind: &str, addr: &str| {
        table
            .iter()
            .any(|l| l.starts_with(kind) && local_addr_of(l) == addr)
    };
    assert!(has("TCP Listen", &listen.to_string()), "TCP listener");
    assert!(
        has("UDP", &listen.to_string()),
        "uTP socket on the TCP port"
    );
    assert!(has("UDP", &format!("127.0.0.1:{}", dht.port)), "DHT socket");

    tokio::time::timeout(Duration::from_secs(30), handle.wait_until_completed())
        .await
        .expect("uTP download timed out")
        .unwrap();
    assert_eq!(
        std::fs::read(
            tmp.path()
                .join("client")
                .join(tor.source_file.file_name().unwrap())
        )
        .unwrap(),
        std::fs::read(&tor.source_file).unwrap()
    );
    client.stop().await;
    drop(handle);
    drop(client);

    // The adapter disappears: Air sockets close, DHT and uTP included.
    probe.up.store(false, Ordering::SeqCst);
    wait_until("waiting for the adapter", 10, || {
        matches!(engine.snapshot().link, Link::Waiting { .. })
    })
    .await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let table = socket_table();
    println!("--- sockets without the adapter ---\n{}", table.join("\n"));
    let tracker_listen = tracker.addr.to_string();
    let open: Vec<_> = table
        .iter()
        .filter(|l| is_open(l))
        .filter(|l| !intake_sockets.contains(l))
        .filter(|l| local_addr_of(l) != dns.addr.to_string()) // the fake DNS server
        .filter(|l| !(l.starts_with("TCP Listen") && local_addr_of(l) == tracker_listen))
        .collect();
    assert!(
        open.is_empty(),
        "sockets still open without the adapter: {open:?}"
    );
    // The all-time totals come from the kept daily history, not from a session: they stay.
    assert_eq!(
        SessionStats {
            uptime_secs: 0,
            all_time_up: 0,
            all_time_down: 0,
            ..engine.session_stats()
        },
        SessionStats::default(),
    );
    assert_eq!(intake_port(&engine), port);
    assert!(intake_sockets.iter().all(|line| table.contains(line)));
    assert!(
        tmp.path().join("bolttorrent-data").join("dht.json").is_file(),
        "the DHT table is kept in the data folder"
    );

    // Back again; then both switched off: the session is rebuilt without UDP for peers.
    probe.up.store(true, Ordering::SeqCst);
    wait_link(&engine).await;
    wait_until("DHT back", 10, || engine.session_stats().dht.is_some()).await;
    engine
        .set_network(Kind::Air, false, false, false, false)
        .await
        .unwrap();
    wait_link(&engine).await;
    assert_eq!(engine.network(), (false, false));
    assert!(engine.session_stats().dht.is_none());
    let listen = listen_addr(&engine);
    assert_eq!(intake_port(&engine), port);
    let table = socket_table();
    println!("--- sockets with DHT and uTP off ---\n{}", table.join("\n"));
    for line in &table {
        if intake_sockets.contains(line) {
            continue;
        }
        let host = local_host_of(line);
        assert!(
            host == "127.0.0.1" || host == DNS_HOST,
            "a socket outside the adapter (or a wildcard): {line}"
        );
    }
    assert!(
        !table
            .iter()
            .any(|l| l.starts_with("UDP") && local_addr_of(l) == listen.to_string()),
        "no uTP socket when uTP is off"
    );
    let dht_port = format!(":{}", dht.port);
    assert!(
        !table
            .iter()
            .any(|l| l.starts_with("UDP") && local_addr_of(l).ends_with(&dht_port)),
        "no DHT socket when DHT is off"
    );
    engine
        .set_network(Kind::Intake, false, true, false, false)
        .await
        .unwrap();
    assert_eq!(listen_addr(&engine), listen, "Air should keep its session");
    let port = intake_port(&engine);
    let table = socket_table();
    for kind in ["TCP Listen", "UDP"] {
        assert!(
            table.iter().any(|line| {
                line.starts_with(kind)
                    && matches!(local_host_of(line), "::" | "0.0.0.0")
                    && local_addr_of(line).ends_with(&format!(":{port}"))
            }),
            "Intake should use port {port} for {kind}: {table:?}"
        );
    }
    engine.shutdown().await;
}
