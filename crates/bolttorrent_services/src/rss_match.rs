//! How an RSS download rule judges an article, as qBittorrent 5.3 does it
//! (`rss_autodownloadrule.cpp`): "must contain" / "must not contain" with wildcards or a regular
//! expression, the episode filter (`1x2;8-15;5;30-;`), the smart episode filter with its global
//! expressions and the REPACK/PROPER exception, and "ignore subsequent matches for N days".
//!
//! BoltTorrent's older rules wrote a regular expression between slashes (`/show\.s01/`); that still
//! works when "use regular expressions" is off.

use anyhow::{Context, bail};
use regex::{Regex, RegexBuilder};

/// qBittorrent's default expressions of the smart episode filter (s01e01, 01x01, 2017.01.01,
/// 01.01.2017).
pub const DEFAULT_SMART_FILTERS: [&str; 4] = [
    r"s(\d+)e(\d+)",
    r"(\d+)x(\d+)",
    r"(\d{4}[.\-]\d{1,2}[.\-]\d{1,2})",
    r"(\d{1,2}[.\-]\d{1,2}[.\-]\d{4})",
];

pub fn default_smart_filters() -> Vec<String> {
    DEFAULT_SMART_FILTERS
        .iter()
        .map(|s| (*s).to_owned())
        .collect()
}

fn build(pattern: &str) -> Result<Regex, regex::Error> {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .size_limit(1 << 20)
        .build()
}

/// A wildcard (`*` any text, `?` one character, `[...]` a set) as an unanchored expression.
pub fn wildcard_to_regex(w: &str) -> String {
    let mut out = String::with_capacity(w.len() + 8);
    let chars: Vec<char> = w.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => out.push_str(".*"),
            '?' => out.push('.'),
            '[' => {
                // a set up to its closing bracket; a lone `[` is a plain character. As in Qt's
                // wildcards, a `]` right after `[` (or `[!`) is a member, not the end.
                let mut start = i + 1;
                let negated = chars.get(start) == Some(&'!');
                if negated {
                    start += 1;
                }
                let search_from = if chars.get(start) == Some(&']') {
                    start + 1
                } else {
                    start
                };
                if search_from <= chars.len()
                    && let Some(end) = chars[search_from..]
                        .iter()
                        .position(|&c| c == ']')
                        .map(|e| e + search_from)
                    && end > start
                {
                    out.push('[');
                    if negated {
                        out.push('^');
                    }
                    for &c in &chars[start..end] {
                        // inside the set every character is itself (a range's `-` excepted)
                        if matches!(c, '\\' | '[' | ']' | '&' | '~') {
                            out.push('\\');
                        }
                        out.push(c);
                    }
                    out.push(']');
                    i = end + 1;
                    continue;
                }
                out.push_str(r"\[");
            }
            c => out.push_str(&regex::escape(&c.to_string())),
        }
        i += 1;
    }
    out
}

/// A piece of plain text as a wildcard that matches exactly it: `*`, `?`, `[`, `]` and `|`
/// each go into a set of their own (`[*]`, `[[]`, `[]]`...).
pub fn escape_wildcard(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '*' | '?' | '[' | ']' | '|' => {
                out.push('[');
                out.push(c);
                out.push(']');
            }
            c => out.push(c),
        }
    }
    out
}

/// `text` split at each `|` that is not inside a `[...]` set.
pub fn split_alternatives(text: &str) -> Vec<&str> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut out = Vec::new();
    let (mut from, mut i) = (0usize, 0usize);
    while i < chars.len() {
        let (pos, c) = chars[i];
        if c == '[' {
            // skip a whole set, read as `wildcard_to_regex` reads it
            let mut j = i + 1;
            if chars.get(j).map(|x| x.1) == Some('!') {
                j += 1;
            }
            if chars.get(j).map(|x| x.1) == Some(']') {
                j += 1;
            }
            if let Some(end) = chars[j.min(chars.len())..].iter().position(|x| x.1 == ']') {
                i = j + end + 1;
                continue;
            }
        } else if c == '|' {
            out.push(&text[from..pos]);
            from = pos + 1;
        }
        i += 1;
    }
    out.push(&text[from..]);
    out
}

enum Alt {
    /// An empty alternative ("a|") matches every title, as in qBittorrent.
    Any,
    Regex(Regex),
    /// Every wildcard must be found, in any order.
    All(Vec<Regex>),
}

impl Alt {
    fn is_match(&self, title: &str) -> bool {
        match self {
            Alt::Any => true,
            Alt::Regex(r) => r.is_match(title),
            Alt::All(ws) => ws.iter().all(|w| w.is_match(title)),
        }
    }
}

