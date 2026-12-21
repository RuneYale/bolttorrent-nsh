//! Search plugins in qBittorrent's format, next to the Torznab indexers (`search.rs`).
//!
//! A plugin is a Python file of someone else's: it runs on this computer with the user's rights,
//! under the Python the user installed (`python.rs`; BoltTorrent never installs Python). BoltTorrent
//! runs it through its own small runner (`py/`, Apache-2.0, not qBittorrent's GPL scripts) that
//! gives plugins the modules they import (`helpers`, `novaprinter`). Searches run every enabled
//! plugin at once as hidden processes; results stream in through `poll`.
//!
//! In the data folder, `search\`: `engines\` (the plugins), `runner\`, `downloads\` (.torrent
//! files plugins saved), `plugins.json` (enabled and what each plugin said about itself),
//! `settings.json` and `tabs.json` (the open search tabs and the query history).
//!
//! Plugins use the regular network like the rest of Intake; nothing here knows Air's adapter.

pub mod meta;
pub mod python;
mod run;
#[cfg(test)]
mod with_python;

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context as _, bail};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::{
    files,
    search::{Hit, IndexerError},
};

/// The official plugins' versions and files (qBittorrent's search-plugins repository).
pub const OFFICIAL_INDEX: &str =
    "https://raw.githubusercontent.com/qbittorrent/search-plugins/master/nova3/engines/";
/// How long one plugin may search.
const SEARCH_LIMIT: Duration = Duration::from_secs(90);
/// How long the plugins may take to say what they are.
const INFO_LIMIT: Duration = Duration::from_secs(30);
/// Results kept per saved tab.
const KEEP_RESULTS: usize = 500;

fn yes() -> bool {
    true
}

fn fifty() -> u32 {
    50
}

/// An installed plugin.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct SearchPlugin {
    /// The file's name without `.py`, which is also its class's name.
    pub id: String,
    /// The plugin's own name for its site (its `name`; qBittorrent 5.4 shows it as the engine).
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version: String,
    /// The site (`url`).
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// It has `download_torrent`: its results are fetched by the plugin itself.
    #[serde(default)]
    pub downloads: bool,
    /// What went wrong when it was last loaded; None when it loads.
    #[serde(default)]
    pub error: Option<String>,
}

/// Settings → Search.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PluginSettings {
    /// The Python to use; empty finds one.
    #[serde(default)]
    pub python_path: String,
    /// Queries remembered (0 = none).
    #[serde(default = "fifty")]
    pub history_len: u32,
    /// The search tabs come back after a restart.
    #[serde(default = "yes")]
    pub keep_tabs: bool,
    /// … with their results.
    #[serde(default)]
    pub keep_results: bool,
    /// A middle click on a search tab closes it.
    #[serde(default = "yes")]
    pub middle_click_closes: bool,
    /// The warning about running someone else's code was shown and accepted.
    #[serde(default)]
    pub warned: bool,
}

impl Default for PluginSettings {
    fn default() -> Self {
        Self {
            python_path: String::new(),
            history_len: fifty(),
            keep_tabs: true,
            keep_results: false,
            middle_click_closes: true,
            warned: false,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum PythonState {
    Ok,
    #[default]
    Missing,
    TooOld,
    /// The path in the settings doesn't run Python.
    BadPath,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct PythonStatus {
    pub state: PythonState,
    pub exe: Option<String>,
    pub version: Option<String>,
    /// "3.9".
    pub min: String,
}

/// What the plugins dialog and Settings show.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct PluginsView {
    pub python: PythonStatus,
    pub plugins: Vec<SearchPlugin>,
    pub settings: PluginSettings,
}

/// A plugin "check for updates" replaced, or tried to.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct PluginUpdated {
    pub id: String,
    pub from: String,
    pub to: String,
    /// Why the newer version was not installed; None when it was.
    #[serde(default)]
    pub error: Option<String>,
}

/// What a running search has found so far.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct PluginSearchPage {
    /// Results from `from` on.
    pub hits: Vec<Hit>,
    /// Where the next poll starts.
    pub next: usize,
    /// Plugins still searching.
    pub running: u32,
    /// Plugins that failed, every one so far.
    pub errors: Vec<IndexerError>,
}

/// The result filters of a search tab.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct SavedFilter {
    #[serde(default)]
    pub text: String,
    /// Only results whose name holds every word of the query.
    #[serde(default)]
    pub names_only: bool,
    #[serde(default)]
    pub min_seeds: Option<u32>,
    #[serde(default)]
    pub max_seeds: Option<u32>,
    #[serde(default)]
    pub min_size: Option<u64>,
    #[serde(default)]
    pub max_size: Option<u64>,
}

