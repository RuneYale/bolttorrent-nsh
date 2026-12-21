//! The pause of the whole session (qBittorrent 5.3) and "start paused", end to end on
//! loopback: resuming starts exactly the torrents the pause stopped.
#![cfg(any(windows, target_os = "macos"))]

mod common;

use common::*;
use bolttorrent_core::{
    AddRequest, Config, Engine, Kind, PauseReason, SeedState, Source, behaviour::Behaviour,
};
use tokio::runtime::Handle;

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
async fn resuming_the_session_restores_only_the_torrents_that_ran() {
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let running = make_single(tmp.path(), 11, &tracker).await;
    let manual = make_single(tmp.path(), 12, &tracker).await;
    let cfg = test_config(tmp.path());
    let engine = start(&cfg).await;
    let folder = tmp.path().join("intake");
    let run_hash = engine
        .add_request(intake(
            Source::File(running.torrent_file.clone()),
            folder.clone(),
        ))
        .await
        .unwrap();
    let manual_hash = engine
        .add_request(AddRequest {
            start_paused: true,
            ..intake(Source::File(manual.torrent_file.clone()), folder.clone())
        })
        .await
        .unwrap();
    wait_until("the first one runs", 15, || {
        row(&engine, &run_hash).state == SeedState::Downloading
    })
    .await;
    assert_eq!(
        row(&engine, &manual_hash).pause_reason,
        Some(PauseReason::Manual)
    );
    assert!(!engine.session_paused(Some(Kind::Intake)));

    // Air's session is not Intake's: pausing Air leaves the downloads alone.
    assert_eq!(
        engine.pause_session(Some(Kind::Air), true).await.unwrap(),
        0
    );
    assert_eq!(row(&engine, &run_hash).state, SeedState::Downloading);

    assert_eq!(
        engine
            .pause_session(Some(Kind::Intake), true)
            .await
            .unwrap(),
        1
    );
    assert!(engine.session_paused(Some(Kind::Intake)));
    assert_eq!(
        row(&engine, &run_hash).pause_reason,
        Some(PauseReason::Session)
    );
    wait_until("the running one stops", 15, || {
        row(&engine, &run_hash).state == SeedState::Paused
    })
    .await;
    assert_eq!(
        row(&engine, &manual_hash).pause_reason,
        Some(PauseReason::Manual),
        "a torrent paused by hand is not the session's"
    );

    assert_eq!(engine.pause_session(None, false).await.unwrap(), 1);
    assert!(!engine.session_paused(None));
    wait_until("the one that ran runs again", 15, || {
        row(&engine, &run_hash).state == SeedState::Downloading
    })
    .await;
    assert_eq!(row(&engine, &manual_hash).state, SeedState::Paused);
    assert_eq!(
        row(&engine, &manual_hash).pause_reason,
        Some(PauseReason::Manual)
    );

    // "Start paused": after a restart what ran waits for the session.
    engine
        .set_behaviour(Behaviour {
            start_paused: true,
            ..Default::default()
        })
        .await
        .unwrap();
    engine.shutdown().await;
    let engine = start(&cfg).await;
    assert_eq!(
        row(&engine, &run_hash).pause_reason,
        Some(PauseReason::Session)
    );
    assert_eq!(
        row(&engine, &manual_hash).pause_reason,
        Some(PauseReason::Manual)
    );
    assert!(engine.session_paused(None));
    engine.pause_session(None, false).await.unwrap();
    wait_until("it runs once resumed", 15, || {
        row(&engine, &run_hash).state == SeedState::Downloading
    })
    .await;
    engine.shutdown().await;
}

/// The session's pause is a state of its own: pausing with nothing running still pauses it
/// (and survives a restart), a torrent added meanwhile waits with the others, resuming
/// starts it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_session_holds_torrents_added_while_paused() {
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let tor = make_single(tmp.path(), 13, &tracker).await;
    let cfg = test_config(tmp.path());
    let engine = start(&cfg).await;
    assert_eq!(
        engine
            .pause_session(Some(Kind::Intake), true)
            .await
            .unwrap(),
        0
    );
    assert!(engine.session_paused(Some(Kind::Intake)));
    assert!(!engine.session_paused(Some(Kind::Air)));
    engine.shutdown().await;

    let engine = start(&cfg).await;
    assert!(engine.session_paused(Some(Kind::Intake)), "kept across a restart");
    let hash = engine
        .add_request(intake(
            Source::File(tor.torrent_file.clone()),
            tmp.path().join("intake"),
        ))
        .await
        .unwrap();
    assert_eq!(row(&engine, &hash).pause_reason, Some(PauseReason::Session));
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    assert_eq!(row(&engine, &hash).state, SeedState::Paused);

    assert_eq!(engine.pause_session(None, false).await.unwrap(), 1);
    assert!(!engine.session_paused(None));
    wait_until("it runs once resumed", 15, || {
        row(&engine, &hash).state == SeedState::Downloading
    })
    .await;
    engine.shutdown().await;
}
