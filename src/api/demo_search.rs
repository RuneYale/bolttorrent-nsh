//! The demo engine's search plugins: a few made-up ones (one broken, one off), Python found,
//! searches whose results come in over a second or two, and one saved search tab.

use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};

use crate::api::{
    IndexerError, PluginSearchPage, PluginSettings, PluginUpdated, PluginsView, PythonState,
    PythonStatus, SavedFilter, SavedTab, SearchPlugin, SearchResult, SearchSession,
};

const GB: f64 = 1024.0 * 1024.0 * 1024.0;

struct Job {
    started: Instant,
    /// (when it shows, the result)
    hits: Vec<(Duration, SearchResult)>,
    /// When every plugin is done.
    done_at: Duration,
    stopped: bool,
}

pub struct DemoPlugins {
    pub settings: PluginSettings,
    pub session: SearchSession,
    plugins: Vec<SearchPlugin>,
    jobs: Vec<Job>,
}

fn plugin(id: &str, name: &str, version: &str, url: &str, cats: &[&str], on: bool) -> SearchPlugin {
    SearchPlugin {
        id: id.into(),
        name: name.into(),
        version: version.into(),
        url: url.into(),
        categories: cats.iter().map(|c| (*c).to_owned()).collect(),
        enabled: on,
        downloads: id == "archiveorg",
        error: None,
    }
}

/// (plugin, title, GB, seeds, leechers, days ago)
const RESULTS: [(&str, &str, f64, u32, u32, u64); 11] = [
    (
        "linuxtracker",
        "ubuntu-24.04.1-desktop-amd64.iso",
        6.1,
        2140,
        37,
        96,
    ),
    (
        "linuxtracker",
        "ubuntu-24.10-live-server-amd64.iso",
        2.7,
        512,
        9,
        54,
    ),
    (
        "linuxtracker",
        "kubuntu-24.04.1-desktop-amd64.iso",
        4.2,
        188,
        4,
        95,
    ),
    (
        "linuxtracker",
        "Fedora-Workstation-Live-x86_64-43",
        2.4,
        1310,
        21,
        12,
    ),
    (
        "linuxtracker",
        "debian-12.9.0-amd64-netinst.iso",
        0.65,
        377,
        3,
        30,
    ),
    (
        "archiveorg",
        "Ubuntu 24.04 LTS Desktop (archive.org mirror)",
        6.0,
        41,
        2,
        120,
    ),
    (
        "archiveorg",
        "Big Buck Bunny (2008) 1080p",
        0.69,
        233,
        5,
        800,
    ),
    ("archiveorg", "Sintel (2010) 4K", 4.4, 187, 6, 700),
    (
        "archiveorg",
        "Night of the Living Dead (1968)",
        1.2,
        96,
        1,
        900,
    ),
    (
        "archiveorg",
        "Blender Open Movies collection",
        64.0,
        22,
        8,
        400,
    ),
    ("archiveorg", "Elephants Dream (2006) HD", 0.82, 54, 0, 1000),
];

