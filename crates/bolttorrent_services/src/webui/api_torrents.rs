//! `torrents/*`: the list, details, adding, and every change, each through the engine's own
//! call (so Air's rules apply as in the window: what Air refuses answers 409 with the engine's
//! words).

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Arc,
};

use hyper::StatusCode;
use serde_json::{Map, Value, json};

use bolttorrent_core::{
    web_seeds::HttpSource,
    AddOptions, AddRequest, Category, ContentLayout, Kind, LimitChoice, SeedLimits, Source,
    StopCondition, TorrentMeta, TorrentRow,
};

use super::{
    api::{
        ApiError, ApiResult, Ctx, all_tags, bad, categories_json, conflict, not_found, off_thread,
        to_kib, torrents_map,
    },
    bencode,
    form::{Params, Upload, pipe_list},
    http::Reply,
    qb,
};
use crate::state::AppState;

const FULL_PATH: &str = if cfg!(target_os = "macos") {
    "Choose a full folder path, such as /Users/you/Torrents"
} else {
    "Choose a full folder path, such as D:\\Torrents"
};

/// A torrent's name, category and tags as they are.
fn meta_of(t: &TorrentRow) -> TorrentMeta {
    TorrentMeta {
        hash: t.info_hash.clone(),
        name: t.display_name.clone(),
        category: t.category.clone(),
        tags: t.tags.clone(),
    }
}

/// Gives the torrents of `hashes` the name, category and tags `edit` makes for each, the
/// changed ones in one go.
async fn relabel(ctx: &Ctx<'_>, edit: impl Fn(&TorrentRow) -> TorrentMeta) -> ApiResult {
    let (hashes, all) = ctx.hashes()?;
    let hashes: HashSet<String> = hashes.into_iter().collect();
    let edits: Vec<TorrentMeta> = {
        let snap = ctx.state.engine.snapshot();
        snap.torrents
            .iter()
            .filter(|t| hashes.contains(&t.info_hash))
            .map(|t| (t, edit(t)))
            .filter(|(t, e)| e.category != t.category || e.tags != t.tags)
            .map(|(_, e)| e)
            .collect()
    };
    Ctx::answer(all, ctx.state.engine.set_torrents_meta(edits).await?)
}