/// A search tab as it is kept between restarts.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct SavedTab {
    pub query: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub results: Vec<Hit>,
    #[serde(default)]
    pub filter: SavedFilter,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct SearchSession {
    #[serde(default)]
    pub tabs: Vec<SavedTab>,
    /// The open tab.
    #[serde(default)]
    pub current: usize,
    /// Newest first.
    #[serde(default)]
    pub history: Vec<String>,
}

#[derive(Serialize, Deserialize, Default)]
struct Stored {
    #[serde(default)]
    plugins: Vec<SearchPlugin>,
}

struct Job {
    hits: Vec<Hit>,
    errors: Vec<IndexerError>,
    running: u32,
    tasks: Vec<tokio::task::AbortHandle>,
    finished: Option<Instant>,
}

/// The plugins' folder, their list and the searches under way.
pub struct Plugins {
    root: PathBuf,
    list: Mutex<Vec<SearchPlugin>>,
    /// The plugins asked about themselves since the start, with the time of the file then. One
    /// that did not load is asked again when its file changes, after a restart, and by hand.
    asked: Mutex<HashMap<String, Option<SystemTime>>>,
    settings: Mutex<PluginSettings>,
    /// The last detection, for the path it was made with.
    python: Mutex<Option<(String, python::Detected)>>,
    jobs: Mutex<HashMap<u64, Arc<Mutex<Job>>>>,
    next_job: Mutex<u64>,
    /// Serialises installing and removing.
    edit: tokio::sync::Mutex<()>,
}

impl Plugins {
    pub fn load(data_dir: &Path) -> Self {
        let root = data_dir.join("search");
        let stored: Stored = files::load(&root.join("plugins.json"));
        let settings: PluginSettings = files::load(&root.join("settings.json"));
        Self {
            root,
            list: Mutex::new(stored.plugins),
            asked: Mutex::new(HashMap::new()),
            settings: Mutex::new(settings),
            python: Mutex::new(None),
            jobs: Mutex::new(HashMap::new()),
            next_job: Mutex::new(0),
            edit: tokio::sync::Mutex::new(()),
        }
    }

    fn engines(&self) -> PathBuf {
        self.root.join("engines")
    }

