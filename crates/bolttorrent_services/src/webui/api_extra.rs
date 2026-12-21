//! `rss/*` (over the app's RSS service), `search/*` (over a `SearchProvider`, by default the
//! Torznab indexers) and `torrentcreator/*` (over the engine's .torrent maker).

use std::{collections::HashMap, path::PathBuf, sync::Arc};

use hyper::StatusCode;
use serde_json::{Map, Value, json};

use bolttorrent_core::{AddOptions, AddRequest, CreateRequest, Kind, Source, TorrentFormat};

use super::{
    api::{ApiResult, Ctx, bad, conflict, not_found},
    form::pipe_list,
    http::Reply,
    qb::unix_now,
    search::{Engines, SearchRun},
};
use crate::{
    rss::{FOLDER_SEP, FeedOp, RssFeed, Rule},
    state::AppState,
};

pub async fn call(ctx: &mut Ctx<'_>, group: &str, name: &str) -> ApiResult {
    match group {
        "rss" => rss(ctx, name).await,
        "search" => search(ctx, name).await,
        _ => creator(ctx, name).await,
    }
}

// ---- RSS ------------------------------------------------------------------------------------

/// qBittorrent's item paths: folders and the feed's name joined with `\` (BoltTorrent's folders use
/// the same separator).
fn feed_path(f: &RssFeed) -> String {
    if f.folder.is_empty() {
        f.name.clone()
    } else {
        format!("{}{FOLDER_SEP}{}", f.folder, f.name)
    }
}

fn clean_path(p: &str) -> String {
    p.trim().trim_matches(FOLDER_SEP).replace('/', &FOLDER_SEP.to_string())
}

/// The parent folder of a path and its last part.
fn split_path(p: &str) -> (String, String) {
    match p.rsplit_once(FOLDER_SEP) {
        Some((parent, last)) => (parent.to_owned(), last.trim().to_owned()),
        None => (String::new(), p.trim().to_owned()),
    }
}

/// What an item path names.
enum RssItemRef {
    Feed(RssFeed),
    Folder(String),
}

/// A feed by its path (or its URL or id, which some clients send), or a folder.
fn item_by_path(services: &crate::Services, path: &str) -> Option<RssItemRef> {
    let path = clean_path(path);
    if let Some(f) = services
        .rss_feeds()
        .into_iter()
        .find(|f| feed_path(f) == path || f.url == path || f.id == path)
    {
        return Some(RssItemRef::Feed(f));
    }
    services
        .rss_folders()
        .into_iter()
        .find(|f| *f == path)
        .map(RssItemRef::Folder)
}

fn within(folder: &str, root: &str) -> bool {
    folder == root || folder.starts_with(&format!("{root}{FOLDER_SEP}"))
}

fn rfc2822(unix: Option<u64>) -> String {
    unix.and_then(|u| chrono::DateTime::<chrono::Utc>::from_timestamp(u as i64, 0))
        .map(|d| d.to_rfc2822())
        .unwrap_or_default()
}

fn feed_json(services: &crate::Services, f: &RssFeed, with_data: bool) -> Value {
    let mut v = json!({ "uid": f.id, "url": f.url });
    if with_data {
        let articles: Vec<Value> = services
            .rss_items(Some(&f.id))
            .into_iter()
            .map(|i| {
                json!({
                    "id": i.id,
                    "date": rfc2822(i.pub_unix),
                    "title": i.title,
                    "torrentURL": i.link,
                    "link": i.info_url.clone().unwrap_or_else(|| i.link.clone()),
                    "description": "",
                    "isRead": i.read,
                })
            })
            .collect();
        v["title"] = json!(f.name);
        v["lastBuildDate"] = json!(rfc2822(f.last_unix));
        v["isLoading"] = json!(false);
        v["hasError"] = json!(f.error.is_some());
        v["articles"] = json!(articles);
    }
    v
}

