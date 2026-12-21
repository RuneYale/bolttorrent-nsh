//! End-to-end tests of Intake's network extras (qBittorrent 5.3): the embedded tracker
//! serving two rqbit sessions, anonymous mode on the wire, trackers added to new downloads.
//! Everything runs on 127.0.0.1. Air's adapter is "down" in these tests, so the loopback
//! address is Intake's alone.
#![cfg(any(windows, target_os = "macos"))]

mod common;

use std::{sync::Arc, time::Duration};

use common::*;
use librqbit::{
    AddTorrent, AddTorrentOptions, CreateTorrentOptions, Session, SessionOptions, create_torrent,
    spawn_utils::BlockingSpawner,
};
use parking_lot::Mutex;
use bolttorrent_core::{EncryptionMode, Engine, NetExtras, Source, store::Store};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    runtime::Handle,
};

async fn engine_with(dir: &std::path::Path, edit: impl FnOnce(&mut Store)) -> Engine {
    let cfg = test_config(dir);
    let mut store = Store::load(cfg.data_dir().join("seeds.json")).unwrap();
    edit(&mut store);
    store.save().unwrap();
    // Air's adapter is down: nothing of Air's is on 127.0.0.1.
    let probe = FakeProbe::new(&cfg.interface, false);
    let engine = Engine::start(cfg, probe, Handle::current()).unwrap();
    wait_until("Intake starts", 15, || {
        matches!(
            engine.snapshot().intake_link,
            bolttorrent_core::IntakeLink::Up { .. }
        )
    })
    .await;
    engine
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

async fn torrent_with_tracker(
    dir: &std::path::Path,
    url: String,
    private: bool,
) -> (Vec<u8>, String, Vec<u8>) {
    std::fs::create_dir_all(dir).unwrap();
    let data = noise(77, 600_000);
    let file = dir.join("netx.bin");
    std::fs::write(&file, &data).unwrap();
    let created = create_torrent(
        &file,
        CreateTorrentOptions {
            trackers: vec![url],
            piece_length: Some(64 * 1024),
            private,
            ..Default::default()
        },
        &BlockingSpawner::new(2),
    )
    .await
    .unwrap();
    (
        created.as_bytes().unwrap().to_vec(),
        created.as_info().info_hash.as_string(),
        data,
    )
}

/// A session that announces to trackers, on 127.0.0.1.
async fn tracker_session(dir: std::path::PathBuf) -> Arc<Session> {
    Session::new_with_opts(
        dir,
        SessionOptions {
            disable_trackers: false,
            ..local_peer_options()
        },
    )
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn embedded_tracker_brings_two_sessions_together() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let engine = engine_with(tmp.path(), |_| {}).await;
    let port = free_port();
    engine
        .set_net_extras(NetExtras {
            tracker_enabled: true,
            tracker_port: port,
            ..Default::default()
        })
        .await
        .unwrap();
    wait_until("the embedded tracker listens", 15, || {
        engine.net_extras().status.tracker_listening == Some(port)
    })
    .await;

    let url = format!("http://127.0.0.1:{port}/announce");
    let seed_dir = tmp.path().join("seeder");
    let (torrent, _hash, data) = torrent_with_tracker(&seed_dir, url, false).await;

    let seeder = tracker_session(seed_dir.clone()).await;
    let handle = seeder
        .add_torrent(
            AddTorrent::from_bytes(torrent.clone()),
            Some(AddTorrentOptions {
                overwrite: true,
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), handle.wait_until_completed())
        .await
        .unwrap()
        .unwrap();
    wait_until("the seeder announced", 15, || {
        engine.net_extras().status.tracker_peers == 1
    })
    .await;

    // The leecher knows no peer: only the embedded tracker can tell it about the seeder.
    let leech_dir = tmp.path().join("leecher");
    std::fs::create_dir_all(&leech_dir).unwrap();
    let leecher = tracker_session(leech_dir.clone()).await;
    let got = leecher
        .add_torrent(AddTorrent::from_bytes(torrent), None)
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), got.wait_until_completed())
        .await
        .expect("the leecher found the seeder through the embedded tracker")
        .unwrap();
    assert_eq!(std::fs::read(leech_dir.join("netx.bin")).unwrap(), data);
    let status = engine.net_extras().status;
    assert_eq!((status.tracker_torrents, status.tracker_peers), (1, 2));

    // Turned off, it stops listening.
    engine.set_net_extras(NetExtras::default()).await.unwrap();
    wait_until("the embedded tracker stops", 15, || {
        engine.net_extras().status.tracker_listening.is_none()
    })
    .await;
    leecher.stop().await;
    seeder.stop().await;
    engine.shutdown().await;
}