    fn save_list(&self, list: &[SearchPlugin]) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.root)?;
        files::save(
            &self.root.join("plugins.json"),
            &Stored {
                plugins: list.to_vec(),
            },
        )
    }

    pub fn settings(&self) -> PluginSettings {
        self.settings.lock().clone()
    }

    pub fn set_settings(&self, mut s: PluginSettings) -> anyhow::Result<()> {
        s.python_path = python::strip_quotes(&s.python_path);
        s.history_len = s.history_len.min(500);
        std::fs::create_dir_all(&self.root)?;
        let mut cur = self.settings.lock();
        files::save(&self.root.join("settings.json"), &s)?;
        *cur = s;
        Ok(())
    }

    /// Python as the settings say, detected once per path (`fresh` asks again).
    async fn detected(&self, fresh: bool) -> python::Detected {
        let path = self.settings.lock().python_path.clone();
        if !fresh
            && let Some((p, d)) = &*self.python.lock()
            && *p == path
        {
            return d.clone();
        }
        let p2 = path.clone();
        let d = tokio::task::spawn_blocking(move || python::detect(&p2))
            .await
            .unwrap_or(python::Detected::Missing);
        match &d {
            python::Detected::Ok(f) => {
                tracing::info!(
                    "Search plugins: Python {} at {}",
                    f.version_text(),
                    f.exe.display()
                )
            }
            other => tracing::info!("Search plugins: no usable Python ({other:?})"),
        }
        *self.python.lock() = Some((path, d.clone()));
        d
    }

    pub async fn python_status(&self, fresh: bool) -> PythonStatus {
        let (a, b, _) = python::MIN;
        let min = format!("{a}.{b}");
        let found = |state, f: &python::Found| PythonStatus {
            state,
            exe: Some(f.exe.display().to_string()),
            version: Some(f.version_text()),
            min: min.clone(),
        };
        match self.detected(fresh).await {
            python::Detected::Ok(f) => found(PythonState::Ok, &f),
            python::Detected::TooOld(f) => found(PythonState::TooOld, &f),
            python::Detected::Missing => PythonStatus {
                state: PythonState::Missing,
                exe: None,
                version: None,
                min,
            },
            python::Detected::BadPath(p) => PythonStatus {
                state: PythonState::BadPath,
                exe: Some(p),
                version: None,
                min,
            },
        }
    }

    /// The runner under a usable Python, or why there is none.
    async fn runner(&self) -> anyhow::Result<run::Runner> {
        let exe = match self.detected(false).await {
            python::Detected::Ok(f) => f.exe,
            python::Detected::TooOld(f) => bail!(
                "Search plugins need Python {}.{} or later; found {}",
                python::MIN.0,
                python::MIN.1,
                f.version_text()
            ),
            python::Detected::BadPath(p) => bail!("\"{p}\" doesn't run Python"),
            python::Detected::Missing => bail!(
                "Search plugins need Python {}.{} or later, and it isn't installed",
                python::MIN.0,
                python::MIN.1
            ),
        };
        let script = run::install_runner(&self.root.join("runner"))?;
        std::fs::create_dir_all(self.engines())?;
        std::fs::create_dir_all(self.root.join("downloads"))?;
        Ok(run::Runner {
            python: exe,
            script,
            engines: self.engines(),
            tmp: self.root.join("downloads"),
            info_limit: INFO_LIMIT,
        })
    }

    /// The list, brought in line with the plugins' folder: a file put there by hand is added,
    /// one deleted is dropped, one whose version changed is read again.
    pub async fn list(&self) -> Vec<SearchPlugin> {
        self.list_again(false).await
    }

    /// `broken_too`: the plugins that did not load are read again as well.
    async fn list_again(&self, broken_too: bool) -> Vec<SearchPlugin> {
        let stale: Vec<Found> = {
            let (list, asked) = (self.list.lock(), self.asked.lock());
            let is_stale = |f: &Found| match list.iter().find(|p| p.id == f.id) {
                Some(p) if p.version != f.version => true,
                Some(p) if p.error.is_some() => broken_too || asked.get(&f.id) != Some(&f.time),
                Some(p) => p.name.is_empty(),
                None => true,
            };
            scan(&self.engines()).into_iter().filter(is_stale).collect()
        };
        let mut info = Vec::new();
        if !stale.is_empty()
            && let Ok(r) = self.runner().await
        {
            let ids: Vec<String> = stale.iter().map(|f| f.id.clone()).collect();
            info = r.info_each(&ids).await;
            let mut asked = self.asked.lock();
            asked.extend(stale.iter().map(|f| (f.id.clone(), f.time)));
        }
        // Reading them may take a minute. What was switched, installed or removed meanwhile
        // stays: only what was learnt is laid over the list as it is now.
        let on_disk = scan(&self.engines());
        let mut list = self.list.lock();
        let before = list.clone();
        list.retain(|p| on_disk.iter().any(|f| f.id == p.id));
        for f in &on_disk {
            let read = stale.iter().any(|s| s.id == f.id && s.version == f.version)
                && info.iter().any(|v| v.get("id").is_some_and(|x| *x == *f.id));
            match list.iter_mut().find(|p| p.id == f.id) {
                // without Python it keeps the old version, and is read once there is one
                Some(p) if read || p.name.is_empty() => p.version = f.version.clone(),
                Some(_) => {}
                None => list.push(SearchPlugin {
                    id: f.id.clone(),
                    version: f.version.clone(),
                    enabled: true,
                    ..Default::default()
                }),
            }
        }
        apply_info(&mut list, info);
        list.sort_by_key(|p| p.display_name().to_lowercase());
        if *list != before
            && let Err(e) = self.save_list(&list)
        {
            tracing::warn!("Search plugins: couldn't save the list: {e:#}");
        }
        list.clone()
    }

    pub async fn view(&self, fresh_python: bool) -> PluginsView {
        let python = self.python_status(fresh_python).await;
        PluginsView {
            python,
            plugins: self.list_again(fresh_python).await,
            settings: self.settings(),
        }
    }

    pub fn set_enabled(&self, id: &str, on: bool) -> anyhow::Result<()> {
        let mut list = self.list.lock();
        let p = list
            .iter_mut()
            .find(|p| p.id == id)
            .context("no such plugin")?;
        p.enabled = on;
        self.save_list(&list)
    }

    pub async fn uninstall(&self, id: &str) -> anyhow::Result<()> {
        let _g = self.edit.lock().await;
        if !meta::valid_id(id) {
            bail!("no such plugin");
        }
        let file = self.engines().join(format!("{id}.py"));
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("couldn't delete the plugin's file"),
        }
        let _ = std::fs::remove_dir_all(self.engines().join("__pycache__"));
        let mut list = self.list.lock();
        list.retain(|p| p.id != id);
        self.save_list(&list)
    }

    /// Installs `source` (a .py file's path or an http(s) link to one), replacing a plugin of
    /// the same name; a file that doesn't load as a plugin is refused and the old one stays.
    pub async fn install(
        &self,
        http: &reqwest::Client,
        source: &str,
    ) -> anyhow::Result<SearchPlugin> {
        let source = python::strip_quotes(source);
        let lower = source.to_ascii_lowercase();
        if lower.starts_with("http://") {
            // a plugin is a program: over plain http anyone on the way could swap it
            bail!(
                "Plugins are installed only from https:// links or from a file on this computer"
            );
        }
        let (id, text) = if lower.starts_with("https://") {
            let id = id_from_url(&source).context(
                "The link must end with the plugin's file name, such as …/engines/eztv.py",
            )?;
            (id, fetch_text(http, &source).await?)
        } else {
            let path = PathBuf::from(&source);
            let id = path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|_| {
                    path.extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("py"))
                })
                .context("Pick the plugin's .py file")?
                .to_owned();
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("couldn't read {}", path.display()))?;
            (id, text)
        };
        self.install_text(&id, &text).await
    }

    async fn install_text(&self, id: &str, text: &str) -> anyhow::Result<SearchPlugin> {
        if !meta::valid_id(id) {
            bail!(
                "\"{id}\" can't be a plugin's name: use letters, digits and _, as the class inside is named"
            );
        }
        if !text.contains(&format!("class {id}")) {
            bail!(
                "The file has no class named \"{id}\": a plugin's file and its class share a name"
            );
        }
        let runner = self.runner().await?;
        let _g = self.edit.lock().await;
        let file = self.engines().join(format!("{id}.py"));
        let old = std::fs::read(&file).ok();
        std::fs::write(&file, text).context("couldn't save the plugin")?;
        let _ = std::fs::remove_dir_all(self.engines().join("__pycache__"));
        let restore = || match &old {
            Some(bytes) => {
                let _ = std::fs::write(&file, bytes);
            }
            None => {
                let _ = std::fs::remove_file(&file);
            }
        };
        let info = match runner.info(&[id.to_owned()]).await {
            Ok(v) => v,
            Err(e) => {
                restore();
                return Err(e);
            }
        };
        let mut probe = vec![SearchPlugin {
            id: id.to_owned(),
            ..Default::default()
        }];
        apply_info(&mut probe, info);
        let mut plugin = probe.remove(0);
        if let Some(e) = plugin.error.take() {
            restore();
            bail!("It doesn't load as a search plugin: {e}");
        }
        plugin.version = meta::header_version(text).unwrap_or_default();
        let mut list = self.list.lock();
        match list.iter_mut().find(|p| p.id == id) {
            Some(p) => {
                plugin.enabled = p.enabled;
                *p = plugin.clone();
            }
            None => {
                plugin.enabled = true;
                list.push(plugin.clone());
            }
        }
        self.save_list(&list)?;
        tracing::info!("Search plugins: installed {id} {}", plugin.version);
        Ok(plugin)
    }

    /// Compares the installed plugins with the official index and installs newer versions of
    /// those found there. One that fails keeps its old version and does not stop the others.
    pub async fn update_all(&self, http: &reqwest::Client) -> anyhow::Result<Vec<PluginUpdated>> {
        self.update_from(http, OFFICIAL_INDEX).await
    }

    /// `update_all` against an index at `base` (ends with "/").
    async fn update_from(
        &self,
        http: &reqwest::Client,
        base: &str,
    ) -> anyhow::Result<Vec<PluginUpdated>> {
        let index = fetch_update(http, &format!("{base}versions.txt")).await?;
        let remote = meta::parse_versions(&index);
        let installed = self.list().await;
        let mut done = Vec::new();
        for p in installed {
            let Some((_, newer)) = remote.iter().find(|(id, _)| *id == p.id) else {
                continue;
            };
            if meta::cmp_versions(newer, &p.version) != std::cmp::Ordering::Greater {
                continue;
            }
            let url = format!("{base}{}.py", p.id);
            let got = match fetch_update(http, &url).await {
                Ok(text) => self.install_text(&p.id, &text).await,
                Err(e) => Err(e),
            };
            let (to, error) = match got {
                Ok(got) => (got.version, None),
                Err(e) => {
                    tracing::warn!("Search plugins: {} was not updated: {e:#}", p.id);
                    (newer.clone(), Some(format!("{e:#}")))
                }
            };
            done.push(PluginUpdated {
                id: p.id.clone(),
                from: p.version.clone(),
                to,
                error,
            });
        }
        Ok(done)
    }

    /// Starts a search with every enabled plugin that knows `category` (or only those in
    /// `only`); returns the job to poll.
    pub async fn start(
        &self,
        query: &str,
        category: &str,
        only: Option<Vec<String>>,
    ) -> anyhow::Result<u64> {
        let cat = meta::category(category).unwrap_or("all");
        let chosen: Vec<SearchPlugin> = self
            .list()
            .await
            .into_iter()
            .filter(|p| match &only {
                Some(ids) => ids.contains(&p.id),
                None => p.enabled,
            })
            .collect();
        // Plugins that don't load are named in the errors rather than left out silently.
        let broken: Vec<IndexerError> = chosen
            .iter()
            .filter_map(|p| {
                p.error.as_ref().map(|e| IndexerError {
                    indexer: p.display_name().to_owned(),
                    error: format!("the plugin doesn't load ({e})"),
                })
            })
            .collect();
        let plugins: Vec<SearchPlugin> = chosen
            .into_iter()
            .filter(|p| p.error.is_none())
            .filter(|p| cat == "all" || p.categories.iter().any(|c| c == cat))
            .collect();
        let runner = if plugins.is_empty() {
            None
        } else {
            Some(self.runner().await?)
        };
        let job = Arc::new(Mutex::new(Job {
            hits: Vec::new(),
            errors: broken,
            running: plugins.len() as u32,
            tasks: Vec::new(),
            finished: plugins.is_empty().then(Instant::now),
        }));
        let id = {
            let mut n = self.next_job.lock();
            *n += 1;
            *n
        };
        {
            let mut jobs = self.jobs.lock();
            // Searches finished long ago go.
            jobs.retain(|_, j| {
                j.lock()
                    .finished
                    .is_none_or(|t| t.elapsed() < Duration::from_secs(600))
            });
            jobs.insert(id, job.clone());
        }
        let query = query.trim().to_owned();
        for p in plugins {
            let (job2, runner) = (job.clone(), runner.clone().expect("plugins need a runner"));
            let query = query.clone();
            let task = tokio::spawn(async move {
                let engine = p.display_name().to_owned();
                let res = runner
                    .search(&p.id, cat, &query, SEARCH_LIMIT, |r| {
                        job2.lock().hits.push(hit(r, &p));
                    })
                    .await;
                let mut j = job2.lock();
                if let Err(e) = res {
                    let error = format!("{e:#}");
                    tracing::warn!("Search plugin {}: {error}", p.id);
                    j.errors.push(IndexerError {
                        indexer: engine,
                        error,
                    });
                }
                j.running = j.running.saturating_sub(1);
                if j.running == 0 {
                    j.finished = Some(Instant::now());
                }
            });
            job.lock().tasks.push(task.abort_handle());
        }
        Ok(id)
    }

    pub fn poll(&self, id: u64, from: usize) -> anyhow::Result<PluginSearchPage> {
        let job = self
            .jobs
            .lock()
            .get(&id)
            .cloned()
            .context("no such search")?;
        let j = job.lock();
        let from = from.min(j.hits.len());
        Ok(PluginSearchPage {
            hits: j.hits[from..].to_vec(),
            next: j.hits.len(),
            running: j.running,
            errors: j.errors.clone(),
        })
    }

    /// Stops a search: its plugins' processes are killed; what they found stays.
    pub fn stop(&self, id: u64) {
        let Some(job) = self.jobs.lock().get(&id).cloned() else {
            return;
        };
        let mut j = job.lock();
        for t in j.tasks.drain(..) {
            t.abort();
        }
        j.running = 0;
        j.finished.get_or_insert_with(Instant::now);
    }

    /// The plugin fetches its own result; returns the saved .torrent's path, or a magnet link.
    pub async fn download(&self, id: &str, url: &str) -> anyhow::Result<String> {
        if !meta::valid_id(id) || !self.list.lock().iter().any(|p| p.id == id) {
            bail!("The plugin \"{id}\" isn't installed any more");
        }
        let runner = self.runner().await?;
        clean_downloads(&runner.tmp);
        runner.download(id, url).await
    }

    pub fn session(&self) -> SearchSession {
        let mut s: SearchSession = files::load(&self.root.join("tabs.json"));
        let set = self.settings();
        if !set.keep_tabs {
            s.tabs.clear();
            s.current = 0;
        }
        s.history.truncate(set.history_len as usize);
        s
    }

    /// Keeps the tabs (as the settings allow: without results unless asked) and the history.
    pub fn set_session(&self, mut s: SearchSession) -> anyhow::Result<()> {
        let set = self.settings();
        if !set.keep_tabs {
            s.tabs.clear();
            s.current = 0;
        }
        for t in &mut s.tabs {
            if set.keep_results {
                t.results.truncate(KEEP_RESULTS);
            } else {
                t.results.clear();
            }
        }
        let mut seen = std::collections::HashSet::new();
        s.history
            .retain(|q| !q.trim().is_empty() && seen.insert(q.trim().to_lowercase()));
        s.history.truncate(set.history_len as usize);
        std::fs::create_dir_all(&self.root)?;
        files::save(&self.root.join("tabs.json"), &s)
    }
}

