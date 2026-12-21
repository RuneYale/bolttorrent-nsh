//! BoltTorrent's peer rules between sessions on the loopback interface: rate limits that skip
//! peers on the LAN or uTP connections, and upload slots.

use std::{
    net::{Ipv4Addr, SocketAddr},
    num::NonZeroU32,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    AddTorrent, AddTorrentOptions, ConnectionOptions, CreateTorrentOptions, ListenerMode,
    ListenerOptions, PeerRulesConfig, Session, SessionOptions, limits::LimitsConfig,
    tests::test_util::create_new_file_with_random_content, torrent_state::ManagedTorrentHandle,
};

async fn session(
    dir: &Path,
    utp: bool,
    rules: PeerRulesConfig,
    up_kib: Option<u32>,
) -> Arc<Session> {
    std::fs::create_dir_all(dir).unwrap();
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
            ratelimits: LimitsConfig {
                upload_bps: up_kib.and_then(|k| NonZeroU32::new(k * 1024)),
                download_bps: None,
            },
            peer_rules: rules,
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

/// A seeding session with one random file of `pieces` pieces of 16 KiB.
async fn seeder(
    dir: &Path,
    pieces: usize,
    utp: bool,
    rules: PeerRulesConfig,
    up_kib: Option<u32>,
) -> (Arc<Session>, bytes::Bytes) {
    std::fs::create_dir_all(dir).unwrap();
    let file = dir.join("data.bin");
    create_new_file_with_random_content(&file, pieces * 16384 - 1000);
    let session = session(dir, utp, rules, up_kib).await;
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
    (session, torrent.as_bytes().unwrap())
}

async fn leech(
    session: &Arc<Session>,
    torrent: bytes::Bytes,
    out: &Path,
    peer: SocketAddr,
) -> ManagedTorrentHandle {
    let h = session
        .add_torrent(
            AddTorrent::from_bytes(torrent),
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
        .unwrap();
    // While a torrent is checked, progress_bytes counts the bytes checked: [`got`] means data
    // received only once it is live.
    h.wait_until_initialized().await.unwrap();
    h
}

fn got(h: &ManagedTorrentHandle) -> u64 {
    h.stats().progress_bytes
}

/// 40 pieces (640 KiB) at a 16 KiB/s upload limit take about 40 s. Whether the leecher has
/// most of it after 4 s says whether the limit applied.
async fn fast_despite_limit(utp: bool, rules: PeerRulesConfig) -> bool {
    let dir = tempfile::tempdir().unwrap();
    let (seed, torrent) = seeder(&dir.path().join("s"), 40, utp, rules, Some(16)).await;
    let leecher = session(&dir.path().join("l"), utp, PeerRulesConfig::default(), None).await;
    let h = leech(
        &leecher,
        torrent,
        &dir.path().join("l"),
        seed.listen_addr().unwrap(),
    )
    .await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    let fast = got(&h) > 400 * 1024;
    leecher.stop().await;
    seed.stop().await;
    fast
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lan_peers_skip_the_rate_limit_when_asked() {
    assert!(
        !fast_despite_limit(false, PeerRulesConfig::default()).await,
        "by default a loopback peer is limited"
    );
    let lan_free = PeerRulesConfig {
        limit_lan: false,
        ..Default::default()
    };
    assert!(fast_despite_limit(false, lan_free).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn utp_skips_the_rate_limit_when_asked() {
    let utp_free = PeerRulesConfig {
        limit_utp: false,
        ..Default::default()
    };
    assert!(fast_despite_limit(true, utp_free).await);
    assert!(
        !fast_despite_limit(true, PeerRulesConfig::default()).await,
        "by default uTP is limited"
    );
}

/// A finished torrent with "seeding outgoing connections" off does not connect out; on, it
/// does and the peer gets the data.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_finished_torrent_connects_out_only_when_allowed() {
    for allowed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let rules = PeerRulesConfig {
            seeding_outgoing: allowed,
            ..Default::default()
        };
        let (seed, torrent) = seeder(&dir.path().join("s"), 8, false, rules, None).await;
        let leecher = session(
            &dir.path().join("l"),
            false,
            PeerRulesConfig::default(),
            None,
        )
        .await;
        let out = dir.path().join("l");
        let h = leecher
            .add_torrent(
                AddTorrent::from_bytes(torrent),
                Some(AddTorrentOptions {
                    output_folder: Some(out.to_str().unwrap().to_owned()),
                    overwrite: true,
                    ..Default::default()
                }),
            )
            .await
            .unwrap()
            .into_handle()
            .unwrap();
        h.wait_until_initialized().await.unwrap();
        let seeding = seed.with_torrents(|it| it.map(|(_, t)| t.clone()).next().unwrap());
        seeding
            .live()
            .unwrap()
            .add_peer_if_not_seen(leecher.listen_addr().unwrap())
            .unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(got(&h) > 0, allowed, "seeding_outgoing = {allowed}");
        leecher.stop().await;
        seed.stop().await;
    }
}

/// A peer not connected to while "seeding outgoing connections" was off is connected to once
/// the setting is turned back on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn held_back_peers_are_connected_when_outgoing_is_allowed_again() {
    let dir = tempfile::tempdir().unwrap();
    let off = PeerRulesConfig {
        seeding_outgoing: false,
        ..Default::default()
    };
    let (seed, torrent) = seeder(&dir.path().join("s"), 8, false, off, None).await;
    let leecher = session(
        &dir.path().join("l"),
        false,
        PeerRulesConfig::default(),
        None,
    )
    .await;
    let out = dir.path().join("l");
    let h = leecher
        .add_torrent(
            AddTorrent::from_bytes(torrent),
            Some(AddTorrentOptions {
                output_folder: Some(out.to_str().unwrap().to_owned()),
                overwrite: true,
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    h.wait_until_initialized().await.unwrap();
    let seeding = seed
        .with_torrents(|it| it.map(|(_, t)| t.clone()).next().unwrap())
        .live()
        .unwrap();
    seeding
        .add_peer_if_not_seen(leecher.listen_addr().unwrap())
        .unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(got(&h), 0, "not connected while off");
    seed.set_peer_rules(PeerRulesConfig::default());
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end && got(&h) == 0 {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(got(&h) > 0, "connected once allowed again");
    leecher.stop().await;
    seed.stop().await;
}

/// One upload slot per torrent: one leecher gets the data, the other waits for the slot.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_upload_slot_serves_one_peer_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let rules = PeerRulesConfig {
        upload_slots_per_torrent: Some(1),
        ..Default::default()
    };
    // 32 KiB/s: neither leecher can finish while the other waits.
    let (seed, torrent) = seeder(&dir.path().join("s"), 40, false, rules, Some(32)).await;
    let addr = seed.listen_addr().unwrap();
    let a = session(
        &dir.path().join("a"),
        false,
        PeerRulesConfig::default(),
        None,
    )
    .await;
    let b = session(
        &dir.path().join("b"),
        false,
        PeerRulesConfig::default(),
        None,
    )
    .await;
    let ha = leech(&a, torrent.clone(), &dir.path().join("a"), addr).await;
    let hb = leech(&b, torrent, &dir.path().join("b"), addr).await;
    let end = Instant::now() + Duration::from_secs(8);
    while Instant::now() < end && got(&ha).max(got(&hb)) < 64 * 1024 {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (ga, gb) = (got(&ha), got(&hb));
    assert!(
        ga.max(gb) >= 64 * 1024,
        "the slot serves someone: {ga} {gb}"
    );
    assert_eq!(ga.min(gb), 0, "the other one waits: {ga} {gb}");
    // Lifting the cap lets the other one in at the next round. The first one has asked for
    // most of the torrent by now: the other one is served in turns with it, not after all of it.
    seed.set_peer_rules(PeerRulesConfig::default());
    let end = Instant::now() + Duration::from_secs(15);
    while Instant::now() < end && got(&ha).min(got(&hb)) == 0 {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (ga, gb) = (got(&ha), got(&hb));
    assert!(ga.min(gb) > 0, "both get data without a cap: {ga} {gb}");
    assert!(
        ga.max(gb) < 28 * 16384,
        "the second one did not wait for the first one's backlog: {ga} {gb}"
    );
    a.stop().await;
    b.stop().await;
    seed.stop().await;
}

/// A raw peer connected to `seed`'s torrent, past the BitTorrent handshake.
async fn raw_peer(
    seed: &Arc<Session>,
) -> (
    crate::read_buf::ReadBuf,
    crate::type_aliases::BoxAsyncReadVectored,
    tokio::net::tcp::OwnedWriteHalf,
) {
    use peer_binary_protocol::Handshake;
    use tokio::io::AsyncWriteExt;
    let info_hash = seed.with_torrents(|it| it.map(|(_, t)| t.info_hash()).next().unwrap());
    let (r, mut w) = tokio::net::TcpStream::connect(seed.listen_addr().unwrap())
        .await
        .unwrap()
        .into_split();
    let mut buf = [0u8; 100];
    let len = Handshake::new(info_hash, librqbit_core::hash_id::Id20::new([7; 20]))
        .serialize_unchecked_len(&mut buf);
    w.write_all(&buf[..len]).await.unwrap();
    let mut r: crate::type_aliases::BoxAsyncReadVectored = Box::new(r);
    let mut rb = crate::read_buf::ReadBuf::new();
    rb.read_handshake(&mut r, Duration::from_secs(5))
        .await
        .unwrap();
    (rb, r, w)
}

/// The `reqq` of the next extended handshake the raw peer reads.
async fn next_reqq(
    rb: &mut crate::read_buf::ReadBuf,
    r: &mut crate::type_aliases::BoxAsyncReadVectored,
) -> Option<u32> {
    use peer_binary_protocol::{Message, extended::ExtendedMessage};
    loop {
        if let Message::Extended(ExtendedMessage::Handshake(h)) = rb
            .read_message(r, Duration::from_secs(5))
            .await
            .unwrap()
        {
            return h.reqq;
        }
    }
}

/// A request cap changed while peers are connected is told to them at once, with the
/// extended handshake sent again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_request_cap_is_told_to_connected_peers() {
    let dir = tempfile::tempdir().unwrap();
    let rules = PeerRulesConfig {
        max_peer_requests: Some(50),
        ..Default::default()
    };
    let (seed, _torrent) = seeder(&dir.path().join("s"), 4, false, rules, None).await;
    let (mut rb, mut r, _w) = raw_peer(&seed).await;
    assert_eq!(next_reqq(&mut rb, &mut r).await, Some(50));
    seed.set_peer_rules(PeerRulesConfig {
        max_peer_requests: Some(5),
        ..rules
    });
    assert_eq!(next_reqq(&mut rb, &mut r).await, Some(5));
    seed.stop().await;
}

/// A choke discards the peer's outstanding requests (BEP 3): what it asked for before the
/// choke and still waits for the upload limit is not sent after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_choke_drops_the_requests_waiting_for_the_limit() {
    let dir = tempfile::tempdir().unwrap();
    let rules = PeerRulesConfig {
        upload_slots_per_torrent: Some(1),
        ..Default::default()
    };
    // 32 KiB/s: the leecher asks for far more than is sent in a second.
    let (seed, torrent) = seeder(&dir.path().join("s"), 40, false, rules, Some(32)).await;
    let a = session(
        &dir.path().join("a"),
        false,
        PeerRulesConfig::default(),
        None,
    )
    .await;
    let ha = leech(
        &a,
        torrent,
        &dir.path().join("a"),
        seed.listen_addr().unwrap(),
    )
    .await;
    let end = Instant::now() + Duration::from_secs(8);
    while Instant::now() < end && got(&ha) < 32 * 1024 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(got(&ha) >= 32 * 1024, "the slot serves the leecher");
    let live = seed
        .with_torrents(|it| it.map(|(_, t)| t.clone()).next().unwrap())
        .live()
        .unwrap();
    let peer = live
        .choke_candidates()
        .into_iter()
        .find(|p| !p.choked)
        .expect("the leecher holds the slot")
        .addr;
    live.set_peer_choked(peer, true);
    // What was already handed to the connection may still arrive.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let at_choke = got(&ha);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let after = got(&ha);
    assert!(
        after - at_choke <= 16384,
        "nothing more after the choke: {at_choke} -> {after}"
    );
    a.stop().await;
    seed.stop().await;
}
