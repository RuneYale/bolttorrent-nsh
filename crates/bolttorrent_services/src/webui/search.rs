//! What `search/*` searches with. The default (`BoltTorrent`) runs qBittorrent's Python search
//! plugins (`crate::plugins`, the same ones as the window's Search) and the Torznab indexers of
//! Settings → Search (Jackett, Prowlarr), which show up as plugins named `torznab:<indexer>`.
//! Another provider can take its place with `Services::set_webui_search`.

use std::{future::Future, pin::Pin, sync::Arc};

use bolttorrent_core::Source;
use parking_lot::Mutex;
use serde::Serialize;

use crate::{
    plugins::{self, SearchPlugin},
    search::Hit,
    state::AppState,
};

/// One search engine as `search/plugins` lists it.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct WebSearchPlugin {
    pub name: String,
    #[serde(rename = "fullName")]
    pub full_name: String,
    pub enabled: bool,
    pub url: String,
    pub version: String,
    #[serde(rename = "supportedCategories")]
    pub categories: Vec<SearchCategory>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct SearchCategory {
    pub id: String,
    pub name: String,
}

/// One result as `search/results` returns it.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct WebSearchResult {
    #[serde(rename = "fileName")]
    pub file_name: String,
    #[serde(rename = "fileUrl")]
    pub file_url: String,
    #[serde(rename = "fileSize")]
    pub file_size: i64,
    #[serde(rename = "nbSeeders")]
    pub seeders: i64,
    #[serde(rename = "nbLeechers")]
    pub leechers: i64,
    #[serde(rename = "siteUrl")]
    pub site_url: String,
    #[serde(rename = "descrLink")]
    pub descr_link: String,
    #[serde(rename = "engineName")]
    pub engine_name: String,
    #[serde(rename = "pubDate")]
    pub pub_date: i64,
}

/// Which engines a search asks: `plugins=all|enabled|a|b`.
#[derive(Clone, Debug, PartialEq)]
pub enum Engines {
    All,
    Enabled,
    Named(Vec<String>),
}

impl Engines {
    pub fn parse(s: &str) -> Self {
        match s.trim() {
            "" | "enabled" => Self::Enabled,
            "all" => Self::All,
            other => Self::Named(super::form::pipe_list(other)),
        }
    }
}

pub type SearchFuture<T> = Pin<Box<dyn Future<Output = anyhow::Result<T>> + Send>>;

/// A running (or finished) search.
pub trait SearchRun: Send + Sync {
    /// Everything found so far, and whether it is still searching.
    fn results(&self) -> (Vec<WebSearchResult>, bool);
    fn stop(&self);
}

pub trait SearchProvider: Send + Sync {
    fn plugins(&self, state: Arc<AppState>) -> SearchFuture<Vec<WebSearchPlugin>>;
    /// `category`: "all" or one of qBittorrent's category ids.
    fn start(
        &self,
        state: Arc<AppState>,
        pattern: String,
        engines: Engines,
        category: String,
    ) -> SearchFuture<Box<dyn SearchRun>>;
    fn enable(&self, state: Arc<AppState>, names: Vec<String>, on: bool) -> SearchFuture<()>;
    /// `.py` files or http(s) links to them.
    fn install(&self, state: Arc<AppState>, sources: Vec<String>) -> SearchFuture<()>;
    fn uninstall(&self, state: Arc<AppState>, names: Vec<String>) -> SearchFuture<()>;
    fn update(&self, state: Arc<AppState>) -> SearchFuture<()>;
    /// A result's .torrent, when its plugin has to fetch it itself (qBittorrent 5.3's
    /// `search/downloadTorrent`): the saved file or the magnet link it found; None: add `url`
    /// as it is.
    fn download(
        &self,
        state: Arc<AppState>,
        plugin: String,
        url: String,
    ) -> SearchFuture<Option<Source>>;
}

const TORZNAB: &str = "torznab:";

