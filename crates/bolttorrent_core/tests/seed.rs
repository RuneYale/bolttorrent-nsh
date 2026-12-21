//! End-to-end tests: a real engine, a real second client, a fake tracker, all on the machine.
//!
//! The loopback pseudo-adapter plays the role of the VPN adapter for Air. Intake uses
//! regular routing and these tests contact only loopback peers and trackers.
#![cfg(any(windows, target_os = "macos"))]

mod common;

use std::{
    num::NonZeroU32,
    path::PathBuf,
    sync::{Arc, atomic::Ordering},
    time::{Duration, UNIX_EPOCH},
};

use common::*;
use librqbit::{
    AddTorrent, AddTorrentOptions, CreateTorrentOptions, ListenerMode, ListenerOptions, Magnet,
    Session, SessionOptions, SessionPersistenceConfig, create_torrent, limits::LimitsConfig,
    spawn_utils::BlockingSpawner,
};
use parking_lot::Mutex;
use bolttorrent_core::{
    AdapterProbe, Engine, EventKind, IntakeLink, Kind, Link, PauseReason, SeedState, Source,
    SystemProbe,
};
use tokio::net::TcpStream;

// ---- tests -------------------------------------------------------------------------------

fn air_port(engine: &Engine) -> u16 {
    let Link::Up {
        listen: Some(addr), ..
    } = engine.snapshot().link
    else {
        panic!("Air is not listening");
    };
    addr.port()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remembers_both_ports_and_replaces_occupied_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = test_config(tmp.path());
    let start = || {
        Engine::start(
            cfg.clone(),
            FakeProbe::new(&cfg.interface, true),
            tokio::runtime::Handle::current(),
        )
        .unwrap()
    };
    let engine = start();
    wait_link(&engine).await;
    let (air, intake) = (air_port(&engine), intake_port(&engine));
    assert_eq!(engine.snapshot().settings.air_port, Some(air));
    assert_eq!(engine.snapshot().settings.intake_port, Some(intake));
    engine.shutdown().await;

    let engine = start();
    wait_link(&engine).await;
    assert_eq!((air_port(&engine), intake_port(&engine)), (air, intake));
    engine.shutdown().await;

    let _occupied_air = std::net::TcpListener::bind(("127.0.0.1", air)).unwrap();
    let _occupied_intake = std::net::UdpSocket::bind(("127.0.0.1", intake)).unwrap();
    let engine = start();
    wait_link(&engine).await;
    let (air_next, intake_next) = (air_port(&engine), intake_port(&engine));
    assert_ne!(air_next, air);
    assert_ne!(intake_next, intake);
    for kind in [Kind::Air, Kind::Intake] {
        assert!(
            engine
                .events()
                .iter()
                .any(|e| e.kind == EventKind::PortFallback && e.scope == Some(kind))
        );
    }
    engine.shutdown().await;
    let saved = bolttorrent_core::store::Store::load(cfg.data_dir().join("seeds.json")).unwrap();
    assert_eq!(
        (saved.settings.air_port, saved.settings.intake_port),
        (Some(air_next), Some(intake_next))
    );
    assert_eq!(
        (saved.settings.air_port_lost, saved.settings.intake_port_lost),
        (Some(air), Some(intake)),
        "the ports that were busy are remembered"
    );

    // Set again once it is free, the old port comes back and is not missed any more.
    drop(_occupied_air);
    let engine = start();
    wait_link(&engine).await;
    assert_eq!(air_port(&engine), air_next);
    engine
        .set_ports(Some(i64::from(air)), Some(i64::from(intake_next)))
        .await
        .unwrap();
    wait_link(&engine).await;
    assert_eq!(air_port(&engine), air);
    let s = engine.snapshot().settings.clone();
    assert_eq!((s.air_port_lost, s.intake_port_lost), (None, Some(intake)));
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incoming_accept_counts_for_air_and_resets_only_when_air_restarts() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = test_config(tmp.path());
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, true),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;
    let port = air_port(&engine);
    assert_eq!(engine.snapshot().air_reach.incoming, 0);
    assert!(engine.snapshot().air_reach.up_since_unix.is_some());
    assert!(!engine.snapshot().air_reach.private_address);
    let peer = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    wait_until("Air counts the accepted connection", 5, || {
        engine.snapshot().air_reach.incoming == 1
    })
    .await;
    drop(peer);

    assert!(
        engine
            .set_ports(Some(65536), None)
            .await
            .unwrap_err()
            .to_string()
            .contains("1024")
    );
    let old_intake = intake_port(&engine);
    engine.set_ports(Some(i64::from(port)), None).await.unwrap();
    assert_ne!(intake_port(&engine), old_intake);
    assert_eq!(air_port(&engine), port);
    assert_eq!(engine.snapshot().air_reach.incoming, 1);

    let intake = intake_port(&engine);
    engine
        .set_ports(None, Some(i64::from(intake)))
        .await
        .unwrap();
    assert_eq!(intake_port(&engine), intake);
    assert_ne!(air_port(&engine), port);
    assert_eq!(engine.snapshot().air_reach.incoming, 0);

    // Intake's port alone: Air keeps its port and its session (its count of connections too).
    let port = air_port(&engine);
    let up_since = engine.snapshot().air_reach.up_since_unix;
    let peer = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    wait_until("Air counts the accepted connection", 5, || {
        engine.snapshot().air_reach.incoming == 1
    })
    .await;
    drop(peer);
    let mut next = 0;
    for _ in 0..5 {
        next = free_port();
        engine.set_intake_port(i64::from(next)).await.unwrap();
        if intake_port(&engine) == next {
            break;
        }
        // A connection of a test beside this one took the port meanwhile.
    }
    assert_eq!(intake_port(&engine), next);
    assert_eq!(air_port(&engine), port);
    assert_eq!(engine.snapshot().settings.air_port, Some(port));
    assert_eq!(engine.snapshot().air_reach.incoming, 1);
    assert_eq!(engine.snapshot().air_reach.up_since_unix, up_since);
    // Air's own port and a port out of range are refused.
    assert!(engine.set_intake_port(i64::from(port)).await.is_err());
    assert!(engine.set_intake_port(80).await.is_err());
    assert_eq!(intake_port(&engine), next);
    engine.shutdown().await;
}

