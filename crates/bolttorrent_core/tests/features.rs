//! End-to-end tests of the engine's newer features: links to .torrent files, the peer list and
//! session numbers, speed limits, creating torrents and reading files as streams. Everything
//! runs on the loopback pseudo-adapter, like `seed.rs`.
#![cfg(any(windows, target_os = "macos"))]

mod common;

use std::{
    io::SeekFrom,
    net::IpAddr,
    num::NonZeroU32,
    time::{Duration, Instant},
};

use common::*;
use librqbit::{
    AddTorrent, AddTorrentOptions, Magnet, Session, SessionOptions, limits::LimitsConfig,
    torrent_from_bytes,
};
use bolttorrent_core::{
    AddingSettings, ContentLayout, CreateRequest, DnsServer, Engine, EventKind, Kind, Link,
    SeedState, Source,
};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt},
    runtime::Handle,
};

fn listen_addr(engine: &Engine) -> std::net::SocketAddr {
    match engine.snapshot().link.clone() {
        Link::Up {
            listen: Some(listen),
            ..
        } => listen,
        other => panic!("the engine is not listening: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_magnet_with_an_unusable_tracker_does_not_fall_back_to_dht() {
    let tmp = tempfile::tempdir().unwrap();
    let dns = FakeDns::start().await;
    let mut cfg = test_config(tmp.path());
    cfg.dht = true;
    cfg.dns = vec![DnsServer(dns.addr)];
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, true),
        Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;
    assert!(engine.session_stats().dht.is_some());

    let magnet = "magnet:?xt=urn:btih:08ada5a7a6183aae1e09d831df6748d566095a10&tr=invalid";
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        engine.preview_for(Kind::Air, Source::Magnet(magnet.to_owned()), None),
    )
    .await
    .expect("an unusable tracker must fail without trying DHT")
    .unwrap_err();
    assert!(format!("{error:#}").contains("no peer discovery source"));
    engine.shutdown().await;
}

/// qBittorrent 5.3: WebTorrent trackers (`wss://`) don't make a magnet fail. They are left out,
/// and a magnet with only those is looked up in DHT like one without trackers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_magnet_with_only_webtorrent_trackers_is_looked_up_in_dht() {
    let tmp = tempfile::tempdir().unwrap();
    let dns = FakeDns::start().await;
    let mut cfg = test_config(tmp.path());
    cfg.dht = true;
    cfg.dns = vec![DnsServer(dns.addr)];
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, true),
        Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;

    let magnet = "magnet:?xt=urn:btih:08ada5a7a6183aae1e09d831df6748d566095a10\
                  &tr=wss%3A%2F%2Ftracker.webtorrent.dev&tr=wss://tracker.btorrent.xyz";
    // DHT has no one to ask here, so the lookup is still going when the time is up.
    let res = tokio::time::timeout(
        Duration::from_secs(3),
        engine.preview_for(Kind::Air, Source::Magnet(magnet.to_owned()), None),
    )
    .await;
    if let Ok(Err(e)) = &res {
        panic!("the magnet failed instead of asking DHT: {e:#}");
    }
    engine.shutdown().await;
}