fn category_name(id: &str) -> &'static str {
    match id {
        "all" => "All categories",
        "anime" => "Anime",
        "books" => "Books",
        "games" => "Games",
        "movies" => "Movies",
        "music" => "Music",
        "pictures" => "Pictures",
        "software" => "Software",
        "tv" => "TV shows",
        _ => "Other",
    }
}

fn categories<'a>(ids: impl IntoIterator<Item = &'a str>) -> Vec<SearchCategory> {
    let mut out = vec![SearchCategory {
        id: "all".to_owned(),
        name: category_name("all").to_owned(),
    }];
    for id in ids {
        if id != "all" && !out.iter().any(|c| c.id == id) {
            out.push(SearchCategory {
                id: id.to_owned(),
                name: category_name(id).to_owned(),
            });
        }
    }
    out
}

fn site(url: &str) -> String {
    url::Url::parse(url)
        .map(|u| format!("{}://{}", u.scheme(), u.host_str().unwrap_or("")))
        .unwrap_or_default()
}

fn result(h: Hit, site_url: String) -> WebSearchResult {
    WebSearchResult {
        file_name: h.title,
        file_url: h.link,
        file_size: h.size.map_or(-1, |s| s as i64),
        seeders: h.seeders.map_or(-1, i64::from),
        leechers: h.leechers.map_or(-1, i64::from),
        site_url,
        descr_link: h.info_url.unwrap_or_default(),
        engine_name: h.indexer,
        pub_date: h.pub_unix.map_or(0, |u| u as i64),
    }
}

/// The Python plugins plus the Torznab indexers.
pub struct BoltTorrent;

/// A plugin by its file name or by the name it gives its site.
fn find<'a>(list: &'a [SearchPlugin], name: &str) -> Option<&'a SearchPlugin> {
    list.iter()
        .find(|p| p.id == name)
        .or_else(|| list.iter().find(|p| p.display_name() == name))
}

/// Names that are not installed plugins (and not indexers) are refused, as in qBittorrent.
fn plugin_ids(list: &[SearchPlugin], names: &[String]) -> anyhow::Result<Vec<String>> {
    names
        .iter()
        .filter(|n| !n.starts_with(TORZNAB))
        .map(|n| {
            find(list, n)
                .map(|p| p.id.clone())
                .ok_or_else(|| anyhow::anyhow!("The search plugin \"{n}\" isn't installed"))
        })
        .collect()
}

struct Run {
    state: Arc<AppState>,
    /// The plugins' search in `crate::plugins`, and the site of each plugin.
    plugin_job: Option<u64>,
    sites: Vec<(String, String)>,
    torznab: Arc<Mutex<(Vec<WebSearchResult>, bool)>>,
    torznab_task: Option<tokio::task::AbortHandle>,
}

impl SearchRun for Run {
    fn results(&self) -> (Vec<WebSearchResult>, bool) {
        let (mut out, mut running) = self.torznab.lock().clone();
        if let Some(job) = self.plugin_job
            && let Ok(page) = self.state.plugins.poll(job, 0)
        {
            running |= page.running > 0;
            out.extend(page.hits.into_iter().map(|h| {
                let site_url = h
                    .plugin
                    .as_ref()
                    .and_then(|id| self.sites.iter().find(|(i, _)| i == id))
                    .map(|(_, s)| s.clone())
                    .unwrap_or_default();
                result(h, site_url)
            }));
        }
        (out, running)
    }

    fn stop(&self) {
        if let Some(job) = self.plugin_job {
            self.state.plugins.stop(job);
        }
        if let Some(t) = &self.torznab_task {
            t.abort();
        }
        self.torznab.lock().1 = false;
    }
}

