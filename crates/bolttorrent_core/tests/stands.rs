//! How long a download has stood (`TorrentRow::stalled_secs`) and Air's hours
//! (`AirReach::hours`), on a real engine over loopback.
#![cfg(any(windows, target_os = "macos"))]

mod common;

use common::*;
use bolttorrent_core::{Config, Engine, SeedState, Source};
use tokio::{net::TcpStream, runtime::Handle};

async fn start(cfg: &Config) -> Engine {
    let engine = Engine::start(
        cfg.clone(),
        FakeProbe::new(&cfg.interface, true),
        Handle::current(),
    )
    .unwrap();
    wait_link(&engine).await;
    wait_until("Intake is up", 15, || engine.snapshot().intake_link.is_up()).await;
    engine
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_without_peers_stands_across_a_restart_until_bytes_come() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let tor = make_single(tmp.path(), 1, &tracker).await;
    let cfg = test_config(tmp.path());
    let engine = start(&cfg).await;
    let hash = engine
        .add_request(intake(
            Source::File(tor.torrent_file.clone()),
            tmp.path().join("dl"),
        ))
        .await
        .unwrap();
    wait_until("it stands", 20, || row(&engine, &hash).stalled_secs >= 3).await;
    let r = row(&engine, &hash);
    assert_eq!(r.state, SeedState::Downloading);
    assert!(r.running_secs >= 2, "{}", r.running_secs);
    assert!(r.lone_pieces.is_some_and(|n| n > 0), "nobody has them");
    let before = r.stalled_secs;
    engine.shutdown().await;

    // The check at the start does not begin the time again.
    let engine = start(&cfg).await;
    wait_until("it runs again", 20, || {
        row(&engine, &hash).state == SeedState::Downloading
    })
    .await;
    let r = row(&engine, &hash);
    assert!(r.stalled_secs >= before, "{} < {before}", r.stalled_secs);
    assert!(r.running_secs < before + 2, "{}", r.running_secs);

    // A pause does.
    engine.set_paused(&hash, true).await.unwrap();
    let r = row(&engine, &hash);
    assert_eq!((r.stalled_secs, r.running_secs), (0, 0));
    engine.set_paused(&hash, false).await.unwrap();
    wait_until("it stands again", 20, || row(&engine, &hash).stalled_secs >= 2).await;

    let source = serve(&tor, &tracker).await;
    engine.reannounce(&hash).unwrap();
    wait_until("downloaded", 40, || row(&engine, &hash).finished).await;
    wait_until("nothing stands", 5, || row(&engine, &hash).stalled_secs == 0).await;
    engine.shutdown().await;
    source.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn airs_hours_count_who_connected_and_survive_a_restart() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let cfg = test_config(tmp.path());
    let engine = start(&cfg).await;
    let Some(port) = (match &engine.snapshot().link {
        bolttorrent_core::Link::Up { listen, .. } => listen.map(|a| a.port()),
        _ => None,
    }) else {
        panic!("Air listens");
    };
    let peer = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    // The hour may turn during the test: the sum over the day does not.
    let total = |engine: &Engine| {
        let hours = engine.snapshot().air_reach.hours;
        hours.iter().flatten().fold((0, 0), |(n, secs), h| {
            (n + h.incoming, secs + h.up_secs)
        })
    };
    wait_until("the hour has it", 10, || {
        let (n, secs) = total(&engine);
        n == 1 && secs >= 1
    })
    .await;
    assert_eq!(engine.snapshot().air_reach.hours[0], None, "not counted yet then");
    drop(peer);
    engine.shutdown().await;

    let engine = start(&cfg).await;
    assert_eq!(engine.snapshot().air_reach.incoming, 0, "a new session");
    assert_eq!(total(&engine).0, 1, "the same day");
    engine.shutdown().await;
}