pub async fn call(ctx: &mut Ctx<'_>, name: &str) -> ApiResult {
    let engine = ctx.state.engine.clone();
    match name {
        "info" => {
            let (state, p) = (ctx.state.clone(), ctx.p.clone());
            off_thread(move || info(&state, &p)).await
        }
        "count" => Ok(Reply::text(
            StatusCode::OK,
            engine.snapshot().torrents.len().to_string(),
        )),
        "properties" => properties(ctx),
        "trackers" => trackers(ctx),
        "webseeds" => {
            let t = ctx.torrent()?;
            let list: Vec<Value> = ctx
                .state
                .engine
                .web_seeds(&t.info_hash)?
                .into_iter()
                .map(|s| json!({ "url": s.url }))
                .collect();
            Ok(Reply::json(&list))
        }
        "files" => files(ctx),
        "pieceStates" => piece_states(ctx),
        "pieceHashes" => {
            let t = ctx.torrent()?;
            let bytes = torrent_bytes(ctx.state, &t.info_hash)?;
            Ok(Reply::json(
                &bencode::piece_hashes(&bytes).unwrap_or_default(),
            ))
        }
        "export" => {
            let t = ctx.torrent()?;
            let bytes = torrent_bytes(ctx.state, &t.info_hash)?;
            let mut r = Reply::new(StatusCode::OK, "application/x-bittorrent", bytes);
            r.headers.push((
                hyper::header::CONTENT_DISPOSITION,
                attachment(&format!("{}.torrent", t.name)),
            ));
            Ok(r)
        }
        "stop" | "pause" | "start" | "resume" => {
            let paused = matches!(name, "stop" | "pause");
            let (hashes, all) = ctx.hashes()?;
            let batch = if all {
                engine.pause_all(None, paused).await?
            } else {
                engine.set_paused_many(hashes, paused).await?
            };
            Ctx::answer(all, batch)
        }
        "delete" => {
            let files = ctx.p.bool("deleteFiles").unwrap_or(false);
            let (hashes, all) = ctx.hashes()?;
            // Nobody may be at this computer to answer a question of Windows.
            Ctx::answer(all, engine.remove_many(hashes, files, false).await?)
        }
        "recheck" => {
            let (hashes, all) = ctx.hashes()?;
            Ctx::answer(all, engine.recheck_many(hashes).await?)
        }
        "reannounce" => {
            ctx.each(|h| {
                let e = engine.clone();
                async move { e.reannounce(&h) }
            })
            .await
        }
        "add" => add(ctx).await,
        "addTrackers" => {
            let urls: Vec<String> = ctx
                .need("urls")?
                .lines()
                .map(str::trim)
                .filter(|u| !u.is_empty())
                .map(str::to_owned)
                .collect();
            if ctx.p.get("hash").is_some_and(|h| !is_all(h)) && ctx.hashes()?.0.is_empty() {
                return Err(not_found("Torrent hash was not found"));
            }
            ctx.each(|h| {
                let (e, urls) = (engine.clone(), urls.clone());
                async move { e.add_trackers(&h, urls).await }
            })
            .await
        }
        "editTracker" => edit_tracker(ctx).await,
        "removeTrackers" => remove_trackers(ctx).await,
        "addPeers" => {
            let peers = pipe_list(ctx.need("peers")?);
            let valid: Vec<String> = peers
                .into_iter()
                .filter(|p| p.parse::<std::net::SocketAddr>().is_ok())
                .collect();
            if valid.is_empty() {
                return Err(bad("None of the supplied peers are valid"));
            }
            let services = ctx.services();
            ctx.each(|h| {
                let (s, v) = (services.clone(), valid.clone());
                async move { s.add_peers(&h, v).await.map(|_| ()) }
            })
            .await
        }
        "increasePrio" | "decreasePrio" | "topPrio" | "bottomPrio" => queue(ctx, name).await,
        "filePrio" => file_prio(ctx).await,
        "downloadLimit" | "uploadLimit" => {
            let hashes: HashSet<String> = ctx.hashes()?.0.into_iter().collect();
            let snap = engine.snapshot();
            let mut out = Map::new();
            for t in snap
                .torrents
                .iter()
                .filter(|t| hashes.contains(&t.info_hash))
            {
                let k = if name == "downloadLimit" {
                    t.down_limit_kib
                } else {
                    t.up_limit_kib
                };
                out.insert(
                    t.info_hash.clone(),
                    json!(k.map_or(0, |k| u64::from(k) * 1024)),
                );
            }
            Ok(Reply::json(&out))
        }
        "setDownloadLimit" | "setUploadLimit" => {
            let limit = ctx
                .p
                .i64("limit")
                .ok_or_else(|| bad("Missing required parameter: 'limit'"))?;
            let down = name == "setDownloadLimit";
            let state = ctx.state.clone();
            ctx.each(|h| {
                let state = state.clone();
                async move {
                    let t = row(&state, &h)?;
                    let (up, dn) = if down {
                        (t.up_limit_kib, to_kib(limit))
                    } else {
                        (to_kib(limit), t.down_limit_kib)
                    };
                    state
                        .engine
                        .set_torrent_limits(&h, up, dn, t.peer_limit)
                        .await
                }
            })
            .await
        }
        "setShareLimits" => {
            let limits = share_limits(ctx)?;
            ctx.each(|h| {
                let e = engine.clone();
                async move { e.set_share_limits(&h, limits).await }
            })
            .await
        }
        "setLocation" | "setSavePath" => {
            let key = if name == "setLocation" {
                "location"
            } else {
                "path"
            };
            let location = ctx
                .p
                .text(key)
                .or_else(|| ctx.p.text("savePath"))
                .ok_or_else(|| bad("Save path is empty"))?
                .to_owned();
            let folder = PathBuf::from(&location);
            if !folder.is_absolute() {
                return Err(bad(FULL_PATH));
            }
            std::fs::create_dir_all(&folder)
                .map_err(|e| conflict(format!("Cannot create save path: {e}")))?;
            set_location(ctx, folder).await
        }
        "setDownloadPath" => Err(conflict(
            "BoltTorrent keeps unfinished downloads in one folder for all of them (Settings → Downloads)",
        )),
        "rename" => {
            let t = ctx.torrent()?;
            let new_name = ctx
                .p
                .text("name")
                .ok_or_else(|| conflict("Torrent name is empty"))?;
            engine
                .set_torrent_meta(
                    &t.info_hash,
                    Some(new_name.to_owned()),
                    t.category.clone(),
                    t.tags.clone(),
                )
                .await?;
            Ok(Reply::ok())
        }
        "setCategory" => {
            let cat = ctx.p.get("category").unwrap_or("").trim().to_owned();
            let cat = if cat.is_empty() {
                cat
            } else {
                existing_category(ctx.state, &cat)
                    .ok_or_else(|| conflict("Category name does not exist"))?
            };
            relabel(ctx, |t| TorrentMeta {
                category: (!cat.is_empty()).then(|| cat.clone()),
                ..meta_of(t)
            })
            .await
        }
        "categories" => Ok(Reply::json(&categories_json(ctx.state))),
        "createCategory" | "editCategory" => edit_category(ctx, name == "createCategory").await,
        "removeCategories" => {
            let gone: Vec<String> = ctx
                .need("categories")?
                .lines()
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(str::to_owned)
                .collect();
            let list: Vec<Category> = engine
                .snapshot()
                .settings
                .categories
                .iter()
                .filter(|c| !gone.iter().any(|g| g.eq_ignore_ascii_case(&c.name)))
                .cloned()
                .collect();
            engine.set_categories(list).await?;
            Ok(Reply::ok())
        }
        "tags" => Ok(Reply::json(&all_tags(ctx.state))),
        "createTags" => {
            let new = tag_list(ctx.need("tags")?);
            remember_tags(ctx.state, &new);
            Ok(Reply::ok())
        }
        "deleteTags" => {
            let gone = tag_list(ctx.need("tags")?);
            ctx.state.webui.tags.lock().retain(|t| !gone.contains(t));
            ctx.state.webui.save_tags();
            let mut edits: Vec<TorrentMeta> = Vec::new();
            for t in engine.snapshot().torrents.iter() {
                if t.tags.iter().any(|x| gone.contains(x)) {
                    let mut edit = meta_of(t);
                    edit.tags.retain(|x| !gone.contains(x));
                    edits.push(edit);
                }
            }
            Ctx::answer(false, engine.set_torrents_meta(edits).await?)
        }
        "addTags" | "removeTags" | "setTags" => {
            let given = tag_list(ctx.p.get("tags").unwrap_or(""));
            if name != "removeTags" {
                remember_tags(ctx.state, &given);
            }
            relabel(ctx, |t| {
                let mut edit = meta_of(t);
                match name {
                    "addTags" => {
                        for g in &given {
                            if !edit.tags.contains(g) {
                                edit.tags.push(g.clone());
                            }
                        }
                    }
                    // an empty list removes every tag
                    "removeTags" if given.is_empty() => edit.tags.clear(),
                    "removeTags" => edit.tags.retain(|x| !given.contains(x)),
                    _ => edit.tags = given.clone(),
                }
                edit
            })
            .await
        }
        "setAutoManagement" => {
            let on = ctx.p.bool("enable").unwrap_or(false);
            ctx.each(|h| {
                let e = engine.clone();
                async move { e.set_auto_tmm(&h, on).await }
            })
            .await
        }
        "toggleSequentialDownload" | "toggleFirstLastPiecePrio" => {
            let seq = name == "toggleSequentialDownload";
            let state = ctx.state.clone();
            ctx.each(|h| {
                let state = state.clone();
                async move {
                    let t = row(&state, &h)?;
                    if seq {
                        state.engine.set_sequential(&h, !t.sequential).await
                    } else {
                        state
                            .engine
                            .set_first_last_pieces(&h, !t.first_last_pieces)
                            .await
                    }
                }
            })
            .await
        }
        "setSequentialDownload" | "setFirstLastPiecePrio" => {
            let on = ctx.p.bool("value").unwrap_or(false);
            let seq = name == "setSequentialDownload";
            ctx.each(|h| {
                let e = engine.clone();
                async move {
                    if seq {
                        e.set_sequential(&h, on).await
                    } else {
                        e.set_first_last_pieces(&h, on).await
                    }
                }
            })
            .await
        }
        "setForceStart" => {
            let on = ctx.p.bool("value").unwrap_or(false);
            ctx.each(|h| {
                let e = engine.clone();
                async move { e.set_forced(&h, on).await }
            })
            .await
        }
        "setSuperSeeding" => {
            let on = ctx.p.bool("value").unwrap_or(false);
            ctx.each(|h| {
                let e = engine.clone();
                async move { e.set_super_seeding(&h, on).await }
            })
            .await
        }
        "renameFile" | "renameFolder" => rename_path(ctx).await,
        "addWebSeeds" | "editWebSeed" | "removeWebSeeds" => web_seeds(ctx, name).await,
        "setComment" => Err(conflict(
            "BoltTorrent keeps the .torrent file as it came: this cannot be changed",
        )),
        _ => Err(not_found("Endpoint does not exist")),
    }
}

