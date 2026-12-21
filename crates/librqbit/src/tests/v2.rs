//! BEP 52: v2 and hybrid torrents between two sessions on the loopback interface.

use std::{
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use crate::{
    AddTorrent, AddTorrentOptions, ConnectionOptions, CreateTorrentOptions, ListenerMode,
    ListenerOptions, Session, SessionOptions, TorrentFormat,
    tests::test_util::create_new_file_with_random_content, torrent_state::ManagedTorrentHandle,
};

async fn session(dir: &Path) -> Arc<Session> {
    Session::new_with_opts(
        dir.to_owned(),
        SessionOptions {
            dht: None,
            disable_trackers: true,
            disable_local_service_discovery: true,
            listen: Some(ListenerOptions {
                mode: ListenerMode::TcpOnly,
                listen_addr: (Ipv4Addr::LOCALHOST, 0).into(),
                ipv4_only: true,
                ..Default::default()
            }),
            connect: Some(ConnectionOptions::default()),
            ipv4_only: true,
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

/// A folder of files whose sizes need pad files between them in the v2 layout.
fn make_release(dir: &Path) -> PathBuf {
    let root = dir.join("Release");
    std::fs::create_dir_all(root.join("sub")).unwrap();
    create_new_file_with_random_content(&root.join("a.bin"), 5 * 16384 + 77);
    create_new_file_with_random_content(&root.join("small.txt"), 300);
    std::fs::write(root.join("empty"), b"").unwrap();
    create_new_file_with_random_content(&root.join("sub").join("b.bin"), 3 * 32768);
    create_new_file_with_random_content(&root.join("sub").join("c.bin"), 40_000);
    root
}

const FILES: [&str; 5] = ["a.bin", "small.txt", "empty", "sub/b.bin", "sub/c.bin"];

async fn seed(
    dir: &Path,
    format: TorrentFormat,
) -> (
    Arc<Session>,
    ManagedTorrentHandle,
    crate::CreateTorrentResult,
    PathBuf,
) {
    let root = make_release(dir);
    let session = session(dir).await;
    let (torrent, handle) = session
        .create_and_serve_torrent(
            &root,
            CreateTorrentOptions {
                piece_length: Some(32768),
                format,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    handle.wait_until_initialized().await.unwrap();
    assert_eq!(
        handle.stats().progress_bytes,
        handle.stats().total_bytes,
        "the seeder checked its files"
    );
    (session, handle, torrent, root)
}

async fn add(
    session: &Arc<Session>,
    add: AddTorrent<'static>,
    out: &Path,
    peer: SocketAddr,
) -> ManagedTorrentHandle {
    session
        .add_torrent(
            add,
            Some(AddTorrentOptions {
                output_folder: Some(out.to_str().unwrap().to_owned()),
                initial_peers: Some(vec![peer]),
                overwrite: true,
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap()
}

fn assert_same_files(from: &Path, to: &Path) {
    for f in FILES {
        assert_eq!(
            std::fs::read(to.join(f)).unwrap(),
            std::fs::read(from.join(f)).unwrap(),
            "{f}"
        );
    }
    // Pad files are never written.
    assert!(!to.join(".pad").exists());
    let names: Vec<_> = std::fs::read_dir(to)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(names.iter().all(|n| !n.starts_with(".pad")), "{names:?}");
}

async fn download(format: TorrentFormat, how: &str) {
    let seed_dir = tempfile::tempdir().unwrap();
    let leech_dir = tempfile::tempdir().unwrap();
    let (seed_session, _seed_handle, torrent, root) = seed(seed_dir.path(), format).await;
    let leech_session = session(leech_dir.path()).await;
    let out = leech_dir.path().join("out");
    let peer = seed_session.listen_addr().unwrap();
    let source = match how {
        "file" => AddTorrent::from_bytes(torrent.as_bytes().unwrap()),
        // The .torrent without `piece layers`: they come from the seeder (hash requests).
        "no-layers" => {
            let mut meta = torrent.meta.clone();
            meta.piece_layers = None;
            let mut b = Vec::new();
            bencode::bencode_serialize_to_writer(&meta, &mut b).unwrap();
            AddTorrent::from_bytes(b)
        }
        // A magnet with the v2 hash only: info dict by ut_metadata, layers by hash requests.
        "btmh" => AddTorrent::from_url(format!(
            "magnet:?xt=urn:btmh:1220{}",
            torrent.info_hash_v2().unwrap().as_string()
        )),
        "magnet" => AddTorrent::from_url(torrent.as_magnet().to_string()),
        other => panic!("{other}"),
    };
    let handle = add(&leech_session, source, &out, peer).await;
    tokio::time::timeout(Duration::from_secs(60), handle.wait_until_completed())
        .await
        .unwrap_or_else(|_| panic!("{format:?} via {how} did not complete"))
        .unwrap();
    assert_same_files(&root, &out);

    // The leecher's saved .torrent has every piece layer, so it can seed on its own. (A
    // hybrid torrent from a magnet is checked by its v1 hashes and keeps no layers.)
    let saved = handle.with_metadata(|m| m.torrent_bytes.clone()).unwrap();
    let parsed = librqbit_core::torrent_metainfo::torrent_from_bytes(&saved).unwrap();
    let mut info = parsed.info.data.clone().validate().unwrap();
    info.attach_piece_layers(parsed.piece_layers.as_ref())
        .unwrap();
    let from_magnet = matches!(how, "magnet" | "btmh");
    assert!(
        info.v2().unwrap().has_all_layers() || (format == TorrentFormat::Hybrid && from_magnet),
        "{how}"
    );

    leech_session.stop().await;
    seed_session.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_download_from_torrent_file() {
    download(TorrentFormat::V2, "file").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hybrid_download_from_torrent_file() {
    download(TorrentFormat::Hybrid, "file").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_piece_layers_come_from_peers() {
    download(TorrentFormat::V2, "no-layers").await;
    download(TorrentFormat::V2, "btmh").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hybrid_magnets_both_swarms() {
    // Both hashes in the link: the v1 swarm.
    download(TorrentFormat::Hybrid, "magnet").await;
    // Only the v2 hash: the seeder takes the connection on its v2 swarm hash.
    download(TorrentFormat::Hybrid, "btmh").await;
}

/// A v2 seeder whose file was changed after the torrent was made does not claim the
/// pieces that no longer match their merkle hashes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v2_check_finds_a_corrupted_block() {
    let dir = tempfile::tempdir().unwrap();
    let root = make_release(dir.path());
    let torrent = crate::create_torrent(
        &root,
        CreateTorrentOptions {
            piece_length: Some(32768),
            format: TorrentFormat::V2,
            ..Default::default()
        },
        &crate::spawn_utils::BlockingSpawner::new(1),
    )
    .await
    .unwrap();
    // One byte in the second 16 KiB block of sub/b.bin (its first piece).
    let path = root.join("sub").join("b.bin");
    let mut data = std::fs::read(&path).unwrap();
    data[16384 + 5] ^= 0xff;
    std::fs::write(&path, data).unwrap();

    let session = session(dir.path()).await;
    let handle = session
        .add_torrent(
            AddTorrent::from_bytes(torrent.as_bytes().unwrap()),
            Some(AddTorrentOptions {
                output_folder: Some(root.to_str().unwrap().to_owned()),
                overwrite: true,
                paused: true,
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    handle.wait_until_initialized().await.unwrap();
    let stats = handle.stats();
    assert_eq!(stats.total_bytes - stats.progress_bytes, 32768);
    session.stop().await;
}