impl SearchPlugin {
    /// The plugin's own name, or its file's while it hasn't loaded.
    pub fn display_name(&self) -> &str {
        if self.name.trim().is_empty() {
            &self.id
        } else {
            &self.name
        }
    }
}

/// A plugin's file in the folder.
#[derive(Clone, Debug)]
struct Found {
    id: String,
    /// The version its header names.
    version: String,
    time: Option<SystemTime>,
}

/// `<id>.py` files in the folder.
fn scan(dir: &Path) -> Vec<Found> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<Found> = rd
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if !path.extension().is_some_and(|x| x == "py") {
                return None;
            }
            let id = path.file_stem()?.to_str()?.to_owned();
            if !meta::valid_id(&id) {
                return None;
            }
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            Some(Found {
                id,
                version: meta::header_version(&text).unwrap_or_default(),
                time: e.metadata().and_then(|m| m.modified()).ok(),
            })
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

/// Writes what the runner's `info` said into the list.
fn apply_info(list: &mut [SearchPlugin], info: Vec<serde_json::Value>) {
    for v in info {
        let Some(id) = v.get("id").and_then(|x| x.as_str()) else {
            continue;
        };
        let Some(p) = list.iter_mut().find(|p| p.id == id) else {
            continue;
        };
        if let Some(e) = v.get("error").and_then(|x| x.as_str()) {
            p.error = Some(e.to_owned());
            continue;
        }
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_owned();
        p.name = s("name");
        p.url = s("url");
        p.categories = v
            .get("categories")
            .and_then(|x| x.as_array())
            .map(|a| {
                let mut c: Vec<String> = a
                    .iter()
                    .filter_map(|x| x.as_str())
                    .filter_map(meta::category)
                    .map(str::to_owned)
                    .collect();
                c.sort_by_key(|x| meta::CATEGORIES.iter().position(|y| y == x));
                c.dedup();
                c
            })
            .unwrap_or_default();
        p.downloads = v
            .get("downloads")
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        p.error = None;
    }
}