/// A compiled "must contain" or "must not contain"; no alternatives = no condition.
pub struct Expr(Vec<Alt>);

impl Expr {
    /// `use_regex`: the whole text is one expression. Otherwise `|` separates alternatives and
    /// spaces separate wildcards that must all be found; BoltTorrent's old `/regex/` is one
    /// expression too.
    pub fn new(text: &str, use_regex: bool, what: &str) -> anyhow::Result<Self> {
        let t = text.trim();
        if t.is_empty() {
            return Ok(Self(Vec::new()));
        }
        if use_regex || is_slashed(t) {
            let p = if use_regex { t } else { &t[1..t.len() - 1] };
            let re = build(p)
                .with_context(|| format!("\"{what}\" is not a valid regular expression"))?;
            return Ok(Self(vec![Alt::Regex(re)]));
        }
        let mut alts = Vec::new();
        for alt in split_alternatives(t) {
            let words: Vec<&str> = alt.split_whitespace().collect();
            if words.is_empty() {
                alts.push(Alt::Any);
                continue;
            }
            let mut res = Vec::with_capacity(words.len());
            for w in words {
                res.push(
                    build(&wildcard_to_regex(w))
                        .with_context(|| format!("\"{what}\": the wildcard {w} is not valid"))?,
                );
            }
            alts.push(Alt::All(res));
        }
        Ok(Self(alts))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Any alternative matches.
    pub fn any(&self, title: &str) -> bool {
        self.0.iter().any(|a| a.is_match(title))
    }
}

/// BoltTorrent's own older way to write an expression: between slashes.
pub fn is_slashed(t: &str) -> bool {
    t.len() >= 2 && t.starts_with('/') && t.ends_with('/')
}

// ---- the episode filter ------------------------------------------------------------------------

/// Whether the text is an episode filter qBittorrent accepts: a season, `x`, then episodes, each
/// ending with `;` (`1x2;8-15;5;30-;`). Empty is no filter and is fine.
pub fn valid_episode_filter(f: &str) -> bool {
    let f = f.trim();
    if f.is_empty() {
        return true;
    }
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\d{1,4}[xX](\d{1,4}(-(\d{1,4})?)?;)+$").expect("a fixed pattern")
    })
    .is_match(f)
}

/// The number at the start of `s` as qBittorrent's `toInt` reads it (0 when there is none).
fn int(s: &str) -> i64 {
    s.parse().unwrap_or(0)
}

/// Whether a title passes the episode filter (qBittorrent's `matchesEpisodeFilterExpression`).
pub fn matches_episode_filter(filter: &str, title: &str) -> bool {
    let filter = filter.trim();
    if filter.is_empty() {
        return true;
    }
    let Some((season, rest)) = filter.split_once(['x', 'X']) else {
        return false;
    };
    if season.is_empty()
        || season.len() > 4
        || !season.chars().all(|c| c.is_ascii_digit())
        || !rest.ends_with(';')
    {
        return false;
    }
    let season_ours = int(season);
    for ep in rest.split(';') {
        if ep.is_empty() {
            continue;
        }
        // leading zeros go, but all zeros is episode zero
        let mut ep = ep;
        while ep.len() > 1 && ep.starts_with('0') {
            ep = &ep[1..];
        }
        if ep.contains('-') {
            let p1 = build(r"\bs0?(\d{1,4})[ -_\.]?e(0?\d{1,4})(?:\D|\b)").expect("fixed");
            let p2 = build(r"\b(\d{1,4})x(0?\d{1,4})(?:\D|\b)").expect("fixed");
            let Some(c) = p1.captures(title).or_else(|| p2.captures(title)) else {
                continue;
            };
            let season_theirs = int(&c[1]);
            let ep_theirs = int(&c[2]);
            if let Some(from) = ep.strip_suffix('-') {
                let from = int(from);
                if (season_theirs == season_ours && ep_theirs >= from)
                    || season_theirs > season_ours
                {
                    return true;
                }
            } else {
                let (a, b) = ep.split_once('-').unwrap_or((ep, ep));
                let (a, b) = (int(a), int(b));
                if a > b {
                    continue;
                }
                if season_theirs == season_ours && a <= ep_theirs && ep_theirs <= b {
                    return true;
                }
            }
        } else {
            let p = format!(
                r"\b(?:s0?{season}[ -_\.]?e0?{ep}|{season}x0?{ep})(?:\D|\b)",
                season = regex::escape(season),
                ep = regex::escape(ep)
            );
            if build(&p).is_ok_and(|r| r.is_match(title)) {
                return true;
            }
        }
    }
    false
}