impl SearchProvider for BoltTorrent {
    fn plugins(&self, state: Arc<AppState>) -> SearchFuture<Vec<WebSearchPlugin>> {
        Box::pin(async move {
            let mut out: Vec<WebSearchPlugin> = state
                .plugins
                .list()
                .await
                .into_iter()
                .map(|p| WebSearchPlugin {
                    name: p.id.clone(),
                    full_name: p.display_name().to_owned(),
                    enabled: p.enabled && p.error.is_none(),
                    url: p.url.clone(),
                    version: p.version.clone(),
                    categories: categories(p.categories.iter().map(String::as_str)),
                })
                .collect();
            out.extend(state.indexers.list().into_iter().map(|i| WebSearchPlugin {
                name: format!("{TORZNAB}{}", i.name),
                full_name: format!("{} (Torznab)", i.name),
                enabled: i.enabled,
                url: site(&i.url),
                version: "torznab".to_owned(),
                categories: categories(plugins::meta::CATEGORIES),
            }));
            Ok(out)
        })
    }

    fn start(
        &self,
        state: Arc<AppState>,
        pattern: String,
        engines: Engines,
        category: String,
    ) -> SearchFuture<Box<dyn SearchRun>> {
        Box::pin(async move {
            let list = state.plugins.list().await;
            let indexers = state.indexers.list();
            // Which plugins (None: the enabled ones) and which indexers.
            let (only, torznab): (Option<Vec<String>>, Vec<String>) = match &engines {
                Engines::Enabled => (
                    None,
                    indexers
                        .iter()
                        .filter(|i| i.enabled)
                        .map(|i| i.name.clone())
                        .collect(),
                ),
                // A disabled indexer is not asked: Services::search asks the enabled ones.
                Engines::All => (
                    Some(list.iter().map(|p| p.id.clone()).collect()),
                    indexers
                        .iter()
                        .filter(|i| i.enabled)
                        .map(|i| i.name.clone())
                        .collect(),
                ),
                Engines::Named(names) => {
                    let ids = plugin_ids(&list, names)?;
                    let tz: Vec<String> = names
                        .iter()
                        .filter_map(|n| n.strip_prefix(TORZNAB))
                        .map(str::to_owned)
                        .collect();
                    if let Some(bad) = tz.iter().find(|n| !indexers.iter().any(|i| &i.name == *n)) {
                        anyhow::bail!("There is no Torznab indexer \"{bad}\"");
                    }
                    (Some(ids), tz)
                }
            };
            let any_plugin = match &only {
                Some(ids) => !ids.is_empty(),
                None => list.iter().any(|p| p.enabled),
            };
            if !any_plugin && torznab.is_empty() {
                anyhow::bail!(
                    "No search engine is on: install a search plugin or add a Torznab indexer in Settings → Search"
                );
            }
            let services = crate::Services {
                state: state.clone(),
            };
            let plugin_job = if any_plugin {
                match services
                    .plugin_search_start(&pattern, &category, only)
                    .await
                {
                    Ok(id) => Some(id),
                    // Python may be missing: the indexers still search.
                    Err(e) if !torznab.is_empty() => {
                        tracing::warn!("Web UI search: the plugins can't run: {e:#}");
                        None
                    }
                    Err(e) => return Err(e),
                }
            } else {
                None
            };
            let found = Arc::new(Mutex::new((Vec::new(), !torznab.is_empty())));
            let torznab_task = (!torznab.is_empty()).then(|| {
                let (found, services) = (found.clone(), services.clone());
                let sites: Vec<(String, String)> = indexers
                    .iter()
                    .map(|i| (i.name.clone(), site(&i.url)))
                    .collect();
                let cat = plugins::meta::torznab_category(&category);
                state
                    .rt
                    .spawn(async move {
                        let r = services.search(&pattern, cat).await;
                        let mut f = found.lock();
                        f.1 = false;
                        match r {
                            Ok(r) => {
                                f.0 = r
                                    .results
                                    .into_iter()
                                    .filter(|h| torznab.contains(&h.indexer))
                                    .map(|h| {
                                        let s = sites
                                            .iter()
                                            .find(|(n, _)| *n == h.indexer)
                                            .map(|(_, s)| s.clone())
                                            .unwrap_or_default();
                                        result(h, s)
                                    })
                                    .collect();
                            }
                            Err(e) => tracing::warn!("Web UI search (Torznab): {e:#}"),
                        }
                    })
                    .abort_handle()
            });
            let sites = list.iter().map(|p| (p.id.clone(), p.url.clone())).collect();
            Ok(Box::new(Run {
                state,
                plugin_job,
                sites,
                torznab: found,
                torznab_task,
            }) as Box<dyn SearchRun>)
        })
    }