/// Intake's port of config.toml is the one that is open: another one is refused, not saved and
/// never opened.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn intakes_port_of_config_toml_is_not_changed_alone_either() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_config(tmp.path());
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    cfg.intake_listen_port = free.local_addr().unwrap().port();
    drop(free);
    let fixed = cfg.intake_listen_port;
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, true),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    let before = engine.snapshot().settings.intake_port;
    let other = if fixed == 50_000 { 50_001 } else { 50_000 };
    let err = engine.set_intake_port(other).await.unwrap_err();
    assert!(err.to_string().contains("config.toml"), "{err:#}");
    engine.set_intake_port(i64::from(fixed)).await.unwrap();
    assert_eq!(engine.snapshot().settings.intake_port, before);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn intake_accepts_on_the_selected_loopback_and_rejects_the_air_adapter() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_config(tmp.path());
    let loopback = cfg.interface.clone();
    cfg.interface = "Air test adapter".to_owned();
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, false),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    assert!(
        engine
            .adapters()
            .unwrap()
            .iter()
            .any(|a| { a.name == loopback && a.up && a.ipv4.is_some_and(|ip| ip.is_loopback()) })
    );
    assert!(
        engine
            .set_intake_adapter(Some(cfg.interface.to_uppercase()))
            .await
            .is_err()
    );

    engine
        .set_intake_adapter(Some("Missing test adapter".to_owned()))
        .await
        .unwrap();
    assert!(matches!(&engine.snapshot().intake_link,
        IntakeLink::Error { reason } if reason.contains("Missing test adapter") && reason.contains("not found")));

    engine
        .set_intake_adapter(Some(loopback.clone()))
        .await
        .unwrap();
    let port = intake_port(&engine);
    assert_eq!(
        engine.snapshot().settings.intake_adapter.as_deref(),
        Some(loopback.as_str())
    );
    let peer = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    wait_until("Intake accepts a loopback connection", 5, || {
        engine.session_stats().incoming == 1
    })
    .await;
    drop(peer);
    engine.shutdown().await;
}