impl DemoPlugins {
    pub fn new() -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let mut me = Self {
            settings: PluginSettings {
                warned: true,
                ..Default::default()
            },
            session: SearchSession::default(),
            plugins: vec![
                plugin(
                    "archiveorg",
                    "Internet Archive",
                    "1.4",
                    "https://archive.org",
                    &["all", "books", "movies", "music", "software"],
                    true,
                ),
                plugin(
                    "linuxtracker",
                    "LinuxTracker",
                    "2.1",
                    "https://linuxtracker.org",
                    &["all", "software"],
                    true,
                ),
                plugin(
                    "publicdomain",
                    "Public Domain Torrents",
                    "1.02",
                    "https://www.publicdomaintorrents.info",
                    &["all", "movies"],
                    false,
                ),
                SearchPlugin {
                    error: Some(
                        "AttributeError: type object 'oldindex' has no attribute 'supported_categories'"
                            .into(),
                    ),
                    ..plugin("oldindex", "", "0.9", "", &[], false)
                },
            ],
            jobs: Vec::new(),
        };
        // One tab kept from the last time, with its results.
        let results = me.matching("big buck bunny", "all", now);
        me.session = SearchSession {
            tabs: vec![SavedTab {
                query: "big buck bunny".into(),
                category: "all".into(),
                results,
                filter: SavedFilter::default(),
            }],
            current: 0,
            history: vec![
                "big buck bunny".into(),
                "sintel".into(),
                "debian netinst".into(),
            ],
        };
        me
    }

    pub fn view(&self) -> PluginsView {
        PluginsView {
            python: PythonStatus {
                state: PythonState::Ok,
                exe: Some(
                    "C:\\Users\\you\\AppData\\Local\\Programs\\Python\\Python313\\python.exe"
                        .into(),
                ),
                version: Some("3.13.1".into()),
                min: "3.9".into(),
            },
            plugins: self.plugins.clone(),
            settings: self.settings.clone(),
        }
    }

    pub fn set_enabled(&mut self, id: &str, on: bool) -> anyhow::Result<()> {
        let p = self
            .plugins
            .iter_mut()
            .find(|p| p.id == id)
            .context("no such plugin")?;
        p.enabled = on;
        Ok(())
    }

    pub fn install(&mut self, source: &str) -> anyhow::Result<SearchPlugin> {
        let s = source.trim().trim_matches('"');
        let file = s.rsplit(['/', '\\']).next().unwrap_or(s);
        let Some(id) = file.strip_suffix(".py").filter(|id| !id.is_empty()) else {
            bail!("Pick the plugin's .py file");
        };
        let mut name = id.replace('_', " ");
        if let Some(first) = name.get_mut(0..1) {
            first.make_ascii_uppercase();
        }
        let p = plugin(
            id,
            &name,
            "1.0",
            &format!("https://{id}.example"),
            &["all"],
            true,
        );
        self.plugins.retain(|x| x.id != id);
        self.plugins.push(p.clone());
        self.plugins.sort_by_key(|p| p.name.to_lowercase());
        self.settings.warned = true;
        Ok(p)
    }

    pub fn uninstall(&mut self, id: &str) -> anyhow::Result<()> {
        self.plugins.retain(|p| p.id != id);
        Ok(())
    }

    pub fn update(&mut self) -> Vec<PluginUpdated> {
        let Some(p) = self.plugins.iter_mut().find(|p| p.id == "linuxtracker") else {
            return Vec::new();
        };
        if p.version == "2.2" {
            return Vec::new();
        }
        let from = std::mem::replace(&mut p.version, "2.2".into());
        vec![PluginUpdated {
            id: p.id.clone(),
            from,
            to: "2.2".into(),
            error: None,
        }]
    }

    fn matching(&self, query: &str, category: &str, now: u64) -> Vec<SearchResult> {
        let words: Vec<String> = query
            .to_lowercase()
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        RESULTS
            .iter()
            .filter(|(pid, title, ..)| {
                let p = self.plugins.iter().find(|p| p.id == *pid);
                p.is_some_and(|p| {
                    p.enabled && (category == "all" || p.categories.iter().any(|c| c == category))
                }) && words
                    .iter()
                    .all(|w| title.to_lowercase().contains(w.as_str()))
            })
            .map(|(pid, title, gb, seeds, leech, days)| {
                let p = self.plugins.iter().find(|p| p.id == *pid);
                let base = p.map_or("", |p| p.url.as_str());
                let slug = title.to_lowercase().replace([' ', '(', ')'], "");
                SearchResult {
                    title: (*title).into(),
                    size: Some((gb * GB) as u64),
                    seeders: Some(*seeds),
                    leechers: Some(*leech),
                    link: if *pid == "archiveorg" {
                        format!("{base}/download/{slug}/{slug}_archive.torrent")
                    } else {
                        format!("magnet:?xt=urn:btih:{:040x}&dn={slug}", slug.len() * 7919)
                    },
                    indexer: p.map_or(*pid, |p| p.name.as_str()).to_owned(),
                    pub_unix: Some(now.saturating_sub(days * 86400)),
                    info_url: Some(format!("{base}/details/{slug}")),
                    plugin: Some((*pid).into()),
                }
            })
            .collect()
    }

    pub fn start(&mut self, query: &str, category: &str) -> u64 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let hits: Vec<(Duration, SearchResult)> = self
            .matching(query, category, now)
            .into_iter()
            .enumerate()
            .map(|(i, r)| {
                // LinuxTracker answers first, the Internet Archive later.
                let base = if r.plugin.as_deref() == Some("linuxtracker") {
                    300
                } else {
                    1100
                };
                (Duration::from_millis(base + 120 * i as u64), r)
            })
            .collect();
        let done_at = hits
            .iter()
            .map(|(d, _)| *d)
            .max()
            .unwrap_or_default()
            .max(Duration::from_millis(700))
            + Duration::from_millis(200);
        self.jobs.push(Job {
            started: Instant::now(),
            hits,
            done_at,
            stopped: false,
        });
        self.jobs.len() as u64
    }

    pub fn poll(&self, job: u64, from: usize) -> anyhow::Result<PluginSearchPage> {
        let j = self
            .jobs
            .get((job as usize).wrapping_sub(1))
            .context("no such search")?;
        let t = j.started.elapsed();
        let shown: Vec<SearchResult> = j
            .hits
            .iter()
            .filter(|(at, _)| j.stopped || *at <= t)
            .map(|(_, r)| r.clone())
            .collect();
        let running = if j.stopped || t >= j.done_at {
            0
        } else if t >= Duration::from_millis(1000) {
            1
        } else {
            2
        };
        let errors = self
            .plugins
            .iter()
            .filter(|p| p.enabled && p.error.is_some())
            .map(|p| IndexerError {
                indexer: p.id.clone(),
                error: format!(
                    "the plugin doesn't load ({})",
                    p.error.clone().unwrap_or_default()
                ),
            })
            .collect();
        let from = from.min(shown.len());
        Ok(PluginSearchPage {
            next: shown.len(),
            hits: shown[from..].to_vec(),
            running,
            errors,
        })
    }

    pub fn stop(&mut self, job: u64) {
        if let Some(j) = self.jobs.get_mut((job as usize).wrapping_sub(1)) {
            let t = j.started.elapsed();
            j.hits.retain(|(at, _)| *at <= t);
            j.stopped = true;
        }
    }

    pub fn download(&self, plugin: &str, url: &str) -> anyhow::Result<String> {
        if !self.plugins.iter().any(|p| p.id == plugin) {
            bail!("The plugin \"{plugin}\" isn't installed any more");
        }
        let name = url
            .rsplit('/')
            .next()
            .filter(|n| n.ends_with(".torrent"))
            .unwrap_or("result.torrent");
        Ok(format!(
            "C:\\Users\\you\\AppData\\Roaming\\bolttorrent\\search\\downloads\\{name}"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_demo_streams_and_stops() {
        let mut d = DemoPlugins::new();
        let job = d.start("ubuntu", "all");
        let first = d.poll(job, 0).unwrap();
        assert!(first.running > 0 && first.hits.is_empty());
        d.stop(job);
        let after = d.poll(job, 0).unwrap();
        assert_eq!(after.running, 0);
        // The broken plugin is enabled, so it says so; the disabled one doesn't search.
        let job = d.start("night", "movies");
        std::thread::sleep(Duration::from_millis(50));
        d.stop(job);
        assert!(
            d.poll(job, 0)
                .unwrap()
                .hits
                .iter()
                .all(|h| h.indexer != "Public Domain Torrents")
        );
        assert_eq!(d.session.tabs[0].results.len(), 1);
        assert_eq!(d.update().len(), 1);
        assert!(d.update().is_empty());
        assert_eq!(d.install("C:\\x\\my_site.py").unwrap().name, "My site");
        assert!(d.install("C:\\x\\notes.txt").is_err());
    }
}
