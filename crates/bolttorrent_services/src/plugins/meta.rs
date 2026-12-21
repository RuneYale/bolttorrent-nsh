//! What BoltTorrent reads from plugins and about them: the `#VERSION:` header, a result line, the
//! official index's `versions.txt`, versions compared loosely (qBittorrent 5.3), and the
//! search categories with their Torznab equivalents.

use std::cmp::Ordering;

/// qBittorrent's search categories, in its order.
pub const CATEGORIES: [&str; 9] = [
    "all", "anime", "books", "games", "movies", "music", "pictures", "software", "tv",
];

/// Names a plugin can't take: the runner's own modules sit next to the plugins.
const RESERVED: [&str; 6] = [
    "helpers",
    "novaprinter",
    "sbnova",
    "socks",
    "nova2",
    "nova2dl",
];

/// A category name as the plugins know it, or None for anything else.
pub fn category(name: &str) -> Option<&'static str> {
    let n = name.trim().to_ascii_lowercase();
    CATEGORIES.iter().copied().find(|c| *c == n)
}

/// The Torznab categories that match one of the plugins' (newznab's top levels); None asks
/// for everything.
pub fn torznab_category(cat: &str) -> Option<&'static str> {
    match category(cat)? {
        "anime" => Some("5070"),
        "books" => Some("7000"),
        "games" => Some("1000,4050"),
        "movies" => Some("2000"),
        "music" => Some("3000"),
        "software" => Some("4000"),
        "tv" => Some("5000"),
        // "all", and pictures (Torznab has no such category).
        _ => None,
    }
}

/// Whether a plugin may be called `id`: a Python module name the runner doesn't use.
pub fn valid_id(id: &str) -> bool {
    let mut chars = id.chars();
    let first_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    first_ok
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !RESERVED.contains(&id.to_ascii_lowercase().as_str())
}

/// The version in a plugin's header, `#VERSION: 1.23` (spaces and case as they come).
pub fn header_version(source: &str) -> Option<String> {
    source.lines().take(30).find_map(|line| {
        let rest = line.trim().strip_prefix('#')?.trim_start();
        let (key, value) = rest.split_once(':')?;
        if !key.trim().eq_ignore_ascii_case("version") {
            return None;
        }
        let v = value.trim();
        (!v.is_empty()).then(|| v.to_owned())
    })
}

/// Compares versions part by part ("1.2" < "1.10" = "1.10.0"); a part's leading digits count
/// and the rest is ignored, so "2.01b" reads as 2.1.
pub fn cmp_versions(a: &str, b: &str) -> Ordering {
    fn parts(v: &str) -> Vec<u64> {
        let mut out: Vec<u64> = v
            .trim()
            .trim_start_matches(['v', 'V'])
            .split('.')
            .map(|p| {
                let digits: String = p.trim().chars().take_while(char::is_ascii_digit).collect();
                digits.parse().unwrap_or(0)
            })
            .collect();
        while out.last() == Some(&0) {
            out.pop();
        }
        out
    }
    parts(a).cmp(&parts(b))
}

/// `versions.txt` of the official plugins: `name: version` per line.
pub fn parse_versions(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| {
            let l = l.trim();
            if l.is_empty() || l.starts_with('#') {
                return None;
            }
            let (name, version) = l.split_once(':')?;
            let (name, version) = (name.trim(), version.trim());
            (valid_id(name) && !version.is_empty()).then(|| (name.to_owned(), version.to_owned()))
        })
        .collect()
}

/// One result as a plugin printed it.
#[derive(Clone, Debug, PartialEq)]
pub struct ResultLine {
    pub link: String,
    pub name: String,
    pub size: Option<u64>,
    pub seeds: Option<u32>,
    pub leech: Option<u32>,
    pub engine_url: String,
    pub desc_link: Option<String>,
    pub pub_unix: Option<u64>,
}

/// `%XX` sequences decoded; the text as it is when they don't make UTF-8.
pub fn percent_decode(s: &str) -> String {
    if !s.contains('%') {
        return s.to_owned();
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push(h * 16 + l);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_owned())
}

fn hex(c: u8) -> Option<u8> {
    (c as char).to_digit(16).map(|d| d as u8)
}

fn number(s: &str) -> Option<f64> {
    let v: f64 = s.trim().parse().ok()?;
    (v.is_finite() && v >= 0.).then_some(v)
}