/// A link is fetched through the adapter (its DNS client, its address), redirects included,
/// once for the preview and the add together; without the adapter nothing is fetched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn air_fetches_urls_through_the_adapter_and_intake_fetches_without_it() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let dns = FakeDns::start().await;
    let tracker = FakeTracker::start().await;
    let tor = make_single(tmp.path(), 1, &tracker).await;
    let bytes = std::fs::read(&tor.torrent_file).unwrap();
    let http = FakeHttp::start(vec![
        (
            "/get/payload.torrent",
            HttpReply::Redirect("/files/payload.torrent".into()),
        ),
        ("/files/payload.torrent", HttpReply::Body(bytes.clone())),
    ])
    .await;
    let url = format!(
        "http://files.bolttorrent-test.invalid:{}/get/payload.torrent",
        http.addr.port()
    );
    let air = bolttorrent_core::AddRequest {
        kind: Kind::Air,
        ..intake(Source::Url(url.clone()), tmp.path().to_owned())
    };

    let mut offline_cfg = test_config(&tmp.path().join("offline"));
    offline_cfg.dns = vec![DnsServer(dns.addr)];
    let offline = Engine::start(
        offline_cfg.clone(),
        FakeProbe::new(&offline_cfg.interface, false),
        Handle::current(),
    )
    .unwrap();
    wait_until("waiting for the adapter", 10, || {
        matches!(offline.snapshot().link, Link::Waiting { .. })
    })
    .await;
    for result in [
        offline
            .preview_for(Kind::Air, Source::Url(url.clone()), None)
            .await
            .map(|_| ()),
        offline.add_request(air.clone()).await.map(|_| ()),
    ] {
        let err = result.expect_err("no adapter, no download");
        assert!(
            format!("{err:#}").contains("Adapter unavailable"),
            "{err:#}"
        );
    }
    assert!(http.hits.lock().is_empty() && dns.queries.lock().is_empty());
    let local_url = Source::Url(format!("http://{}/get/payload.torrent", http.addr));
    let preview = offline.preview(local_url.clone(), None).await.unwrap();
    let hash = offline
        .add_request(intake(local_url, tmp.path().join("dl")))
        .await
        .unwrap();
    assert_eq!(preview.info_hash, hash);
    assert_eq!(hash, tor.hash);
    assert_eq!(
        http.hits.lock().len(),
        2,
        "Intake reuses the downloaded copy"
    );
    assert!(dns.queries.lock().is_empty(), "Intake bypasses Air DNS");
    offline.shutdown().await;
    http.hits.lock().clear();

    let mut cfg = test_config(tmp.path());
    cfg.dns = vec![DnsServer(dns.addr)];
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, true),
        Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;
    let preview = engine
        .preview_for(Kind::Air, Source::Url(url.clone()), None)
        .await
        .unwrap();
    assert_eq!(preview.info_hash, tor.hash);
    assert!(
        dns.asked("files.bolttorrent-test.invalid"),
        "the name must be resolved by the configured DNS server: {:?}",
        dns.queries.lock()
    );
    let hits = http.hits.lock().clone();
    assert_eq!(
        hits.iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        ["/get/payload.torrent", "/files/payload.torrent"]
    );
    assert!(
        hits.iter()
            .all(|(_, from)| from.ip() == IpAddr::from([127, 0, 0, 1])),
        "requests leave from the adapter's address: {hits:?}"
    );
    assert_eq!(engine.cached_torrent(&tor.hash), Some(bytes.clone()));

    let hash = engine.add_request(air).await.unwrap();
    assert_eq!(hash, tor.hash);
    assert_eq!(
        http.hits.lock().len(),
        2,
        "the add reuses the downloaded copy"
    );
    assert_eq!(
        std::fs::read(engine.torrent_file(&hash).unwrap()).unwrap(),
        bytes
    );
    // Added: the release behind the link may be a new one the next time.
    let again = engine
        .preview_for(Kind::Air, Source::Url(url.clone()), None)
        .await
        .unwrap();
    assert_eq!(again.already, Some(Kind::Air));
    assert_eq!(http.hits.lock().len(), 4, "the link is asked again after the add");

    let err = engine
        .preview(Source::Url("ftp://127.0.0.1/x.torrent".into()), None)
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("Unsupported link scheme"),
        "{err:#}"
    );
    let missing = format!("http://127.0.0.1:{}/nope.torrent", http.addr.port());
    assert!(engine.preview(Source::Url(missing), None).await.is_err());
    engine.shutdown().await;
}

