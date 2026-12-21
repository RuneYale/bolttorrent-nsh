//! End-to-end tests of the share limits (qBittorrent 5.3 parity): the action at the limits
//! (stop, remove, remove with files, super seeding), "match all", the inactive seeding time,
//! Air's own limits, and the queue's extras (slow torrents, maximum active torrents). Everything
//! runs on loopback like `controls.rs`.
#![cfg(any(windows, target_os = "macos"))]

mod common;

use std::path::Path;

use common::*;
use bolttorrent_core::{
    Config, Engine, EventKind, LimitChoice, PauseReason, SeedLimits, SeedState, ShareAction,
    ShareSettings, Source,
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

fn has(engine: &Engine, hash: &str) -> bool {
    engine
        .snapshot()
        .torrents
        .iter()
        .any(|r| r.info_hash == hash)
}

fn event_text(engine: &Engine, hash: &str, kind: EventKind) -> Option<String> {
    engine
        .events()
        .into_iter()
        .find(|e| e.kind == kind && e.info_hash.as_deref() == Some(hash))
        .map(|e| e.text)
}

/// Stops at once: no seeding time is needed (own limit of 0 minutes).
fn at_once(action: ShareAction) -> SeedLimits {
    SeedLimits {
        seed_time_mins: LimitChoice::Own(0),
        action: Some(action),
        ..SeedLimits::default()
    }
}

async fn add_download(engine: &Engine, file: &Path, folder: &Path) -> String {
    engine
        .add_request(intake(Source::File(file.to_owned()), folder.to_owned()))
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_share_action_stops_removes_or_super_seeds() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let engine = start(&test_config(tmp.path())).await;
    let dl = tmp.path().join("dl");
    let mut sources = Vec::new();
    let mut hashes = Vec::new();
    let actions = [
        ShareAction::Stop,
        ShareAction::Remove,
        ShareAction::RemoveWithFiles,
        ShareAction::SuperSeed,
    ];
    for (i, action) in actions.into_iter().enumerate() {
        let tor = make_single(tmp.path(), i as u32 + 1, &tracker).await;
        sources.push(serve(&tor, &tracker).await);
        let hash = add_download(&engine, &tor.torrent_file, &dl).await;
        // Added with the default ratio: it follows the global limits.
        assert_eq!(row(&engine, &hash).share, SeedLimits::default());
        engine
            .set_share_limits(&hash, at_once(action))
            .await
            .unwrap();
        hashes.push(hash);
    }
    let file = |i: usize| dl.join(format!("payload-{}.bin", i + 1));

    wait_until("stop: done at the limit", 30, || {
        let r = row(&engine, &hashes[0]);
        r.state == SeedState::Done && r.pause_reason == Some(PauseReason::Ratio)
    })
    .await;
    assert_eq!(
        event_text(&engine, &hashes[0], EventKind::RatioReached).as_deref(),
        Some("Seeding time limit reached")
    );

    wait_until("remove: gone from the list", 30, || {
        !has(&engine, &hashes[1])
    })
    .await;
    assert!(file(1).exists(), "remove keeps the files");
    assert!(
        event_text(&engine, &hashes[1], EventKind::RatioReached)
            .is_some_and(|t| t.ends_with("removing"))
    );

    wait_until("remove with files: gone", 30, || !has(&engine, &hashes[2])).await;
    wait_until("its file deleted", 10, || !file(2).exists()).await;
    assert!(file(0).exists(), "other downloads keep their files");

    wait_until("super seeding switched on, still seeding", 30, || {
        let r = row(&engine, &hashes[3]);
        r.super_seeding && r.state == SeedState::Seeding
    })
    .await;
    assert!(
        event_text(&engine, &hashes[3], EventKind::RatioReached)
            .is_some_and(|t| t.ends_with("super seeding on"))
    );
    // It keeps seeding: the action is not repeated.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    assert_eq!(row(&engine, &hashes[3]).pause_reason, None);

    // Resuming a stopped one seeds on without limits.
    engine.set_paused(&hashes[0], false).await.unwrap();
    wait_until("seeds on after resume", 15, || {
        row(&engine, &hashes[0]).state == SeedState::Seeding
    })
    .await;
    let l = row(&engine, &hashes[0]).share;
    assert_eq!(
        (l.ratio, l.seed_time_mins, l.inactive_mins),
        (
            LimitChoice::Unlimited,
            LimitChoice::Unlimited,
            LimitChoice::Unlimited
        )
    );
    engine.shutdown().await;
    for s in sources {
        s.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn match_all_waits_for_every_limit_set() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let tor = make_single(tmp.path(), 1, &tracker).await;
    let source = serve(&tor, &tracker).await;
    let engine = start(&test_config(tmp.path())).await;
    engine
        .set_share_settings(ShareSettings {
            match_all: true,
            ..ShareSettings::default()
        })
        .await
        .unwrap();
    let hash = add_download(&engine, &tor.torrent_file, &tmp.path().join("dl")).await;
    // The ratio of 0 is reached at once, an hour of seeding is not.
    engine
        .set_share_limits(
            &hash,
            SeedLimits {
                ratio: LimitChoice::Own(0.0),
                seed_time_mins: LimitChoice::Own(60),
                inactive_mins: LimitChoice::Unlimited,
                action: None,
            },
        )
        .await
        .unwrap();
    wait_until("downloaded and seeding", 30, || {
        row(&engine, &hash).state == SeedState::Seeding
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    assert_eq!(
        row(&engine, &hash).state,
        SeedState::Seeding,
        "with match all, one limit is not enough"
    );
    // Any one limit (the default) stops it.
    engine
        .set_share_settings(ShareSettings::default())
        .await
        .unwrap();
    wait_until("stopped at the ratio", 15, || {
        row(&engine, &hash).state == SeedState::Done
    })
    .await;
    assert_eq!(
        event_text(&engine, &hash, EventKind::RatioReached).as_deref(),
        Some("Ratio limit reached")
    );
    engine.shutdown().await;
    source.stop().await;
}

/// A minute seeding without any upload reaches an inactive limit of one minute; the global
/// value applies to a download that follows the global limits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_inactive_seeding_time_stops_an_idle_download() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let tor = make_single(tmp.path(), 1, &tracker).await;
    let source = serve(&tor, &tracker).await;
    let engine = start(&test_config(tmp.path())).await;
    engine
        .set_share_settings(ShareSettings {
            inactive_mins: Some(1),
            ..ShareSettings::default()
        })
        .await
        .unwrap();
    let hash = add_download(&engine, &tor.torrent_file, &tmp.path().join("dl")).await;
    assert_eq!(row(&engine, &hash).inactive_limit_mins, Some(1));
    wait_until("seeding", 30, || {
        row(&engine, &hash).state == SeedState::Seeding
    })
    .await;
    wait_until("the idle time is counted", 10, || {
        row(&engine, &hash).idle_secs >= 2
    })
    .await;
    assert_eq!(row(&engine, &hash).state, SeedState::Seeding);
    wait_until("stopped after a minute without upload", 90, || {
        row(&engine, &hash).state == SeedState::Done
    })
    .await;
    assert!(row(&engine, &hash).idle_secs >= 60);
    assert_eq!(
        event_text(&engine, &hash, EventKind::RatioReached).as_deref(),
        Some("Inactive seeding time limit reached")
    );
    engine.shutdown().await;
    source.stop().await;
}

/// Air takes no global limit and refuses removing actions; its own limit stops it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn air_keeps_seeding_unless_its_own_limit_says_otherwise() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let tor = make_single(tmp.path(), 7, &tracker).await;
    let engine = start(&test_config(tmp.path())).await;
    engine
        .set_share_settings(ShareSettings {
            action: ShareAction::RemoveWithFiles,
            inactive_mins: Some(1),
            ..ShareSettings::default()
        })
        .await
        .unwrap();
    engine.add(&tor.torrent_file, tmp.path()).await.unwrap();
    let hash = tor.hash.clone();
    let r = row(&engine, &hash);
    assert_eq!(
        (r.ratio_limit, r.seed_time_limit_mins, r.inactive_limit_mins),
        (None, None, None),
        "the global limits never apply to Air"
    );
    assert_eq!(r.share_action, ShareAction::Stop, "Air never removes");
    assert!(
        engine
            .set_share_limits(&hash, at_once(ShareAction::Remove))
            .await
            .is_err()
    );
    assert!(
        engine
            .set_share_limits(&hash, at_once(ShareAction::RemoveWithFiles))
            .await
            .is_err()
    );
    wait_until("Air seeds", 15, || {
        row(&engine, &hash).state == SeedState::Seeding
    })
    .await;
    engine
        .set_share_limits(&hash, at_once(ShareAction::Stop))
        .await
        .unwrap();
    wait_until("its own limit stops it", 15, || {
        row(&engine, &hash).state == SeedState::Done
    })
    .await;
    assert!(tor.source_file.exists());
    engine.set_paused(&hash, false).await.unwrap();
    wait_until("seeds on without limits", 15, || {
        row(&engine, &hash).state == SeedState::Seeding
    })
    .await;
    engine.shutdown().await;
}

/// Downloads without any peer are slow: with the exemption on, after the timer they stop
/// counting and the queued one starts; the overall cap counts downloads and seeds together.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_torrents_leave_the_queue_and_the_overall_cap_holds() {
    init_logs();
    let tmp = tempfile::tempdir().unwrap();
    let tracker = FakeTracker::start().await;
    let one = make_single(tmp.path(), 1, &tracker).await;
    let two = make_single(tmp.path(), 2, &tracker).await;
    let engine = start(&test_config(tmp.path())).await;
    engine.set_max_active(1).await.unwrap();
    let dl = tmp.path().join("dl");
    let h1 = add_download(&engine, &one.torrent_file, &dl).await;
    let h2 = add_download(&engine, &two.torrent_file, &dl).await;
    wait_until("one runs, one waits", 15, || {
        row(&engine, &h1).state == SeedState::Downloading
            && row(&engine, &h2).state == SeedState::Queued
    })
    .await;
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    assert_eq!(
        row(&engine, &h2).state,
        SeedState::Queued,
        "slow ones count unless asked"
    );

    engine
        .set_share_settings(ShareSettings {
            skip_slow: true,
            slow_secs: 1,
            ..ShareSettings::default()
        })
        .await
        .unwrap();
    wait_until("the slow one takes no place: both run", 15, || {
        row(&engine, &h1).state == SeedState::Downloading
            && row(&engine, &h2).state == SeedState::Downloading
    })
    .await;

    // The overall cap: one torrent at once, whatever the download limit says.
    engine.set_max_active(3).await.unwrap();
    engine
        .set_share_settings(ShareSettings {
            max_active_torrents: Some(1),
            ..ShareSettings::default()
        })
        .await
        .unwrap();
    wait_until("only one runs again", 15, || {
        let states = [row(&engine, &h1).state, row(&engine, &h2).state];
        states.contains(&SeedState::Downloading) && states.contains(&SeedState::Queued)
    })
    .await;
    assert!(
        engine
            .set_share_settings(ShareSettings {
                max_active_torrents: Some(0),
                ..ShareSettings::default()
            })
            .await
            .is_err()
    );
    engine.shutdown().await;
}