/// A tracker that keeps each request's head and sends every client to `peer`.
async fn recording_tracker(peer: u16) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/announce", listener.local_addr().unwrap());
    let heads = Arc::new(Mutex::new(Vec::new()));
    let log = heads.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                return;
            };
            let log = log.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 2048];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    let Ok(n) = s.read(&mut chunk).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                log.lock().push(String::from_utf8_lossy(&buf).into_owned());
                let mut body = b"d8:intervali1800e5:peers6:\x7f\x00\x00\x01".to_vec();
                body.extend_from_slice(&peer.to_be_bytes());
                body.push(b'e');
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(head.as_bytes()).await;
                let _ = s.write_all(&body).await;
            });
        }
    });
    (url, heads)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn anonymous_mode_sends_no_client_name_or_prefix() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let peer = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (url, heads) = recording_tracker(peer.local_addr().unwrap().port()).await;
    let engine = engine_with(tmp.path(), |s| {
        // The fake peer below speaks the plain protocol.
        s.settings.intake_encryption = EncryptionMode::Off;
        s.settings.net.anonymous = true;
    })
    .await;

    let src = tmp.path().join("src");
    let (torrent, hash, _) = torrent_with_tracker(&src, url, false).await;
    let file = tmp.path().join("anon.torrent");
    std::fs::write(&file, &torrent).unwrap();
    let downloads = tmp.path().join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    engine
        .add_request(intake(Source::File(file), downloads))
        .await
        .unwrap();

    // The peer Intake connects to sees the handshake and the extension handshake.
    let (mut s, _) = tokio::time::timeout(Duration::from_secs(20), peer.accept())
        .await
        .expect("Intake connected to the peer the tracker named")
        .unwrap();
    let mut hs = [0u8; 68];
    s.read_exact(&mut hs).await.unwrap();
    assert_eq!(&hs[1..20], b"BitTorrent protocol");
    let peer_id = &hs[48..68];
    assert!(
        peer_id.iter().all(u8::is_ascii_alphanumeric),
        "a peer id without a client prefix: {:?}",
        String::from_utf8_lossy(peer_id)
    );
    // Answer with extensions on, then read until the extension handshake comes.
    let mut answer = hs;
    answer[20..28].copy_from_slice(&[0, 0, 0, 0, 0, 0x10, 0, 0]);
    answer[48..68].copy_from_slice(b"-XX0001-123456789012");
    s.write_all(&answer).await.unwrap();
    let ext = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let len = s.read_u32().await.unwrap() as usize;
            let mut msg = vec![0u8; len];
            s.read_exact(&mut msg).await.unwrap();
            if len >= 2 && msg[0] == 20 && msg[1] == 0 {
                return msg[2..].to_vec();
            }
        }
    })
    .await
    .expect("an extension handshake");
    let ext = String::from_utf8_lossy(&ext).into_owned();
    assert!(ext.starts_with('d') && ext.contains("1:m"), "{ext}");
    assert!(
        !ext.contains("1:v"),
        "the client version is not sent: {ext}"
    );

    // The tracker got no User-Agent and the same prefix-less peer id.
    let heads = heads.lock().clone();
    assert!(!heads.is_empty());
    for head in &heads {
        assert!(
            !head.to_ascii_lowercase().contains("user-agent"),
            "no User-Agent: {head}"
        );
        assert!(
            head.contains(&format!("peer_id={}", String::from_utf8_lossy(peer_id))),
            "{head}"
        );
        assert!(!head.contains("&ip="), "{head}");
    }
    let _ = hash;
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trackers_are_added_to_new_public_downloads_only() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let engine = engine_with(tmp.path(), |s| {
        s.settings.net.add_trackers_enabled = true;
        s.settings.net.add_trackers =
            "udp://extra.example:6969/announce\n\nhttp://second.example/announce".into();
    })
    .await;
    let downloads = tmp.path().join("downloads");
    std::fs::create_dir_all(&downloads).unwrap();
    for (name, private) in [("public", false), ("private", true)] {
        let (torrent, hash, _) =
            torrent_with_tracker(&tmp.path().join(name), tracker.url(), private).await;
        let file = tmp.path().join(format!("{name}.torrent"));
        std::fs::write(&file, &torrent).unwrap();
        engine
            .add_request(intake(Source::File(file), downloads.join(name)))
            .await
            .unwrap();
        let rows = engine.trackers(&hash).unwrap();
        let got: Vec<(String, u32)> = rows.iter().map(|r| (r.url.clone(), r.tier)).collect();
        if private {
            assert_eq!(
                got,
                vec![(tracker.url(), 0)],
                "a private torrent keeps its own"
            );
        } else {
            assert_eq!(
                got,
                vec![
                    (tracker.url(), 0),
                    ("udp://extra.example:6969/announce".to_owned(), 1),
                    ("http://second.example/announce".to_owned(), 2),
                ]
            );
        }
    }
    engine.shutdown().await;
}
