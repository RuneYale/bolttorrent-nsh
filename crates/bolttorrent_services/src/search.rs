//! Search through Torznab indexers (Jackett, Prowlarr): every enabled one at once, each with its
//! own time limit, over the regular network. Kept in `indexers.json` in the data folder.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::bail;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::{feed, files};

const SEARCH_TIMEOUT: Duration = Duration::from_secs(20);

fn yes() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Indexer {
    pub name: String,
    /// The Torznab API address, e.g. http://127.0.0.1:9117/api/v2.0/indexers/all/results/torznab/api
    pub url: String,
    #[serde(default)]
    pub api_key: String,
    #[serde(default = "yes")]
    pub enabled: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Hit {
    pub title: String,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub seeders: Option<u32>,
    #[serde(default)]
    pub leechers: Option<u32>,
    /// A magnet or a .torrent address.
    pub link: String,
    /// The Torznab indexer's name, or the search plugin's name for its site.
    pub indexer: String,
    #[serde(default)]
    pub pub_unix: Option<u64>,
    /// The result's description page.
    #[serde(default)]
    pub info_url: Option<String>,
    /// The search plugin that found it (its file name); None for Torznab.
    #[serde(default)]
    pub plugin: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct IndexerError {
    pub indexer: String,
    pub error: String,
}

#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct Found {
    pub results: Vec<Hit>,
    pub errors: Vec<IndexerError>,
}

pub struct Indexers {
    file: PathBuf,
    list: Mutex<Vec<Indexer>>,
}

impl Indexers {
    pub fn load(data_dir: &Path) -> Self {
        let file = data_dir.join("indexers.json");
        let list = files::load(&file);
        Self {
            file,
            list: Mutex::new(list),
        }
    }

    pub fn list(&self) -> Vec<Indexer> {
        self.list.lock().clone()
    }

    pub fn set(&self, list: Vec<Indexer>) -> anyhow::Result<()> {
        let mut clean = Vec::with_capacity(list.len());
        for mut i in list {
            i.url = i.url.trim().to_owned();
            i.api_key = i.api_key.trim().to_owned();
            let lower = i.url.to_ascii_lowercase();
            if !(lower.starts_with("http://") || lower.starts_with("https://")) {
                bail!(
                    "Indexer \"{}\": use the http:// address of its Torznab feed",
                    i.name.trim()
                );
            }
            i.name = i.name.trim().to_owned();
            if i.name.is_empty() {
                i.name = i
                    .url
                    .split("://")
                    .nth(1)
                    .unwrap_or(&i.url)
                    .split('/')
                    .next()
                    .unwrap_or("")
                    .to_owned();
            }
            clean.push(i);
        }
        let mut cur = self.list.lock();
        files::save(&self.file, &clean)?;
        *cur = clean;
        Ok(())
    }
}

fn hit(item: feed::ParsedItem, indexer: &str) -> Hit {
    Hit {
        title: item.title,
        size: item.size,
        seeders: item.seeders,
        leechers: item.leechers,
        link: item.link,
        indexer: indexer.to_owned(),
        pub_unix: item.pub_unix,
        info_url: item.info_url,
        plugin: None,
    }
}

/// Asks every indexer given at once. Results come sorted by seeders, most first; an indexer
/// that fails or is too slow gives an entry in `errors` and the others still count.
pub async fn ask_all(
    http: &reqwest::Client,
    indexers: Vec<Indexer>,
    query: &str,
    category: Option<&str>,
    timeout: Duration,
) -> Found {
    let mut set = tokio::task::JoinSet::new();
    for ix in indexers {
        let http = http.clone();
        let query = query.trim().to_owned();
        let category = category
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_owned);
        set.spawn(async move {
            let mut params: Vec<(&str, &str)> = vec![("t", "search")];
            if !ix.api_key.is_empty() {
                params.push(("apikey", &ix.api_key));
            }
            if !query.is_empty() {
                params.push(("q", &query));
            }
            if let Some(c) = &category {
                params.push(("cat", c));
            }
            let res = tokio::time::timeout(
                timeout + Duration::from_secs(1),
                feed::fetch(&http, &ix.url, &params, timeout),
            )
            .await;
            let res = match res {
                Ok(r) => r,
                Err(_) => Err(anyhow::anyhow!("the indexer did not answer in time")),
            };
            (ix.name, res)
        });
    }
    let mut found = Found::default();
    while let Some(joined) = set.join_next().await {
        let Ok((name, res)) = joined else {
            continue;
        };
        match res {
            Ok(parsed) => found
                .results
                .extend(parsed.items.into_iter().map(|i| hit(i, &name))),
            Err(e) => {
                let error = format!("{e:#}");
                tracing::warn!("Search: {name}: {error}");
                found.errors.push(IndexerError {
                    indexer: name,
                    error,
                });
            }
        }
    }
    found.results.sort_by(|a, b| {
        b.seeders
            .cmp(&a.seeders)
            .then_with(|| b.pub_unix.cmp(&a.pub_unix))
    });
    found.errors.sort_by(|a, b| a.indexer.cmp(&b.indexer));
    found
}