/// Links added at the same moment look side by side: one nobody has takes its own minute and
/// nobody else's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dead_magnet_does_not_hold_up_the_others() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let alive = make_single(tmp.path(), 1, &tracker).await;
    let source = serve(&alive, &tracker).await;
    let cfg = test_config(tmp.path());
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, true),
        Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;
    let magnet = |hash: &str| {
        let source = Source::Magnet(magnet_url(hash, &tracker));
        intake(source, tmp.path().join("downloads"))
    };
    let dead = "00000000000000000000000000000000000000aa";
    let stuck = tokio::spawn(engine.add_request(magnet(dead)));
    wait_until("the dead link asks the tracker", 10, || {
        !tracker.announces_for(dead).is_empty()
    })
    .await;
    let (first, second) = tokio::time::timeout(Duration::from_secs(20), async {
        tokio::join!(
            engine.preview(Source::Magnet(magnet_url(&alive.hash, &tracker)), None),
            engine.add_request(magnet(&alive.hash)),
        )
    })
    .await
    .expect("the live link does not wait for the dead one");
    assert_eq!(first.unwrap().info_hash, alive.hash);
    assert_eq!(second.unwrap(), alive.hash);
    assert!(!stuck.is_finished(), "the dead one still has its minute");
    engine.shutdown().await;
    assert!(stuck.await.unwrap().is_err());
    source.stop().await;
}

fn magnet_url(hash: &str, tracker: &FakeTracker) -> String {
    Magnet::from_id20(hash.parse().unwrap(), vec![tracker.url()], None).to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn url_cache_keeps_tracker_fields_for_each_url() {
    let tmp = tempfile::tempdir().unwrap();
    let first = FakeTracker::start().await;
    let second = FakeTracker::start().await;
    let payload = tmp.path().join("payload.bin");
    std::fs::write(&payload, b"same info dictionary").unwrap();
    let mut torrents = Vec::new();
    for tracker in [&first, &second] {
        let torrent = librqbit::create_torrent(
            &payload,
            librqbit::CreateTorrentOptions {
                trackers: vec![tracker.url()],
                ..Default::default()
            },
            &librqbit::spawn_utils::BlockingSpawner::new(1),
        )
        .await
        .unwrap();
        torrents.push((torrent.info_hash().as_string(), torrent.as_bytes().unwrap()));
    }
    assert_eq!(torrents[0].0, torrents[1].0);
    assert_ne!(torrents[0].1, torrents[1].1);
    let http = FakeHttp::start(vec![
        ("/first.torrent", HttpReply::Body(torrents[0].1.to_vec())),
        ("/second.torrent", HttpReply::Body(torrents[1].1.to_vec())),
    ])
    .await;
    let url = |name| Source::Url(format!("http://{}/{name}.torrent", http.addr));
    let cfg = test_config(tmp.path());
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, true),
        Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;

    for name in ["first", "second"] {
        assert_eq!(
            engine.preview(url(name), None).await.unwrap().info_hash,
            torrents[0].0
        );
    }
    assert!(engine.cached_torrent(&torrents[0].0).is_none());
    let hash = engine
        .add_request(intake(url("first"), tmp.path().join("downloads")))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(engine.torrent_file(&hash).unwrap()).unwrap(),
        torrents[0].1
    );
    assert_eq!(http.hits.lock().len(), 2);
    engine.shutdown().await;
}

