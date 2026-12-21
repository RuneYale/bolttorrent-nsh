//! RSS download rules in qBittorrent's JSON format (`download_rules.json`, "Export rules…" /
//! "Import rules…" of its RSS downloader): an object of rule name → rule. qBittorrent 5.x writes
//! the add options both in `torrentParams` and in the older keys (`savePath`,
//! `assignedCategory`, `addPaused`, `torrentContentLayout`), and reads `torrentParams` first.
//! Feeds are named by their address there and by their id here.

use anyhow::{Context, bail};
use bolttorrent_core::ContentLayout;
use serde_json::{Map, Value, json};

use crate::{
    files,
    rss::{NO_FEEDS, RULE_SYNTAX, Rule, validate_rule},
    rss_match,
};

fn layout_name(l: ContentLayout) -> &'static str {
    match l {
        ContentLayout::Original => "Original",
        ContentLayout::Subfolder => "Subfolder",
        ContentLayout::NoSubfolder => "NoSubfolder",
    }
}

fn layout_of(s: &str) -> Option<ContentLayout> {
    match s {
        "Original" => Some(ContentLayout::Original),
        "Subfolder" => Some(ContentLayout::Subfolder),
        "NoSubfolder" => Some(ContentLayout::NoSubfolder),
        _ => None,
    }
}

/// RFC 2822 as Qt writes it ("Thu, 11 Dec 2026 10:00:00 +0000"), "" for none.
fn date_text(unix: Option<u64>) -> String {
    unix.and_then(|u| chrono::DateTime::from_timestamp(i64::try_from(u).ok()?, 0))
        .map(|d| d.to_rfc2822())
        .unwrap_or_default()
}

/// A rule's boxes as qBittorrent reads them: one regular expression each, or wildcards.
/// BoltTorrent's `/regex/` in one box makes both boxes expressions; plain words in the other then
/// become an expression that means the same.
fn boxes_for_qb(r: &Rule) -> (bool, String, String) {
    if r.use_regex {
        return (true, r.must_contain.clone(), r.must_not_contain.clone());
    }
    let (c, n) = (r.must_contain.trim(), r.must_not_contain.trim());
    if !rss_match::is_slashed(c) && !rss_match::is_slashed(n) {
        return (false, c.to_owned(), n.to_owned());
    }
    let as_regex = |t: &str| -> String {
        if t.is_empty() {
            return String::new();
        }
        if rss_match::is_slashed(t) {
            return t[1..t.len() - 1].to_owned();
        }
        lookaheads(t)
    };
    (true, as_regex(c), as_regex(n))
}

const AHEAD: &str = "(?=.*";

/// Alternatives of words that must all be there, as one expression: lookaheads, which
/// qBittorrent's PCRE knows and the expressions here do not.
fn lookaheads(words: &str) -> String {
    rss_match::split_alternatives(words)
        .into_iter()
        .map(|alt| {
            alt.split_whitespace()
                .map(|w| format!("{AHEAD}{})", rss_match::wildcard_to_regex(w)))
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("|")
}

/// The words behind an expression of `lookaheads`, so that a rule of ours comes back as it was;
/// None for any other expression.
fn words_of(expr: &str) -> Option<String> {
    let mut alts: Vec<String> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut rest = expr;
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix('|') {
            alts.push(std::mem::take(&mut words).join(" "));
            rest = r;
            continue;
        }
        let r = rest.strip_prefix(AHEAD)?;
        // up to the bracket that closes it: not an escaped one, nor one inside a set
        let (mut in_set, mut escaped) = (false, false);
        let end = r.char_indices().find_map(|(at, c)| {
            if std::mem::take(&mut escaped) {
                return None;
            }
            match c {
                '\\' => escaped = true,
                '[' => in_set = true,
                ']' => in_set = false,
                ')' if !in_set => return Some(at),
                _ => {}
            }
            None
        })?;
        words.push(wildcard_of(&r[..end]));
        rest = &r[end + 1..];
    }
    alts.push(words.join(" "));
    let text = alts.join("|");
    (expr.starts_with(AHEAD) && lookaheads(&text) == expr).then_some(text)
}

/// `rss_match::wildcard_to_regex` backwards, as far as it goes: `words_of` checks the result.
fn wildcard_of(expr: &str) -> String {
    let mut out = String::new();
    let mut chars = expr.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '.' if chars.next_if_eq(&'*').is_some() => out.push('*'),
            '.' => out.push('?'),
            '\\' => out.extend(chars.next()),
            '[' if chars.next_if_eq(&'^').is_some() => out.push_str("[!"),
            c => out.push(c),
        }
    }
    out
}