/// The feed tree as `rss/items` gives it: a folder is an object of its children, a feed an
/// object with `uid` and `url`.
fn rss_tree(services: &crate::Services, with_data: bool) -> Map<String, Value> {
    fn node<'a>(root: &'a mut Map<String, Value>, folder: &str) -> &'a mut Map<String, Value> {
        let mut at = root;
        for part in folder.split(FOLDER_SEP).filter(|p| !p.is_empty()) {
            let v = at
                .entry(part.to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if !v.is_object() {
                *v = Value::Object(Map::new());
            }
            at = v.as_object_mut().expect("just made an object");
        }
        at
    }
    let mut root = Map::new();
    for folder in services.rss_folders() {
        node(&mut root, &folder);
    }
    for f in services.rss_feeds() {
        node(&mut root, &f.folder).insert(f.name.clone(), feed_json(services, &f, with_data));
    }
    root
}

fn refused(e: anyhow::Error) -> super::api::ApiError {
    conflict(format!("{e:#}"))
}

/// The rules in qBittorrent's JSON (`rss_qb`, the same format as its rule export).
fn rules_json(services: &crate::Services) -> Result<Value, super::api::ApiError> {
    let text = services
        .rss_rules_to_qb(&services.rss_rules())
        .map_err(refused)?;
    serde_json::from_str(&text).map_err(|e| conflict(e.to_string()))
}