// ---- the smart episode filter -------------------------------------------------------------------

/// The global expressions of the smart filter as one (qBittorrent's `computeSmartFilterRegex`).
pub struct SmartFilter(Option<Regex>);

impl SmartFilter {
    pub fn new(filters: &[String]) -> anyhow::Result<Self> {
        let parts: Vec<&str> = filters
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if parts.is_empty() {
            return Ok(Self(None));
        }
        let pattern = format!(r"(?:_|\b)(?:{})(?:_|\b)", parts.join(")|(?:"));
        let re = RegexBuilder::new(&pattern)
            .case_insensitive(true)
            .ignore_whitespace(true)
            .size_limit(1 << 20)
            .build()
            .context("The smart episode filter has an invalid expression")?;
        Ok(Self(Some(re)))
    }

    /// The episode a title is about ("1x2" for S01E02, "2026.12.11" for a date), or None.
    pub fn episode(&self, title: &str) -> Option<String> {
        let re = self.0.as_ref()?;
        let c = re.captures(title)?;
        let parts: Vec<String> = c
            .iter()
            .skip(1)
            .flatten()
            .map(|m| m.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| {
                s.parse::<i32>()
                    .map_or_else(|_| s.to_owned(), |n| n.to_string())
            })
            .collect();
        (!parts.is_empty()).then(|| parts.join("x"))
    }

    /// qBittorrent's `matchesSmartEpisodeFilter`: None = refused (this episode was taken
    /// already); Some(episodes to remember when the article is taken).
    pub fn check(&self, previous: &[String], title: &str, repacks: bool) -> Option<Vec<String>> {
        let Some(ep) = self.episode(title) else {
            return Some(Vec::new());
        };
        if !previous.contains(&ep) {
            return Some(vec![ep]);
        }
        if !repacks {
            return None;
        }
        let upper = title.to_uppercase();
        let (repack, proper) = (upper.contains("REPACK"), upper.contains("PROPER"));
        if !repack && !proper {
            return None;
        }
        let full = format!(
            "{ep}{}{}",
            if repack { "-REPACK" } else { "" },
            if proper { "-PROPER" } else { "" }
        );
        if previous.contains(&full) {
            return None;
        }
        let mut out = vec![full];
        if repack && proper {
            out.push(format!("{ep}-REPACK"));
            out.push(format!("{ep}-PROPER"));
        }
        Some(out)
    }
}

/// Checks the expressions of the smart filter before they are kept.
pub fn validate_smart_filters(filters: &[String]) -> anyhow::Result<()> {
    for f in filters.iter().map(|f| f.trim()).filter(|f| !f.is_empty()) {
        if let Err(e) = build(f) {
            bail!("\"{f}\" is not a valid regular expression: {e}");
        }
    }
    SmartFilter::new(filters).map(drop)
}