/// The rules as qBittorrent's `download_rules.json`. `feeds`: (id, address) of every feed; a
/// rule for every feed lists them all, as qBittorrent has no "every feed".
pub fn export(rules: &[Rule], feeds: &[(String, String)]) -> anyhow::Result<String> {
    let mut out = Map::new();
    for (priority, r) in rules.iter().enumerate() {
        let urls: Vec<String> = if r.feeds.is_empty() {
            feeds.iter().map(|(_, u)| u.clone()).collect()
        } else {
            r.feeds
                .iter()
                .filter_map(|f| {
                    feeds
                        .iter()
                        .find(|(id, _)| id == f)
                        .map(|(_, u)| u.clone())
                        .or_else(|| f.contains("://").then(|| f.clone()))
                })
                .collect()
        };
        let (use_regex, must, not) = boxes_for_qb(r);
        let save_path = r.folder.clone().unwrap_or_default();
        let category = r.category.clone().unwrap_or_default();
        let mut params = json!({
            "category": category,
            "tags": r.tags,
            "save_path": save_path,
            "download_path": "",
            "operating_mode": "AutoManaged",
            "skip_checking": false,
            "upload_limit": -1,
            "download_limit": -1,
            "seeding_time_limit": -2,
            "inactive_seeding_time_limit": -2,
            "share_limit_action": "Default",
            "ratio_limit": -2,
            "ssl_certificate": "",
            "ssl_private_key": "",
            "ssl_dh_params": "",
        });
        if r.paused {
            params["stopped"] = json!(true);
        }
        if let Some(l) = r.content_layout {
            params["content_layout"] = json!(layout_name(l));
        }
        if r.folder.is_some() {
            params["use_auto_tmm"] = json!(false);
        }
        let mut name = r.name.trim().to_owned();
        if name.is_empty() {
            name = format!("Rule {}", priority + 1);
        }
        while out.contains_key(&name) {
            name.push_str(" (2)");
        }
        out.insert(
            name,
            json!({
                "enabled": r.enabled,
                "priority": priority,
                "useRegex": use_regex,
                "mustContain": must,
                "mustNotContain": not,
                "episodeFilter": r.episode_filter,
                "affectedFeeds": urls,
                "lastMatch": date_text(r.last_match),
                "ignoreDays": r.ignore_days,
                "smartFilter": r.smart_filter,
                "previouslyMatchedEpisodes": r.previously_matched,
                "addPaused": if r.paused { json!(true) } else { Value::Null },
                "torrentContentLayout": r.content_layout.map_or(Value::Null, |l| json!(layout_name(l))),
                "savePath": save_path,
                "assignedCategory": category,
                "torrentParams": params,
            }),
        );
    }
    Ok(serde_json::to_string_pretty(&Value::Object(out))? + "\n")
}

