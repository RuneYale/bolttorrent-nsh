//! BoltTorrent's torrents as qBittorrent's WebAPI shows them: the state strings, the fields of
//! `torrents/info` and `sync/maindata`, the state filters and sorting.

use std::{cmp::Ordering, collections::HashMap, path::Path, sync::Arc};

use serde_json::{Map, Value, json};

use bolttorrent_core::{
    FilePriority, Kind, LimitChoice, PauseReason, SeedState, ShareAction, TorrentRow,
};

use crate::state::AppState;

/// qBittorrent's "infinite" ETA (100 days).
pub const MAX_ETA: u64 = 8_640_000;
const MAX_RATIO: f64 = 9999.0;

/// What seldom changes for a torrent, read from the engine when its mark changed.
#[derive(Clone, Debug, Default)]
pub struct StaticInfo {
    /// A single-file torrent: its file name.
    pub single_file: Option<String>,
    pub private: bool,
    pub pieces: u32,
    pub piece_length: u32,
    pub comment: String,
    pub created_by: String,
    pub creation_unix: Option<u64>,
    pub magnet: String,
    /// Tracker URLs with personal keys masked.
    pub trackers: Vec<String>,
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The static info of a torrent.
pub fn static_info(state: &AppState, hash: &str) -> Arc<StaticInfo> {
    kept_info(state, hash, state.engine.info_mark(hash))
}

/// The same for the whole list, by info hash. What was kept for torrents that are gone is
/// dropped.
pub fn static_infos(
    state: &AppState,
    torrents: &[TorrentRow],
) -> HashMap<String, Arc<StaticInfo>> {
    let marks = state.engine.info_marks();
    state.webui.info.lock().retain(|h, _| marks.contains_key(h));
    torrents
        .iter()
        .map(|t| {
            let mark = marks.get(&t.info_hash).copied().unwrap_or(0);
            (t.info_hash.clone(), kept_info(state, &t.info_hash, mark))
        })
        .collect()
}

/// What is kept for a torrent if it was read at `mark`, else what the engine says now. The mark
/// is asked for before the reading, so a change in between is seen the next time.
fn kept_info(state: &AppState, hash: &str, mark: u64) -> Arc<StaticInfo> {
    if let Some((at, info)) = state.webui.info.lock().get(hash)
        && *at == mark
    {
        return info.clone();
    }
    let info = Arc::new(read_info(state, hash));
    state
        .webui
        .info
        .lock()
        .insert(hash.to_owned(), (mark, info.clone()));
    info
}

fn read_info(state: &AppState, hash: &str) -> StaticInfo {
    let mut info = StaticInfo::default();
    if let Ok(files) = state.engine.files(hash)
        && files.len() == 1
        && files[0].path.len() == 1
    {
        info.single_file = files[0].path.first().cloned();
    }
    if let Ok(t) = state.engine.torrent_info(hash) {
        info.private = t.private;
        info.pieces = t.pieces;
        info.piece_length = t.piece_length;
        info.comment = t.comment.unwrap_or_default();
        info.created_by = t.created_by.unwrap_or_default();
        info.creation_unix = t.creation_unix;
    }
    info.magnet = state.engine.magnet_link(hash).unwrap_or_default();
    info.trackers = state
        .engine
        .trackers(hash)
        .map(|l| l.into_iter().map(|t| t.url).collect())
        .unwrap_or_default();
    info
}

fn is_missing_files(error: &str) -> bool {
    let e = error.to_ascii_lowercase();
    e.contains("missing")
        || e.contains("not found")
        || e.contains("cannot find")
        || e.contains("no such file")
}

/// qBittorrent 5's state string.
pub fn state_name(t: &TorrentRow) -> &'static str {
    let done = t.finished || t.kind == Kind::Air;
    match &t.state {
        SeedState::Error => {
            if t.error.as_deref().is_some_and(is_missing_files) {
                "missingFiles"
            } else {
                "error"
            }
        }
        SeedState::Checking { .. } => {
            if done {
                "checkingUP"
            } else {
                "checkingDL"
            }
        }
        SeedState::Moving { .. } => "moving",
        SeedState::Paused | SeedState::Done => {
            if done || t.pause_reason == Some(PauseReason::Ratio) {
                "stoppedUP"
            } else {
                "stoppedDL"
            }
        }
        SeedState::Queued => {
            if done {
                "queuedUP"
            } else {
                "queuedDL"
            }
        }
        SeedState::Seeding => {
            if t.forced {
                "forcedUP"
            } else if t.up_speed_bps > 0 {
                "uploading"
            } else {
                "stalledUP"
            }
        }
        SeedState::Downloading => {
            if t.forced {
                "forcedDL"
            } else if t.down_speed_bps > 0 {
                "downloading"
            } else {
                "stalledDL"
            }
        }
        // waiting for Air's adapter or Intake's network: running, but nothing moves
        SeedState::WaitingAdapter | SeedState::WaitingNetwork => {
            if done {
                "stalledUP"
            } else {
                "stalledDL"
            }
        }
    }
}

