//! BoltTorrent: downloads over I2P between sessions through the in-process SAM bridge and an
//! I2P tracker reached over it.

use std::{
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use i2p_sam::fake::{FakeI2pTracker, FakeSamBridge};

use crate::{
    AddTorrent, AddTorrentOptions, ConnectionKind, CreateTorrentOptions, ListenerOptions,
    PeerStatsFilter, PeerStatsFilterState, Session, SessionOptions, i2p::I2pOptions,
    tests::test_util::create_new_file_with_random_content, torrent_state::ManagedTorrentHandle,
};

const TRACKER: &str = "http://tracker.i2p/announce";

/// A session that listens on TCP on the loopback too (so a test sees that I2P torrents
/// don't use it) and has I2P through `bridge`.
async fn session(dir: &Path, bridge: &FakeSamBridge, mixed: bool) -> Arc<Session> {
    let s = Session::new_with_opts(
        dir.to_owned(),
        SessionOptions {
            dht: None,
            disable_local_service_discovery: true,
            listen: Some(ListenerOptions {
                listen_addr: (Ipv4Addr::LOCALHOST, 0).into(),
                ipv4_only: true,
                ..Default::default()
            }),
            ipv4_only: true,
            i2p: Some(I2pOptions {
                sam_host: "127.0.0.1".into(),
                sam_port: bridge.addr().port(),
                key_file: Some(dir.join("i2p.key")),
                mixed_mode: mixed,
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    for _ in 0..400 {
        if s.i2p_status().is_some_and(|st| st.connected) {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no I2P session: {:?}", s.i2p_status());
}

async fn seed(
    session: &Arc<Session>,
    dir: &Path,
    trackers: Vec<String>,
) -> (ManagedTorrentHandle, bytes::Bytes, PathBuf) {
    let file = dir.join("data.bin");
    create_new_file_with_random_content(&file, 24 * 16384 - 100);
    let (torrent, handle) = session
        .create_and_serve_torrent(
            &file,
            CreateTorrentOptions {
                piece_length: Some(16384),
                trackers,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    handle.wait_until_initialized().await.unwrap();
    (handle, torrent.as_bytes().unwrap(), file)
}

async fn leech(
    session: &Arc<Session>,
    torrent: bytes::Bytes,
    out: &Path,
    peers: Vec<SocketAddr>,
) -> ManagedTorrentHandle {
    session
        .add_torrent(
            AddTorrent::from_bytes(torrent),
            Some(AddTorrentOptions {
                output_folder: Some(out.to_str().unwrap().to_owned()),
                initial_peers: Some(peers),
                overwrite: true,
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap()
}

/// (stand-in address, connection kind, sources) of each peer that was connected.
fn peers(handle: &ManagedTorrentHandle) -> Vec<(SocketAddr, Option<ConnectionKind>, u8)> {
    let Some(live) = handle.live() else {
        return Vec::new();
    };
    let snap = live.per_peer_stats_snapshot(PeerStatsFilter {
        state: PeerStatsFilterState::All,
    });
    snap.peers
        .iter()
        .map(|(a, p)| (a.parse().unwrap(), p.conn_kind, p.sources))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn download_from_an_i2p_tracker_over_i2p_only() {
    crate::tests::test_util::setup_test_logging();
    let bridge = FakeSamBridge::start().await.unwrap();
    let tracker = FakeI2pTracker::start().await.unwrap();
    bridge.add_server("tracker.i2p", tracker.addr());

    let (sd, ld) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let seeder = session(sd.path(), &bridge, false).await;
    let leecher = session(ld.path(), &bridge, false).await;
    let (seed_handle, torrent, file) = seed(&seeder, sd.path(), vec![TRACKER.into()]).await;
    // The seeder's TCP address is given too: an I2P torrent without mixed mode must not use it.
    let handle = leech(
        &leecher,
        torrent,
        ld.path(),
        vec![seeder.listen_addr().unwrap()],
    )
    .await;
    tokio::time::timeout(Duration::from_secs(60), handle.wait_until_completed())
        .await
        .expect("the download over I2P did not finish")
        .unwrap();
    assert_eq!(
        std::fs::read(ld.path().join("data.bin")).unwrap(),
        std::fs::read(&file).unwrap()
    );

    // Only I2P peers, the seeder found through the tracker.
    let seen = peers(&handle);
    assert!(!seen.is_empty());
    for (addr, kind, sources) in &seen {
        assert!(crate::i2p::is_i2p_addr(addr), "{addr} is not an I2P peer");
        assert!(matches!(kind, None | Some(ConnectionKind::I2p)), "{kind:?}");
        assert_ne!(*sources & crate::PEER_SOURCE_TRACKER, 0);
    }
    assert!(peers(&seed_handle).iter().all(
        |(a, k, _)| crate::i2p::is_i2p_addr(a) && matches!(k, None | Some(ConnectionKind::I2p))
    ));
    let b32 = crate::i2p::b32_of(&seen[0].0).unwrap();
    assert_eq!(Some(b32), seeder.i2p_status().unwrap().b32);

    // What the tracker saw: our destination as ip=, the fake port, no client name, and a
    // peer ID of our own for I2P (never the one IP trackers and peers see).
    let announces = tracker.seen();
    assert!(announces.len() >= 2);
    let clearnet = [
        seed_handle.live().unwrap().peer_id().0.to_vec(),
        handle.live().unwrap().peer_id().0.to_vec(),
    ];
    for a in &announces {
        assert_eq!(a.peer_id.len(), 20);
        assert!(!clearnet.contains(&a.peer_id), "the clearnet peer ID went to I2P");
        let ip = a.ip.as_deref().unwrap();
        assert!(ip.ends_with(".i2p"));
        assert!(i2p_sam::Destination::from_b64(ip).is_ok());
        assert_eq!(a.port.as_deref(), Some("6881"));
        assert!(a.compact);
        assert!(
            !a.headers.iter().any(|h| h.starts_with("user-agent")),
            "{:?}",
            a.headers
        );
    }
    // Two sessions, each with its own key file.
    assert_eq!(bridge.session_destinations().len(), 2);
    assert!(sd.path().join("i2p.key").exists() && ld.path().join("i2p.key").exists());

    leecher.stop().await;
    seeder.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mixed_mode_decides_whether_ip_peers_are_used() {
    crate::tests::test_util::setup_test_logging();
    let bridge = FakeSamBridge::start().await.unwrap();
    // A tracker nobody answers for: the torrent is an I2P torrent all the same.
    let trackers = vec!["http://nobody.i2p/announce".to_owned()];

    // Mixed mode off: the TCP peer is not tried.
    let (sd, ld) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let seeder = session(sd.path(), &bridge, false).await;
    let leecher = session(ld.path(), &bridge, false).await;
    let (_h, torrent, _file) = seed(&seeder, sd.path(), trackers.clone()).await;
    let handle = leech(
        &leecher,
        torrent,
        ld.path(),
        vec![seeder.listen_addr().unwrap()],
    )
    .await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(handle.stats().progress_bytes, 0);
    assert!(peers(&handle).is_empty(), "{:?}", peers(&handle));
    leecher.stop().await;
    seeder.stop().await;

    // Mixed mode on: it downloads over TCP.
    let (sd, ld) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let seeder = session(sd.path(), &bridge, true).await;
    let leecher = session(ld.path(), &bridge, true).await;
    let (_h, torrent, file) = seed(&seeder, sd.path(), trackers).await;
    let handle = leech(
        &leecher,
        torrent,
        ld.path(),
        vec![seeder.listen_addr().unwrap()],
    )
    .await;
    tokio::time::timeout(Duration::from_secs(30), handle.wait_until_completed())
        .await
        .expect("mixed mode: no download over TCP")
        .unwrap();
    assert_eq!(
        std::fs::read(ld.path().join("data.bin")).unwrap(),
        std::fs::read(&file).unwrap()
    );
    // (Finished, the leecher has let the seeder go: the peer is no longer live.)
    assert!(
        peers(&handle)
            .iter()
            .any(|(a, _, _)| !crate::i2p::is_i2p_addr(a))
    );
    leecher.stop().await;
    seeder.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn i2p_pex_tells_leechers_about_each_other() {
    crate::tests::test_util::setup_test_logging();
    let bridge = FakeSamBridge::start().await.unwrap();
    // The tracker names only the seeder: the two leechers learn of each other by I2P PEX.
    let tracker = FakeI2pTracker::start_with(true).await.unwrap();
    bridge.add_server("tracker.i2p", tracker.addr());
    let dirs: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let seeder = session(dirs[0].path(), &bridge, false).await;
    // Slow, so that the leechers are still connected when the PEX messages go out (a
    // finished leecher lets the seeder go): `a` alone would need about 48 s.
    seeder
        .ratelimits
        .set_upload_bps(std::num::NonZeroU32::new(8 * 1024));
    let a = session(dirs[1].path(), &bridge, false).await;
    let b = session(dirs[2].path(), &bridge, false).await;
    let (_h, torrent, _file) = seed(&seeder, dirs[0].path(), vec![TRACKER.into()]).await;
    let ha = leech(&a, torrent.clone(), dirs[1].path(), Vec::new()).await;
    let b_b32 = b.i2p_status().unwrap().b32.unwrap();
    let a_b32 = a.i2p_status().unwrap().b32.unwrap();
    let from_pex = |h: &ManagedTorrentHandle, other: &str| {
        peers(h).iter().any(|(addr, _, sources)| {
            crate::i2p::b32_of(addr).as_deref() == Some(other)
                && sources & crate::PEER_SOURCE_PEX != 0
        })
    };
    let show = |h: &ManagedTorrentHandle| {
        peers(h)
            .iter()
            .map(|(addr, kind, sources)| {
                format!("{addr} {kind:?} {sources:#x} {:?}", crate::i2p::b32_of(addr))
            })
            .collect::<Vec<_>>()
    };

    // `a` comes alone and stays more than 10 s with only the seeder, so the seeder's first
    // look for it finds nobody; `b` comes after that. `a` still hears of `b` 10 s after `b`
    // came (it is looked at again every 10 s until it was told of someone), not a minute
    // later.
    let mut a_in = false;
    for _ in 0..240 {
        if peers(&ha).iter().any(|(addr, _, _)| crate::i2p::is_i2p_addr(addr)) {
            a_in = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(125)).await;
    }
    assert!(a_in, "a never reached the seeder: {:?}", show(&ha));
    tokio::time::sleep(Duration::from_secs(11)).await;
    let hb = leech(&b, torrent, dirs[2].path(), Vec::new()).await;

    // (a minute between looks would only tell `a` some 60 s after it came: past this wait)
    let mut found = false;
    for _ in 0..160 {
        if from_pex(&ha, &b_b32) {
            found = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert!(
        found,
        "a did not learn of b by I2P PEX; a's peers {:?}, b's peers {:?} (b learned of a: {})",
        show(&ha),
        show(&hb),
        from_pex(&hb, &a_b32)
    );
    a.stop().await;
    b.stop().await;
    seeder.stop().await;
}

/// An I2P torrent (mixed mode off) never uses its web seeds over the clearnet, and a `.i2p`
/// web seed is never asked (its name would go to DNS).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn i2p_torrents_never_use_web_seeds() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    crate::tests::test_util::setup_test_logging();
    let hits = Arc::new(AtomicUsize::new(0));
    let app = axum::Router::new().route(
        "/{*path}",
        axum::routing::get({
            let hits = hits.clone();
            move || async move {
                hits.fetch_add(1, Ordering::Relaxed);
                axum::http::StatusCode::NOT_FOUND
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move { axum::serve(listener, app).await });

    let bridge = FakeSamBridge::start().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("x.bin");
    create_new_file_with_random_content(&file, 40_000);
    let torrent = crate::create_torrent(
        &file,
        CreateTorrentOptions {
            piece_length: Some(16384),
            trackers: vec!["http://nobody.i2p/announce".into()],
            web_seeds: vec![format!("http://127.0.0.1:{port}/")],
            ..Default::default()
        },
        &crate::spawn_utils::BlockingSpawner::new(1),
    )
    .await
    .unwrap();
    let out = tempfile::tempdir().unwrap();
    let s = session(out.path(), &bridge, false).await;
    let handle = leech(&s, torrent.as_bytes().unwrap(), out.path(), Vec::new()).await;
    assert_eq!(handle.web_seeds().len(), 1);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(hits.load(Ordering::Relaxed), 0, "an I2P torrent asked a web seed");
    s.stop().await;
    server.abort();
}