fn is_all(h: &str) -> bool {
    h.trim().eq_ignore_ascii_case("all") || h.trim() == "*"
}

fn row(state: &AppState, hash: &str) -> anyhow::Result<TorrentRow> {
    state
        .engine
        .snapshot()
        .torrents
        .iter()
        .find(|t| t.info_hash == hash)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("Torrent hash was not found"))
}

fn torrent_bytes(state: &AppState, hash: &str) -> Result<Vec<u8>, ApiError> {
    let path = state.engine.torrent_file(hash)?;
    std::fs::read(path).map_err(|e| conflict(format!("Could not read the .torrent file: {e}")))
}

/// `Content-Disposition` of a file to save: the name in ASCII for old clients, and as it is in
/// `filename*` (RFC 6266); a header with other letters in it would not be sent at all.
fn attachment(name: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| if c.is_control() || r#"\/:*?"<>|"#.contains(c) { '_' } else { c })
        .collect();
    let plain: String = name.chars().map(|c| if c.is_ascii() { c } else { '_' }).collect();
    let mut exact = String::new();
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            exact.push(char::from(b));
        } else {
            exact.push_str(&format!("%{b:02X}"));
        }
    }
    format!("attachment; filename=\"{plain}\"; filename*=UTF-8''{exact}")
}

fn tag_list(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect()
}

fn remember_tags(state: &AppState, new: &[String]) {
    let mut changed = false;
    {
        let mut tags = state.webui.tags.lock();
        for t in new {
            if !tags.contains(t) {
                tags.push(t.clone());
                changed = true;
            }
        }
    }
    if changed {
        state.webui.save_tags();
    }
}

/// One folder written two ways: letter case, the kind of slash and one at the end do not count.
fn same_folder(a: &str, b: &str) -> bool {
    Path::new(&a.to_lowercase()) == Path::new(&b.to_lowercase())
}

/// Moves the torrents' files to `folder`. The answer comes at once, as in qBittorrent: copying
/// to another disk can take hours. What goes wrong then is written into the journal.
async fn set_location(ctx: &Ctx<'_>, folder: PathBuf) -> ApiResult {
    let engine = ctx.state.engine.clone();
    let (hashes, all) = ctx.hashes()?;
    let mut refused = None;
    let mut moves = Vec::new();
    for h in hashes {
        let Ok(t) = row(ctx.state, &h) else { continue };
        if t.kind == Kind::Air {
            // refused before anything is done, in the engine's own words
            refused = engine.move_storage(&h, folder.clone()).await.err().or(refused);
            continue;
        }
        let (now_in, ..) = qb::paths(&t, &qb::static_info(ctx.state, &h));
        // a torrent that is there already has nothing to move
        if !same_folder(&now_in, &folder.to_string_lossy()) {
            moves.push(h);
        }
    }
    ctx.state.rt.spawn(async move {
        for h in moves {
            if let Err(e) = engine.move_storage(&h, folder.clone()).await {
                let head = crate::notify::localize(
                    "The files were not moved",
                    "Файлы не\u{a0}перенесены",
                );
                tracing::warn!("Web UI: could not move {h}: {e:#}");
                engine.note_torrent_problem(&h, &format!("{head}: {e:#}"));
            }
        }
    });
    match refused {
        Some(e) if !all => Err(e.into()),
        _ => Ok(Reply::ok()),
    }
}

// ---- the list and details ---------------------------------------------------------------------

fn info(state: &AppState, p: &Params) -> ApiResult {
    let map = torrents_map(state);
    let filter = p.get("filter").unwrap_or("all");
    let hashes: Option<HashSet<String>> = p.text("hashes").map(|h| {
        pipe_list(h)
            .into_iter()
            .map(|h| h.to_ascii_lowercase())
            .collect()
    });
    let mut list: Vec<Map<String, Value>> = map
        .into_iter()
        .filter_map(|(_, v)| match v {
            Value::Object(o) => Some(o),
            _ => None,
        })
        .filter(|o| qb::filter_matches(filter, o))
        .filter(|o| match p.get("category") {
            None => true,
            // names that differ only in case are one category, see `existing_category`
            Some(c) => o
                .get("category")
                .and_then(Value::as_str)
                .is_some_and(|x| x.eq_ignore_ascii_case(c)),
        })
        .filter(|o| match p.get("tag") {
            None => true,
            Some("") => o.get("tags").and_then(Value::as_str) == Some(""),
            Some(tag) => o
                .get("tags")
                .and_then(Value::as_str)
                .is_some_and(|t| t.split(", ").any(|x| x == tag)),
        })
        .filter(|o| match &hashes {
            None => true,
            Some(h) => o
                .get("hash")
                .and_then(Value::as_str)
                .is_some_and(|x| h.contains(&x.to_ascii_lowercase())),
        })
        .filter(|o| match p.bool("private") {
            None => true,
            Some(want) => o.get("private").and_then(Value::as_bool) == Some(want),
        })
        .collect();
    if let Some(key) = p.text("sort") {
        list.sort_by(|a, b| qb::compare(a, b, key));
    } else {
        list.sort_by(|a, b| qb::compare(a, b, "added_on"));
    }
    if p.bool("reverse").unwrap_or(false) {
        list.reverse();
    }
    let len = list.len() as i64;
    let offset = p.i64("offset").unwrap_or(0);
    let start = if offset < 0 {
        (len + offset).max(0)
    } else {
        offset.min(len)
    } as usize;
    let mut list: Vec<Map<String, Value>> = list.into_iter().skip(start).collect();
    if let Some(limit) = p.i64("limit").filter(|&l| l > 0) {
        list.truncate(limit as usize);
    }
    Ok(Reply::json(&list))
}

