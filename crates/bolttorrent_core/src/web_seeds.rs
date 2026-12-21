//! HTTP sources of an Intake torrent, as edited in the window: BEP 19 web seeds (the
//! .torrent's `url-list`, a magnet's `ws=`) and BEP 17 HTTP seeds (`httpseeds`) in one list.

use anyhow::bail;
use serde::{Deserialize, Serialize};

/// One HTTP source of a torrent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpSource {
    pub url: String,
    /// A BEP 17 HTTP seed (asked for whole pieces by number), not a BEP 19 web seed.
    #[serde(default)]
    pub bep17: bool,
}

impl HttpSource {
    pub fn web(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            bep17: false,
        }
    }
}

/// Both lists as one, web seeds first.
pub fn join(web_seeds: &[String], http_seeds: &[String]) -> Vec<HttpSource> {
    web_seeds
        .iter()
        .map(|u| HttpSource::web(u.clone()))
        .chain(http_seeds.iter().map(|u| HttpSource {
            url: u.clone(),
            bep17: true,
        }))
        .collect()
}

/// The list as saved, split back into web seeds and HTTP seeds, each cleaned as by
/// `clean_list` (the same address may be both kinds: they are asked differently).
pub fn clean_sources(list: Vec<HttpSource>) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    let (http, web): (Vec<_>, Vec<_>) = list.into_iter().partition(|s| s.bep17);
    Ok((
        clean_list(web.into_iter().map(|s| s.url).collect())?,
        clean_list(http.into_iter().map(|s| s.url).collect())?,
    ))
}

/// The list as saved: each URL trimmed, http or https with a host, each once, in the order
/// given. Editing one address keeps the others (qBittorrent 5.3 lost them).
pub fn clean_list(urls: Vec<String>) -> anyhow::Result<Vec<String>> {
    let mut out: Vec<String> = Vec::with_capacity(urls.len());
    for raw in urls {
        let u = raw.trim();
        if u.is_empty() {
            continue;
        }
        let ok = url::Url::parse(u)
            .is_ok_and(|p| matches!(p.scheme(), "http" | "https") && p.has_host());
        if !ok {
            bail!("\"{u}\" is not a web seed address. Use an http:// or https:// URL");
        }
        if !out.iter().any(|x| x == u) {
            out.push(u.to_owned());
        }
    }
    Ok(out)
}

/// `list` with the URL at `index` replaced by `url` (or removed when `url` is empty); the
/// other addresses stay where they were.
pub fn edit(list: &[String], index: usize, url: &str) -> Vec<String> {
    let mut out = list.to_vec();
    if index < out.len() {
        if url.trim().is_empty() {
            out.remove(index);
        } else {
            out[index] = url.trim().to_owned();
        }
    }
    out
}

/// `edit` for the joined list: the source at `index` gets `url` and keeps its kind (an empty
/// `url` removes it); the others stay where they were.
pub fn edit_source(list: &[HttpSource], index: usize, url: &str) -> Vec<HttpSource> {
    let mut out = list.to_vec();
    if index < out.len() {
        if url.trim().is_empty() {
            out.remove(index);
        } else {
            out[index].url = url.trim().to_owned();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_is_cleaned_and_kept_in_order() {
        let got = clean_list(vec![
            " https://a.example/files/ ".into(),
            String::new(),
            "http://b.example/x".into(),
            "https://a.example/files/".into(),
        ])
        .unwrap();
        assert_eq!(got, vec!["https://a.example/files/", "http://b.example/x"]);
        assert!(clean_list(vec!["ftp://c.example/".into()]).is_err());
        assert!(clean_list(vec!["not a url".into()]).is_err());
    }

    #[test]
    fn editing_one_keeps_the_others() {
        let list = vec![
            "http://a/".to_owned(),
            "http://b/".into(),
            "http://c/".into(),
        ];
        assert_eq!(
            edit(&list, 1, "http://bb/"),
            vec!["http://a/", "http://bb/", "http://c/"]
        );
        assert_eq!(edit(&list, 0, " "), vec!["http://b/", "http://c/"]);
        assert_eq!(edit(&list, 9, "http://x/"), list);
    }

    #[test]
    fn both_kinds_make_one_list_and_split_back() {
        let web = vec!["http://a/".to_owned()];
        let http = vec!["http://h/seed.php".to_owned()];
        let list = join(&web, &http);
        assert_eq!(list.len(), 2);
        assert!(!list[0].bep17 && list[1].bep17);
        let mut edited = list.clone();
        edited[1].url = " http://h2/seed.php ".into();
        edited.push(HttpSource::web("http://b/"));
        assert_eq!(
            clean_sources(edited).unwrap(),
            (
                vec!["http://a/".to_owned(), "http://b/".into()],
                vec!["http://h2/seed.php".to_owned()]
            )
        );
        assert!(clean_sources(vec![HttpSource::web("ftp://x/")]).is_err());
        // Editing keeps the kind; an empty address removes the source.
        let e = edit_source(&list, 1, "http://h3/s");
        assert!(e[1].bep17 && e[1].url == "http://h3/s");
        assert_eq!(edit_source(&list, 0, ""), vec![list[1].clone()]);
    }
}