async fn rss(ctx: &mut Ctx<'_>, name: &str) -> ApiResult {
    let services = ctx.services();
    let state = ctx.state.clone();
    match name {
        "items" => {
            let with_data = ctx.p.bool("withData").unwrap_or(false);
            Ok(Reply::json(&rss_tree(&services, with_data)))
        }
        "addFolder" => {
            let path = clean_path(ctx.need("path")?);
            services
                .rss_feed_op(FeedOp::AddFolder(path))
                .map_err(refused)?;
            Ok(Reply::ok())
        }
        "addFeed" => {
            let url = ctx.need("url")?.trim().to_owned();
            let path = ctx.p.text("path").map(clean_path).unwrap_or_default();
            let (folder, feed_name) = split_path(&path);
            if !folder.is_empty() && !services.rss_folders().contains(&folder) {
                return Err(conflict(format!("Parent folder \"{folder}\" doesn't exist")));
            }
            let id = services
                .rss_add_feed(&url, (!feed_name.is_empty()).then_some(feed_name))
                .map_err(refused)?;
            if !folder.is_empty() {
                services
                    .rss_feed_op(FeedOp::MoveFeed {
                        id,
                        folder,
                        before: None,
                    })
                    .map_err(refused)?;
            }
            Ok(Reply::ok())
        }
        "removeItem" => {
            match item_by_path(&services, ctx.need("path")?)
                .ok_or_else(|| conflict("Item doesn't exist"))?
            {
                RssItemRef::Feed(f) => services.rss_remove_feed(&f.id).map_err(refused)?,
                // As qBittorrent: the folder goes with everything in it.
                RssItemRef::Folder(path) => {
                    for f in services.rss_feeds() {
                        if within(&f.folder, &path) {
                            services.rss_remove_feed(&f.id).map_err(refused)?;
                        }
                    }
                    let mut inner: Vec<String> = services
                        .rss_folders()
                        .into_iter()
                        .filter(|p| within(p, &path))
                        .collect();
                    inner.sort_by_key(|p| std::cmp::Reverse(p.matches(FOLDER_SEP).count()));
                    for p in inner {
                        services
                            .rss_feed_op(FeedOp::RemoveFolder(p))
                            .map_err(refused)?;
                    }
                }
            }
            Ok(Reply::ok())
        }
        "moveItem" => {
            let item = item_by_path(&services, ctx.need("itemPath")?)
                .ok_or_else(|| conflict("Item doesn't exist"))?;
            let (to_folder, to_name) = split_path(&clean_path(ctx.need("destPath")?));
            if to_name.is_empty() {
                return Err(conflict("Incorrect item name"));
            }
            if !to_folder.is_empty() && !services.rss_folders().contains(&to_folder) {
                return Err(conflict(format!(
                    "Parent folder \"{to_folder}\" doesn't exist"
                )));
            }
            match item {
                RssItemRef::Feed(f) => {
                    if f.name != to_name {
                        services
                            .rss_set_feed(&f.id, Some(to_name), f.enabled)
                            .map_err(refused)?;
                    }
                    if f.folder != to_folder {
                        services
                            .rss_feed_op(FeedOp::MoveFeed {
                                id: f.id,
                                folder: to_folder,
                                before: None,
                            })
                            .map_err(refused)?;
                    }
                }
                RssItemRef::Folder(path) => {
                    let (from_folder, _) = split_path(&path);
                    if from_folder != to_folder {
                        return Err(conflict(
                            "BoltTorrent renames folders in place: move the feeds inside instead",
                        ));
                    }
                    services
                        .rss_feed_op(FeedOp::RenameFolder {
                            path,
                            name: to_name,
                        })
                        .map_err(refused)?;
                }
            }
            Ok(Reply::ok())
        }
        "markAsRead" => {
            let item = item_by_path(&services, ctx.need("itemPath")?)
                .ok_or_else(|| conflict("Item doesn't exist"))?;
            let op = match (ctx.p.text("articleId"), item) {
                (Some(a), _) => FeedOp::MarkRead {
                    item: Some(a.to_owned()),
                    feed: None,
                    folder: None,
                },
                (None, RssItemRef::Feed(f)) => FeedOp::MarkRead {
                    item: None,
                    feed: Some(f.id),
                    folder: None,
                },
                (None, RssItemRef::Folder(p)) => FeedOp::MarkRead {
                    item: None,
                    feed: None,
                    folder: Some(p),
                },
            };
            services.rss_feed_op(op).map_err(refused)?;
            Ok(Reply::ok())
        }
        "refreshItem" => {
            let ids: Vec<String> = match ctx.p.text("itemPath").and_then(|p| item_by_path(&services, p)) {
                Some(RssItemRef::Feed(f)) => vec![f.id],
                Some(RssItemRef::Folder(p)) => services
                    .rss_feeds()
                    .into_iter()
                    .filter(|f| within(&f.folder, &p))
                    .map(|f| f.id)
                    .collect(),
                None => Vec::new(),
            };
            let s = services.clone();
            state.rt.spawn(async move {
                let r = if ids.is_empty() {
                    s.rss_refresh(None).await
                } else {
                    let mut last = Ok(());
                    for id in ids {
                        if let Err(e) = s.rss_refresh(Some(id)).await {
                            last = Err(e);
                        }
                    }
                    last
                };
                if let Err(e) = r {
                    tracing::warn!("Web UI: RSS refresh: {e:#}");
                }
            });
            Ok(Reply::ok())
        }
        "setFeedURL" => {
            let Some(RssItemRef::Feed(f)) = item_by_path(&services, ctx.need("path")?) else {
                return Err(conflict("Feed doesn't exist"));
            };
            let url = ctx.need("url")?.trim().to_owned();
            if url == f.url {
                return Ok(Reply::ok());
            }
            if services.rss_feeds().iter().any(|x| x.url == url) {
                return Err(conflict("A feed with this URL already exists"));
            }
            services.rss_set_feed_url(&f.id, &url).map_err(refused)?;
            Ok(Reply::ok())
        }
        "setFeedRefreshInterval" => Err(conflict(
            "BoltTorrent fetches every feed on one schedule: set the refresh interval in \
             app/setPreferences (rss_refresh_interval)",
        )),
        "rules" => Ok(Reply::json(&rules_json(&services)?)),
        "setRule" => {
            let rule_name = ctx.need("ruleName")?.trim().to_owned();
            if rule_name.is_empty() {
                return Err(bad("Invalid rule name"));
            }
            let def: Value = serde_json::from_str(ctx.need("ruleDef")?)
                .map_err(|_| bad("Invalid rule definition"))?;
            if !def.is_object() {
                return Err(bad("Invalid rule definition"));
            }
            let mut one = Map::new();
            one.insert(rule_name.clone(), def);
            let mut got = services
                .rss_rules_from_qb(&Value::Object(one).to_string())
                .map_err(refused)?;
            let Some(mut rule) = got.pop() else {
                return Err(bad("Invalid rule definition"));
            };
            rule.name = rule_name.clone();
            // The client sent the episodes and the last match: they are the rule's now.
            rule.take_state = true;
            let mut rules = services.rss_rules();
            match rules.iter_mut().find(|r| r.name == rule_name) {
                Some(r) => {
                    rule.id = r.id.clone();
                    *r = rule;
                }
                None => {
                    rule.id = String::new();
                    rules.push(rule);
                }
            }
            services.rss_set_rules(rules).map_err(refused)?;
            Ok(Reply::ok())
        }
        "renameRule" | "cloneRule" => {
            let (from, to) = if name == "renameRule" {
                (ctx.need("ruleName")?, ctx.need("newRuleName")?)
            } else {
                (ctx.need("sourceName")?, ctx.need("cloneName")?)
            };
            let (from, to) = (from.trim().to_owned(), to.trim().to_owned());
            let mut rules = services.rss_rules();
            let Some(i) = rules.iter().position(|r| r.name == from) else {
                return Err(conflict("Rule not found"));
            };
            if rules.iter().any(|r| r.name == to) {
                return Err(conflict("A rule with this name already exists"));
            }
            if name == "renameRule" {
                rules[i].name = to;
            } else {
                let mut copy = rules[i].clone();
                copy.id = String::new();
                copy.name = to;
                copy.take_state = true;
                rules.push(copy);
            }
            services.rss_set_rules(rules).map_err(refused)?;
            Ok(Reply::ok())
        }
        "removeRule" => {
            let rule_name = ctx.need("ruleName")?.trim().to_owned();
            let rules: Vec<Rule> = services
                .rss_rules()
                .into_iter()
                .filter(|r| r.name != rule_name)
                .collect();
            services.rss_set_rules(rules).map_err(refused)?;
            Ok(Reply::ok())
        }
        "matchingArticles" => {
            let rule_name = ctx.need("ruleName")?.trim().to_owned();
            let rule = services
                .rss_rules()
                .into_iter()
                .find(|r| r.name == rule_name)
                .ok_or_else(|| conflict("Rule not found"))?;
            let ids = services.rss_test_rule(&rule).map_err(refused)?;
            let feeds = services.rss_feeds();
            let items = services.rss_items(None);
            let mut out: Map<String, Value> = Map::new();
            for id in ids {
                let Some(item) = items.iter().find(|i| i.id == id) else {
                    continue;
                };
                let feed = feeds
                    .iter()
                    .find(|f| f.id == item.feed_id)
                    .map_or_else(|| item.feed_id.clone(), |f| f.name.clone());
                if let Value::Array(a) = out.entry(feed).or_insert_with(|| json!([])) {
                    a.push(json!(item.title));
                }
            }
            Ok(Reply::json(&out))
        }
        _ => Err(not_found("Endpoint does not exist")),
    }
}