fn properties(ctx: &Ctx) -> ApiResult {
    let t = ctx.torrent()?;
    let info = qb::static_info(ctx.state, &t.info_hash);
    let (save_path, _, download_path) = qb::paths(&t, &info);
    let now = qb::unix_now();
    let elapsed = now.saturating_sub(t.added_unix).max(1);
    let have = state_pieces_have(ctx.state, &t, &info);
    let last = ctx.state.webui.activity.lock().get(&t.info_hash).copied().unwrap_or(0);
    let seeds = t
        .peers
        .iter()
        .filter(|p| p.progress.is_some_and(|p| p >= 1.0))
        .count();
    let opt = |v: Option<u64>| v.map_or(-1, |v| v as i64);
    // json! has a recursion limit: two halves
    let mut out = json!({
        "addition_date": t.added_unix,
        "comment": info.comment,
        "completion_date": opt(t.finished_unix),
        "created_by": info.created_by,
        "creation_date": opt(info.creation_unix),
        "dl_limit": t.down_limit_kib.map_or(-1, |k| i64::from(k) * 1024),
        "dl_speed": t.down_speed_bps,
        "dl_speed_avg": t.downloaded_bytes / elapsed,
        "download_path": download_path,
        "eta": t.eta_secs.unwrap_or(qb::MAX_ETA).min(qb::MAX_ETA),
        "has_metadata": true,
        "hash": t.info_hash,
        "infohash_v1": qb::infohash_v1(&t),
        "infohash_v2": t.info_hash_v2.clone().unwrap_or_default(),
        "isPrivate": info.private,
        "is_private": info.private,
        "last_seen": match qb::seen_complete(&t, qb::last_activity(&t, last, now), now) {
            0 => -1,
            at => at as i64,
        },
        "name": t.name,
    });
    let rest = json!({
        "nb_connections": t.peers_connected,
        "nb_connections_limit": t.peer_limit.map_or(-1, i64::from),
        "peers": t.peers.len().saturating_sub(seeds),
        "peers_total": t.leechers.unwrap_or(0),
        "piece_size": info.piece_length,
        "pieces_have": have,
        "pieces_num": info.pieces,
        "popularity": 0,
        "reannounce": t.trackers.iter().filter_map(|x| x.next_announce_secs).min().unwrap_or(0),
        "save_path": save_path,
        "seeding_time": t.seeding_secs,
        "seeds": seeds,
        "seeds_total": t.seeders.unwrap_or(0),
        "share_ratio": qb::ratio(&t),
        "time_elapsed": if t.finished { t.seeding_secs } else { elapsed },
        "total_downloaded": t.downloaded_bytes,
        "total_downloaded_session": t.downloaded_bytes,
        "total_size": t.total_bytes,
        "total_uploaded": t.uploaded_bytes,
        "total_uploaded_session": t.uploaded_bytes,
        "total_wasted": 0,
        "up_limit": t.up_limit_kib.map_or(-1, |k| i64::from(k) * 1024),
        "up_speed": t.up_speed_bps,
        "up_speed_avg": t.uploaded_bytes / elapsed,
    });
    if let (Value::Object(a), Value::Object(b)) = (&mut out, rest) {
        a.extend(b);
    }
    Ok(Reply::json(&out))
}

fn state_pieces_have(state: &AppState, t: &TorrentRow, info: &StaticInfo) -> u64 {
    match state.engine.haves(&t.info_hash) {
        Ok((bits, count)) => (0..count as usize)
            .filter(|i| bits.get(i / 8).is_some_and(|b| b & (0x80 >> (i % 8)) != 0))
            .count() as u64,
        Err(_) if t.finished || t.kind == Kind::Air => u64::from(info.pieces),
        Err(_) => 0,
    }
}

use qb::StaticInfo;

fn piece_states(ctx: &Ctx) -> ApiResult {
    let t = ctx.torrent()?;
    let info = qb::static_info(ctx.state, &t.info_hash);
    let states: Vec<u8> = match ctx.state.engine.haves(&t.info_hash) {
        Ok((bits, count)) => (0..count as usize)
            .map(|i| {
                if bits.get(i / 8).is_some_and(|b| b & (0x80 >> (i % 8)) != 0) {
                    2
                } else {
                    0
                }
            })
            .collect(),
        Err(_) => {
            let v = if t.finished || t.kind == Kind::Air {
                2
            } else {
                0
            };
            vec![v; info.pieces as usize]
        }
    };
    Ok(Reply::json(&states))
}