fn hit(r: meta::ResultLine, p: &SearchPlugin) -> Hit {
    Hit {
        title: r.name,
        size: r.size,
        seeders: r.seeds,
        leechers: r.leech,
        link: r.link,
        indexer: p.display_name().to_owned(),
        pub_unix: r.pub_unix,
        // it is opened in the browser: nothing but a web page
        info_url: r.desc_link.filter(|u| {
            let u = u.to_ascii_lowercase();
            u.starts_with("https://") || u.starts_with("http://")
        }),
        plugin: Some(p.id.clone()),
    }
}

/// `…/name.py` (query and fragment ignored) → "name".
pub fn id_from_url(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next()?;
    let last = path.rsplit('/').next()?;
    let id = last.strip_suffix(".py")?;
    meta::valid_id(id).then(|| id.to_owned())
}

/// Largest plugin file.
const MAX_PLUGIN_BYTES: usize = 2 * 1024 * 1024;

/// A plugin's text over https only (a redirect to plain http is refused too), read piece by
/// piece and given up as soon as it passes `MAX_PLUGIN_BYTES`.
async fn fetch_text(http: &reqwest::Client, url: &str) -> anyhow::Result<String> {
    // the tests' own server on this computer speaks plain http
    let test_server = |u: &str| cfg!(test) && u.starts_with("http://127.0.0.1:");
    if !url.to_ascii_lowercase().starts_with("https://") && !test_server(url) {
        bail!("Plugins are installed only from https:// links or from a file on this computer");
    }
    let mut resp = http
        .get(url)
        .timeout(Duration::from_secs(30))
        .send()
        .await
        .map_err(crate::feed::http_error)?;
    if resp.url().scheme() != "https" && !test_server(resp.url().as_str()) {
        bail!("the link led to a plain http:// address; plugins come only over https");
    }
    if !resp.status().is_success() {
        bail!("the server answered {}", resp.status());
    }
    let too_big = || anyhow::anyhow!("the file is too big for a search plugin");
    if resp
        .content_length()
        .is_some_and(|n| n > MAX_PLUGIN_BYTES as u64)
    {
        return Err(too_big());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(crate::feed::http_error)? {
        if bytes.len() + chunk.len() > MAX_PLUGIN_BYTES {
            return Err(too_big());
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).context("the file isn't text")
}

/// The same address over https, for a plain `http://` one.
fn https_of(url: &str) -> Option<String> {
    let scheme = url.get(..7)?;
    scheme
        .eq_ignore_ascii_case("http://")
        .then(|| format!("https://{}", &url[7..]))
}

/// A file of a plugin update. A plain http:// address is read over https:// instead (a
/// plugin is a program and plain http lets anyone on the way swap it); when that fails the
/// update says it needs https rather than failing without a reason.
async fn fetch_update(http: &reqwest::Client, url: &str) -> anyhow::Result<String> {
    let plain_test_server = cfg!(test) && url.starts_with("http://127.0.0.1:");
    let Some(secure) = https_of(url).filter(|_| !plain_test_server) else {
        return fetch_text(http, url).await;
    };
    fetch_text(http, &secure).await.map_err(|e| {
        anyhow::anyhow!(
            "The update needs https: {url} is a plain http:// address and {secure} could not be read ({e:#})"
        )
    })
}

/// .torrent files plugins saved more than a day ago go.
fn clean_downloads(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(86400));
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

impl crate::Services {
    pub async fn search_plugins(&self, fresh_python: bool) -> PluginsView {
        self.state.plugins.view(fresh_python).await
    }

    pub fn set_plugin_settings(&self, s: PluginSettings) -> anyhow::Result<()> {
        self.state.plugins.set_settings(s)
    }

    pub fn set_plugin_enabled(&self, id: &str, on: bool) -> anyhow::Result<()> {
        self.state.plugins.set_enabled(id, on)
    }

    pub async fn install_plugin(&self, source: &str) -> anyhow::Result<SearchPlugin> {
        self.state.plugins.install(&self.state.http, source).await
    }

    pub async fn uninstall_plugin(&self, id: &str) -> anyhow::Result<()> {
        self.state.plugins.uninstall(id).await
    }

    pub async fn update_plugins(&self) -> anyhow::Result<Vec<PluginUpdated>> {
        self.state.plugins.update_all(&self.state.http).await
    }

    pub async fn plugin_search_start(
        &self,
        query: &str,
        category: &str,
        only: Option<Vec<String>>,
    ) -> anyhow::Result<u64> {
        self.state.plugins.start(query, category, only).await
    }

    pub fn plugin_search_poll(&self, id: u64, from: usize) -> anyhow::Result<PluginSearchPage> {
        self.state.plugins.poll(id, from)
    }

    pub fn plugin_search_stop(&self, id: u64) {
        self.state.plugins.stop(id)
    }

    pub async fn plugin_download(&self, plugin: &str, url: &str) -> anyhow::Result<String> {
        self.state.plugins.download(plugin, url).await
    }

    pub fn search_session(&self) -> SearchSession {
        self.state.plugins.session()
    }

    pub fn set_search_session(&self, s: SearchSession) -> anyhow::Result<()> {
        self.state.plugins.set_session(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_from_links() {
        assert_eq!(
            id_from_url("https://raw.githubusercontent.com/x/y/master/nova3/engines/eztv.py"),
            Some("eztv".into())
        );
        assert_eq!(
            id_from_url("https://e/p/my_site.py?raw=1#x"),
            Some("my_site".into())
        );
        assert_eq!(id_from_url("https://e/p/my-site.py"), None);
        assert_eq!(id_from_url("https://e/p/"), None);
    }

    #[test]
    fn info_fills_the_list() {
        let mut list = vec![
            SearchPlugin {
                id: "a".into(),
                ..Default::default()
            },
            SearchPlugin {
                id: "b".into(),
                ..Default::default()
            },
        ];
        apply_info(
            &mut list,
            vec![
                serde_json::json!({"id":"a","name":"Site A","url":"https://a","categories":["tv","all","porn","movies"],"downloads":true}),
                serde_json::json!({"id":"b","error":"SyntaxError: bad"}),
            ],
        );
        assert_eq!(list[0].name, "Site A");
        assert_eq!(list[0].categories, ["all", "movies", "tv"]);
        assert!(list[0].downloads && list[0].error.is_none());
        assert_eq!(list[1].error.as_deref(), Some("SyntaxError: bad"));
        assert_eq!(list[1].display_name(), "b");
    }

    #[test]
    fn sessions_keep_what_the_settings_allow() {
        let dir = tempfile::tempdir().unwrap();
        let p = Plugins::load(dir.path());
        let hit = Hit {
            title: "x".into(),
            size: None,
            seeders: None,
            leechers: None,
            link: "magnet:?x".into(),
            indexer: "E".into(),
            pub_unix: None,
            info_url: None,
            plugin: Some("e".into()),
        };
        let s = SearchSession {
            tabs: vec![SavedTab {
                query: "ubuntu".into(),
                category: "software".into(),
                results: vec![hit.clone()],
                filter: SavedFilter::default(),
            }],
            current: 0,
            history: vec!["ubuntu".into(), "Ubuntu".into(), " ".into(), "arch".into()],
        };
        p.set_session(s.clone()).unwrap();
        let back = Plugins::load(dir.path()).session();
        assert_eq!(back.tabs.len(), 1);
        assert!(
            back.tabs[0].results.is_empty(),
            "results are not kept by default"
        );
        assert_eq!(back.history, ["ubuntu", "arch"]);
        p.set_settings(PluginSettings {
            keep_results: true,
            history_len: 1,
            python_path: " \"C:\\Python\\python.exe\" ".into(),
            ..Default::default()
        })
        .unwrap();
        p.set_session(s.clone()).unwrap();
        let again = Plugins::load(dir.path());
        assert_eq!(again.settings().python_path, "C:\\Python\\python.exe");
        let back = again.session();
        assert_eq!(back.tabs[0].results, [hit]);
        assert_eq!(back.history, ["ubuntu"]);
        p.set_settings(PluginSettings {
            keep_tabs: false,
            ..Default::default()
        })
        .unwrap();
        assert!(Plugins::load(dir.path()).session().tabs.is_empty());
    }

    #[tokio::test]
    async fn plugins_come_over_https_only_and_capped() {
        let dir = tempfile::tempdir().unwrap();
        let p = Plugins::load(dir.path());
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let e = p
            .install(&http, "http://plugins.example/engines/eztv.py")
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("https"), "{e:#}");
        assert!(fetch_text(&http, "ftp://x.example/a.py").await.is_err());
        // a body past the cap is given up while it streams
        let big = "x".repeat(MAX_PLUGIN_BYTES + 10);
        let base = crate::testserver::serve(move |_| crate::testserver::Reply::ok(&big)).await;
        let e = fetch_text(&http, &format!("{base}/big.py")).await.unwrap_err();
        assert!(format!("{e:#}").contains("too big"), "{e:#}");
    }

    #[tokio::test]
    async fn an_update_over_plain_http_is_tried_over_https() {
        assert_eq!(
            https_of("HTTP://site.example/engines/").as_deref(),
            Some("https://site.example/engines/")
        );
        assert_eq!(https_of("https://site.example/a.py"), None);
        assert_eq!(https_of("ftp://x"), None);
        assert_eq!(https_of("http"), None);
        // a plain http index on this computer: https is tried (nothing answers there) and the
        // update says it needs https
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let base = format!("http://localhost:{port}");
        let dir = tempfile::tempdir().unwrap();
        let p = Plugins::load(dir.path());
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let e = p.update_from(&http, &format!("{base}/")).await.unwrap_err();
        let text = format!("{e:#}");
        assert!(text.contains("The update needs https"), "{text}");
        assert!(text.contains("https://localhost:"), "{text}");
    }

    #[test]
    fn old_settings_files_load() {
        let s: PluginSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(s, PluginSettings::default());
        let p: SearchPlugin = serde_json::from_str(r#"{"id":"x"}"#).unwrap();
        assert!(p.enabled);
    }
}