fn limit_choice_f(c: LimitChoice<f32>) -> f64 {
    match c {
        LimitChoice::Global => -2.0,
        LimitChoice::Unlimited => -1.0,
        LimitChoice::Own(v) => round(f64::from(v)),
    }
}

fn limit_choice_u(c: LimitChoice<u32>) -> i64 {
    match c {
        LimitChoice::Global => -2,
        LimitChoice::Unlimited => -1,
        LimitChoice::Own(v) => i64::from(v),
    }
}

pub fn action_name(a: Option<ShareAction>) -> &'static str {
    match a {
        None => "Default",
        Some(ShareAction::Stop) => "Stop",
        Some(ShareAction::Remove) => "Remove",
        Some(ShareAction::RemoveWithFiles) => "RemoveWithContent",
        Some(ShareAction::SuperSeed) => "EnableSuperSeeding",
    }
}

pub fn action_from(name: &str) -> Option<Option<ShareAction>> {
    Some(match name.trim() {
        "" | "Default" | "-1" => None,
        "Stop" | "Pause" | "0" => Some(ShareAction::Stop),
        "Remove" | "1" => Some(ShareAction::Remove),
        "RemoveWithContent" | "3" => Some(ShareAction::RemoveWithFiles),
        "EnableSuperSeeding" | "2" => Some(ShareAction::SuperSeed),
        _ => return None,
    })
}

fn round(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

/// Uploaded over the size of the chosen files: the ratio the engine stops a torrent at
/// (`reached` in core's `share.rs`) and the one the window shows. qBittorrent divides by what was
/// downloaded, with blocks that came twice or damaged. Said here, that ratio could stay below
/// the limit of a torrent that was stopped by it, and Sonarr and Radarr, which remove a finished
/// download only once its ratio has reached the limit, would keep it for good.
pub fn ratio(t: &TorrentRow) -> f64 {
    let up = t.uploaded_bytes as f64;
    let size = if t.selected_bytes > 0 {
        t.selected_bytes
    } else {
        t.total_bytes
    };
    if size == 0 {
        return if up > 0.0 { MAX_RATIO } else { 0.0 };
    }
    round((up / size as f64).min(MAX_RATIO))
}

/// Connected to its swarm now: its times run.
fn running(t: &TorrentRow) -> bool {
    matches!(t.state, SeedState::Seeding | SeedState::Downloading)
}

/// When the torrent last moved data (qBittorrent's `last_activity`). `known`: the latest answer
/// so far in this run of the app (0: none). What the engine keeps across restarts is enough to
/// tell it later: how long a running torrent has been idle, the hours it uploaded in, when it
/// was finished.
pub fn last_activity(t: &TorrentRow, known: u64, now: u64) -> u64 {
    if t.up_speed_bps > 0 || t.down_speed_bps > 0 {
        return now;
    }
    let idle = match t.state {
        SeedState::Seeding => now.saturating_sub(t.idle_secs),
        SeedState::Downloading => now.saturating_sub(t.stalled_secs),
        _ => 0,
    };
    // the start of the last hour it uploaded in (the row's last hour is the present one)
    let hour = t
        .up_hours
        .iter()
        .rev()
        .position(|b| *b > 0)
        .map_or(0, |ago| (now / 3600).saturating_sub(ago as u64) * 3600);
    [known, idle, hour, t.finished_unix.unwrap_or(0), t.added_unix]
        .into_iter()
        .max()
        .unwrap_or(0)
}

/// When a full copy was last there: now while it seeds, its last activity when it is stopped.
pub fn seen_complete(t: &TorrentRow, last_activity: u64, now: u64) -> u64 {
    match (t.finished || t.kind == Kind::Air, running(t)) {
        (false, _) => 0,
        (true, true) => now,
        (true, false) => last_activity,
    }
}

pub fn progress(t: &TorrentRow) -> f64 {
    if t.kind == Kind::Air || (t.finished && t.selected_bytes == t.progress_bytes) {
        return 1.0;
    }
    if t.selected_bytes == 0 {
        return 0.0;
    }
    (t.progress_bytes as f64 / t.selected_bytes as f64).clamp(0.0, 1.0)
}

/// The folder of a multi-file torrent's own name its files are in, when there is one: its
/// name is the first part of every file name the WebAPI shows.
pub fn root_name(t: &TorrentRow, info: &StaticInfo) -> Option<String> {
    if info.single_file.is_some() || t.original_name.is_empty() {
        return None;
    }
    t.folder
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| n.eq_ignore_ascii_case(&t.original_name))
}