fn trackers(ctx: &Ctx) -> ApiResult {
    let t = ctx.torrent()?;
    let info = qb::static_info(ctx.state, &t.info_hash);
    let snap = ctx.state.engine.snapshot();
    let s = &snap.settings;
    let (dht, lsd) = if t.kind == Kind::Intake {
        (s.intake_dht, s.intake_lsd)
    } else {
        (ctx.state.engine.network().0, false)
    };
    let pseudo = |name: &str, on: bool| {
        let (status, msg) = if info.private {
            (0, "This torrent is private")
        } else if on {
            (2, "")
        } else {
            (0, "")
        };
        json!({
            "url": name, "status": status, "tier": -1, "msg": msg,
            "num_peers": 0, "num_seeds": 0, "num_leeches": 0, "num_downloaded": 0,
        })
    };
    let mut out = vec![
        pseudo("** [DHT] **", dht),
        pseudo("** [PeX] **", true),
        pseudo("** [LSD] **", lsd),
    ];
    for row in ctx.state.engine.trackers(&t.info_hash).unwrap_or_default() {
        let host = bolttorrent_core::status::host_of(&row.url);
        let live = t.trackers.iter().find(|x| x.host == host);
        let status = match live {
            Some(l) if l.error.is_some() => 4,
            Some(l) if l.contacted => 2,
            _ => 1,
        };
        let seeds = live.and_then(|l| l.seeders).map_or(-1, i64::from);
        let leeches = live.and_then(|l| l.leechers).map_or(-1, i64::from);
        let next = live.and_then(|l| l.next_announce_secs).unwrap_or(0);
        out.push(json!({
            "url": row.url,
            "status": status,
            "tier": row.tier,
            "msg": live.and_then(|l| l.error.clone()).unwrap_or_default(),
            "num_peers": if seeds < 0 { -1 } else { seeds + leeches.max(0) },
            "num_seeds": seeds,
            "num_leeches": leeches,
            "num_downloaded": -1,
            "next_announce": next,
            "min_announce": next,
            "endpoints": [],
        }));
    }
    Ok(Reply::json(&out))
}

fn files(ctx: &Ctx) -> ApiResult {
    let t = ctx.torrent()?;
    let info = qb::static_info(ctx.state, &t.info_hash);
    let root = qb::root_name(&t, &info);
    let wanted: Option<Vec<usize>> = ctx
        .p
        .text("indexes")
        .map(|s| pipe_list(s).iter().filter_map(|i| i.parse().ok()).collect());
    let files = ctx.state.engine.files(&t.info_hash)?;
    let piece = u64::from(info.piece_length.max(1));
    // How many connected peers have each piece; empty while the torrent is not running.
    let counts = ctx
        .state
        .engine
        .piece_availability(&t.info_hash)
        .unwrap_or_default();
    let mut offset = 0u64;
    let mut out = Vec::new();
    for f in &files {
        let first = offset / piece;
        let last = (offset + f.length.max(1) - 1) / piece;
        offset += f.length;
        if wanted.as_ref().is_some_and(|w| !w.contains(&f.index)) {
            continue;
        }
        let mut name = f.path.join("/");
        if let Some(r) = &root {
            name = format!("{r}/{name}");
        }
        let progress = if f.length == 0 {
            1.0
        } else {
            f.have_bytes as f64 / f.length as f64
        };
        out.push(json!({
            "index": f.index,
            "name": name,
            "size": f.length,
            "progress": progress,
            "priority": qb::file_priority(f.priority, f.included),
            "is_seed": f.have_bytes >= f.length,
            "piece_range": [first, last],
            "availability": file_availability(&counts, first, last),
        }));
    }
    Ok(Reply::json(&out))
}

/// qBittorrent's file availability: the share of the file's pieces some connected peer has;
/// -1 while the torrent is not running.
fn file_availability(counts: &[u32], first: u64, last: u64) -> f64 {
    let (first, last) = (first as usize, last as usize);
    if counts.is_empty() || first >= counts.len() {
        return -1.0;
    }
    let range = &counts[first..=last.min(counts.len() - 1)];
    range.iter().filter(|c| **c > 0).count() as f64 / range.len() as f64
}

// ---- adding -----------------------------------------------------------------------------------

/// What `torrents/add` asks besides the sources.
#[derive(Clone)]
struct AddParams {
    folder: PathBuf,
    category: Option<String>,
    tags: Vec<String>,
    paused: bool,
    skip_check: bool,
    layout: Option<ContentLayout>,
    rename: Option<String>,
    up: Option<u32>,
    down: Option<u32>,
    share: Option<SeedLimits>,
    auto_tmm: Option<bool>,
    sequential: bool,
    first_last: bool,
    top: Option<bool>,
    stop_condition: Option<StopCondition>,
    forced: bool,
}

fn layout_from(ctx: &Ctx) -> Option<ContentLayout> {
    if let Some(l) = ctx.p.text("contentLayout") {
        return match l {
            "Subfolder" | "Create subfolder" => Some(ContentLayout::Subfolder),
            "NoSubfolder" | "Don't create subfolder" => Some(ContentLayout::NoSubfolder),
            _ => Some(ContentLayout::Original),
        };
    }
    match ctx.p.bool("root_folder") {
        Some(true) => Some(ContentLayout::Subfolder),
        Some(false) => Some(ContentLayout::NoSubfolder),
        None => None,
    }
}

fn limit_choice_f(v: Option<f64>) -> LimitChoice<f32> {
    match v {
        None => LimitChoice::Global,
        Some(v) if v <= -2.0 => LimitChoice::Global,
        Some(v) if v < 0.0 => LimitChoice::Unlimited,
        Some(v) => LimitChoice::Own(v as f32),
    }
}

fn limit_choice_u(v: Option<i64>) -> LimitChoice<u32> {
    match v {
        None => LimitChoice::Global,
        Some(v) if v <= -2 => LimitChoice::Global,
        Some(v) if v < 0 => LimitChoice::Unlimited,
        Some(v) => LimitChoice::Own(u32::try_from(v).unwrap_or(u32::MAX)),
    }
}

fn share_limits(ctx: &Ctx) -> Result<SeedLimits, ApiError> {
    let ratio = ctx.p.f64("ratioLimit");
    let time = ctx.p.i64("seedingTimeLimit");
    if ratio.is_none() && time.is_none() {
        return Err(bad("Missing required parameter: 'ratioLimit'"));
    }
    let action = match ctx.p.get("shareLimitAction") {
        None => None,
        Some(a) => qb::action_from(a).ok_or_else(|| bad("Invalid shareLimitAction"))?,
    };
    Ok(SeedLimits {
        ratio: limit_choice_f(ratio),
        seed_time_mins: limit_choice_u(time),
        inactive_mins: limit_choice_u(ctx.p.i64("inactiveSeedingTimeLimit")),
        action,
    })
}