// ---- search ---------------------------------------------------------------------------------

pub struct SearchJob {
    pattern: String,
    category: String,
    plugins: String,
    run: Box<dyn SearchRun>,
}

#[derive(Default)]
pub struct SearchJobs {
    next: u64,
    jobs: HashMap<u64, SearchJob>,
}

const MAX_RUNNING_SEARCHES: usize = 5;

fn job_id(ctx: &Ctx) -> Result<u64, super::api::ApiError> {
    ctx.p
        .i64("id")
        .and_then(|i| u64::try_from(i).ok())
        .ok_or_else(|| bad("Missing required parameter: 'id'"))
}

fn status_text(running: bool) -> &'static str {
    if running { "Running" } else { "Stopped" }
}

async fn search(ctx: &mut Ctx<'_>, name: &str) -> ApiResult {
    let state = ctx.state.clone();
    let provider = state.webui.search.lock().clone();
    let refused = |e: anyhow::Error| conflict(format!("{e:#}"));
    match name {
        "start" => {
            let pattern = ctx.need("pattern")?.trim().to_owned();
            if pattern.is_empty() {
                return Err(bad("Missing required parameter: 'pattern'"));
            }
            let category = ctx.p.text("category").unwrap_or("all").to_owned();
            let plugins_raw = ctx.p.text("plugins").unwrap_or("enabled").to_owned();
            let running = state
                .webui
                .searches
                .lock()
                .jobs
                .values()
                .filter(|j| j.run.results().1)
                .count();
            if running >= MAX_RUNNING_SEARCHES {
                return Err(conflict("Unable to create more than 5 concurrent searches."));
            }
            let run = provider
                .start(
                    state.clone(),
                    pattern.clone(),
                    Engines::parse(&plugins_raw),
                    category.clone(),
                )
                .await
                .map_err(refused)?;
            let mut jobs = state.webui.searches.lock();
            jobs.next += 1;
            let id = jobs.next;
            jobs.jobs.insert(
                id,
                SearchJob {
                    pattern,
                    category,
                    plugins: plugins_raw,
                    run,
                },
            );
            Ok(Reply::json(&json!({ "id": id })))
        }
        "stop" | "delete" => {
            let id = job_id(ctx)?;
            let mut jobs = state.webui.searches.lock();
            let Some(job) = jobs.jobs.get(&id) else {
                return Err(not_found("Search job was not found"));
            };
            job.run.stop();
            if name == "delete" {
                jobs.jobs.remove(&id);
            }
            Ok(Reply::ok())
        }
        "status" => {
            let jobs = state.webui.searches.lock();
            let one = ctx.p.i64("id").and_then(|i| u64::try_from(i).ok());
            if let Some(id) = one
                && !jobs.jobs.contains_key(&id)
            {
                return Err(not_found("Search job was not found"));
            }
            let mut list: Vec<(&u64, &SearchJob)> = jobs
                .jobs
                .iter()
                .filter(|(id, _)| one.is_none_or(|o| o == **id))
                .collect();
            list.sort_by_key(|(id, _)| **id);
            let out: Vec<Value> = list
                .into_iter()
                .map(|(id, j)| {
                    let (results, running) = j.run.results();
                    json!({
                        "id": id,
                        "status": status_text(running),
                        "total": results.len(),
                        "pattern": j.pattern,
                        "category": j.category,
                        "plugins": j.plugins,
                    })
                })
                .collect();
            Ok(Reply::json(&out))
        }
        "results" => {
            let id = job_id(ctx)?;
            let (results, running) = {
                let jobs = state.webui.searches.lock();
                let job = jobs
                    .jobs
                    .get(&id)
                    .ok_or_else(|| not_found("Search job was not found"))?;
                job.run.results()
            };
            let total = results.len() as i64;
            let offset = ctx.p.i64("offset").unwrap_or(0);
            if offset.abs() > total && total > 0 {
                return Err(conflict("Offset is out of range"));
            }
            let start = if offset < 0 { total + offset } else { offset }.clamp(0, total) as usize;
            let limit = ctx.p.i64("limit").unwrap_or(0);
            let end = if limit > 0 {
                (start + limit as usize).min(total as usize)
            } else {
                total as usize
            };
            Ok(Reply::json(&json!({
                "results": results[start..end],
                "status": status_text(running),
                "total": total,
            })))
        }
        "plugins" => Ok(Reply::json(
            &provider.plugins(state.clone()).await.map_err(refused)?,
        )),
        "installPlugin" => {
            let sources = pipe_list(ctx.need("sources")?);
            provider
                .install(state.clone(), sources)
                .await
                .map_err(refused)?;
            Ok(Reply::ok())
        }
        "uninstallPlugin" => {
            let names = pipe_list(ctx.need("names")?);
            provider
                .uninstall(state.clone(), names)
                .await
                .map_err(refused)?;
            Ok(Reply::ok())
        }
        "enablePlugin" => {
            let on = ctx.p.bool("enable").unwrap_or(false);
            let names = pipe_list(ctx.need("names")?);
            provider
                .enable(state.clone(), names, on)
                .await
                .map_err(refused)?;
            Ok(Reply::ok())
        }
        "updatePlugins" => {
            // qBittorrent answers at once and updates in the background.
            let st = state.clone();
            state.rt.spawn(async move {
                if let Err(e) = provider.update(st).await {
                    tracing::warn!("Web UI: could not update the search plugins: {e:#}");
                }
            });
            Ok(Reply::ok())
        }
        "downloadTorrent" => {
            let url = ctx
                .need("torrentUrl")
                .or_else(|_| ctx.need("url"))?
                .trim()
                .to_owned();
            let plugin = ctx.p.text("pluginName").unwrap_or("").trim().to_owned();
            if !(url.starts_with("magnet:")
                || url.starts_with("http://")
                || url.starts_with("https://"))
            {
                return Err(bad("Not a link BoltTorrent can add"));
            }
            let folder = PathBuf::from(state.settings.lock().download_dir.clone());
            let st = state.clone();
            state.rt.spawn(async move {
                // 5.3: the plugin fetches its own result (it may need the site's cookies).
                let source = match provider.download(st.clone(), plugin, url.clone()).await {
                    Ok(Some(source)) => source,
                    Ok(None) if url.starts_with("magnet:") => Source::Magnet(url),
                    Ok(None) => Source::Url(url),
                    Err(e) => {
                        tracing::warn!("Web UI: the search plugin could not download: {e:#}");
                        return;
                    }
                };
                let s = st.engine.snapshot().settings.clone();
                let r = st
                    .engine
                    .add_request(AddRequest {
                        source,
                        kind: Kind::Intake,
                        folder,
                        only_files: None,
                        start_paused: s.adding.start_paused,
                        ratio_limit: s.default_ratio_limit,
                        opts: AddOptions::default(),
                    })
                    .await;
                if let Err(e) = r {
                    tracing::warn!("Web UI: could not add a search result: {e:#}");
                }
            });
            Ok(Reply::ok())
        }
        _ => Err(not_found("Endpoint does not exist")),
    }
}