/// (save path, content path, download path) as qBittorrent names them.
/// qBittorrent's `infohash_v1`: empty for a v2-only torrent, whose `hash` is its truncated v2
/// hash.
pub fn infohash_v1(t: &TorrentRow) -> String {
    match &t.info_hash_v2 {
        Some(v2) if v2.get(..40) == Some(t.info_hash.as_str()) => String::new(),
        _ => t.info_hash.clone(),
    }
}

pub fn paths(t: &TorrentRow, info: &StaticInfo) -> (String, String, String) {
    let folder = &t.folder;
    let (base, content) = match &info.single_file {
        Some(file) => (folder.clone(), folder.join(file)),
        None if root_name(t, info).is_some() => (
            folder
                .parent()
                .map_or_else(|| folder.clone(), Path::to_path_buf),
            folder.clone(),
        ),
        None => (folder.clone(), folder.clone()),
    };
    match &t.final_folder {
        // still in the folder for incomplete downloads: it moves to `final_folder` when done
        Some(target) => (
            target.display().to_string(),
            content.display().to_string(),
            base.display().to_string(),
        ),
        None => (
            base.display().to_string(),
            content.display().to_string(),
            String::new(),
        ),
    }
}

/// One torrent of `torrents/info` and `sync/maindata`.
pub fn torrent_json(
    t: &TorrentRow,
    info: &StaticInfo,
    priority: i64,
    last_activity: u64,
    now: u64,
) -> Map<String, Value> {
    let (save_path, content_path, download_path) = paths(t, info);
    let seeds = t
        .peers
        .iter()
        .filter(|p| p.progress.is_some_and(|p| p >= 1.0))
        .count();
    let leechs = t.peers.len().saturating_sub(seeds);
    let state = state_name(t);
    let next_announce = t
        .trackers
        .iter()
        .filter_map(|tr| tr.next_announce_secs)
        .min()
        .unwrap_or(0);
    let tracker = info
        .trackers
        .iter()
        .find(|url| {
            let host = bolttorrent_core::status::host_of(url);
            t.trackers
                .iter()
                .any(|tr| tr.host == host && tr.contacted && tr.error.is_none())
        })
        .cloned()
        .unwrap_or_default();
    let has_tracker_error =
        !t.trackers.is_empty() && t.trackers.iter().all(|tr| tr.error.is_some());
    let amount_left = t.selected_bytes.saturating_sub(t.progress_bytes);
    let time_active = if t.finished || t.kind == Kind::Air {
        t.seeding_secs
    } else {
        // stopped or queued, its clock stands still
        let until = if running(t) { now } else { last_activity };
        until.saturating_sub(t.added_unix)
    };
    let kib = |k: Option<u32>| k.map_or(0, |k| i64::from(k) * 1024);
    let mut m = Map::new();
    let mut put = |k: &str, v: Value| {
        m.insert(k.to_owned(), v);
    };
    put("added_on", json!(t.added_unix));
    put(
        "amount_left",
        json!(if t.kind == Kind::Air { 0 } else { amount_left }),
    );
    put("auto_tmm", json!(t.auto_tmm));
    put("availability", json!(t.availability.map_or(-1.0, f64::from)));
    put("category", json!(t.category.clone().unwrap_or_default()));
    put("comment", json!(info.comment));
    put("completed", json!(t.progress_bytes));
    put(
        "completion_on",
        json!(t.finished_unix.map_or(-1, |u| u as i64)),
    );
    put("content_path", json!(content_path));
    put("dl_limit", json!(kib(t.down_limit_kib)));
    put("dlspeed", json!(t.down_speed_bps));
    put("download_path", json!(download_path));
    put("downloaded", json!(t.downloaded_bytes));
    put("downloaded_session", json!(t.downloaded_bytes));
    put("eta", json!(t.eta_secs.unwrap_or(MAX_ETA).min(MAX_ETA)));
    put("f_l_piece_prio", json!(t.first_last_pieces));
    put("force_start", json!(t.forced));
    put("has_metadata", json!(true));
    put("has_other_announce_error", json!(false));
    put("has_tracker_error", json!(has_tracker_error));
    put("has_tracker_warning", json!(false));
    put("hash", json!(t.info_hash));
    put(
        "inactive_seeding_time_limit",
        json!(limit_choice_u(t.share.inactive_mins)),
    );
    put("infohash_v1", json!(infohash_v1(t)));
    put("infohash_v2", json!(t.info_hash_v2.clone().unwrap_or_default()));
    put("isPrivate", json!(info.private));
    put("private", json!(info.private));
    put("last_activity", json!(last_activity));
    put("magnet_uri", json!(info.magnet));
    put(
        "max_inactive_seeding_time",
        json!(t.inactive_limit_mins.map_or(-1, i64::from)),
    );
    put(
        "max_ratio",
        json!(t.ratio_limit.map_or(-1.0, |r| round(f64::from(r)))),
    );
    put(
        "max_seeding_time",
        json!(t.seed_time_limit_mins.map_or(-1, i64::from)),
    );
    put("name", json!(t.name));
    put("num_complete", json!(t.seeders.unwrap_or(0)));
    put("num_incomplete", json!(t.leechers.unwrap_or(0)));
    put("num_leechs", json!(leechs));
    put("num_seeds", json!(seeds));
    put("popularity", json!(0));
    put("priority", json!(priority));
    put("progress", json!(progress(t)));
    put("ratio", json!(ratio(t)));
    put("ratio_limit", json!(limit_choice_f(t.share.ratio)));
    put("reannounce", json!(next_announce));
    put(
        "root_path",
        json!(if info.single_file.is_some() {
            String::new()
        } else {
            content_path.clone()
        }),
    );
    put("save_path", json!(save_path));
    put("seeding_time", json!(t.seeding_secs));
    put(
        "seeding_time_limit",
        json!(limit_choice_u(t.share.seed_time_mins)),
    );
    put("seen_complete", json!(seen_complete(t, last_activity, now)));
    put("seq_dl", json!(t.sequential));
    put("share_limit_action", json!(action_name(t.share.action)));
    put("share_limits_mode", json!("Default"));
    put(
        "size",
        json!(t.selected_bytes.max(if t.kind == Kind::Air {
            t.total_bytes
        } else {
            0
        })),
    );
    put("state", json!(state));
    put("super_seeding", json!(t.super_seeding));
    put("tags", json!(t.tags.join(", ")));
    put("time_active", json!(time_active));
    put("total_size", json!(t.total_bytes));
    put("tracker", json!(tracker));
    put("trackers_count", json!(info.trackers.len()));
    put("up_limit", json!(kib(t.up_limit_kib)));
    put("uploaded", json!(t.uploaded_bytes));
    put("uploaded_session", json!(t.uploaded_bytes));
    put("upspeed", json!(t.up_speed_bps));
    put("error", json!(t.error.clone().unwrap_or_default()));
    // BoltTorrent's own: Air (a release of one's own files) or Intake (a download)
    put(
        "bolttorrent_kind",
        json!(if t.kind == Kind::Air { "air" } else { "intake" }),
    );
    m
}