/// The category that has this name, as it is written in the list. Two that differ only in case
/// cannot both exist (the engine refuses them), so Sonarr's "TV" is the "tv" that is there.
fn existing_category(state: &AppState, name: &str) -> Option<String> {
    let snap = state.engine.snapshot();
    let mut all = snap.settings.categories.iter();
    all.find(|c| c.name.eq_ignore_ascii_case(name)).map(|c| c.name.clone())
}

/// Adds the category when there is none of this name; the name to give to torrents.
async fn ensure_category(state: &AppState, name: &str) -> anyhow::Result<String> {
    if let Some(name) = existing_category(state, name) {
        return Ok(name);
    }
    let snap = state.engine.snapshot();
    let mut list = snap.settings.categories.clone();
    list.push(Category {
        name: name.to_owned(),
        folder: None,
    });
    state.engine.set_categories(list).await?;
    Ok(name.to_owned())
}

/// Adds one source to Intake and applies the options the engine takes after adding.
async fn add_one(state: Arc<AppState>, source: Source, p: AddParams) -> anyhow::Result<String> {
    let settings = state.engine.snapshot().settings.clone();
    let hash = state
        .engine
        .add_request(AddRequest {
            source,
            kind: Kind::Intake,
            folder: p.folder.clone(),
            only_files: None,
            start_paused: p.paused,
            ratio_limit: settings.default_ratio_limit,
            opts: AddOptions {
                layout: p.layout,
                auto_tmm: p.auto_tmm,
                category: p.category.clone(),
                stop_condition: p.stop_condition,
                add_to_top: p.top,
                skip_check: p.skip_check,
                ..AddOptions::default()
            },
        })
        .await?;
    let t = row(&state, &hash)?;
    let mut tags = t.tags.clone();
    for g in &p.tags {
        if !tags.contains(g) {
            tags.push(g.clone());
        }
    }
    if p.rename.is_some() || tags != t.tags || p.category != t.category {
        state
            .engine
            .set_torrent_meta(
                &hash,
                p.rename.clone().or(t.display_name.clone()),
                p.category.clone().or(t.category.clone()),
                tags,
            )
            .await?;
    }
    if p.up.is_some() || p.down.is_some() {
        state
            .engine
            .set_torrent_limits(&hash, p.up, p.down, t.peer_limit)
            .await?;
    }
    if let Some(share) = p.share {
        state.engine.set_share_limits(&hash, share).await?;
    }
    if p.sequential {
        state.engine.set_sequential(&hash, true).await?;
    }
    if p.first_last {
        state.engine.set_first_last_pieces(&hash, true).await?;
    }
    if p.forced {
        state.engine.set_forced(&hash, true).await?;
    }
    Ok(hash)
}

async fn add(ctx: &mut Ctx<'_>) -> ApiResult {
    let p = &ctx.p;
    let urls: Vec<String> = p
        .get("urls")
        .unwrap_or("")
        .lines()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_owned)
        .collect();
    let uploads: Vec<Upload> = p.files.get("torrents").cloned().unwrap_or_default();
    if urls.is_empty() && uploads.is_empty() {
        return Err(bad("Missing required parameter: 'urls' or 'torrents'"));
    }
    let category = match p.text("category") {
        Some(c) => Some(ensure_category(ctx.state, c).await?),
        None => None,
    };
    let save = p.text("savepath").or_else(|| p.text("savePath"));
    let folder = match save {
        Some(s) => {
            let f = PathBuf::from(s);
            if !f.is_absolute() {
                return Err(bad(FULL_PATH));
            }
            f
        }
        None => PathBuf::from(ctx.state.settings.lock().download_dir.clone()),
    };
    let share = if p.has("ratioLimit") || p.has("seedingTimeLimit") {
        Some(SeedLimits {
            ratio: limit_choice_f(p.f64("ratioLimit")),
            seed_time_mins: limit_choice_u(p.i64("seedingTimeLimit")),
            inactive_mins: limit_choice_u(p.i64("inactiveSeedingTimeLimit")),
            action: p
                .get("shareLimitAction")
                .and_then(qb::action_from)
                .flatten(),
        })
    } else {
        None
    };
    let settings = ctx.state.engine.snapshot().settings.clone();
    let params = AddParams {
        folder,
        category,
        tags: tag_list(p.get("tags").unwrap_or("")),
        paused: p
            .bool("stopped")
            .or_else(|| p.bool("paused"))
            .unwrap_or(settings.adding.start_paused),
        skip_check: p
            .bool("skip_checking")
            .or_else(|| p.bool("seedMode"))
            .unwrap_or(false),
        layout: layout_from(ctx),
        rename: p.text("rename").map(str::to_owned),
        up: p.i64("upLimit").and_then(to_kib),
        down: p.i64("dlLimit").and_then(to_kib),
        share,
        // an explicit folder means manual mode, as in qBittorrent
        auto_tmm: p.bool("autoTMM").or(save.map(|_| false)),
        sequential: p.bool("sequentialDownload").unwrap_or(false),
        first_last: p.bool("firstLastPiecePrio").unwrap_or(false),
        top: p.bool("addToTopOfQueue"),
        stop_condition: match p.text("stopCondition") {
            Some("MetadataReceived") => Some(StopCondition::MetadataReceived),
            Some("FilesChecked") => Some(StopCondition::FilesChecked),
            Some("None") => Some(StopCondition::None),
            _ => None,
        },
        forced: p.bool("forced").unwrap_or(false),
    };
    remember_tags(ctx.state, &params.tags);

    let (mut success, mut failure, mut pending) = (0u32, 0u32, 0u32);
    let mut added = Vec::new();
    let mut last_error = None;
    // .torrent files are added at once
    let dir = ctx.state.engine.data_dir().join("webui-upload");
    for up in uploads {
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join(format!(
            "{}-{}.torrent",
            std::process::id(),
            super::auth::random_token()
        ));
        if let Err(e) = std::fs::write(&file, &up.data) {
            failure += 1;
            last_error = Some(format!("{e}"));
            continue;
        }
        let r = add_one(
            ctx.state.clone(),
            Source::File(file.clone()),
            params.clone(),
        )
        .await;
        let _ = std::fs::remove_file(&file);
        match r {
            Ok(h) => {
                success += 1;
                added.push(h);
            }
            Err(e) => {
                tracing::warn!("Web UI: could not add {}: {e:#}", up.filename);
                if format!("{e:#}").contains("Invalid .torrent") {
                    return Err(ApiError(
                        StatusCode::UNSUPPORTED_MEDIA_TYPE,
                        "Torrent file is not valid".into(),
                    ));
                }
                last_error = Some(format!("{e:#}"));
                failure += 1;
            }
        }
    }
    // links are fetched in the background (a magnet's file list can take minutes)
    for url in urls {
        let source = if url.starts_with("magnet:") {
            Source::Magnet(url.clone())
        } else if url.starts_with("http://") || url.starts_with("https://") {
            Source::Url(url.clone())
        } else if let Some(path) = url.strip_prefix("file:///") {
            Source::File(PathBuf::from(path))
        } else if url.len() == 40 && url.chars().all(|c| c.is_ascii_hexdigit()) {
            Source::Magnet(format!("magnet:?xt=urn:btih:{url}"))
        } else if PathBuf::from(&url).is_absolute() {
            Source::File(PathBuf::from(&url))
        } else {
            failure += 1;
            last_error = Some(format!("Not a link BoltTorrent can add: {url}"));
            continue;
        };
        pending += 1;
        let (state, params) = (ctx.state.clone(), params.clone());
        ctx.state.rt.spawn(async move {
            if let Err(e) = add_one(state, source, params).await {
                tracing::warn!(
                    "Web UI: could not add {}: {e:#}",
                    bolttorrent_core::status::sanitize(&url)
                );
            }
        });
    }
    let body = json!({
        "success_count": success,
        "pending_count": pending,
        "failure_count": failure,
        "added_torrent_ids": added,
    });
    if success == 0 && pending == 0 {
        return Err(conflict(
            last_error.unwrap_or_else(|| "No torrents were added".into()),
        ));
    }
    let mut r = Reply::json(&body);
    if pending > 0 {
        r.status = StatusCode::ACCEPTED;
    }
    Ok(r)
}