// ---- torrent creator ------------------------------------------------------------------------

#[derive(Clone)]
pub struct CreatorTask {
    id: String,
    source: String,
    output: PathBuf,
    private: bool,
    piece_size: u32,
    comment: String,
    /// As sent: an empty entry starts the next tier.
    trackers: Vec<String>,
    url_seeds: Vec<String>,
    source_field: String,
    format: TorrentFormat,
    optimize_alignment: bool,
    padded_limit: i64,
    ignore_dotfiles: bool,
    status: &'static str,
    error: String,
    added: u64,
    started: Option<u64>,
    finished: Option<u64>,
}

#[derive(Default)]
pub struct CreatorTasks {
    list: Vec<CreatorTask>,
    /// One .torrent is made at a time (the engine's maker is single).
    turn: Arc<tokio::sync::Mutex<()>>,
}

fn task_json(t: &CreatorTask, progress: f64) -> Value {
    json!({
        "taskID": t.id,
        "sourcePath": t.source,
        "torrentFilePath": t.output.display().to_string(),
        "pieceSize": t.piece_size,
        "private": t.private,
        "format": format_name(t.format),
        "optimizeAlignment": t.optimize_alignment,
        "paddedFileSizeLimit": t.padded_limit,
        "status": t.status,
        "comment": t.comment,
        "source": t.source_field,
        "trackers": t.trackers,
        "urlSeeds": t.url_seeds,
        "timeAdded": t.added,
        "timeStarted": t.started,
        "timeFinished": t.finished,
        "progress": progress,
        "errorMessage": t.error,
        "ignoreDotfiles": t.ignore_dotfiles,
    })
}