/// A line of `link|name|size|seeds|leech|engine_url|desc_link[|pub_date]`. A name with a bare
/// "|" (an old plugin printing by hand) keeps it: the fields are counted from both ends.
pub fn parse_line(line: &str) -> Option<ResultLine> {
    let line = line.trim_end_matches(['\r', '\n']);
    let parts: Vec<&str> = line.split('|').collect();
    if parts.len() < 7 {
        return None;
    }
    // Eight fields since pub_date came; seven before it.
    let with_date = parts.len() >= 8
        && (parts[parts.len() - 1].trim() == "-1"
            || parts[parts.len() - 1].trim().parse::<f64>().is_ok());
    let tail = if with_date { 6 } else { 5 };
    let n = parts.len();
    let link = parts[0].trim().replace("%7C", "|");
    if link.is_empty() {
        return None;
    }
    let name = percent_decode(&parts[1..n - tail].join("|"))
        .trim()
        .to_owned();
    let t = &parts[n - tail..];
    let desc = t[4].trim().replace("%7C", "|");
    Some(ResultLine {
        link,
        name,
        size: number(t[0]).map(|v| v as u64),
        seeds: number(t[1]).map(|v| v.min(u32::MAX as f64) as u32),
        leech: number(t[2]).map(|v| v.min(u32::MAX as f64) as u32),
        engine_url: t[3].trim().replace("%7C", "|"),
        desc_link: (!desc.is_empty() && desc != "-1").then_some(desc),
        pub_unix: if with_date {
            number(t[5]).map(|v| v as u64).filter(|v| *v > 0)
        } else {
            None
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_result_lines() {
        let l = parse_line("magnet:?xt=urn:btih:5F5E|ubuntu-20.04.6-desktop-amd64.iso|4351463424|15|2|https://torrents.example.org|https://torrents.example.org/description.php?id=72774917|1696870394").unwrap();
        assert_eq!(l.name, "ubuntu-20.04.6-desktop-amd64.iso");
        assert_eq!(
            (l.size, l.seeds, l.leech, l.pub_unix),
            (Some(4351463424), Some(15), Some(2), Some(1696870394))
        );
        assert_eq!(
            l.desc_link.as_deref(),
            Some("https://torrents.example.org/description.php?id=72774917")
        );
        // 5.3 percent-encodes the name.
        let l = parse_line("magnet:?xt=urn:btih:02|Tears%20of%20Steel%20%282012%29%20%7C%201080p|571346576|24|0|https://e|https://e/1|1350291937").unwrap();
        assert_eq!(l.name, "Tears of Steel (2012) | 1080p");
        // Unknown numbers, no description page.
        let l = parse_line("http://e/t.torrent|A|-1|-1|-1|https://e|-1|-1").unwrap();
        assert_eq!(
            (l.size, l.seeds, l.leech, l.pub_unix),
            (None, None, None, None)
        );
        assert_eq!(l.desc_link, None);
        // An old plugin: no date, a bare "|" in the name.
        let l = parse_line("magnet:?x|Left | right|10|1|2|https://e|https://e/d").unwrap();
        assert_eq!(
            (l.name.as_str(), l.size, l.pub_unix),
            ("Left | right", Some(10), None)
        );
        // Seeds as a float string, a "%" that isn't an escape.
        let l = parse_line("m|100% done|5|3.0|0|u|d|1.7e9").unwrap();
        assert_eq!((l.name.as_str(), l.seeds), ("100% done", Some(3)));
        assert_eq!(l.pub_unix, Some(1_700_000_000));
        assert!(parse_line("not a result").is_none());
        assert!(parse_line("|name|1|1|1|u|d|1").is_none());
    }

    #[test]
    fn versions_compare_loosely() {
        assert_eq!(cmp_versions("1.2", "1.10"), Ordering::Less);
        assert_eq!(cmp_versions("1.10", "1.10.0"), Ordering::Equal);
        assert_eq!(cmp_versions("2", "1.99"), Ordering::Greater);
        assert_eq!(cmp_versions("v1.3", "1.2.9"), Ordering::Greater);
        assert_eq!(cmp_versions("2.01b", "2.1"), Ordering::Equal);
        assert_eq!(cmp_versions("", "0.1"), Ordering::Less);
    }

    #[test]
    fn reads_headers_and_the_index() {
        let src = "#VERSION: 2.14\n# AUTHORS: someone\nclass x: pass\n";
        assert_eq!(header_version(src).as_deref(), Some("2.14"));
        assert_eq!(
            header_version("# coding: utf-8\n# version : 1.0.3\n").as_deref(),
            Some("1.0.3")
        );
        assert_eq!(header_version("class x: pass\n"), None);
        let v =
            parse_versions("eztv: 1.17\nlimetorrents: 4.11\n\n# x\nbad name: 1\njackett: 4.3\n");
        assert_eq!(
            v,
            [
                ("eztv".to_owned(), "1.17".to_owned()),
                ("limetorrents".to_owned(), "4.11".to_owned()),
                ("jackett".to_owned(), "4.3".to_owned())
            ]
        );
    }

    #[test]
    fn names_and_categories() {
        assert!(valid_id("archive") && valid_id("my_site2") && valid_id("_x"));
        assert!(!valid_id("2fast") && !valid_id("bad-name") && !valid_id(""));
        assert!(!valid_id("helpers") && !valid_id("NovaPrinter"));
        assert_eq!(category(" Movies "), Some("movies"));
        assert_eq!(category("porn"), None);
        assert_eq!(torznab_category("all"), None);
        assert_eq!(torznab_category("movies"), Some("2000"));
        assert_eq!(torznab_category("tv"), Some("5000"));
        assert_eq!(torznab_category("games"), Some("1000,4050"));
        assert_eq!(torznab_category("pictures"), None);
        assert_eq!(torznab_category("nonsense"), None);
    }
}