// ---- trackers ---------------------------------------------------------------------------------

async fn edit_tracker(ctx: &Ctx<'_>) -> ApiResult {
    let t = ctx.torrent()?;
    let old = ctx
        .p
        .text("url")
        .or_else(|| ctx.p.text("origUrl"))
        .ok_or_else(|| bad("Missing required parameter: 'url'"))?;
    let new = ctx.p.text("newUrl");
    let engine = &ctx.state.engine;
    let list = engine.trackers(&t.info_hash)?;
    let id = list
        .iter()
        .find(|r| r.url == old)
        .map(|r| r.id)
        .ok_or_else(|| conflict("Tracker not found"))?;
    if let Some(new) = new {
        let ok = url::Url::parse(new)
            .is_ok_and(|u| matches!(u.scheme(), "http" | "https" | "udp" | "ws" | "wss"));
        if !ok {
            return Err(bad("New tracker URL is invalid"));
        }
        if list.iter().any(|r| r.url == new) {
            return Err(conflict("New tracker URL already exists"));
        }
        engine
            .add_trackers(&t.info_hash, vec![new.to_owned()])
            .await?;
        engine.remove_tracker(&t.info_hash, id).await?;
    }
    Ok(Reply::new(StatusCode::NO_CONTENT, "text/plain", ""))
}

async fn remove_trackers(ctx: &Ctx<'_>) -> ApiResult {
    let urls = pipe_list(ctx.need("urls")?);
    let (hashes, _) = ctx.hashes()?;
    if hashes.is_empty() {
        return Err(not_found("Torrent hash was not found"));
    }
    let engine = &ctx.state.engine;
    let mut removed = 0;
    for h in hashes {
        let list = engine.trackers(&h).unwrap_or_default();
        let mut ids: Vec<u64> = list
            .iter()
            .filter(|r| urls.contains(&r.url))
            .map(|r| r.id)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        for id in ids {
            engine.remove_tracker(&h, id).await?;
            removed += 1;
        }
    }
    if removed == 0 {
        return Err(conflict("All urls were not found"));
    }
    Ok(Reply::ok())
}

// ---- queue and files --------------------------------------------------------------------------

async fn queue(ctx: &Ctx<'_>, name: &str) -> ApiResult {
    let (hashes, _) = ctx.hashes()?;
    let engine = &ctx.state.engine;
    let mut first_err = None;
    let mut ordered = hashes.clone();
    // move the later ones first when going up, the earlier ones first when going down, so a
    // group keeps its own order
    let ranks = qb::queue_ranks(&engine.snapshot().torrents);
    ordered.sort_by_key(|h| ranks.get(h).copied().unwrap_or(i64::MAX));
    if matches!(name, "decreasePrio" | "topPrio") {
        ordered.reverse();
    }
    for h in ordered {
        let ranks = qb::queue_ranks(&engine.snapshot().torrents);
        let Some(&rank) = ranks.get(&h) else { continue };
        let pos = (rank - 1) as usize;
        let new = match name {
            "increasePrio" => pos.saturating_sub(1),
            "decreasePrio" => pos + 1,
            "topPrio" => 0,
            _ => usize::MAX / 2,
        };
        if let Err(e) = engine.move_in_queue(&h, new).await
            && first_err.is_none()
        {
            first_err = Some(e);
        }
    }
    match first_err {
        Some(e) => Err(e.into()),
        None => Ok(Reply::ok()),
    }
}

async fn file_prio(ctx: &Ctx<'_>) -> ApiResult {
    let prio = ctx
        .p
        .i64("priority")
        .and_then(qb::priority_from)
        .ok_or_else(|| bad("Priority is invalid"))?;
    let ids: Result<Vec<usize>, _> = pipe_list(ctx.need("id")?)
        .iter()
        .map(|i| i.parse::<usize>())
        .collect();
    let ids = ids.map_err(|_| bad("File IDs must be integers"))?;
    let t = ctx.torrent()?;
    let files = ctx.state.engine.files(&t.info_hash)?;
    if ids.iter().any(|i| !files.iter().any(|f| f.index == *i)) {
        return Err(conflict("File IDs are not valid"));
    }
    ctx.state
        .engine
        .set_file_priority(&t.info_hash, ids, prio)
        .await?;
    Ok(Reply::ok())
}