/// qBittorrent's queue position of each unfinished download (1 = first); 0 for the rest.
pub fn queue_ranks(torrents: &[TorrentRow]) -> std::collections::HashMap<String, i64> {
    let mut queued: Vec<(&TorrentRow, u32)> = torrents
        .iter()
        .filter_map(|t| t.queue_pos.map(|p| (t, p)))
        .collect();
    queued.sort_by_key(|(_, p)| *p);
    queued
        .into_iter()
        .enumerate()
        .map(|(i, (t, _))| (t.info_hash.clone(), i as i64 + 1))
        .collect()
}

/// `torrents/info?filter=`.
pub fn filter_matches(filter: &str, obj: &Map<String, Value>) -> bool {
    let state = obj.get("state").and_then(Value::as_str).unwrap_or("");
    let up = obj.get("upspeed").and_then(Value::as_u64).unwrap_or(0);
    let down = obj.get("dlspeed").and_then(Value::as_u64).unwrap_or(0);
    let downloading = matches!(
        state,
        "downloading"
            | "metaDL"
            | "forcedMetaDL"
            | "stalledDL"
            | "checkingDL"
            | "stoppedDL"
            | "pausedDL"
            | "queuedDL"
            | "forcedDL"
    );
    let uploading = matches!(
        state,
        "uploading" | "stalledUP" | "checkingUP" | "queuedUP" | "forcedUP"
    );
    let completed = matches!(
        state,
        "uploading"
            | "stalledUP"
            | "checkingUP"
            | "stoppedUP"
            | "pausedUP"
            | "queuedUP"
            | "forcedUP"
    ) || state == "moving" && obj.get("progress").and_then(Value::as_f64) == Some(1.0);
    let stopped = matches!(state, "stoppedDL" | "stoppedUP" | "pausedDL" | "pausedUP");
    let active = up > 0
        || down > 0
        || matches!(state, "downloading" | "uploading" | "forcedDL" | "forcedUP");
    let errored = matches!(state, "error" | "missingFiles" | "unknown");
    match filter {
        "" | "all" => true,
        "downloading" => downloading,
        "seeding" => uploading,
        "completed" => completed,
        "stopped" | "paused" => stopped,
        "running" | "resumed" => !stopped,
        "active" => active,
        "inactive" => !active,
        "stalled" => matches!(state, "stalledUP" | "stalledDL"),
        "stalled_uploading" => state == "stalledUP",
        "stalled_downloading" => state == "stalledDL",
        "checking" => matches!(state, "checkingUP" | "checkingDL" | "checkingResumeData"),
        "moving" => state == "moving",
        "errored" => errored,
        _ => true,
    }
}