/// The adapter chosen in the window: Air leaves the old one, waits for one that is not there,
/// starts on one that is, and the choice holds after a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn airs_adapter_is_chosen_while_running_and_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_config(tmp.path());
    let loopback = cfg.interface.clone();
    cfg.interface = "Adapter of config.toml".to_owned();
    let start = || {
        Engine::start(
            cfg.clone(),
            FakeProbe::new(&cfg.interface, true),
            tokio::runtime::Handle::current(),
        )
        .unwrap()
    };
    let engine = start();
    wait_until("Air waits for config.toml's adapter", 5, || {
        matches!(&engine.snapshot().link, Link::Waiting { reason } if reason.contains("config.toml"))
    })
    .await;
    assert_eq!(engine.air_adapter(), cfg.interface);
    assert!(engine.adapters().unwrap().iter().all(|a| !a.air));

    // One that is up: Air runs on it at once, without waiting for the next look.
    engine.set_air_adapter(Some(loopback.clone())).await.unwrap();
    assert!(engine.snapshot().link.is_up());
    assert_eq!(engine.air_adapter(), loopback);
    assert!(engine.adapters().unwrap().iter().any(|a| a.air && a.name == loopback));
    let port = air_port(&engine);
    drop(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
    // Intake can't take it now.
    assert!(engine.set_intake_adapter(Some(loopback.clone())).await.is_err());

    // One that is not there: Air stops, its port closes, and it stays stopped.
    engine.set_air_adapter(Some("Gone adapter".to_owned())).await.unwrap();
    assert!(matches!(&engine.snapshot().link, Link::Waiting { reason } if reason.contains("Gone adapter")));
    assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!engine.snapshot().link.is_up());
    // The old one is free for Intake, and then not for Air.
    engine.set_intake_adapter(Some(loopback.clone())).await.unwrap();
    assert!(engine.set_air_adapter(Some(loopback.clone())).await.is_err());
    assert_eq!(engine.air_adapter(), "Gone adapter");
    engine.set_intake_adapter(None).await.unwrap();
    assert!(engine.set_air_adapter(Some("  ".to_owned())).await.is_err());

    engine.set_air_adapter(Some(loopback.clone())).await.unwrap();
    engine.shutdown().await;
    drop(engine);
    let engine = start();
    assert_eq!(engine.air_adapter(), loopback);
    wait_link(&engine).await;
    // config.toml's own adapter is kept as "no choice".
    engine.set_air_adapter(Some(cfg.interface.to_uppercase())).await.unwrap();
    assert_eq!(engine.snapshot().settings.air_adapter, None);
    assert_eq!(engine.air_adapter(), cfg.interface);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retracker_is_hidden_and_never_queried_by_air_but_intake_announces() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    let tmp = tempfile::tempdir().unwrap();
    let dns = FakeDns::start().await;
    let tracker = FakeTracker::start().await;
    let rel = make_release(
        tmp.path(),
        &format!("http://ReTracker.Local:{}/announce", tracker.addr.port()),
    )
    .await;
    let torrent = write_torrent(tmp.path(), &rel);
    let mut cfg = test_config(tmp.path());
    cfg.dns = vec![bolttorrent_core::DnsServer(dns.addr)];
    let loopback = cfg.interface.clone();
    cfg.interface = "Air test adapter".to_owned();
    let engine = Engine::start(
        cfg,
        FakeProbe::new(&loopback, true),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;

    engine.add(torrent.clone(), rel.parent).await.unwrap();
    wait_until("Air seeds without the retracker", 10, || {
        engine
            .snapshot()
            .torrents
            .iter()
            .any(|t| t.state == SeedState::Seeding)
    })
    .await;
    assert!(engine.trackers(&rel.info_hash).unwrap().is_empty());
    assert!(engine.snapshot().torrents[0].trackers.is_empty());
    assert!(dns.queries.lock().is_empty());
    assert!(tracker.announces_for(&rel.info_hash).is_empty());
    assert!(
        !engine
            .events()
            .iter()
            .any(|e| e.kind == EventKind::TrackerError)
    );
    engine.remove(&rel.info_hash, false).await.unwrap();

    // socks5h sends the domain to this loopback proxy, which only connects to the fake tracker.
    let socks = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!("socks5h://{}", socks.local_addr().unwrap());
    let target = tracker.addr;
    let proxy = tokio::spawn(async move {
        let (mut client, _) = socks.accept().await.unwrap();
        let mut greeting = [0; 3];
        client.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [5, 1, 0]);
        client.write_all(&[5, 0]).await.unwrap();
        let mut request = [0; 5];
        client.read_exact(&mut request).await.unwrap();
        assert_eq!(&request[..4], &[5, 1, 0, 3]);
        let mut hostname = vec![0; usize::from(request[4])];
        client.read_exact(&mut hostname).await.unwrap();
        assert_eq!(hostname, b"retracker.local");
        assert_eq!(client.read_u16().await.unwrap(), target.port());
        let mut tracker = TcpStream::connect(target).await.unwrap();
        client
            .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0])
            .await
            .unwrap();
        tokio::io::copy_bidirectional(&mut client, &mut tracker)
            .await
            .unwrap();
    });
    engine
        .set_engine_options(bolttorrent_core::EngineOptions {
            intake_proxy: Some(proxy_url),
            ..Default::default()
        })
        .await
        .unwrap();
    engine.set_intake_adapter(Some(loopback)).await.unwrap();
    engine
        .add_request(bolttorrent_core::AddRequest {
            source: Source::File(torrent),
            kind: Kind::Intake,
            folder: tmp.path().join("intake"),
            only_files: None,
            start_paused: false,
            ratio_limit: None,
            opts: Default::default(),
        })
        .await
        .unwrap();
    wait_until("Intake announces to retracker.local", 10, || {
        engine.snapshot().torrents[0]
            .trackers
            .iter()
            .any(|t| t.host == "retracker.local" && t.last_ok_secs.is_some())
    })
    .await;
    assert!(!tracker.announces_for(&rel.info_hash).is_empty());
    tokio::time::timeout(Duration::from_secs(5), proxy)
        .await
        .unwrap()
        .unwrap();
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rechecks_announces_as_full_seed_and_uploads() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let rel = make_release(tmp.path(), &tracker.url()).await;
    let torrent_path = write_torrent(tmp.path(), &rel);

    let engine = Engine::start(
        test_config(tmp.path()),
        FakeProbe::new(&loopback_adapter_name(), true),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;

    // The user picks the folder that CONTAINS the release folder; both ways must work.
    let analysis = engine
        .add(torrent_path, rel.parent.clone())
        .await
        .expect("add");
    assert_eq!(analysis.info_hash, rel.info_hash);
    assert!(analysis.folder.ends_with("Release.2026"));
    assert_eq!(analysis.files_total, 3);

    wait_until("seeding", 20, || {
        engine
            .snapshot()
            .torrents
            .first()
            .map(|t| t.state == SeedState::Seeding)
            .unwrap_or(false)
    })
    .await;

    // The tracker must have seen a complete source.
    wait_until("first announce", 10, || {
        !tracker.announces_for(&rel.info_hash).is_empty()
    })
    .await;
    let first = tracker.announces_for(&rel.info_hash)[0].clone();
    assert_eq!(first.left, 0, "must announce as a full source (left=0)");
    assert_eq!(first.event.as_deref(), Some("started"));
    let listen = match engine.snapshot().link.clone() {
        Link::Up { listen, adapter } => {
            assert_eq!(first.from.ip(), std::net::IpAddr::V4(adapter.ipv4.unwrap()));
            listen.expect("listen address")
        }
        other => panic!("expected the link to be up, got {other:?}"),
    };
    assert_eq!(
        first.port,
        listen.port(),
        "announced port is the listening port"
    );

    // Tracker numbers reach the UI model.
    wait_until("tracker numbers", 10, || {
        engine.snapshot().torrents[0].seeders == Some(1)
    })
    .await;

    // Give the leecher a partial bitfield to advertise at connection time.
    let dl = tmp.path().join("leecher");
    let leecher_folder = dl.join("Release.2026");
    let (path, data) = &rel.files[0];
    std::fs::create_dir_all(&leecher_folder).unwrap();
    std::fs::write(leecher_folder.join(path), data).unwrap();
    let total: u64 = rel.files.iter().map(|(_, d)| d.len() as u64).sum();
    let leecher = Session::new_with_opts(
        dl.clone(),
        SessionOptions {
            dht: None,
            disable_trackers: true,
            disable_local_service_discovery: true,
            ipv4_only: true,
            // Keep the peer connected until the engine publishes its progress.
            ratelimits: LimitsConfig {
                download_bps: NonZeroU32::new(128 * 1024),
                ..Default::default()
            },
            listen: Some(ListenerOptions {
                mode: ListenerMode::TcpOnly,
                listen_addr: "127.0.0.1:0".parse().unwrap(),
                ipv4_only: true,
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let handle = leecher
        .add_torrent(
            AddTorrent::from_bytes(rel.torrent.clone()),
            Some(AddTorrentOptions {
                output_folder: Some(leecher_folder.to_string_lossy().into_owned()),
                initial_peers: Some(vec![listen]),
                overwrite: true,
                paused: true,
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), handle.wait_until_initialized())
        .await
        .expect("leecher check timed out")
        .unwrap();
    let existing = handle.stats().progress_bytes;
    assert!(
        (1..total).contains(&existing),
        "leecher should have some pieces"
    );
    let expected_upload = total - existing;
    leecher.unpause(&handle).await.unwrap();
    wait_until("leecher progress", 20, || {
        engine.snapshot().torrents[0]
            .peers
            .iter()
            .any(|peer| peer.progress.is_some_and(|p| p > 0.0 && p < 1.0))
    })
    .await;
    leecher.ratelimits.set_download_bps(None);
    tokio::time::timeout(Duration::from_secs(60), handle.wait_until_completed())
        .await
        .expect("download timed out")
        .unwrap();
    for (got, (_, want)) in read_all(&dl, &rel).iter().zip(&rel.files) {
        assert_eq!(got, want, "downloaded bytes differ from the release");
    }

    wait_until("uploaded counter", 10, || {
        engine.snapshot().torrents[0].uploaded_bytes >= expected_upload
    })
    .await;

    // The originals are untouched.
    for (got, (_, want)) in read_all(tmp.path().join("releases").as_path(), &rel)
        .iter()
        .zip(&rel.files)
    {
        assert_eq!(got, want, "the seeded files were modified");
    }
    leecher.stop().await;
    engine.shutdown().await;

    // Restart with the same data folder: the list, the uploaded counter and (through the resume
    // data) the "seeding" state come back without a new full hash check.
    let announces_before = tracker.announces_for(&rel.info_hash).len();
    let engine = Engine::start(
        test_config(tmp.path()),
        FakeProbe::new(&loopback_adapter_name(), true),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    assert_eq!(
        engine.snapshot().torrents.len(),
        1,
        "the list is restored at once"
    );
    assert!(
        engine.snapshot().torrents[0].uploaded_bytes >= expected_upload,
        "the uploaded counter survives a restart"
    );
    wait_link(&engine).await;
    wait_until("seeding after restart", 30, || {
        engine.snapshot().torrents[0].state == SeedState::Seeding
    })
    .await;
    wait_until("announce after restart", 10, || {
        tracker.announces_for(&rel.info_hash).len() > announces_before
    })
    .await;
    assert_eq!(
        tracker.announces_for(&rel.info_hash).last().unwrap().left,
        0
    );
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn damaged_files_are_never_announced_or_repaired() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let rel = make_release(tmp.path(), &tracker.url()).await;
    let torrent_path = write_torrent(tmp.path(), &rel);

    // Same sizes, one flipped byte in the middle of a.bin.
    let victim = rel.parent.join("Release.2026").join("a.bin");
    let mut data = std::fs::read(&victim).unwrap();
    data[350_000] ^= 0xFF;
    std::fs::write(&victim, &data).unwrap();
    let before = read_all(&rel.parent, &rel);

    let engine = Engine::start(
        test_config(tmp.path()),
        FakeProbe::new(&loopback_adapter_name(), true),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;
    engine
        .add(torrent_path, rel.parent.join("Release.2026"))
        .await
        .expect("sizes match, so adding is accepted");

    wait_until("error state", 20, || {
        engine
            .snapshot()
            .torrents
            .first()
            .map(|t| t.state == SeedState::Error)
            .unwrap_or(false)
    })
    .await;
    let row = engine.snapshot().torrents[0].clone();
    let msg = row.error.clone().expect("error text");
    assert!(msg.contains("The files do not match the torrent"), "{msg}");

    // Nothing was announced, and nothing on disk changed.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        tracker.announces_for(&rel.info_hash).is_empty(),
        "a torrent with damaged files must not announce"
    );
    assert_eq!(read_all(&rel.parent, &rel), before, "files were modified");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_files_are_rejected_before_adding() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let rel = make_release(tmp.path(), &tracker.url()).await;
    let torrent_path = write_torrent(tmp.path(), &rel);
    std::fs::remove_file(rel.parent.join("Release.2026").join("notes.txt")).unwrap();

    let engine = Engine::start(
        test_config(tmp.path()),
        FakeProbe::new(&loopback_adapter_name(), true),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    let err = engine
        .add(torrent_path, rel.parent.clone())
        .await
        .expect_err("must be refused");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("missing files") && msg.contains("notes.txt"),
        "{msg}"
    );
    assert!(engine.snapshot().torrents.is_empty());
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn kill_switch_stops_air_and_intake_keeps_seeding() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let rel = make_release(tmp.path(), &tracker.url()).await;
    let torrent_path = write_torrent(tmp.path(), &rel);
    let download = make_single(tmp.path(), 1, &tracker).await;
    let probe = FakeProbe::new(&loopback_adapter_name(), true);

    let engine = Engine::start(
        test_config(tmp.path()),
        probe.clone(),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;
    engine.add(torrent_path, rel.parent.clone()).await.unwrap();
    engine
        .add_request(intake(
            Source::File(download.torrent_file.clone()),
            tmp.path().to_owned(),
        ))
        .await
        .unwrap();
    let port = intake_port(&engine);
    wait_until("seeding", 20, || {
        row(&engine, &rel.info_hash).state == SeedState::Seeding
            && row(&engine, &download.hash).state == SeedState::Seeding
    })
    .await;
    let listen = match engine.snapshot().link.clone() {
        Link::Up { listen, .. } => listen.unwrap(),
        _ => unreachable!(),
    };
    TcpStream::connect(listen)
        .await
        .expect("listener is open while up");
    wait_until("announces", 10, || {
        tracker.announces_for(&rel.info_hash).len() >= 2
    })
    .await;

    // The adapter "disappears".
    probe.up.store(false, Ordering::SeqCst);
    wait_until("waiting state", 10, || {
        matches!(engine.snapshot().link, Link::Waiting { .. })
    })
    .await;
    assert_eq!(
        row(&engine, &rel.info_hash).state,
        SeedState::WaitingAdapter
    );
    // Give the shutdown a moment, then nothing may listen and nothing may be sent.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        TcpStream::connect(listen).await.is_err(),
        "the listening socket must be closed"
    );
    assert_eq!(intake_port(&engine), port);
    assert_eq!(row(&engine, &download.hash).state, SeedState::Seeding);
    fetch(&engine, &download, tmp.path().join("intake-leecher")).await;
    let count = tracker.announces_for(&rel.info_hash).len();
    tokio::time::sleep(Duration::from_secs(5)).await; // > 2 announce intervals
    assert_eq!(
        tracker.announces_for(&rel.info_hash).len(),
        count,
        "no announce may be sent while the adapter is missing"
    );

    // The adapter returns: seeding resumes by itself.
    probe.up.store(true, Ordering::SeqCst);
    wait_until("link up again", 10, || engine.snapshot().link.is_up()).await;
    wait_until("seeding again", 30, || {
        row(&engine, &rel.info_hash).state == SeedState::Seeding
    })
    .await;
    wait_until("announce after resume", 10, || {
        tracker.announces_for(&rel.info_hash).len() > count
    })
    .await;
    let listen2 = match engine.snapshot().link.clone() {
        Link::Up { listen, .. } => listen.unwrap(),
        _ => unreachable!(),
    };
    TcpStream::connect(listen2).await.expect("listener is back");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_adapter_air_does_not_listen_or_announce() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let rel = make_release(tmp.path(), &tracker.url()).await;
    let torrent_path = write_torrent(tmp.path(), &rel);

    // Pick a port and make sure the engine does not open it.
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mut cfg = test_config(tmp.path());
    cfg.listen_port = port;
    let engine = Engine::start(
        cfg,
        FakeProbe::new(&loopback_adapter_name(), false),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    wait_until("waiting for adapter", 10, || {
        matches!(engine.snapshot().link, Link::Waiting { .. })
    })
    .await;
    assert_ne!(intake_port(&engine), port);

    // Adding while waiting is allowed and remembered.
    engine.add(torrent_path, rel.parent.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let snap = engine.snapshot();
    assert_eq!(snap.torrents.len(), 1);
    assert_eq!(snap.torrents[0].state, SeedState::WaitingAdapter);
    assert!(
        TcpStream::connect(("127.0.0.1", port)).await.is_err(),
        "no listener while the adapter is missing"
    );
    assert!(tracker.log.lock().is_empty(), "no tracker contact");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tracker_failure_is_shown_without_the_personal_key() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    *tracker.fail.lock() = Some("Torrent not registered".to_owned());
    let rel = make_release(tmp.path(), &tracker.url()).await;
    let torrent_path = write_torrent(tmp.path(), &rel);

    let engine = Engine::start(
        test_config(tmp.path()),
        FakeProbe::new(&loopback_adapter_name(), true),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;
    engine.add(torrent_path, rel.parent.clone()).await.unwrap();
    wait_until("tracker error", 30, || {
        engine
            .snapshot()
            .torrents
            .first()
            .and_then(|t| t.trackers.first())
            .and_then(|t| t.error.clone())
            .is_some()
    })
    .await;
    let row = engine.snapshot().torrents[0].clone();
    assert_eq!(row.state, SeedState::Seeding);
    let err = row.trackers[0].error.clone().unwrap();
    assert!(err.contains("Torrent not registered"), "{err}");
    assert_eq!(row.trackers[0].host, "127.0.0.1");
    engine.shutdown().await;
}

/// Windows reserves port ranges (Hyper-V, WSL). Binding there fails with os error 10013; the
/// engine must then take a random port and tell the user, not refuse to start.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reserved_port_falls_back_to_a_random_one() {
    init_logs();
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new("netsh")
        .args([
            "interface",
            "ipv4",
            "show",
            "excludedportrange",
            "protocol=tcp",
        ])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .output()
        .expect("netsh");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let reserved = text.lines().find_map(|l| {
        let mut it = l.split_whitespace();
        let a: u16 = it.next()?.parse().ok()?;
        let b: u16 = it.next()?.parse().ok()?;
        (a >= 49152 && b >= a).then_some(a)
    });
    let Some(port) = reserved else {
        eprintln!("no reserved port range on this machine: nothing to test");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_config(tmp.path());
    cfg.listen_port = port;
    let engine = Engine::start(
        cfg,
        FakeProbe::new(&loopback_adapter_name(), true),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;
    let snap = engine.snapshot();
    let Link::Up { listen, .. } = &snap.link else {
        unreachable!()
    };
    assert_ne!(
        listen.unwrap().port(),
        port,
        "the reserved port cannot have been used"
    );
    let notice = snap.notice.clone().expect("the user must be told");
    assert!(notice.contains(&port.to_string()), "{notice}");
    engine.shutdown().await;
}

/// A tracker given by NAME is resolved by our own DNS client, through the adapter, using the
/// configured DNS server, and never by the system resolver (the name ends in `.invalid`, which no
/// system resolver can resolve).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tracker_hostname_is_resolved_through_the_configured_dns() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();

    // Fake DNS server: answers every A query with 127.0.0.1 and counts the queries.
    let dns = tokio::net::UdpSocket::bind((DNS_HOST, 0)).await.unwrap();
    let dns_addr = dns.local_addr().unwrap();
    let queries = Arc::new(Mutex::new(Vec::<String>::new()));
    let q2 = queries.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        loop {
            let Ok((n, from)) = dns.recv_from(&mut buf).await else {
                return;
            };
            if n < 17 {
                continue;
            }
            // Name labels start at offset 12; the question ends with type and class.
            let mut pos = 12;
            let mut name = String::new();
            while buf[pos] != 0 {
                let l = buf[pos] as usize;
                name.push_str(std::str::from_utf8(&buf[pos + 1..pos + 1 + l]).unwrap());
                name.push('.');
                pos += 1 + l;
            }
            let qtype = u16::from_be_bytes([buf[pos + 1], buf[pos + 2]]);
            q2.lock().push(format!("{name} type {qtype}"));
            let question_end = pos + 5;
            let mut reply = buf[..question_end].to_vec();
            reply[2] = 0x81;
            reply[3] = 0x80;
            if qtype == 1 {
                reply[7] = 1; // one answer
                reply.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4, 127, 0, 0, 1]);
            }
            let _ = dns.send_to(&reply, from).await;
        }
    });

    let tracker = FakeTracker::start().await;
    let url_by_name = format!(
        "http://tracker.bolttorrent-test.invalid:{}/announce",
        tracker.addr.port()
    );
    let rel = make_release(tmp.path(), &url_by_name).await;
    let torrent_path = write_torrent(tmp.path(), &rel);

    let mut cfg = test_config(tmp.path());
    cfg.dns = vec![bolttorrent_core::DnsServer(dns_addr)];
    let engine = Engine::start(
        cfg,
        FakeProbe::new(&loopback_adapter_name(), true),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;
    engine.add(torrent_path, rel.parent.clone()).await.unwrap();
    wait_until("announce reached the tracker through our DNS", 30, || {
        !tracker.announces_for(&rel.info_hash).is_empty()
    })
    .await;
    let seen = queries.lock().clone();
    assert!(
        seen.iter()
            .any(|q| q.starts_with("tracker.bolttorrent-test.invalid. type 1")),
        "our DNS client must have asked the configured server, saw: {seen:?}"
    );
    engine.shutdown().await;
}

/// Against the REAL adapter of this machine (not run by default):
///
///   $env:BOLTTORRENT_REAL_ADAPTER = "TorrentVPN"
///   cargo test -p bolttorrent-core --test seed real_adapter -- --ignored --nocapture
///
/// The fake tracker listens on the adapter's own address, so the traffic never leaves the
/// computer. The socket audit allows Air's adapter sockets and Intake's two wildcard listeners.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore]
async fn real_adapter_end_to_end_and_socket_audit() {
    let Ok(name) = std::env::var("BOLTTORRENT_REAL_ADAPTER") else {
        eprintln!("BOLTTORRENT_REAL_ADAPTER is not set: skipped");
        return;
    };
    init_logs();
    let probe = SystemProbe::new(name.clone());
    let adapter = probe.probe().expect("the adapter must be up");
    let ip = std::net::IpAddr::V4(adapter.ipv4.expect("adapter has an IPv4 address"));
    println!(
        "adapter {name:?}: {} (index {})",
        adapter.addresses(),
        adapter.index
    );

    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start_on(ip).await;
    let rel = make_release(tmp.path(), &tracker.url()).await;
    let torrent_path = write_torrent(tmp.path(), &rel);
    let mut cfg = test_config(tmp.path());
    cfg.interface = name.clone();
    // The test can withhold the real probe's result from this engine alone. The Windows
    // adapter and the user's running seeding session stay up throughout the test.
    let gate = FakeProbe::new(&name, true);
    let engine = Engine::start(cfg, gate.clone(), tokio::runtime::Handle::current()).unwrap();
    wait_link(&engine).await;
    engine.add(torrent_path, rel.parent.clone()).await.unwrap();
    wait_until("seeding", 30, || {
        engine.snapshot().torrents[0].state == SeedState::Seeding
    })
    .await;
    wait_until("announce", 10, || {
        !tracker.announces_for(&rel.info_hash).is_empty()
    })
    .await;
    let first = tracker.announces_for(&rel.info_hash)[0].clone();
    println!("tracker saw: {first:?}");
    assert_eq!(
        first.from.ip(),
        ip,
        "the announce must come from the adapter's address"
    );
    assert_eq!(first.left, 0);
    let listen = match engine.snapshot().link.clone() {
        Link::Up { listen, .. } => listen.unwrap(),
        other => panic!("{other:?}"),
    };
    assert_eq!(listen.ip(), ip, "listening on the adapter's address only");

    let table = socket_table().join("\n");
    println!(
        "--- socket table of the process ---
{table}
-----------------------------------"
    );
    assert!(!table.trim().is_empty(), "could not read the socket table");
    let ip_s = ip.to_string();
    let intake_port = intake_port(&engine);
    let mut wildcard_udp = 0;
    for line in table.lines().filter(|l| !l.trim().is_empty()) {
        let host = local_host_of(line);
        if matches!(host, "::" | "0.0.0.0") {
            if line.starts_with("UDP") {
                wildcard_udp += 1;
            } else {
                assert!(
                    line.starts_with("TCP Listen")
                        && local_addr_of(line).ends_with(&format!(":{intake_port}"))
                );
            }
            continue;
        }
        assert!(
            host == ip_s || host == "127.0.0.1" || host == "::1",
            "socket outside the adapter: {line}"
        );
    }
    assert_eq!(wildcard_udp, 1, "Intake's UDP tracker client");
    gate.up.store(false, Ordering::SeqCst);
    wait_until("Air waits for the real adapter", 12, || {
        matches!(engine.snapshot().link, Link::Waiting { .. })
            && row(&engine, &rel.info_hash).state == SeedState::WaitingAdapter
    }).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(TcpStream::connect(listen).await.is_err(), "old socket still open");
    let stopped = tracker.announces_for(&rel.info_hash).len();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(tracker.announces_for(&rel.info_hash).len(), stopped);
    assert_eq!(self::intake_port(&engine), intake_port);
    probe.probe().expect("Windows adapter remained present");
    gate.up.store(true, Ordering::SeqCst);
    wait_until("Air restored on the same adapter", 30, || {
        row(&engine, &rel.info_hash).state == SeedState::Seeding
            && tracker.announces_for(&rel.info_hash).len() > stopped
    }).await;
    let Link::Up { listen: Some(back), .. } = engine.snapshot().link else {
        panic!("Air did not resume listening")
    };
    assert_eq!(back.ip(), ip);
    TcpStream::connect(back).await.expect("restored listener");
    assert!(tracker.announces_for(&rel.info_hash).iter().all(|a| a.from.ip() == ip));
    assert_eq!(self::intake_port(&engine), intake_port);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn separate_sessions_use_read_only_air_and_download_cached_magnet() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let air = make_single(tmp.path(), 1, &tracker).await;
    let incoming = make_single(tmp.path(), 2, &tracker).await;
    let source = serve(&incoming, &tracker).await;
    let cfg = test_config(tmp.path());
    let probe = FakeProbe::new(&cfg.interface, true);
    let engine = Engine::start(cfg, probe, tokio::runtime::Handle::current()).unwrap();
    wait_link(&engine).await;
    let before = std::fs::metadata(&air.source_file)
        .unwrap()
        .modified()
        .unwrap();
    let original = std::fs::read(&air.source_file).unwrap();
    engine.add(&air.torrent_file, tmp.path()).await.unwrap();
    assert!(engine.remove(&air.hash, true).await.is_err());

    let magnet =
        Magnet::from_id20(incoming.hash.parse().unwrap(), vec![tracker.url()], None).to_string();
    let preview = engine
        .preview(Source::Magnet(magnet.clone()), None)
        .await
        .unwrap();
    assert_eq!(preview.info_hash, incoming.hash);
    assert_eq!(preview.files[0].length, incoming.len);
    let output = tmp.path().join("intake");
    let mut request = intake(Source::Magnet(magnet), output.clone());
    request.only_files = Some(vec![preview.files[0].index]);
    request.ratio_limit = Some(0.5);
    engine.add_request(request).await.unwrap();
    wait_until("both torrents are active in their sessions", 30, || {
        row(&engine, &air.hash).state == SeedState::Seeding && row(&engine, &incoming.hash).finished
    })
    .await;
    assert_eq!(
        std::fs::read(output.join(incoming.source_file.file_name().unwrap())).unwrap(),
        std::fs::read(&incoming.source_file).unwrap()
    );
    assert_eq!(
        engine.files(&incoming.hash).unwrap()[0].have_bytes,
        incoming.len
    );
    let (haves, count) = engine.haves(&incoming.hash).unwrap();
    assert!(count > 0 && haves[0] == 255, "{count}: {haves:?}");
    assert_eq!(row(&engine, &incoming.hash).kind, Kind::Intake);
    assert_eq!(row(&engine, &air.hash).kind, Kind::Air);
    wait_until("sample includes reception and disk bytes", 5, || {
        let history = engine.history(bolttorrent_core::ChartSpan::HalfHour);
        history.down.iter().any(|&bytes| bytes > 0) && history.disk.iter().any(|&bytes| bytes > 0)
    })
    .await;
    assert_eq!(std::fs::read(&air.source_file).unwrap(), original);
    assert_eq!(
        std::fs::metadata(&air.source_file)
            .unwrap()
            .modified()
            .unwrap(),
        before
    );

    // Keep BitTorrent's announce from pointing the downloader at the original seed.
    tracker.peers.lock().remove(&incoming.hash);
    source.stop().await;
    let (leecher, _) = start_fetch(&engine, &incoming, tmp.path().join("ratio-leecher")).await;
    wait_until("ratio stop", 20, || {
        row(&engine, &incoming.hash).state == SeedState::Done
    })
    .await;
    leecher.stop().await;
    let done = row(&engine, &incoming.hash);
    assert_eq!(done.pause_reason, Some(PauseReason::Ratio));
    assert!(done.uploaded_bytes >= incoming.len / 2);
    assert_eq!(
        engine
            .events()
            .iter()
            .filter(|e| e.kind == EventKind::RatioReached && e.scope == Some(Kind::Intake))
            .count(),
        1
    );
    engine.set_paused(&incoming.hash, false).await.unwrap();
    wait_until("unlimited seeding after manual resume", 5, || {
        let row = row(&engine, &incoming.hash);
        row.ratio_limit.is_none() && row.state == SeedState::Seeding
    })
    .await;
    engine.shutdown().await;
}

#[tokio::test]
async fn air_network_settings_reject_lsd_and_upnp() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = test_config(tmp.path());
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, false),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    for (lsd, upnp) in [(true, false), (false, true)] {
        let error = engine
            .set_network(Kind::Air, true, true, lsd, upnp)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "LSD and UPnP are not available on Air: they would bypass the adapter"
        );
    }
    assert_eq!(engine.network(), (false, false));
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn intake_waits_and_retries_then_restores_legacy_fastresume_without_air() {
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let torrent = make_single(tmp.path(), 1, &tracker).await;
    let cfg = test_config(tmp.path());
    let probe = FakeProbe::new(&cfg.interface, false);
    let start = || {
        Engine::start(
            cfg.clone(),
            probe.clone(),
            tokio::runtime::Handle::current(),
        )
        .unwrap()
    };

    let engine = start();
    engine
        .add_request(intake(
            Source::File(torrent.torrent_file.clone()),
            tmp.path().to_owned(),
        ))
        .await
        .unwrap();
    wait_until("verified Intake data", 15, || {
        row(&engine, &torrent.hash).finished
    })
    .await;
    engine.shutdown().await;
    drop(engine);

    let persistence = cfg.data_dir().join("session-intake");
    let legacy = cfg.data_dir().join("session");
    // the stopped session may still hold a file for a moment; Windows refuses the rename until it lets go
    let mut tries = 0;
    while let Err(e) = std::fs::rename(&persistence, &legacy) {
        tries += 1;
        assert!(tries < 40, "could not rename the Intake storage: {e}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    std::fs::write(&persistence, b"temporarily blocks Intake storage").unwrap();
    let bitmap_path = legacy.join(format!("{}.bitv", torrent.hash));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&bitmap_path)
        .unwrap();
    file.set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000_000))
        .unwrap();
    let modified = file.metadata().unwrap().modified().unwrap();
    drop(file);
    let announces = tracker.announces_for(&torrent.hash).len();

    let restored = start();
    wait_until("Intake startup error", 10, || {
        matches!(restored.snapshot().intake_link, IntakeLink::Error { .. })
    })
    .await;
    assert_eq!(
        row(&restored, &torrent.hash).state,
        SeedState::WaitingNetwork
    );
    assert!(
        restored
            .events()
            .iter()
            .any(|e| { e.kind == EventKind::SessionError && e.scope == Some(Kind::Intake) })
    );
    std::fs::remove_file(&persistence).unwrap();

    wait_until("Intake seeding after retry", 15, || {
        restored.snapshot().intake_link.is_up()
            && row(&restored, &torrent.hash).state == SeedState::Seeding
    })
    .await;
    assert!(!restored.snapshot().link.is_up());
    wait_until("Intake announcing without the adapter", 10, || {
        tracker.announces_for(&torrent.hash).len() > announces
    })
    .await;
    assert!(!bitmap_path.exists());
    assert_eq!(
        std::fs::metadata(persistence.join(bitmap_path.file_name().unwrap()))
            .unwrap()
            .modified()
            .unwrap(),
        modified,
        "the old bitmap is reused"
    );
    restored.shutdown().await;
}

/// A cross-seed of the same release from another tracker (another hash, the same file names)
/// must not be downloaded over the files Air seeds, nor delete them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_never_targets_files_seeded_in_air() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let air_dir = tmp.path().join("real").join("payload");
    std::fs::create_dir_all(&air_dir).unwrap();
    let air = make_single(&air_dir, 1, &tracker).await;
    let original = std::fs::read(&air.source_file).unwrap();

    // the same file name with other bytes: another torrent
    let other_dir = tmp.path().join("other");
    std::fs::create_dir_all(&other_dir).unwrap();
    let twin = other_dir.join(air.source_file.file_name().unwrap());
    std::fs::write(&twin, noise(77, 800_000)).unwrap();
    let created = create_torrent(
        &twin,
        CreateTorrentOptions {
            name: None,
            trackers: vec![tracker.url()],
            piece_length: Some(64 * 1024),
            ..Default::default()
        },
        &BlockingSpawner::new(2),
    )
    .await
    .unwrap();
    let twin_torrent = tmp.path().join("twin.torrent");
    std::fs::write(&twin_torrent, created.as_bytes().unwrap()).unwrap();

    let cfg = test_config(tmp.path());
    let probe = FakeProbe::new(&cfg.interface, true);
    let engine = Engine::start(cfg, probe, tokio::runtime::Handle::current()).unwrap();
    wait_link(&engine).await;
    engine.add(&air.torrent_file, &air_dir).await.unwrap();

    let err = engine
        .add_request(intake(Source::File(twin_torrent.clone()), air_dir.clone()))
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("being seeded in Air"),
        "{err:#}"
    );
    // the same path spelled with other letter case and slashes is still the same file
    let shouted = PathBuf::from(air_dir.to_string_lossy().to_uppercase().replace('\\', "/"));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let junction = std::process::Command::new("cmd.exe")
            .args(["/D", "/C", "mklink", "/J", "alias", "real"])
            .current_dir(tmp.path())
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .output()
            .unwrap();
        assert!(junction.status.success(), "{junction:?}");
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink("real", tmp.path().join("alias")).unwrap();
    let aliased = tmp.path().join("alias").join("payload");
    assert_eq!(
        std::fs::canonicalize(&aliased).unwrap(),
        std::fs::canonicalize(&air_dir).unwrap()
    );
    let error = engine
        .add_request(intake(Source::File(twin_torrent.clone()), aliased))
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("being seeded in Air"),
        "{error:#}"
    );

    assert!(
        engine
            .add_request(intake(Source::File(twin_torrent.clone()), shouted))
            .await
            .is_err()
    );
    // another folder is fine
    let hash = engine
        .add_request(intake(Source::File(twin_torrent), tmp.path().join("dl")))
        .await
        .unwrap();
    engine.remove(&hash, true).await.unwrap();
    assert_eq!(std::fs::read(&air.source_file).unwrap(), original);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn air_never_takes_a_file_targeted_by_intake() {
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let tor = make_single(tmp.path(), 1, &tracker).await;
    let air = create_torrent(
        &tor.source_file,
        CreateTorrentOptions {
            private: true,
            ..Default::default()
        },
        &BlockingSpawner::new(1),
    )
    .await
    .unwrap();
    let air_file = tmp.path().join("air.torrent");
    std::fs::write(&air_file, air.as_bytes().unwrap()).unwrap();

    let cfg = test_config(tmp.path());
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, false),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    let hash = engine
        .add_request(intake(
            Source::File(tor.torrent_file),
            tmp.path().to_owned(),
        ))
        .await
        .unwrap();
    let error = engine.add(&air_file, tmp.path()).await.unwrap_err();
    let text = format!("{error:#}");
    assert!(text.contains("the download \"payload-1.bin\""), "{text}");
    assert!(
        text.contains("Remove it from the list first and keep its files"),
        "{text}"
    );
    engine.remove(&hash, false).await.unwrap();
    engine.add(&air_file, tmp.path()).await.unwrap();
    assert!(tor.source_file.is_file());
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn download_queue_fills_free_slots_and_respects_manual_pause() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let cfg = test_config(tmp.path());
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, true),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;
    let mut torrents = Vec::new();
    for i in 1..=4 {
        let tor = make_single(tmp.path(), i, &tracker).await;
        engine
            .add_request(intake(
                Source::File(tor.torrent_file.clone()),
                tmp.path().join("intake"),
            ))
            .await
            .unwrap();
        torrents.push(tor);
    }
    wait_until("three download slots", 10, || {
        torrents[..3]
            .iter()
            .all(|t| row(&engine, &t.hash).state == SeedState::Downloading)
    })
    .await;
    assert_eq!(row(&engine, &torrents[3].hash).state, SeedState::Queued);
    assert!(tracker.announces_for(&torrents[3].hash).is_empty());

    let source = serve(&torrents[0], &tracker).await;
    wait_until("download completion releases a slot", 25, || {
        row(&engine, &torrents[0].hash).finished
            && row(&engine, &torrents[3].hash).state == SeedState::Downloading
    })
    .await;
    engine.set_paused(&torrents[1].hash, true).await.unwrap();
    engine.set_max_active(4).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(row(&engine, &torrents[1].hash).state, SeedState::Paused);
    assert_eq!(
        row(&engine, &torrents[1].hash).pause_reason,
        Some(PauseReason::Manual)
    );
    assert!(
        engine
            .events()
            .iter()
            .any(|e| e.kind == EventKind::DownloadDone
                && e.info_hash.as_deref() == Some(&torrents[0].hash))
    );
    source.stop().await;
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn upload_total_survives_pause_and_resumes_accumulating() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let tor = make_single(tmp.path(), 1, &tracker).await;
    let cfg = test_config(tmp.path());
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, true),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;
    engine.add(&tor.torrent_file, tmp.path()).await.unwrap();
    wait_until("ready to seed", 10, || {
        row(&engine, &tor.hash).state == SeedState::Seeding
    })
    .await;
    fetch(&engine, &tor, tmp.path().join("first")).await;
    let before = row(&engine, &tor.hash).uploaded_bytes;
    engine.set_paused(&tor.hash, true).await.unwrap();
    let paused = row(&engine, &tor.hash).uploaded_bytes;
    assert!(paused >= before && paused >= tor.len);
    assert_eq!(row(&engine, &tor.hash).state, SeedState::Paused);
    engine.set_paused(&tor.hash, false).await.unwrap();
    assert!(row(&engine, &tor.hash).uploaded_bytes >= paused);
    fetch(&engine, &tor, tmp.path().join("second")).await;
    wait_until("second upload accumulated", 10, || {
        row(&engine, &tor.hash).uploaded_bytes >= paused + tor.len
    })
    .await;
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn adapter_events_are_logged_once_per_transition() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = test_config(tmp.path());
    let probe = FakeProbe::new(&cfg.interface, true);
    let engine = Engine::start(cfg, probe.clone(), tokio::runtime::Handle::current()).unwrap();
    wait_link(&engine).await;
    probe.up.store(false, Ordering::SeqCst);
    wait_until("adapter lost", 10, || {
        matches!(engine.snapshot().link, Link::Waiting { .. })
    })
    .await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    probe.up.store(true, Ordering::SeqCst);
    wait_link(&engine).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;

    let events = engine.events();
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind == EventKind::AdapterLost)
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind == EventKind::AdapterBack)
            .count(),
        1
    );
    assert_eq!(events[0].kind, EventKind::AdapterBack);
    assert_eq!(events[1].kind, EventKind::AdapterLost);
    assert!(events.iter().all(|e| e.scope == Some(Kind::Air)));
    assert!(engine.snapshot().events_rev >= 2);
    assert!(tmp.path().join("bolttorrent-data/events.json").is_file());
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn explicit_session_restore_reuses_fastresume_without_auto_adding_torrents() {
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let torrent = make_single(tmp.path(), 1, &tracker).await;
    let persistence = tmp.path().join("session-data");
    let options = |disable_persistence_restore| SessionOptions {
        fastresume: true,
        disable_persistence_restore,
        persistence: Some(SessionPersistenceConfig::Json {
            folder: Some(persistence.clone()),
        }),
        ..local_peer_options()
    };
    let add = async |session: &Arc<Session>| {
        let handle = session
            .add_torrent(
                AddTorrent::from_bytes(std::fs::read(&torrent.torrent_file).unwrap()),
                Some(AddTorrentOptions {
                    paused: true,
                    overwrite: true,
                    ..Default::default()
                }),
            )
            .await
            .unwrap()
            .into_handle()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), handle.wait_until_initialized())
            .await
            .unwrap()
            .unwrap();
        assert!(handle.stats().finished);
    };
    {
        let old = Session::new_with_opts(tmp.path().to_owned(), options(false))
            .await
            .unwrap();
        add(&old).await;
        old.stop().await;
    }
    // Dropping the old session flushes its bitfield in the background; let that write land
    // before the file is stamped, or it would change the time checked below.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let bitfield = std::fs::read_dir(&persistence)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|ext| ext == "bitv"))
        .unwrap();
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&bitfield)
        .unwrap();
    file.set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000_000))
        .unwrap();
    let modified = file.metadata().unwrap().modified().unwrap();
    drop(file);

    let restored = Session::new_with_opts(tmp.path().to_owned(), options(true))
        .await
        .unwrap();
    assert_eq!(restored.with_torrents(|torrents| torrents.count()), 0);
    add(&restored).await;
    assert_eq!(
        std::fs::metadata(bitfield).unwrap().modified().unwrap(),
        modified,
        "an unchanged bitmap should have been read rather than recomputed"
    );
    restored.stop().await;
}