fn text(o: &Map<String, Value>, key: &str) -> String {
    o.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn strings(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// Rules from qBittorrent's JSON, in its priority order, with new ids; feeds known here by
/// their address get their ids, others keep the address until such a feed is added. A rule
/// without feeds takes nothing, as there. One whose expression cannot be read here comes
/// switched off.
pub fn import(json_text: &str, feeds: &[(String, String)]) -> anyhow::Result<Vec<Rule>> {
    let v: Value = serde_json::from_str(json_text.trim_start_matches('\u{feff}'))
        .context("This is not a qBittorrent rules file: it is not JSON")?;
    let Value::Object(map) = v else {
        bail!("This is not a qBittorrent rules file: it is not a JSON object of rules");
    };
    let mut out: Vec<(i64, Rule)> = Vec::new();
    for (name, rv) in map {
        let Value::Object(o) = rv else {
            bail!("This is not a qBittorrent rules file: \"{name}\" is not a rule");
        };
        let urls = strings(o.get("affectedFeeds"));
        let mut feed_ids: Vec<String> = urls
            .iter()
            .map(|u| {
                feeds
                    .iter()
                    .find(|(_, url)| url == u)
                    .map_or_else(|| u.clone(), |(id, _)| id.clone())
            })
            .collect();
        if feed_ids.is_empty() {
            feed_ids.push(NO_FEEDS.to_owned());
        }
        let mut use_regex = o.get("useRegex").and_then(Value::as_bool).unwrap_or(false);
        let (mut must, mut not) = (text(&o, "mustContain"), text(&o, "mustNotContain"));
        if use_regex {
            // a rule of ours with an expression in one box and words in the other
            let (m, n) = (words_of(&must), words_of(&not));
            if m.is_some() || n.is_some() {
                let slashed = |t: String| if t.is_empty() { t } else { format!("/{t}/") };
                must = m.unwrap_or_else(|| slashed(must));
                not = n.unwrap_or_else(|| slashed(not));
                use_regex = false;
            }
        }
        let last_match = o
            .get("lastMatch")
            .and_then(Value::as_str)
            .and_then(|s| chrono::DateTime::parse_from_rfc2822(s.trim()).ok())
            .and_then(|d| u64::try_from(d.timestamp()).ok());
        let (category, save_path, tags, paused, layout) = match o.get("torrentParams") {
            Some(Value::Object(p)) => (
                text(p, "category"),
                text(p, "save_path"),
                strings(p.get("tags")),
                p.get("stopped").and_then(Value::as_bool).unwrap_or(false),
                p.get("content_layout")
                    .and_then(Value::as_str)
                    .and_then(layout_of),
            ),
            _ => (
                text(&o, "assignedCategory"),
                text(&o, "savePath"),
                Vec::new(),
                o.get("addPaused").and_then(Value::as_bool).unwrap_or(false),
                match o.get("torrentContentLayout") {
                    Some(Value::String(s)) => layout_of(s),
                    _ => match o.get("createSubfolder").and_then(Value::as_bool) {
                        Some(true) => Some(ContentLayout::Original),
                        Some(false) => Some(ContentLayout::NoSubfolder),
                        None => None,
                    },
                },
            ),
        };
        let mut rule = Rule {
            id: files::new_id(&name),
            name: name.clone(),
            enabled: o.get("enabled").and_then(Value::as_bool).unwrap_or(true),
            feeds: feed_ids,
            must_contain: must,
            must_not_contain: not,
            category: Some(category).filter(|c| !c.is_empty()),
            folder: Some(save_path).filter(|c| !c.is_empty()),
            paused,
            use_regex,
            episode_filter: text(&o, "episodeFilter"),
            smart_filter: o
                .get("smartFilter")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            previously_matched: strings(o.get("previouslyMatchedEpisodes")),
            ignore_days: o
                .get("ignoreDays")
                .and_then(Value::as_u64)
                .map_or(0, |d| u32::try_from(d).unwrap_or(u32::MAX)),
            last_match,
            tags,
            content_layout: layout,
            syntax: RULE_SYNTAX,
            take_state: true,
        };
        if rule.enabled && let Err(e) = validate_rule(&rule) {
            tracing::warn!("RSS: the rule \"{name}\" is imported switched off: {e:#}");
            rule.enabled = false;
        }
        let priority = o.get("priority").and_then(Value::as_i64).unwrap_or(0);
        out.push((priority, rule));
    }
    // qBittorrent sorts by priority; equal ones keep the file's order
    out.sort_by_key(|(p, _)| *p);
    Ok(out.into_iter().map(|(_, r)| r).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A rules file as qBittorrent 5.1 writes it (written by hand from its source:
    /// `AutoDownloadRule::toJsonObject` and `serializeAddTorrentParams`), plus one rule in the
    /// older form of 4.x without `torrentParams`.
    const QB_FILE: &str = r#"{
    "TV: The Show": {
        "addPaused": null,
        "affectedFeeds": [
            "https://tracker.example/rss/tv",
            "https://other.example/feed.xml"
        ],
        "assignedCategory": "TV",
        "enabled": true,
        "episodeFilter": "2x1-;",
        "ignoreDays": 2,
        "lastMatch": "Thu, 10 Dec 2026 21:15:00 +0000",
        "mustContain": "the show 1080p",
        "mustNotContain": "x265|hevc",
        "previouslyMatchedEpisodes": [
            "2x1",
            "2x2"
        ],
        "priority": 1,
        "savePath": "D:/TV/The Show",
        "smartFilter": true,
        "torrentContentLayout": "Subfolder",
        "torrentParams": {
            "category": "TV",
            "content_layout": "Subfolder",
            "download_limit": -1,
            "download_path": "",
            "inactive_seeding_time_limit": -2,
            "operating_mode": "AutoManaged",
            "ratio_limit": -2,
            "save_path": "D:/TV/The Show",
            "seeding_time_limit": -2,
            "share_limit_action": "Default",
            "skip_checking": false,
            "ssl_certificate": "",
            "ssl_dh_params": "",
            "ssl_private_key": "",
            "tags": [
                "show",
                "hd"
            ],
            "upload_limit": -1,
            "use_auto_tmm": false
        },
        "useRegex": false
    },
    "Distros": {
        "addPaused": true,
        "affectedFeeds": "https://distrowatch.example/torrents.xml",
        "assignedCategory": "",
        "enabled": false,
        "episodeFilter": "",
        "ignoreDays": 0,
        "lastMatch": "",
        "mustContain": "^(fedora|debian).*\\.iso",
        "mustNotContain": "",
        "priority": 0,
        "savePath": "",
        "smartFilter": false,
        "useRegex": true
    }
}"#;

    fn feeds() -> Vec<(String, String)> {
        vec![
            ("f1".into(), "https://tracker.example/rss/tv".into()),
            (
                "f2".into(),
                "https://distrowatch.example/torrents.xml".into(),
            ),
        ]
    }

    #[test]
    fn reads_a_qbittorrent_rules_file() {
        let rules = import(QB_FILE, &feeds()).unwrap();
        assert_eq!(rules.len(), 2);
        // priority 0 first
        let d = &rules[0];
        assert_eq!(d.name, "Distros");
        assert!(
            !d.enabled && d.use_regex && d.paused,
            "older keys: addPaused"
        );
        assert_eq!(d.feeds, ["f2"], "a single address instead of a list");
        assert_eq!(d.must_contain, r"^(fedora|debian).*\.iso");
        assert_eq!(d.last_match, None);

        let s = &rules[1];
        assert_eq!(s.name, "TV: The Show");
        assert_eq!(
            s.feeds,
            ["f1", "https://other.example/feed.xml"],
            "an unknown feed keeps its address"
        );
        assert_eq!(
            (s.must_contain.as_str(), s.must_not_contain.as_str()),
            ("the show 1080p", "x265|hevc")
        );
        assert_eq!(s.episode_filter, "2x1-;");
        assert!(s.smart_filter && !s.use_regex && !s.paused);
        assert_eq!(s.previously_matched, ["2x1", "2x2"]);
        assert_eq!(s.ignore_days, 2);
        assert_eq!(s.last_match, Some(1_796_937_300));
        assert_eq!(s.category.as_deref(), Some("TV"));
        assert_eq!(s.folder.as_deref(), Some("D:/TV/The Show"));
        assert_eq!(s.tags, ["show", "hd"]);
        assert_eq!(s.content_layout, Some(ContentLayout::Subfolder));
        assert!(s.take_state, "the imported episodes replace the rule's own");
        // and it works as a rule here
        let m = rss_match::Expr::new(&s.must_contain, s.use_regex, "x").unwrap();
        assert!(m.any("The.Show.S02E03.1080p.WEB"));
    }

    #[test]
    fn round_trip_keeps_every_field() {
        let rules = import(QB_FILE, &feeds()).unwrap();
        let text = export(&rules, &feeds()).unwrap();
        let back = import(&text, &feeds()).unwrap();
        let strip = |mut r: Rule| {
            r.id.clear();
            r
        };
        assert_eq!(
            back.into_iter().map(strip).collect::<Vec<_>>(),
            rules.into_iter().map(strip).collect::<Vec<_>>()
        );

        // what qBittorrent reads: the same keys and values as its own file
        let ours: Value = serde_json::from_str(&text).unwrap();
        let theirs: Value = serde_json::from_str(QB_FILE).unwrap();
        let (o, t) = (&ours["TV: The Show"], &theirs["TV: The Show"]);
        for key in [
            "enabled",
            "useRegex",
            "mustContain",
            "mustNotContain",
            "episodeFilter",
            "affectedFeeds",
            "ignoreDays",
            "smartFilter",
            "previouslyMatchedEpisodes",
            "savePath",
            "assignedCategory",
            "torrentContentLayout",
            "addPaused",
        ] {
            assert_eq!(o[key], t[key], "{key}");
        }
        assert_eq!(o["torrentParams"], t["torrentParams"]);
        assert_eq!(
            chrono::DateTime::parse_from_rfc2822(o["lastMatch"].as_str().unwrap()).unwrap(),
            chrono::DateTime::parse_from_rfc2822(t["lastMatch"].as_str().unwrap()).unwrap()
        );
        assert_eq!(ours["Distros"]["torrentParams"]["stopped"], json!(true));
    }

    #[test]
    fn bolttorrent_rules_go_out_as_qbittorrent_reads_them() {
        let every_feed = Rule {
            name: "Old style".into(),
            enabled: true,
            must_contain: r"/show\.s01/".into(),
            must_not_contain: "720p|cam".into(),
            ..Default::default()
        };
        let text = export(&[every_feed], &feeds()).unwrap();
        let v: Value = serde_json::from_str(&text).unwrap();
        let r = &v["Old style"];
        assert_eq!(r["useRegex"], json!(true));
        assert_eq!(r["mustContain"], json!(r"show\.s01"));
        assert_eq!(r["mustNotContain"], json!("(?=.*720p)|(?=.*cam)"));
        assert_eq!(
            r["affectedFeeds"],
            json!([
                "https://tracker.example/rss/tv",
                "https://distrowatch.example/torrents.xml"
            ]),
            "every feed is spelled out"
        );
        assert_eq!(r["lastMatch"], json!(""));
        assert_eq!(r["addPaused"], Value::Null);
    }

    #[test]
    fn a_rule_without_feeds_takes_none_and_goes_out_without_any() {
        for def in ["{}", r#"{"affectedFeeds": [], "enabled": true}"#] {
            let rules = import(&format!("{{\"New\": {def}}}"), &feeds()).unwrap();
            assert!(rules[0].has_no_feeds() && rules[0].enabled, "{def}");
            let v: Value = serde_json::from_str(&export(&rules, &feeds()).unwrap()).unwrap();
            assert_eq!(v["New"]["affectedFeeds"], json!([]));
        }
    }

    #[test]
    fn our_own_mixed_rules_come_back_and_unknown_expressions_come_switched_off() {
        for (must, not) in [
            (r"/show\.s01/", "720p|cam [sb]d* a?c x(1)"),
            ("the show [!a-z]1080p [|]", "/x265/"),
            ("[Group] a.b", "/x/"),
        ] {
            let rule = Rule {
                name: "R".into(),
                enabled: true,
                must_contain: must.into(),
                must_not_contain: not.into(),
                ..Default::default()
            };
            let back = import(&export(&[rule], &feeds()).unwrap(), &feeds()).unwrap();
            let r = &back[0];
            assert_eq!((r.must_contain.as_str(), r.must_not_contain.as_str()), (must, not));
            assert!(r.enabled && !r.use_regex);
        }
        let theirs = r#"{"R": {"affectedFeeds": ["https://x.example/"], "useRegex": true,
            "mustContain": "show(?!.*cam)", "enabled": true}}"#;
        let r = &import(theirs, &feeds()).unwrap()[0];
        assert!(!r.enabled && r.use_regex);
        assert_eq!(r.must_contain, "show(?!.*cam)", "kept as it was written");
    }

    #[test]
    fn refuses_what_is_not_a_rules_file() {
        assert!(import("[1,2]", &[]).is_err());
        assert!(import("{\"a\": 1}", &[]).is_err());
        assert!(import("not json", &[]).is_err());
        assert!(import("{}", &[]).unwrap().is_empty());
    }
}