/// Orders two torrents by one of their fields.
pub fn compare(a: &Map<String, Value>, b: &Map<String, Value>, key: &str) -> Ordering {
    match (a.get(key), b.get(key)) {
        (Some(Value::String(x)), Some(Value::String(y))) => x.to_lowercase().cmp(&y.to_lowercase()),
        (Some(Value::Bool(x)), Some(Value::Bool(y))) => x.cmp(y),
        (Some(x), Some(y)) => {
            let (x, y) = (x.as_f64().unwrap_or(0.0), y.as_f64().unwrap_or(0.0));
            x.partial_cmp(&y).unwrap_or(Ordering::Equal)
        }
        (Some(_), None) => Ordering::Greater,
        (None, Some(_)) => Ordering::Less,
        (None, None) => Ordering::Equal,
    }
}

/// qBittorrent's file priority number.
pub fn file_priority(p: FilePriority, included: bool) -> i64 {
    match (included, p) {
        (false, _) | (_, FilePriority::Skip) => 0,
        (true, FilePriority::Normal) => 1,
        (true, FilePriority::High) => 6,
    }
}

pub fn priority_from(n: i64) -> Option<FilePriority> {
    match n {
        0 => Some(FilePriority::Skip),
        1..=5 => Some(FilePriority::Normal),
        6 | 7 => Some(FilePriority::High),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(state: SeedState) -> TorrentRow {
        TorrentRow {
            info_hash: "aa".into(),
            kind: Kind::Intake,
            state,
            ..Default::default()
        }
    }

    #[test]
    fn states_follow_qbittorrent() {
        let mut t = row(SeedState::Downloading);
        assert_eq!(state_name(&t), "stalledDL");
        t.down_speed_bps = 10;
        assert_eq!(state_name(&t), "downloading");
        t.forced = true;
        assert_eq!(state_name(&t), "forcedDL");
        let mut t = row(SeedState::Seeding);
        t.finished = true;
        assert_eq!(state_name(&t), "stalledUP");
        t.up_speed_bps = 5;
        assert_eq!(state_name(&t), "uploading");
        let mut t = row(SeedState::Paused);
        assert_eq!(state_name(&t), "stoppedDL");
        t.finished = true;
        assert_eq!(state_name(&t), "stoppedUP");
        assert_eq!(state_name(&row(SeedState::Queued)), "queuedDL");
        assert_eq!(
            state_name(&row(SeedState::Checking { fraction: 0.5 })),
            "checkingDL"
        );
        let mut air = row(SeedState::Checking { fraction: 0.5 });
        air.kind = Kind::Air;
        assert_eq!(state_name(&air), "checkingUP");
        air.state = SeedState::WaitingAdapter;
        assert_eq!(state_name(&air), "stalledUP");
        assert_eq!(
            state_name(&row(SeedState::Moving { fraction: 0.5 })),
            "moving"
        );
        let mut e = row(SeedState::Error);
        e.error = Some("File not found: D:\\x".into());
        assert_eq!(state_name(&e), "missingFiles");
        e.error = Some("hash mismatch".into());
        assert_eq!(state_name(&e), "error");
    }

    #[test]
    fn filters() {
        let o = |state: &str, up: u64| {
            let mut m = Map::new();
            m.insert("state".into(), json!(state));
            m.insert("upspeed".into(), json!(up));
            m.insert("dlspeed".into(), json!(0));
            m
        };
        assert!(filter_matches("downloading", &o("stoppedDL", 0)));
        assert!(filter_matches("stopped", &o("stoppedUP", 0)));
        assert!(filter_matches("paused", &o("stoppedUP", 0)));
        assert!(!filter_matches("running", &o("stoppedUP", 0)));
        assert!(filter_matches("seeding", &o("stalledUP", 0)));
        assert!(filter_matches("completed", &o("stoppedUP", 0)));
        assert!(filter_matches("active", &o("stalledUP", 3)));
        assert!(filter_matches("inactive", &o("stalledUP", 0)));
        assert!(filter_matches("errored", &o("missingFiles", 0)));
    }

    #[test]
    fn ratio_of_an_own_seed_counts_its_size() {
        let mut t = row(SeedState::Seeding);
        t.kind = Kind::Air;
        t.total_bytes = 1000;
        t.selected_bytes = 1000;
        t.progress_bytes = 1000;
        t.uploaded_bytes = 2500;
        assert_eq!(ratio(&t), 2.5);
        t.total_bytes = 0;
        t.selected_bytes = 0;
        assert_eq!(ratio(&t), MAX_RATIO);
    }

    #[test]
    fn ratio_is_the_one_the_limit_is_judged_by() {
        // 3 % came twice; the engine stops it when the size of the chosen files is uploaded
        let mut t = row(SeedState::Done);
        t.finished = true;
        t.total_bytes = 20_000;
        t.selected_bytes = 10_000;
        t.progress_bytes = 10_000;
        t.downloaded_bytes = 10_300;
        t.uploaded_bytes = 10_000;
        t.ratio_limit = Some(1.0);
        assert_eq!(ratio(&t), 1.0);
        // half of the files were there already: not twice the window's ratio
        t.downloaded_bytes = 5_000;
        assert_eq!(ratio(&t), 1.0);
    }

    #[test]
    fn the_last_activity_outlives_a_restart() {
        const NOW: u64 = 1_800_000_000;
        let mut t = row(SeedState::Seeding);
        t.finished = true;
        t.added_unix = NOW - 90 * 86_400;
        t.finished_unix = Some(NOW - 80 * 86_400);
        t.idle_secs = 60;
        assert_eq!(last_activity(&t, 0, NOW), NOW - 60);
        // stopped: the last hour it uploaded in, else when it was finished
        t.state = SeedState::Paused;
        t.up_hours = vec![0; 24];
        assert_eq!(last_activity(&t, 0, NOW), NOW - 80 * 86_400);
        t.up_hours[20] = 5;
        let hour = (NOW / 3600 - 3) * 3600;
        assert_eq!(last_activity(&t, 0, NOW), hour);
        // what was seen since the start counts when it is later, and data moving is now
        assert_eq!(last_activity(&t, NOW - 5, NOW), NOW - 5);
        t.up_speed_bps = 1;
        assert_eq!(last_activity(&t, 0, NOW), NOW);
        // a download that gets nothing
        let mut t = row(SeedState::Downloading);
        t.added_unix = NOW - 1000;
        t.stalled_secs = 300;
        assert_eq!(last_activity(&t, 0, NOW), NOW - 300);
    }

    #[test]
    fn the_times_of_a_stopped_torrent_stand_still() {
        let info = StaticInfo::default();
        let mut t = row(SeedState::Paused);
        t.added_unix = 1000;
        let at = |t: &TorrentRow, now| torrent_json(t, &info, 0, last_activity(t, 0, now), now);
        assert_eq!(at(&t, 5000), at(&t, 9000));
        t.finished = true;
        t.finished_unix = Some(3000);
        assert_eq!(at(&t, 5000), at(&t, 9000));
        t.state = SeedState::Seeding;
        assert_eq!(at(&t, 9000)["seen_complete"], 9000);
    }
}