/// The seeding side lists the downloading client with its address, connection kind and the
/// bytes sent to it; the session totals grow; a peer added by hand is dialled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peers_and_session_stats_while_a_client_downloads() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let tor = make_single(tmp.path(), 1, &tracker).await;
    let cfg = test_config(tmp.path());
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, true),
        Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;
    engine.add(&tor.torrent_file, tmp.path()).await.unwrap();
    wait_until("seeding", 20, || {
        row(&engine, &tor.hash).state == SeedState::Seeding
    })
    .await;
    assert_eq!(
        std::fs::read(engine.torrent_file(&tor.hash).unwrap()).unwrap(),
        std::fs::read(&tor.torrent_file).unwrap()
    );
    let before = engine.session_stats();
    assert!(before.dht.is_none(), "DHT is off by default");

    // A slow client keeps the connection open while the engine is looked at.
    let client = Session::new_with_opts(
        tmp.path().join("client"),
        SessionOptions {
            ratelimits: LimitsConfig {
                download_bps: NonZeroU32::new(96 * 1024),
                ..Default::default()
            },
            ..local_peer_options()
        },
    )
    .await
    .unwrap();
    let handle = client
        .add_torrent(
            AddTorrent::from_bytes(std::fs::read(&tor.torrent_file).unwrap()),
            Some(AddTorrentOptions {
                initial_peers: Some(vec![listen_addr(&engine)]),
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    wait_until("the client is listed with bytes sent to it", 20, || {
        engine
            .peers(&tor.hash)
            .unwrap()
            .iter()
            .any(|p| p.state == "live" && p.uploaded_bytes > 0)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let peers = engine.peers(&tor.hash).unwrap();
    let peer = peers
        .iter()
        .find(|p| p.state == "live")
        .expect("a live peer");
    assert!(peer.addr.starts_with("127.0.0.1:"), "{peer:?}");
    assert_eq!(peer.conn_kind.as_deref(), Some("tcp"), "{peer:?}");
    assert!(peer.uploaded_bytes > 0 && peer.up_bps > 0, "{peer:?}");
    assert_eq!(
        peer.downloaded_bytes, 0,
        "a seed receives nothing: {peer:?}"
    );
    assert!(peer.client.is_some(), "{peer:?}");
    assert!(peer.progress.is_some_and(|p| p < 1.0), "{peer:?}");

    let stats = engine.session_stats();
    assert!(
        stats.uploaded_bytes > before.uploaded_bytes && stats.peers_live >= 1,
        "{stats:?}"
    );
    wait_until("uptime counts", 5, || {
        engine.session_stats().uptime_secs >= 1
    })
    .await;

    // A peer given by hand is dialled (through the adapter, like every connection).
    let client_listen = client.listen_addr().unwrap();
    assert_eq!(
        engine
            .add_peers(&tor.hash, vec![client_listen])
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        engine
            .add_peers(&tor.hash, vec![client_listen])
            .await
            .unwrap(),
        0,
        "a known peer is not added twice"
    );
    wait_until("an outgoing TCP attempt", 10, || {
        engine.session_stats().tcp.attempts >= 1
    })
    .await;

    tokio::time::timeout(Duration::from_secs(30), handle.wait_until_completed())
        .await
        .expect("download timed out")
        .unwrap();
    wait_until("the whole file counted", 10, || {
        engine.session_stats().uploaded_bytes >= tor.len
    })
    .await;
    client.stop().await;
    assert!(engine.peers(&"0".repeat(40)).is_err());
    engine.shutdown().await;
}

/// A download limit holds the speed down (roughly) and lifting it lets the download finish.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn download_limit_is_applied_and_lifted() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let tor = make_single(tmp.path(), 3, &tracker).await;
    let source = serve(&tor, &tracker).await;
    let cfg = test_config(tmp.path());
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, true),
        Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;
    engine.set_limits(Some(512), Some(64)).await.unwrap();
    let settings = engine.snapshot().settings.clone();
    assert_eq!(
        (settings.upload_limit_kib, settings.download_limit_kib),
        (Some(512), Some(64))
    );
    engine
        .add_request(intake(
            Source::File(tor.torrent_file.clone()),
            tmp.path().join("intake"),
        ))
        .await
        .unwrap();
    wait_until("the download started", 20, || {
        row(&engine, &tor.hash).progress_bytes > 0
    })
    .await;
    let start = row(&engine, &tor.hash).progress_bytes;
    let t0 = Instant::now();
    tokio::time::sleep(Duration::from_secs(3)).await;
    let got = row(&engine, &tor.hash).progress_bytes - start;
    let secs = t0.elapsed().as_secs_f64();
    // 64 KiB/s, one second of burst and one piece of rounding at most.
    let ceiling = (64.0 * 1024.0 * (secs + 1.0)) as u64 + 64 * 1024;
    assert!(
        got <= ceiling,
        "{got} bytes in {secs:.1} s with a 64 KiB/s limit (ceiling {ceiling})"
    );
    assert!(!row(&engine, &tor.hash).finished);

    engine.set_limits(None, None).await.unwrap();
    wait_until("finished without the limit", 15, || {
        row(&engine, &tor.hash).finished
    })
    .await;
    assert_eq!(
        std::fs::read(
            tmp.path()
                .join("intake")
                .join(tor.source_file.file_name().unwrap())
        )
        .unwrap(),
        std::fs::read(&tor.source_file).unwrap()
    );
    source.stop().await;
    engine.shutdown().await;
}

/// A private torrent made from a folder carries private=1, the trackers in order and the
/// comment; rqbit's parser gives the same info hash; with `seed` it seeds from Air.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn private_torrent_is_created_and_seeded_in_air() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let mirror = FakeTracker::start().await;
    let folder = tmp.path().join("Made");
    std::fs::create_dir_all(folder.join("sub")).unwrap();
    let a = noise(5, 300_000);
    std::fs::write(folder.join("a.bin"), &a).unwrap();
    std::fs::write(folder.join("sub").join("b.bin"), noise(6, 500_000)).unwrap();
    let cfg = test_config(tmp.path());
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, true),
        Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;
    let output = tmp.path().join("out").join("made.torrent");
    let request = CreateRequest {
        path: folder.clone(),
        name: None,
        trackers: vec![tracker.url(), mirror.url()],
        private: true,
        piece_length: Some(64 * 1024),
        comment: Some("Сделано для теста".into()),
        output: output.clone(),
        seed: Some(Kind::Air),
        ..Default::default()
    };
    assert!(
        engine
            .create_torrent(CreateRequest {
                piece_length: Some(1000),
                ..request.clone()
            })
            .await
            .is_err(),
        "a piece length that is not a power of two is refused"
    );
    assert!(!output.exists());

    std::fs::create_dir_all(output.parent().unwrap()).unwrap();
    let old_tmp = output.with_extension("torrent.tmp");
    std::fs::write(&old_tmp, b"unrelated file").unwrap();
    std::fs::write(&output, b"old torrent").unwrap();
    let created = engine.create_torrent(request.clone()).await.unwrap();
    assert_eq!(std::fs::read(old_tmp).unwrap(), b"unrelated file");
    assert_eq!(
        engine.create_progress(),
        None,
        "nothing is being created now"
    );
    assert_eq!(created.file, output);
    assert_eq!(created.name, "Made");
    assert_eq!(created.total_bytes, 800_000);
    assert_eq!(created.piece_length, 64 * 1024);
    assert_eq!(created.pieces, 13);

    let bytes = std::fs::read(&output).unwrap();
    let parsed = torrent_from_bytes(&bytes).unwrap();
    assert!(parsed.info.data.private, "private=1 in the info dictionary");
    assert_eq!(parsed.info_hash.as_string(), created.info_hash);
    let announce: Vec<String> = parsed
        .iter_announce()
        .map(|a| String::from_utf8(a.as_ref().to_vec()).unwrap())
        .collect();
    assert_eq!(announce, [tracker.url(), mirror.url()]);
    assert_eq!(
        parsed.comment.as_ref().map(|c| c.as_ref().to_vec()),
        Some("Сделано для теста".as_bytes().to_vec())
    );

    wait_until("seeding from Air", 30, || {
        engine
            .snapshot()
            .torrents
            .iter()
            .any(|r| r.info_hash == created.info_hash && r.state == SeedState::Seeding)
    })
    .await;
    assert_eq!(row(&engine, &created.info_hash).kind, Kind::Air);
    wait_until("announced as a full source", 10, || {
        tracker
            .announces_for(&created.info_hash)
            .first()
            .is_some_and(|a| a.left == 0)
    })
    .await;
    assert_eq!(std::fs::read(folder.join("a.bin")).unwrap(), a);

    // Made again: Air has it already. The file is there all the same, and the answer says why it
    // is not seeded from it.
    let again = tmp.path().join("out").join("again.torrent");
    let second = engine
        .create_torrent(CreateRequest { output: again.clone(), ..request.clone() })
        .await
        .unwrap();
    assert!(again.is_file());
    assert_eq!(created.seed_error, None);
    assert!(second.seed_error.unwrap().contains("already"));

    let nested = folder.join("sub").join("old.torrent");
    std::fs::write(&nested, b"old torrent in the source").unwrap();
    for (path, output, message) in [
        (
            folder.clone(),
            nested.clone(),
            "cannot be saved inside the source folder",
        ),
        (nested.clone(), nested.clone(), "cannot be the source file"),
        (nested.clone(), folder.join("a.bin"), "being seeded in Air"),
    ] {
        let error = engine
            .create_torrent(CreateRequest {
                path,
                output,
                seed: None,
                ..request.clone()
            })
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains(message), "{error:#}");
    }
    assert_eq!(std::fs::read(nested).unwrap(), b"old torrent in the source");
    assert_eq!(std::fs::read(folder.join("a.bin")).unwrap(), a);

    // A single file seeded under another name could not be found on disk: refused at once.
    let err = engine
        .create_torrent(CreateRequest {
            path: folder.join("a.bin"),
            name: Some("other.bin".into()),
            trackers: vec![tracker.url()],
            private: false,
            piece_length: None,
            comment: None,
            output: tmp.path().join("out").join("single.torrent"),
            seed: Some(Kind::Air),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("the torrent name must match the file name"),
        "{err:#}"
    );
    engine.shutdown().await;
}