/// A port nobody has, and below those Windows gives to outgoing connections: the other tests of
/// this file make hundreds of them, and one took the port before the engine opened it.
fn free_port() -> u16 {
    use std::sync::atomic::AtomicU16;
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let start = 20_000 + (std::process::id() % 20_000) as u16;
    loop {
        let port = start + NEXT.fetch_add(1, Ordering::SeqCst);
        if std::net::TcpListener::bind(("0.0.0.0", port)).is_ok() {
            return port;
        }
    }
}

/// A port set in config.toml is the one that is open: the window's box used to say "saved"
/// about another one that nothing ever opened.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_port_of_config_toml_is_not_changed_by_the_window() {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = test_config(tmp.path());
    cfg.intake_listen_port = free_port();
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, true),
        tokio::runtime::Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;
    let (air, intake) = (air_port(&engine), cfg.intake_listen_port);
    assert_eq!(engine.fixed_ports(), (None, Some(intake)));
    let before = engine.snapshot().settings.clone();
    let err = engine
        .set_ports(Some(i64::from(air)), Some(i64::from(free_port())))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("config.toml (intake_listen_port"), "{err:#}");
    assert_eq!(engine.snapshot().settings.intake_port, before.intake_port);
    // The other session's port still changes.
    let next = free_port();
    engine
        .set_ports(Some(i64::from(next)), before.intake_port.map(i64::from).or(Some(intake.into())))
        .await
        .unwrap();
    wait_link(&engine).await;
    assert_eq!(air_port(&engine), next);
    assert_eq!(intake_port(&engine), intake);
    engine.shutdown().await;
}