impl crate::Services {
    pub fn indexers(&self) -> Vec<Indexer> {
        self.state.indexers.list()
    }

    pub fn set_indexers(&self, indexers: Vec<Indexer>) -> anyhow::Result<()> {
        self.state.indexers.set(indexers)
    }

    pub async fn search(&self, query: &str, category: Option<&str>) -> anyhow::Result<Found> {
        let on: Vec<Indexer> = self
            .state
            .indexers
            .list()
            .into_iter()
            .filter(|i| i.enabled)
            .collect();
        if on.is_empty() {
            anyhow::bail!(
                "No search indexers are switched on. Add a Jackett or Prowlarr indexer in Settings"
            );
        }
        let found = ask_all(&self.state.http, on, query, category, SEARCH_TIMEOUT).await;
        tracing::info!(
            "Search: {} results, {} indexer errors",
            found.results.len(),
            found.errors.len()
        );
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testserver::{Reply, serve};

    const ANSWER: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
<item><title>Few seeds</title><guid>https://a/1</guid><link>http://127.0.0.1/dl/1</link>
<size>100</size><pubDate>Mon, 07 Dec 2026 10:00:00 GMT</pubDate>
<torznab:attr name="seeders" value="2"/><torznab:attr name="peers" value="3"/></item>
<item><title>Many seeds</title><link>http://127.0.0.1/dl/2</link>
<torznab:attr name="magneturl" value="magnet:?xt=urn:btih:ee"/>
<torznab:attr name="seeders" value="50"/></item>
</channel></rss>"#;

    #[tokio::test]
    async fn merges_indexers_and_reports_each_failure() {
        let ok = serve(|path| {
            assert!(
                path.contains("t=search")
                    && path.contains("q=ubuntu+iso")
                    && path.contains("apikey=k1")
                    && path.contains("cat=2000"),
                "{path}"
            );
            Reply::ok(ANSWER)
        })
        .await;
        let bad_key =
            serve(|_| Reply::ok(r#"<error code="100" description="Invalid API Key"/>"#)).await;
        let down = serve(|_| Reply::status(500)).await;
        let slow = serve(|_| Reply::slow(Duration::from_secs(5))).await;
        let ix = |name: &str, base: &str| Indexer {
            name: name.to_owned(),
            url: format!("{base}/api"),
            api_key: "k1".to_owned(),
            enabled: true,
        };
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let found = ask_all(
            &http,
            vec![
                ix("ok", &ok),
                ix("bad", &bad_key),
                ix("down", &down),
                ix("slow", &slow),
            ],
            " ubuntu iso ",
            Some("2000"),
            Duration::from_secs(1),
        )
        .await;
        assert_eq!(
            found
                .results
                .iter()
                .map(|h| h.title.as_str())
                .collect::<Vec<_>>(),
            ["Many seeds", "Few seeds"]
        );
        let many = &found.results[0];
        assert_eq!(
            (many.link.as_str(), many.indexer.as_str()),
            ("magnet:?xt=urn:btih:ee", "ok")
        );
        let few = &found.results[1];
        assert_eq!(
            (few.size, few.leechers, few.pub_unix),
            (Some(100), Some(1), Some(1_796_637_600))
        );
        assert_eq!(few.info_url.as_deref(), Some("https://a/1"));
        let errors: Vec<(&str, &str)> = found
            .errors
            .iter()
            .map(|e| (e.indexer.as_str(), e.error.as_str()))
            .collect();
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(errors[0].0 == "bad" && errors[0].1.contains("Invalid API Key"));
        assert!(errors[1].0 == "down" && errors[1].1.contains("500"));
        assert!(errors[2].0 == "slow");
        assert!(
            found.errors.iter().all(|e| !e.error.contains("k1")),
            "no API key in errors"
        );
    }

    #[test]
    fn indexers_are_checked_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let ix = Indexers::load(dir.path());
        assert!(
            ix.set(vec![Indexer {
                name: "x".into(),
                url: "localhost:9117".into(),
                api_key: String::new(),
                enabled: true
            }])
            .is_err()
        );
        ix.set(vec![Indexer {
            name: " ".into(),
            url: " http://127.0.0.1:9696/1/api ".into(),
            api_key: " key ".into(),
            enabled: false,
        }])
        .unwrap();
        let again = Indexers::load(dir.path()).list();
        assert_eq!(again[0].name, "127.0.0.1:9696");
        assert_eq!(again[0].api_key, "key");
        assert!(!again[0].enabled);
    }
}