/// `renameFile` / `renameFolder`: the paths as `files` shows them (the torrent's own folder
/// first). The engine renames the last part in place.
async fn rename_path(ctx: &Ctx<'_>) -> ApiResult {
    let t = ctx.torrent()?;
    let old = ctx.need("oldPath")?.trim().replace('\\', "/");
    let new = ctx
        .p
        .get("newPath")
        .ok_or_else(|| bad("Missing required parameter: 'newPath'"))?
        .trim()
        .replace('\\', "/");
    let info = qb::static_info(ctx.state, &t.info_hash);
    let root = qb::root_name(&t, &info);
    let inside = |p: &str| -> Result<Vec<String>, ApiError> {
        let mut parts: Vec<String> = p
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if let Some(r) = &root {
            if parts.first() != Some(r) || parts.len() < 2 {
                return Err(conflict(
                    "Renaming the torrent's own folder is not supported: rename the torrent",
                ));
            }
            parts.remove(0);
        }
        if parts.is_empty() {
            return Err(conflict("Invalid path"));
        }
        Ok(parts)
    };
    let from = inside(&old)?;
    let to = inside(&new)?;
    if from[..from.len() - 1] != to[..to.len() - 1] {
        return Err(conflict(
            "Moving a file to another folder is not supported: only its name can change",
        ));
    }
    let new_name = to.last().cloned().unwrap_or_default();
    ctx.state
        .engine
        .rename_path(&t.info_hash, from, new_name)
        .await?;
    Ok(Reply::ok())
}

// ---- categories -------------------------------------------------------------------------------

async fn edit_category(ctx: &Ctx<'_>, create: bool) -> ApiResult {
    let name = ctx
        .p
        .text("category")
        .ok_or_else(|| bad("Category name is empty"))?
        .to_owned();
    if name.contains('\\') || name.starts_with('/') || name.ends_with('/') || name.contains("//") {
        return Err(conflict("Category name is invalid"));
    }
    let folder = ctx
        .p
        .text("savePath")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty());
    if let Some(f) = &folder
        && !f.is_absolute()
    {
        return Err(conflict(FULL_PATH));
    }
    let engine = &ctx.state.engine;
    let mut list = engine.snapshot().settings.categories.clone();
    match list.iter_mut().find(|c| c.name.eq_ignore_ascii_case(&name)) {
        Some(c) if create && c.name != name => {
            return Err(conflict(format!(
                "Category already exists as \"{}\": names that differ only in case are one",
                c.name
            )));
        }
        Some(_) if create => return Err(conflict("Category already exists")),
        Some(c) => {
            if ctx.p.has("savePath") {
                c.folder = folder;
            }
        }
        None if create => list.push(Category { name, folder }),
        None => return Err(not_found("Category does not exist")),
    }
    engine.set_categories(list).await?;
    Ok(Reply::ok())
}

// ---- web seeds --------------------------------------------------------------------------------

/// A web seed address qBittorrent accepts: http or https with a host.
fn web_seed_url(u: &str) -> Result<String, ApiError> {
    let u = u.trim();
    let ok = url::Url::parse(u).is_ok_and(|p| matches!(p.scheme(), "http" | "https") && p.has_host());
    if ok {
        Ok(u.to_owned())
    } else {
        Err(bad(format!("URL is not valid: {u}")))
    }
}

/// `addWebSeeds`, `editWebSeed`, `removeWebSeeds` (one torrent, `hash`). Intake only: the
/// engine refuses Air, whose files never come over HTTP outside the adapter.
async fn web_seeds(ctx: &Ctx<'_>, name: &str) -> ApiResult {
    let t = ctx.torrent()?;
    let engine = &ctx.state.engine;
    let mut list = engine.web_seeds(&t.info_hash)?;
    match name {
        "addWebSeeds" => {
            for u in pipe_list(ctx.need("urls")?) {
                let u = web_seed_url(&u)?;
                if !list.iter().any(|s| s.url == u && !s.bep17) {
                    list.push(HttpSource::web(u));
                }
            }
        }
        "editWebSeed" => {
            let orig = ctx.need("origUrl")?.trim().to_owned();
            let new = web_seed_url(ctx.need("newUrl")?)?;
            let Some(i) = list.iter().position(|s| s.url == orig) else {
                return Err(conflict(format!("\"{orig}\" is not an existing URL")));
            };
            if new != orig {
                if list.iter().any(|s| s.url == new && s.bep17 == list[i].bep17) {
                    return Err(conflict(format!("\"{new}\" is already a web seed")));
                }
                list[i].url = new;
            }
        }
        _ => {
            let gone: Vec<String> = pipe_list(ctx.need("urls")?)
                .iter()
                .map(|u| web_seed_url(u))
                .collect::<Result<_, _>>()?;
            list.retain(|s| !gone.contains(&s.url));
        }
    }
    engine.set_web_seeds(&t.info_hash, list).await?;
    Ok(Reply::ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn a_folder_written_another_way_is_the_same() {
        assert!(same_folder("D:\\Фильмы\\TV", "d:/фильмы/tv/"));
        assert!(!same_folder("D:\\Films", "D:\\Films\\TV"));
    }

    #[test]
    fn a_file_name_in_any_alphabet() {
        assert_eq!(
            attachment("Debian (12).torrent"),
            "attachment; filename=\"Debian (12).torrent\"; filename*=UTF-8''Debian%20%2812%29.torrent"
        );
        let h = attachment("Фильм: \"1\"\n.torrent");
        assert_eq!(
            h,
            "attachment; filename=\"______ _1__.torrent\"; \
             filename*=UTF-8''%D0%A4%D0%B8%D0%BB%D1%8C%D0%BC_%20_1__.torrent"
        );
        assert!(hyper::header::HeaderValue::from_str(&h).is_ok());
    }
}