/// Without a VPN adapter the torrent just made seeds over the regular network, from the files it
/// was made of: they are checked where they are, and nothing set for new downloads touches them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_torrent_just_made_seeds_the_originals_over_the_regular_network() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let own = tmp.path().join("own");
    let folder = own.join("Made");
    std::fs::create_dir_all(folder.join("sub")).unwrap();
    std::fs::write(folder.join("a.txt"), noise(5, 300_000)).unwrap();
    std::fs::write(folder.join("sub").join("b.bin"), noise(6, 500_000)).unwrap();
    std::fs::write(folder.join(".hidden"), b"not in the torrent").unwrap();
    std::fs::write(own.join("one.bin"), noise(7, 400_000)).unwrap();
    /// Every file under `dir` with its bytes and the time it was written.
    fn all(dir: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>, std::time::SystemTime)> {
        let mut out = Vec::new();
        for e in std::fs::read_dir(dir).unwrap() {
            let path = e.unwrap().path();
            if path.is_dir() {
                out.extend(all(&path));
            } else {
                let at = path.metadata().unwrap().modified().unwrap();
                out.push((path.clone(), std::fs::read(&path).unwrap(), at));
            }
        }
        out.sort();
        out
    }
    let before = all(&own);

    let cfg = test_config(tmp.path());
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, false),
        Handle::current(),
    )
    .unwrap();
    wait_until("the regular network is up", 15, || {
        engine.snapshot().intake_link.is_up()
    })
    .await;
    // All of it would move, rename or leave out something of a download.
    let incomplete = tmp.path().join("incomplete");
    engine
        .set_disk_options(true, Some(incomplete.clone()), true)
        .await
        .unwrap();
    engine
        .set_adding(AddingSettings {
            content_layout: ContentLayout::Subfolder,
            excluded_names: vec!["*.txt".into()],
            auto_tmm: true,
            ..engine.snapshot().settings.adding.clone()
        })
        .await
        .unwrap();
    engine.set_save_path(Some(tmp.path().join("dl"))).await.unwrap();
    engine.set_default_ratio(Some(0.1)).await.unwrap();

    for (path, root, total) in [
        (folder.clone(), folder.clone(), 800_000),
        (own.join("one.bin"), own.clone(), 400_000),
    ] {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let made = engine
            .create_torrent(CreateRequest {
                path,
                trackers: vec![tracker.url()],
                piece_length: Some(64 * 1024),
                output: tmp.path().join("out").join(format!("{name}.torrent")),
                seed: Some(Kind::Intake),
                ignore_dotfiles: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(made.seed_error, None);
        wait_until("seeding over the regular network", 30, || {
            row(&engine, &made.info_hash).state == SeedState::Seeding
        })
        .await;
        let r = row(&engine, &made.info_hash);
        assert_eq!((r.kind, r.finished), (Kind::Intake, true));
        assert_eq!((r.folder, r.selected_bytes), (root, total));
        assert_eq!(r.ratio_limit, None, "the limits of downloads are not for one's own files");
        wait_until("announced as a full source", 10, || {
            tracker
                .announces_for(&made.info_hash)
                .first()
                .is_some_and(|a| a.left == 0)
        })
        .await;
    }
    let told = engine.events();
    assert!(
        !told.iter().any(|e| e.kind == EventKind::DownloadDone),
        "nothing was downloaded: {told:?}"
    );
    engine.shutdown().await;
    assert_eq!(all(&own), before, "the originals are as they were");
    assert!(!incomplete.exists() && !tmp.path().join("dl").exists());
}

/// Files read as streams match the originals: from Air at once, from a download as its
/// pieces arrive.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stream_reads_seeded_and_downloading_files() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let air = make_single(tmp.path(), 1, &tracker).await;
    let incoming = make_single(tmp.path(), 2, &tracker).await;
    let source = serve(&incoming, &tracker).await;
    let cfg = test_config(tmp.path());
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, true),
        Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;

    engine.add(&air.torrent_file, tmp.path()).await.unwrap();
    wait_until("seeding", 20, || {
        row(&engine, &air.hash).state == SeedState::Seeding
    })
    .await;
    let original = std::fs::read(&air.source_file).unwrap();
    let (mut stream, len) = engine.stream(&air.hash, 0).unwrap();
    assert_eq!(len, air.len);
    let mut got = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut got))
        .await
        .expect("reading a seeded file timed out")
        .unwrap();
    assert_eq!(got, original);
    stream.seek(SeekFrom::Start(300_000)).await.unwrap();
    let mut part = vec![0u8; 1000];
    stream.read_exact(&mut part).await.unwrap();
    assert_eq!(part, original[300_000..301_000]);
    drop(stream);
    assert!(engine.stream(&air.hash, 7).is_err(), "no such file");

    // A slow download, so the stream really waits for pieces.
    engine.set_limits(None, Some(128)).await.unwrap();
    engine
        .add_request(intake(
            Source::File(incoming.torrent_file.clone()),
            tmp.path().join("intake"),
        ))
        .await
        .unwrap();
    let end = Instant::now() + Duration::from_secs(20);
    let (mut stream, len) = loop {
        match engine.stream(&incoming.hash, 0) {
            Ok(opened) => break opened,
            Err(e) if Instant::now() < end => {
                tracing::debug!("not yet: {e:#}");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => panic!("the download never opened for reading: {e:#}"),
        }
    };
    assert_eq!(len, incoming.len);
    let mut got = Vec::new();
    tokio::time::timeout(Duration::from_secs(30), stream.read_to_end(&mut got))
        .await
        .expect("reading a downloading file timed out")
        .unwrap();
    assert_eq!(got, std::fs::read(&incoming.source_file).unwrap());
    drop(stream);
    source.stop().await;
    engine.shutdown().await;
}