    fn enable(&self, state: Arc<AppState>, names: Vec<String>, on: bool) -> SearchFuture<()> {
        Box::pin(async move {
            if names.iter().any(|n| n.starts_with(TORZNAB)) {
                anyhow::bail!("Turn Torznab indexers on and off in BoltTorrent's Settings → Search");
            }
            let list = state.plugins.list().await;
            for id in plugin_ids(&list, &names)? {
                state.plugins.set_enabled(&id, on)?;
            }
            Ok(())
        })
    }

    fn install(&self, state: Arc<AppState>, sources: Vec<String>) -> SearchFuture<()> {
        Box::pin(async move {
            let services = crate::Services { state };
            let mut errors = Vec::new();
            for s in sources {
                if let Err(e) = services.install_plugin(&s).await {
                    errors.push(format!("{s}: {e:#}"));
                }
            }
            if errors.is_empty() {
                Ok(())
            } else {
                anyhow::bail!("{}", errors.join("; "))
            }
        })
    }

    fn uninstall(&self, state: Arc<AppState>, names: Vec<String>) -> SearchFuture<()> {
        Box::pin(async move {
            if names.iter().any(|n| n.starts_with(TORZNAB)) {
                anyhow::bail!("Remove Torznab indexers in BoltTorrent's Settings → Search");
            }
            let list = state.plugins.list().await;
            for id in plugin_ids(&list, &names)? {
                state.plugins.uninstall(&id).await?;
            }
            Ok(())
        })
    }

    fn update(&self, state: Arc<AppState>) -> SearchFuture<()> {
        Box::pin(async move {
            crate::Services { state }.update_plugins().await?;
            Ok(())
        })
    }

    fn download(
        &self,
        state: Arc<AppState>,
        plugin: String,
        url: String,
    ) -> SearchFuture<Option<Source>> {
        Box::pin(async move {
            if plugin.is_empty() || plugin.starts_with(TORZNAB) {
                return Ok(None);
            }
            let list = state.plugins.list().await;
            let Some(p) = find(&list, &plugin) else {
                // An engine we don't know (a Torznab indexer's own name, say): the link as is.
                return Ok(None);
            };
            // A magnet, or a plugin without its own `download_torrent`: Intake fetches the link.
            if url.starts_with("magnet:") || !p.downloads {
                return Ok(None);
            }
            let got = state.plugins.download(&p.id, &url).await?;
            let magnet = got
                .get(..7)
                .is_some_and(|s| s.eq_ignore_ascii_case("magnet:"));
            Ok(Some(match magnet {
                true => Source::Magnet(got),
                false => Source::File(got.into()),
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engines_and_categories() {
        assert_eq!(Engines::parse("enabled"), Engines::Enabled);
        assert_eq!(Engines::parse("all"), Engines::All);
        assert_eq!(
            Engines::parse("archive|torznab:Jackett"),
            Engines::Named(vec!["archive".into(), "torznab:Jackett".into()])
        );
        let c = categories(["movies", "tv", "all"]);
        assert_eq!(c.len(), 3);
        assert_eq!(c[0].id, "all");
        assert_eq!(c[2].name, "TV shows");
        let list = vec![SearchPlugin {
            id: "eztv".into(),
            name: "EZTV".into(),
            ..Default::default()
        }];
        assert_eq!(find(&list, "EZTV").map(|p| p.id.as_str()), Some("eztv"));
        assert!(plugin_ids(&list, &["nope".into()]).is_err());
        assert_eq!(
            plugin_ids(&list, &["eztv".into(), "torznab:x".into()]).unwrap(),
            vec!["eztv".to_owned()]
        );
    }
}
