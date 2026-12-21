//! Protocol encryption, super seeding and web seeds between sessions on the loopback
//! interface.

use std::{
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use crate::{
    AddTorrent, AddTorrentOptions, ConnectionOptions, CreateTorrentOptions, EncryptionMode,
    ListenerMode, ListenerOptions, PeerStatsFilter, PeerStatsFilterState, Session, SessionOptions,
    tests::test_util::create_new_file_with_random_content, torrent_state::ManagedTorrentHandle,
};

async fn session(dir: &Path, encryption: EncryptionMode) -> Arc<Session> {
    session_over(dir, encryption, false).await
}

/// A loopback session; with `utp` it listens and connects over uTP only.
async fn session_over(dir: &Path, encryption: EncryptionMode, utp: bool) -> Arc<Session> {
    Session::new_with_opts(
        dir.to_owned(),
        SessionOptions {
            dht: None,
            disable_trackers: true,
            disable_local_service_discovery: true,
            listen: Some(ListenerOptions {
                mode: if utp {
                    ListenerMode::UtpOnly
                } else {
                    ListenerMode::TcpOnly
                },
                listen_addr: (Ipv4Addr::LOCALHOST, 0).into(),
                ipv4_only: true,
                ..Default::default()
            }),
            connect: Some(ConnectionOptions {
                enable_tcp: !utp,
                ..Default::default()
            }),
            ipv4_only: true,
            encryption,
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

/// A seeding session with one random file of `pieces` pieces of 16 KiB.
async fn seeder(
    dir: &Path,
    encryption: EncryptionMode,
    pieces: usize,
) -> (Arc<Session>, ManagedTorrentHandle, bytes::Bytes, PathBuf) {
    seeder_over(dir, encryption, pieces, false).await
}

async fn seeder_over(
    dir: &Path,
    encryption: EncryptionMode,
    pieces: usize,
    utp: bool,
) -> (Arc<Session>, ManagedTorrentHandle, bytes::Bytes, PathBuf) {
    let file = dir.join("data.bin");
    create_new_file_with_random_content(&file, pieces * 16384 - 1000);
    let session = session_over(dir, encryption, utp).await;
    let (torrent, handle) = session
        .create_and_serve_torrent(
            &file,
            CreateTorrentOptions {
                piece_length: Some(16384),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    handle.wait_until_initialized().await.unwrap();
    (session, handle, torrent.as_bytes().unwrap(), file)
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

/// (connections seen, of them encrypted) over every peer of the torrent.
fn connection_counts(handle: &ManagedTorrentHandle) -> (u32, u32) {
    let snap = handle
        .live()
        .unwrap()
        .per_peer_stats_snapshot(PeerStatsFilter {
            state: PeerStatsFilterState::All,
        });
    snap.peers.values().fold((0, 0), |(all, enc), p| {
        (
            all + p.counters.connections + p.counters.incoming_connections,
            enc + p.counters.encrypted_connections,
        )
    })
}

/// Transfers a small torrent from a seeder to a leecher with these modes. Returns the
/// (seeder, leecher) connection counts, or None when it did not finish in `within`.
async fn transfer(
    seed_mode: EncryptionMode,
    leech_mode: EncryptionMode,
    within: Duration,
) -> Option<((u32, u32), (u32, u32))> {
    transfer_over(seed_mode, leech_mode, within, false).await
}

async fn transfer_over(
    seed_mode: EncryptionMode,
    leech_mode: EncryptionMode,
    within: Duration,
    utp: bool,
) -> Option<((u32, u32), (u32, u32))> {
    let seed_dir = tempfile::tempdir().unwrap();
    let leech_dir = tempfile::tempdir().unwrap();
    let (seed_session, seed_handle, torrent, file) =
        seeder_over(seed_dir.path(), seed_mode, 20, utp).await;
    let leech_session = session_over(leech_dir.path(), leech_mode, utp).await;
    let handle = leech(
        &leech_session,
        torrent,
        leech_dir.path(),
        vec![seed_session.listen_addr().unwrap()],
    )
    .await;
    let done = tokio::time::timeout(within, handle.wait_until_completed()).await;
    let result = match done {
        Ok(r) => {
            r.unwrap();
            assert_eq!(
                std::fs::read(leech_dir.path().join("data.bin")).unwrap(),
                std::fs::read(&file).unwrap()
            );
            Some((connection_counts(&seed_handle), connection_counts(&handle)))
        }
        Err(_) => {
            assert_eq!(handle.stats().progress_bytes, 0);
            None
        }
    };
    leech_session.stop().await;
    seed_session.stop().await;
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn encryption_require_and_prefer_interoperate() {
    use EncryptionMode::*;
    let long = Duration::from_secs(60);

    // Outgoing "prefer" to incoming "require": RC4 both ways.
    let (seed, leech) = transfer(Require, Prefer, long).await.unwrap();
    assert!(seed.1 >= 1 && seed.1 == seed.0, "seeder saw {seed:?}");
    assert!(leech.1 >= 1, "leecher saw {leech:?}");

    // Outgoing "require" to incoming "prefer".
    let (seed, leech) = transfer(Prefer, Require, long).await.unwrap();
    assert!(seed.1 >= 1 && leech.1 >= 1 && leech.1 == leech.0);

    // The same over uTP.
    let (seed, leech) = transfer_over(Require, Prefer, long, true).await.unwrap();
    assert!(seed.1 >= 1 && seed.1 == seed.0 && leech.1 >= 1, "{seed:?} {leech:?}");

    // "prefer" falls back to a plain connection to a peer that does not encrypt.
    let (seed, leech) = transfer(Off, Prefer, long).await.unwrap();
    assert_eq!((seed.1, leech.1), (0, 0));
    assert!(seed.0 >= 1);

    // "allow" starts plain.
    let (seed, _) = transfer(Allow, Allow, long).await.unwrap();
    assert_eq!(seed.1, 0);

    // A peer that never encrypts cannot reach one that requires it.
    assert!(
        transfer(Require, Off, Duration::from_secs(4))
            .await
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn super_seeding_uploads_each_piece_about_once() {
    const PIECES: usize = 96;
    crate::tests::test_util::setup_test_logging();
    let seed_dir = tempfile::tempdir().unwrap();
    let (seed_session, seed_handle, torrent, file) =
        seeder(seed_dir.path(), EncryptionMode::Prefer, PIECES).await;
    seed_handle.set_super_seeding(true);
    assert!(seed_handle.super_seeding());
    let total = std::fs::metadata(&file).unwrap().len();

    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let a = session(dirs[0].path(), EncryptionMode::Prefer).await;
    let b = session(dirs[1].path(), EncryptionMode::Prefer).await;
    let seed_addr = seed_session.listen_addr().unwrap();
    let (a_addr, b_addr) = (a.listen_addr().unwrap(), b.listen_addr().unwrap());
    let ha = leech(&a, torrent.clone(), dirs[0].path(), vec![seed_addr, b_addr]).await;
    let hb = leech(&b, torrent, dirs[1].path(), vec![seed_addr, a_addr]).await;

    tokio::time::timeout(Duration::from_secs(90), async {
        ha.wait_until_completed().await.unwrap();
        hb.wait_until_completed().await.unwrap();
    })
    .await
    .expect("both leechers finish");
    for dir in &dirs {
        assert_eq!(
            std::fs::read(dir.path().join("data.bin")).unwrap(),
            std::fs::read(&file).unwrap()
        );
    }

    let seeded = seed_handle.stats().uploaded_bytes;
    let traded = ha.stats().uploaded_bytes + hb.stats().uploaded_bytes;
    tracing::info!(
        seeded,
        traded,
        total,
        ratio = seeded as f64 / total as f64,
        "super seeding"
    );
    // Every piece left the seed at least once; duplicates are rare.
    assert!(seeded >= total, "seeded {seeded} of {total}");
    assert!(
        seeded <= total * 5 / 4,
        "the seed uploaded {seeded} bytes for a {total} byte torrent"
    );
    // The leechers got the rest from each other.
    assert!(traded >= total / 2, "leechers traded {traded} bytes");

    // Off again: back to normal.
    seed_handle.set_super_seeding(false);
    assert!(!seed_handle.super_seeding());

    for s in [a, b, seed_session] {
        s.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn super_seeding_serves_a_lone_leecher() {
    // With nobody to pass pieces on to, the next piece follows the leecher's own HAVE.
    let seed_dir = tempfile::tempdir().unwrap();
    let (seed_session, seed_handle, torrent, file) =
        seeder(seed_dir.path(), EncryptionMode::Prefer, 24).await;
    seed_handle.set_super_seeding(true);
    let dir = tempfile::tempdir().unwrap();
    let leecher = session(dir.path(), EncryptionMode::Prefer).await;
    let handle = leech(
        &leecher,
        torrent,
        dir.path(),
        vec![seed_session.listen_addr().unwrap()],
    )
    .await;
    tokio::time::timeout(Duration::from_secs(60), handle.wait_until_completed())
        .await
        .expect("the leecher finishes")
        .unwrap();
    let total = std::fs::metadata(&file).unwrap().len();
    assert_eq!(seed_handle.stats().uploaded_bytes, total);
    leecher.stop().await;
    seed_session.stop().await;
}

mod web {
    use axum::{
        Router,
        extract::{Path, State},
        http::{HeaderMap, StatusCode, header},
        response::{IntoResponse, Response},
        routing::get,
    };

    use super::*;

    #[derive(Clone)]
    struct Files {
        root: PathBuf,
        served: Arc<AtomicUsize>,
        failed: Arc<AtomicUsize>,
    }

    async fn serve(
        State(files): State<Files>,
        Path(path): Path<String>,
        headers: HeaderMap,
    ) -> Response {
        files.served.fetch_add(1, Ordering::Relaxed);
        let Ok(data) = std::fs::read(files.root.join(&path)) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let Some((from, to)) = headers
            .get(header::RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("bytes="))
            .and_then(|v| v.split_once('-'))
        else {
            return (StatusCode::OK, data).into_response();
        };
        let from: usize = from.parse().unwrap();
        let to = to.parse::<usize>().unwrap().min(data.len() - 1);
        (
            StatusCode::PARTIAL_CONTENT,
            [(
                header::CONTENT_RANGE,
                format!("bytes {from}-{to}/{}", data.len()),
            )],
            data[from..=to].to_vec(),
        )
            .into_response()
    }

    async fn broken(State(files): State<Files>) -> StatusCode {
        files.failed.fetch_add(1, Ordering::Relaxed);
        StatusCode::INTERNAL_SERVER_ERROR
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn web_seed_alone_completes_a_download() {
        let src = tempfile::tempdir().unwrap();
        let release = src.path().join("Release");
        std::fs::create_dir_all(release.join("sub")).unwrap();
        create_new_file_with_random_content(&release.join("a.bin"), 100_000);
        create_new_file_with_random_content(&release.join("sub").join("b c.bin"), 150_001);

        let files = Files {
            root: src.path().to_owned(),
            served: Default::default(),
            failed: Default::default(),
        };
        let app = Router::new()
            .route("/files/{*path}", get(serve))
            .route("/broken/{*path}", get(broken))
            .with_state(files.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        let torrent = crate::create_torrent(
            &release,
            CreateTorrentOptions {
                piece_length: Some(16384),
                web_seeds: vec![
                    format!("http://127.0.0.1:{port}/broken/"),
                    format!("http://127.0.0.1:{port}/files/"),
                ],
                ..Default::default()
            },
            &crate::spawn_utils::BlockingSpawner::new(1),
        )
        .await
        .unwrap();

        let out = tempfile::tempdir().unwrap();
        let session = session(out.path(), EncryptionMode::Prefer).await;
        let handle = leech(&session, torrent.as_bytes().unwrap(), out.path(), Vec::new()).await;
        assert_eq!(handle.web_seeds().len(), 2);
        tokio::time::timeout(Duration::from_secs(60), handle.wait_until_completed())
            .await
            .expect("the download completes from the web seed")
            .unwrap();

        for name in ["a.bin", "sub/b c.bin"] {
            assert_eq!(
                std::fs::read(out.path().join(name)).unwrap(),
                std::fs::read(release.join(name)).unwrap(),
                "{name}"
            );
        }
        let stats = handle.stats();
        assert_eq!(stats.progress_bytes, stats.total_bytes);
        assert!(files.served.load(Ordering::Relaxed) > 0);
        // The broken one backed off after its first failures instead of being hammered.
        let failed = files.failed.load(Ordering::Relaxed);
        assert!(failed <= 9, "the broken web seed was asked {failed} times");

        // BoltTorrent's HTTP sources: both kinds are replaced at run time, each in its own list.
        session
            .update_web_seeds(
                &handle,
                vec![format!("http://127.0.0.1:{port}/files/")],
                vec![format!("http://127.0.0.1:{port}/seed.php"), "ftp://x/".into()],
            )
            .await
            .unwrap();
        assert_eq!(handle.web_seeds().len(), 1);
        assert_eq!(
            handle.http_seeds(),
            vec![url::Url::parse(&format!("http://127.0.0.1:{port}/seed.php")).unwrap()]
        );

        session.stop().await;
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn seed_only_torrent_never_asks_web_seeds() {
        let src = tempfile::tempdir().unwrap();
        let file = src.path().join("x.bin");
        create_new_file_with_random_content(&file, 40_000);
        let hits = Arc::new(AtomicUsize::new(0));
        let app = Router::new().route(
            "/{*path}",
            get({
                let hits = hits.clone();
                move || async move {
                    hits.fetch_add(1, Ordering::Relaxed);
                    StatusCode::NOT_FOUND
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let torrent = crate::create_torrent(
            &file,
            CreateTorrentOptions {
                piece_length: Some(16384),
                web_seeds: vec![format!("http://127.0.0.1:{port}/")],
                ..Default::default()
            },
            &crate::spawn_utils::BlockingSpawner::new(1),
        )
        .await
        .unwrap();
        let out = tempfile::tempdir().unwrap();
        let session = session(out.path(), EncryptionMode::Prefer).await;
        let handle = session
            .add_torrent(
                AddTorrent::from_bytes(torrent.as_bytes().unwrap()),
                Some(AddTorrentOptions {
                    output_folder: Some(out.path().to_str().unwrap().to_owned()),
                    seed_only: true,
                    overwrite: true,
                    ..Default::default()
                }),
            )
            .await
            .unwrap()
            .into_handle()
            .unwrap();
        let _ = handle.wait_until_initialized().await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(hits.load(Ordering::Relaxed), 0);
        session.stop().await;
        server.abort();
    }
}