/// "Ignore subsequent matches for N days": false while the last match is less than `days` old
/// at the article's date.
pub fn outside_ignore_window(days: u32, last_match: Option<u64>, article_unix: u64) -> bool {
    match last_match {
        Some(last) if days > 0 => article_unix >= last.saturating_add(u64::from(days) * 86_400),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(text: &str, re: bool) -> Expr {
        Expr::new(text, re, "x").unwrap()
    }

    #[test]
    fn wildcards_spaces_and_alternatives() {
        let m = e("show s01", false);
        assert!(m.any("The.Show.S01E02.1080p"));
        assert!(!m.any("The.Show.S02E01"));
        // order of the words does not matter; `*` and `?` are wildcards
        assert!(e("1080p show", false).any("The.Show.S01E02.1080p"));
        assert!(e("show*1080p", false).any("The.Show.S01E02.1080p"));
        assert!(!e("1080p*show", false).any("The.Show.S01E02.1080p"));
        assert!(e("s0?e02", false).any("The.Show.S01E02"));
        assert!(e("[0-9]080p", false).any("x 1080p"));
        assert!(e("x[!y]z", false).any("xaz") && !e("x[!y]z", false).any("xyz"));
        // `|` is OR, an empty alternative matches all
        let alt = e("720p|cam", false);
        assert!(alt.any("A 720p") && alt.any("A CAM") && !alt.any("A 1080p"));
        assert!(e("nothing|", false).any("whatever"));
        // dots and brackets are plain characters
        assert!(e("a.b", false).any("a.b") && !e("a.b", false).any("axb"));
        assert!(e("фильм", false).any("Новый ФИЛЬМ 2026"));
        assert!(e("", false).is_empty());
    }

    #[test]
    fn regex_mode_and_the_old_slashes() {
        let m = e(r"show\.s01e0[1-3]", true);
        assert!(m.any("The.SHOW.S01E03") && !m.any("The.Show.S01E04"));
        // with regex mode on, `|` is the expression's own OR
        assert!(e("a|b", true).any("xbx"));
        let old = e(r"/show\.s01e0[1-3]/", false);
        assert!(old.any("The.Show.S01E02"));
        assert!(Expr::new("(", true, "x").is_err());
        assert!(Expr::new("/(/", false, "x").is_err());
    }

    #[test]
    fn episode_filter_syntax() {
        for ok in ["1x2;8-15;5;30-;", "1x2;", "12x01-;", "0001x1;"] {
            assert!(valid_episode_filter(ok), "{ok}");
        }
        for bad in ["1x2", "x2;", "1x;", "1x2;a;", "12345x1;", "1x2-3-4;"] {
            assert!(!valid_episode_filter(bad), "{bad}");
        }
        assert!(valid_episode_filter(""));
    }

    #[test]
    fn episode_filter_matches_like_qbittorrent() {
        let f = "1x2;8-15;5;30-;";
        for yes in [
            "Show S01E02 720p",
            "Show.s1e5",
            "Show 1x08",
            "Show S01E15",
            "Show s01e30",
            "Show S01E99",
            "Show S02E01",
        ] {
            assert!(matches_episode_filter(f, yes), "{yes}");
        }
        for no in [
            "Show S01E03",
            "Show S01E16",
            "Show S01E29",
            "Show s00e40",
            "Show",
        ] {
            assert!(!matches_episode_filter(f, no), "{no}");
        }
        // a later season is not taken by a normal range
        assert!(!matches_episode_filter("1x2-4;", "Show S02E03"));
        // a backwards range is ignored
        assert!(!matches_episode_filter("1x9-3;", "Show S01E05"));
        // leading zeros in the filter
        assert!(matches_episode_filter("1x02;", "Show S01E02"));
        assert!(!matches_episode_filter("not a filter", "Show S01E02"));
        assert!(matches_episode_filter("", "anything"));
    }

    #[test]
    fn smart_filter_episodes() {
        let s = SmartFilter::new(&default_smart_filters()).unwrap();
        assert_eq!(s.episode("Show.S01E02.1080p").as_deref(), Some("1x2"));
        assert_eq!(s.episode("Show 1x02 HDTV").as_deref(), Some("1x2"));
        assert_eq!(
            s.episode("News 2026.12.11 720p").as_deref(),
            Some("2026.12.11")
        );
        assert_eq!(s.episode("News 11-12-2026").as_deref(), Some("11-12-2026"));
        assert_eq!(s.episode("A film (2026)"), None);

        // the second copy of an episode is refused, a REPACK of it is not, once
        let prev = vec!["1x2".to_owned()];
        assert_eq!(
            s.check(&[], "Show.S01E02.720p", true),
            Some(vec!["1x2".into()])
        );
        assert_eq!(s.check(&prev, "Show.S01E02.1080p", true), None);
        let rp = s.check(&prev, "Show.S01E02.REPACK.720p", true).unwrap();
        assert_eq!(rp, ["1x2-REPACK"]);
        let prev2 = vec!["1x2".to_owned(), "1x2-REPACK".to_owned()];
        assert_eq!(s.check(&prev2, "Show.S01E02.REPACK.1080p", true), None);
        assert_eq!(s.check(&prev, "Show.S01E02.REPACK", false), None);
        let both = s.check(&prev, "Show.S01E02.PROPER.REPACK", true).unwrap();
        assert!(both.contains(&"1x2-REPACK-PROPER".to_owned()));
        assert!(both.contains(&"1x2-PROPER".to_owned()));
        // a title without an episode always passes and leaves nothing to remember
        assert_eq!(s.check(&prev, "A film", true), Some(Vec::new()));

        assert!(validate_smart_filters(&["(".to_owned()]).is_err());
        let none = SmartFilter::new(&[]).unwrap();
        assert_eq!(none.episode("Show S01E02"), None);
    }

    #[test]
    fn ignore_days() {
        let day = 86_400;
        assert!(outside_ignore_window(0, Some(1000), 1000));
        assert!(outside_ignore_window(3, None, 1000));
        assert!(!outside_ignore_window(3, Some(1000), 1000 + 2 * day));
        assert!(outside_ignore_window(3, Some(1000), 1000 + 3 * day));
    }
}