fn format_name(f: TorrentFormat) -> &'static str {
    match f {
        TorrentFormat::V1 => "v1",
        TorrentFormat::V2 => "v2",
        TorrentFormat::Hybrid => "hybrid",
    }
}

/// qBittorrent's tracker list: one URL an entry, an empty entry starts the next tier.
fn tracker_tiers(list: &[String]) -> (Vec<String>, Vec<u32>) {
    let (mut urls, mut tiers, mut tier) = (Vec::new(), Vec::new(), 0u32);
    for t in list {
        if t.is_empty() {
            if !urls.is_empty() {
                tier += 1;
            }
        } else {
            urls.push(t.clone());
            tiers.push(tier);
        }
    }
    (urls, tiers)
}

/// A list parameter: `|` or new lines between the entries, each trimmed.
fn entries(raw: &str) -> Vec<String> {
    raw.split(['\n', '|']).map(|s| s.trim().to_owned()).collect()
}

fn set_task(state: &AppState, id: &str, f: impl FnOnce(&mut CreatorTask)) {
    if let Some(t) = state
        .webui
        .creator
        .lock()
        .list
        .iter_mut()
        .find(|t| t.id == id)
    {
        f(t);
    }
}

async fn creator(ctx: &mut Ctx<'_>, name: &str) -> ApiResult {
    let state = ctx.state.clone();
    match name {
        "addTask" => {
            let source = ctx.need("sourcePath")?.trim().to_owned();
            if !std::path::Path::new(&source).exists() {
                return Err(bad(format!("Path not found: {source}")));
            }
            // qBittorrent (libtorrent 2) makes hybrid torrents unless told otherwise.
            let format = match ctx.p.text("format").unwrap_or("hybrid") {
                "v1" => TorrentFormat::V1,
                "v2" => TorrentFormat::V2,
                "hybrid" => TorrentFormat::Hybrid,
                other => return Err(bad(format!("Invalid format: {other}"))),
            };
            // Which network the owner's own files go to, the regular one or Air's VPN adapter, is
            // chosen in the window. Nothing from the Web UI may add to Air, and a guess could show
            // them on the regular network, which is what Air exists to prevent: refused.
            if ctx.p.bool("startSeeding").unwrap_or(false) {
                return Err(conflict(
                    "The Web UI cannot seed a torrent it creates: the network your files go to is chosen in BoltTorrent's window. Create the torrent without startSeeding, then add the .torrent file there.",
                ));
            }
            let id = super::auth::random_token();
            let output = match ctx.p.text("torrentFilePath") {
                Some(p) => {
                    let p = PathBuf::from(p);
                    if !p.is_absolute() {
                        return Err(bad("torrentFilePath must be a full path"));
                    }
                    // never overwrite a file: the name is taken now with an empty placeholder
                    // that only this task replaces
                    if let Some(dir) = p.parent() {
                        std::fs::create_dir_all(dir).map_err(|e| conflict(format!("{e}")))?;
                    }
                    match std::fs::OpenOptions::new().write(true).create_new(true).open(&p) {
                        Ok(_) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                            return Err(conflict(format!(
                                "File already exists: {}",
                                p.display()
                            )));
                        }
                        Err(e) => return Err(conflict(format!("{}: {e}", p.display()))),
                    }
                    p
                }
                None => {
                    let dir = state.engine.data_dir().join("webui-created");
                    std::fs::create_dir_all(&dir).map_err(|e| conflict(format!("{e}")))?;
                    dir.join(format!("{id}.torrent"))
                }
            };
            let mut trackers = entries(ctx.p.get("trackers").unwrap_or(""));
            while trackers.last().is_some_and(String::is_empty) {
                trackers.pop();
            }
            let url_seeds: Vec<String> = entries(ctx.p.get("urlSeeds").unwrap_or(""))
                .into_iter()
                .filter(|u| !u.is_empty())
                .collect();
            let piece_size = ctx.p.i64("pieceSize").unwrap_or(0).max(0) as u32;
            let task = CreatorTask {
                id: id.clone(),
                source: source.clone(),
                output: output.clone(),
                private: ctx.p.bool("private").unwrap_or(false),
                piece_size,
                comment: ctx.p.get("comment").unwrap_or("").to_owned(),
                trackers: trackers.clone(),
                url_seeds,
                source_field: ctx.p.get("source").unwrap_or("").trim().to_owned(),
                format,
                optimize_alignment: ctx.p.bool("optimizeAlignment").unwrap_or(false),
                padded_limit: ctx.p.i64("paddedFileSizeLimit").unwrap_or(-1),
                ignore_dotfiles: ctx.p.bool("ignoreDotfiles").unwrap_or(true),
                status: "Queued",
                error: String::new(),
                added: unix_now(),
                started: None,
                finished: None,
            };
            let turn = {
                let mut c = state.webui.creator.lock();
                c.list.push(task.clone());
                c.turn.clone()
            };
            let st = state.clone();
            state.rt.spawn(async move {
                let _turn = turn.lock().await;
                // the empty placeholder that held the name, when no torrent came of it
                let drop_placeholder = |p: &std::path::Path| {
                    if std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() == 0) {
                        let _ = std::fs::remove_file(p);
                    }
                };
                if !st.webui.creator.lock().list.iter().any(|t| t.id == task.id) {
                    drop_placeholder(&task.output);
                    return; // deleted while queued
                }
                set_task(&st, &task.id, |t| {
                    t.status = "Running";
                    t.started = Some(unix_now());
                });
                let (trackers, tracker_tiers) = tracker_tiers(&task.trackers);
                // Pad files (libtorrent 1.2's "optimize alignment") exist in v1 only: -1 none,
                // 0 every file, n files of at least n bytes.
                let align_files_from = (task.format == TorrentFormat::V1
                    && task.optimize_alignment
                    && task.padded_limit >= 0)
                    .then_some(task.padded_limit as u64);
                let r = st
                    .engine
                    .create_torrent(CreateRequest {
                        path: PathBuf::from(&task.source),
                        name: None,
                        trackers,
                        tracker_tiers,
                        private: task.private,
                        piece_length: (task.piece_size > 0).then_some(task.piece_size),
                        comment: (!task.comment.is_empty()).then(|| task.comment.clone()),
                        output: task.output.clone(),
                        // Never from here (`startSeeding` above).
                        seed: None,
                        format: task.format,
                        web_seeds: task.url_seeds.clone(),
                        source: (!task.source_field.is_empty()).then(|| task.source_field.clone()),
                        ignore_dotfiles: task.ignore_dotfiles,
                        align_files_from,
                    })
                    .await;
                if r.is_err() {
                    drop_placeholder(&task.output);
                }
                set_task(&st, &task.id, |t| {
                    t.finished = Some(unix_now());
                    match r {
                        Ok(_) => t.status = "Finished",
                        Err(e) => {
                            t.status = "Failed";
                            t.error = format!("{e:#}");
                        }
                    }
                });
            });
            Ok(Reply::json(&json!({ "taskID": id })))
        }
        "status" => {
            let progress = state.engine.create_progress();
            let list = state.webui.creator.lock().list.clone();
            let one = ctx.p.text("taskID");
            if let Some(id) = one
                && !list.iter().any(|t| t.id == id)
            {
                return Err(not_found("Task not found"));
            }
            let out: Vec<Value> = list
                .iter()
                .filter(|t| one.is_none_or(|id| t.id == id))
                .map(|t| {
                    let p = match t.status {
                        "Finished" => 100.0,
                        "Running" => progress
                            .map_or(0.0, |(done, all)| done as f64 * 100.0 / all.max(1) as f64),
                        _ => 0.0,
                    };
                    task_json(t, p)
                })
                .collect();
            Ok(Reply::json(&out))
        }
        "torrentFile" => {
            let id = ctx.need("taskID")?;
            let task = state
                .webui
                .creator
                .lock()
                .list
                .iter()
                .find(|t| t.id == id)
                .cloned()
                .ok_or_else(|| not_found("Task not found"))?;
            match task.status {
                "Finished" => {
                    let bytes = std::fs::read(&task.output)
                        .map_err(|e| conflict(format!("Could not read the .torrent file: {e}")))?;
                    Ok(Reply::new(
                        StatusCode::OK,
                        "application/x-bittorrent",
                        bytes,
                    ))
                }
                "Failed" => Err(conflict(format!(
                    "Torrent creation failed. Reason: {}",
                    task.error
                ))),
                _ => Err(conflict("Torrent creation is still unfinished.")),
            }
        }
        "deleteTask" => {
            let id = ctx.need("taskID")?.to_owned();
            let mut c = state.webui.creator.lock();
            let before = c.list.len();
            c.list.retain(|t| t.id != id);
            if c.list.len() == before {
                return Err(not_found("Task not found"));
            }
            Ok(Reply::ok())
        }
        _ => Err(not_found("Endpoint does not exist")),
    }
}
