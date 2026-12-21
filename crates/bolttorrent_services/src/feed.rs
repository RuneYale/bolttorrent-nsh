//! Reads RSS 2.0, Atom and Torznab answers (Torznab is RSS with `torznab:attr` extras) into one
//! shape, and fetches them over the regular network. Feeds in the wild are often sloppy, so the
//! reader forgives unmatched tags and unknown entities, and keeps what it read before an error.

use std::{io::Read as _, time::Duration};

use anyhow::{Context, anyhow, bail};
use quick_xml::{
    Reader, XmlVersion,
    events::{BytesStart, Event},
};

/// Largest feed or search answer read.
const MAX_BODY: usize = 8 * 1024 * 1024;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct ParsedItem {
    pub title: String,
    /// guid (RSS) or id (Atom); empty when the feed gives none.
    pub guid: String,
    /// The best link to the torrent: magnet, enclosure, then the item's own link.
    pub link: String,
    /// A page about the torrent (comments, details), when it differs from `link`.
    pub info_url: Option<String>,
    pub size: Option<u64>,
    pub pub_unix: Option<u64>,
    pub seeders: Option<u32>,
    pub leechers: Option<u32>,
    /// Magnet and .torrent links written in the article's text (description, content).
    pub content_links: Vec<String>,
    /// `link` is only the article's own address (no magnet, enclosure or .torrent link was
    /// found): most likely a web page about the torrent rather than the torrent.
    pub page_link: bool,
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct ParsedFeed {
    pub title: Option<String>,
    pub items: Vec<ParsedItem>,
}

/// What one item says before the link is chosen.
#[derive(Default)]
struct Raw {
    title: String,
    guid: String,
    link_text: String,
    alternate: String,
    enclosure: String,
    enclosure_len: Option<u64>,
    magnet: String,
    comments: String,
    size: Option<u64>,
    date: String,
    seeders: Option<u32>,
    peers: Option<u32>,
    leechers: Option<u32>,
    /// description, content:encoded, Atom content or summary: where torrent links hide.
    content: String,
}

fn is_magnet(s: &str) -> bool {
    // `get`: a guid like "Сериал-1" has no character boundary at byte 7
    s.len() > 7
        && s.get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("magnet:"))
}

fn is_http(s: &str) -> bool {
    let l = s.to_ascii_lowercase();
    l.starts_with("http://") || l.starts_with("https://")
}

/// Magnet links and links to .torrent files in an article's text (often HTML), first seen
/// first, each once, at most 20.
pub fn links_in_text(text: &str) -> Vec<String> {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::RegexBuilder::new(
            r#"magnet:\?[^\s"'<>]+|https?://[^\s"'<>]+?\.torrent(?:\?[^\s"'<>]*)?(?:$|[\s"'<>])"#,
        )
        .case_insensitive(true)
        .build()
        .expect("a fixed pattern")
    });
    let mut out: Vec<String> = Vec::new();
    for m in re.find_iter(text) {
        let l = m
            .as_str()
            .trim_end_matches(|c: char| c.is_whitespace() || "\"'<>".contains(c))
            .replace("&amp;", "&");
        if !l.is_empty() && !out.contains(&l) {
            out.push(l);
            if out.len() == 20 {
                break;
            }
        }
    }
    out
}

/// The address ends in .torrent (before its query).
fn names_a_torrent(link: &str) -> bool {
    let path = link.split(['?', '#']).next().unwrap_or(link);
    path.to_ascii_lowercase().ends_with(".torrent")
}

impl Raw {
    fn finish(self) -> Option<ParsedItem> {
        let content_links = links_in_text(&self.content);
        let content_magnet = content_links.iter().find(|l| is_magnet(l)).cloned();
        let content_file = content_links.iter().find(|l| is_http(l)).cloned();
        // what the item itself says comes first: a magnet, then the enclosure, then its own link
        // when that names a .torrent. Only an item that has none of them is looked through for a
        // link in its text, which may well be about another release.
        let own_file = [&self.link_text, &self.alternate]
            .into_iter()
            .find(|s| is_http(s) && names_a_torrent(s))
            .cloned();
        let link = [
            &self.magnet,
            &self.enclosure,
            &self.link_text,
            &self.alternate,
            &self.guid,
        ]
        .into_iter()
        .find(|s| is_magnet(s))
        .cloned()
        .or_else(|| is_http(&self.enclosure).then(|| self.enclosure.clone()))
        .or(own_file)
        .or(content_magnet)
        .or(content_file)
        .or_else(|| {
            [&self.link_text, &self.alternate]
                .into_iter()
                .find(|s| is_http(s))
                .cloned()
        })?;
        let page_link = !is_magnet(&link)
            && link != self.enclosure
            && !content_links.contains(&link)
            && !names_a_torrent(&link);
        let info_url = [&self.comments, &self.alternate, &self.link_text, &self.guid]
            .into_iter()
            .find(|s| is_http(s) && **s != link)
            .cloned();
        let leechers = self.leechers.or(match (self.peers, self.seeders) {
            (Some(p), Some(s)) => Some(p.saturating_sub(s)),
            (Some(p), None) => Some(p),
            _ => None,
        });
        let title = if self.title.is_empty() {
            link.clone()
        } else {
            self.title
        };
        Some(ParsedItem {
            title,
            guid: self.guid,
            link,
            info_url,
            size: self.size.or(self.enclosure_len).filter(|&s| s > 0),
            pub_unix: parse_date(&self.date),
            seeders: self.seeders,
            leechers,
            content_links,
            page_link,
        })
    }
}

/// RFC 2822 (RSS), RFC 3339 (Atom, dc:date) and a bare "YYYY-MM-DD HH:MM:SS" (taken as UTC).
pub fn parse_date(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let ts = chrono::DateTime::parse_from_rfc2822(s)
        .or_else(|_| chrono::DateTime::parse_from_rfc3339(s))
        .map(|d| d.timestamp())
        .or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
                .or_else(|_| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S"))
                .map(|d| d.and_utc().timestamp())
        })
        .ok()?;
    u64::try_from(ts).ok()
}

/// Turns the body into UTF-8: a byte-order mark first, then the charset of the HTTP answer, then
/// the XML declaration (Russian trackers still send windows-1251), else UTF-8.
pub fn to_utf8(bytes: &[u8], content_type: Option<&str>) -> String {
    let from_header = content_type.and_then(|ct| {
        ct.split(';')
            .filter_map(|p| p.trim().strip_prefix("charset="))
            .next()
            .and_then(|c| encoding_rs::Encoding::for_label(c.trim_matches('"').as_bytes()))
    });
    let from_decl = || {
        let head = &bytes[..bytes.len().min(256)];
        let head = String::from_utf8_lossy(head);
        let decl = head.split("?>").next()?;
        let at = decl.find("encoding")?;
        let rest = decl[at + "encoding".len()..]
            .trim_start()
            .strip_prefix('=')?;
        let rest = rest.trim_start();
        let quote = rest.chars().next().filter(|c| *c == '"' || *c == '\'')?;
        let label = rest[1..].split(quote).next()?;
        encoding_rs::Encoding::for_label(label.as_bytes())
    };
    let enc = encoding_rs::Encoding::for_bom(bytes)
        .map(|(e, _)| e)
        .or(from_header)
        .or_else(from_decl)
        .unwrap_or(encoding_rs::UTF_8);
    // decode() strips a BOM itself and replaces broken bytes instead of failing
    enc.decode(bytes).0.into_owned()
}

fn lower_local(name: &[u8]) -> String {
    String::from_utf8_lossy(name).to_ascii_lowercase()
}

fn attrs(e: &BytesStart<'_>) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut it = e.attributes();
    it.with_checks(false);
    for a in it.flatten() {
        let key = lower_local(a.key.local_name().as_ref());
        let value = a
            .normalized_value(XmlVersion::Implicit1_0)
            .map(|v| v.into_owned())
            .unwrap_or_else(|_| String::from_utf8_lossy(&a.value).into_owned());
        out.push((key, value));
    }
    out
}

fn attr<'a>(list: &'a [(String, String)], key: &str) -> Option<&'a str> {
    list.iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty())
}

fn number<T: std::str::FromStr>(s: &str) -> Option<T> {
    s.trim().parse().ok()
}

/// A size in bytes, or as people write it: "1.2 GiB", "700 MB" (both by 1024, as trackers mean it).
fn size(s: &str) -> Option<u64> {
    let s = s.trim();
    if let Some(n) = number(s) {
        return Some(n);
    }
    let at = s.find(|c: char| c.is_ascii_alphabetic())?;
    let n: f64 = s[..at].trim().replace(',', ".").parse().ok()?;
    let power = match s[at..].to_ascii_lowercase().as_str() {
        "b" | "bytes" => 0,
        "k" | "kb" | "kib" => 1,
        "m" | "mb" | "mib" => 2,
        "g" | "gb" | "gib" => 3,
        "t" | "tb" | "tib" => 4,
        _ => return None,
    };
    (n.is_finite() && n >= 0.0).then(|| (n * 1024f64.powi(power)) as u64)
}

/// Reads a feed. Errors when the text is not a feed at all, or is a Torznab `<error>`.
pub fn parse(text: &str) -> anyhow::Result<ParsedFeed> {
    let mut reader = Reader::from_str(text);
    {
        let c = reader.config_mut();
        c.check_end_names = false;
        c.allow_unmatched_ends = true;
    }
    let mut feed = ParsedFeed::default();
    // the open elements, by lower-case local name
    let mut stack: Vec<String> = Vec::new();
    let mut root: Option<String> = None;
    let mut item: Option<(usize, Raw)> = None;
    let mut text_buf = String::new();
    loop {
        let event = match reader.read_event() {
            Ok(Event::Eof) => break,
            Ok(e) => e,
            Err(e) => {
                if feed.items.is_empty() && item.is_none() {
                    return Err(anyhow!("The answer is not valid XML: {e}"));
                }
                tracing::debug!("Feed: stopped reading at an XML error: {e}");
                break;
            }
        };
        match event {
            Event::Start(e) if root.is_none() => {
                let name = check_root(&e)?;
                root = Some(name.clone());
                stack.push(name);
            }
            Event::Empty(e) if root.is_none() => {
                root = Some(check_root(&e)?);
            }
            Event::Start(e) => {
                let name = lower_local(e.local_name().as_ref());
                let a = attrs(&e);
                on_element(&name, &a, &stack, &mut item);
                text_buf.clear();
                stack.push(name);
            }
            Event::Empty(e) => {
                let name = lower_local(e.local_name().as_ref());
                let a = attrs(&e);
                on_element(&name, &a, &stack, &mut item);
            }
            Event::Text(t) => {
                if let Ok(s) = t.xml10_content() {
                    text_buf.push_str(&s);
                }
            }
            Event::CData(t) => {
                if let Ok(s) = t.decode() {
                    text_buf.push_str(&s);
                }
            }
            Event::GeneralRef(r) => {
                let name = r.decode().map(|n| n.into_owned()).unwrap_or_default();
                match r.resolve_char_ref() {
                    Ok(Some(c)) => text_buf.push(c),
                    _ => match quick_xml::escape::resolve_predefined_entity(&name) {
                        Some(v) => text_buf.push_str(v),
                        // an HTML entity in a sloppy feed: keep it readable as it was written
                        None => match name.as_str() {
                            "nbsp" => text_buf.push(' '),
                            _ => {
                                text_buf.push('&');
                                text_buf.push_str(&name);
                                text_buf.push(';');
                            }
                        },
                    },
                }
            }
            Event::End(e) => {
                let name = lower_local(e.local_name().as_ref());
                // forgive unmatched end tags: close up to the matching open element, if any
                let Some(pos) = stack.iter().rposition(|n| *n == name) else {
                    continue;
                };
                stack.truncate(pos);
                let value = text_buf.trim().to_owned();
                text_buf.clear();
                let foreign = e.name().prefix().is_some();
                on_text(&name, foreign, value, &stack, &mut item, &mut feed);
            }
            _ => {}
        }
    }
    if root.is_none() {
        bail!("The answer is empty or not a feed");
    }
    if let Some((_, raw)) = item.take()
        && let Some(done) = raw.finish()
    {
        feed.items.push(done);
    }
    Ok(feed)
}

/// The first element tells a feed from an indexer's error or a login page.
fn check_root(e: &BytesStart<'_>) -> anyhow::Result<String> {
    let name = lower_local(e.local_name().as_ref());
    match name.as_str() {
        "rss" | "feed" | "rdf" | "channel" => Ok(name),
        "error" => {
            let a = attrs(e);
            let code = attr(&a, "code").unwrap_or("?");
            let what = attr(&a, "description").unwrap_or("unknown error");
            bail!("The indexer answered with error {code}: {what}");
        }
        "html" => bail!("The address gives a web page, not a feed"),
        other => bail!("Not an RSS or Atom feed (it starts with <{other}>)"),
    }
}

fn on_element(
    name: &str,
    a: &[(String, String)],
    stack: &[String],
    item: &mut Option<(usize, Raw)>,
) {
    if name == "item" || name == "entry" {
        // an item never nests; a new one starts where the last one ended
        *item = Some((stack.len(), Raw::default()));
        return;
    }
    let Some((depth, raw)) = item.as_mut() else {
        return;
    };
    let direct = stack.len() == *depth + 1;
    match name {
        "enclosure" => {
            if let Some(url) = attr(a, "url") {
                raw.enclosure = url.to_owned();
                raw.enclosure_len = attr(a, "length").and_then(number);
            }
        }
        // Atom links carry their address in attributes
        "link" if direct => {
            let Some(href) = attr(a, "href") else {
                return;
            };
            let rel = attr(a, "rel").unwrap_or("alternate");
            let torrent_type = attr(a, "type").is_some_and(|t| t.contains("bittorrent"));
            if rel == "enclosure" || torrent_type {
                raw.enclosure = href.to_owned();
                raw.enclosure_len = attr(a, "length").and_then(number);
            } else if rel == "alternate" && raw.alternate.is_empty() {
                raw.alternate = href.to_owned();
            }
        }
        "attr" => {
            let (Some(key), Some(value)) = (attr(a, "name"), attr(a, "value")) else {
                return;
            };
            match key.to_ascii_lowercase().as_str() {
                "magneturl" => raw.magnet = value.to_owned(),
                "size" => raw.size = number(value).or(raw.size),
                "seeders" => raw.seeders = number(value),
                "peers" => raw.peers = number(value),
                "leechers" => raw.leechers = number(value),
                _ => {}
            }
        }
        _ => {}
    }
}

/// `foreign`: the element has a prefix (`media:title`, `dc:date`). It says something only where
/// the item's own element says nothing.
fn on_text(
    name: &str,
    foreign: bool,
    value: String,
    stack: &[String],
    item: &mut Option<(usize, Raw)>,
    feed: &mut ParsedFeed,
) {
    if name == "item" || name == "entry" {
        if let Some((_, raw)) = item.take()
            && let Some(done) = raw.finish()
        {
            feed.items.push(done);
        }
        return;
    }
    let Some((depth, raw)) = item.as_mut() else {
        // the feed's own title: <channel><title> or <feed><title>
        if name == "title"
            && feed.title.is_none()
            && stack.last().is_some_and(|p| p == "channel" || p == "feed")
            && !value.is_empty()
        {
            feed.title = Some(value);
        }
        return;
    };
    if stack.len() != *depth + 1 || value.is_empty() {
        return;
    }
    let set = |field: &mut String, value: String| {
        if !foreign || field.is_empty() {
            *field = value;
        }
    };
    match name {
        "title" => set(&mut raw.title, value),
        "link" => set(&mut raw.link_text, value),
        "guid" | "id" => set(&mut raw.guid, value),
        "pubdate" | "published" | "date" => set(&mut raw.date, value),
        "updated" if raw.date.is_empty() => raw.date = value,
        "size" | "contentlength" => raw.size = size(&value).or(raw.size),
        "magneturi" => raw.magnet = value,
        "comments" => set(&mut raw.comments, value),
        "seeders" | "seeds" => raw.seeders = number(&value).or(raw.seeders),
        "leechers" => raw.leechers = number(&value).or(raw.leechers),
        "peers" => raw.peers = number(&value).or(raw.peers),
        "description" | "encoded" | "content" | "summary" if raw.content.len() < 64 * 1024 => {
            raw.content.push_str(&value);
            raw.content.push('\n');
        }
        _ => {}
    }
}

/// A plain client on the regular network for feeds, indexers and nothing of Air's.
pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("BoltTorrent/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(45))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// An error of the HTTP client in plain words, without the address: feed and indexer addresses
/// carry passkeys and API keys that must not reach the log or the window.
pub fn http_error(e: reqwest::Error) -> anyhow::Error {
    let kind = if e.is_timeout() {
        "the server did not answer in time"
    } else if e.is_connect() {
        "could not connect to the server"
    } else if e.is_redirect() {
        "too many redirects"
    } else if e.is_body() || e.is_decode() {
        "the answer broke off"
    } else {
        "the request failed"
    };
    let detail = e.without_url().to_string();
    anyhow!("{kind} ({detail})")
}

/// Which version of a feed the server sent, in its own words.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Version {
    etag: Option<String>,
    modified: Option<String>,
}

/// Downloads a feed or a Torznab answer (at most 8 MiB) and reads it.
pub async fn fetch(
    http: &reqwest::Client,
    url: &str,
    query: &[(&str, &str)],
    timeout: Duration,
) -> anyhow::Result<ParsedFeed> {
    let got = get(http, url, query, None, timeout).await?;
    Ok(got.context("the server sent no answer")?.0)
}

/// Downloads a feed, or None when the server says that it is still the `known` version.
pub async fn fetch_changed(
    http: &reqwest::Client,
    url: &str,
    known: Option<&Version>,
    timeout: Duration,
) -> anyhow::Result<Option<(ParsedFeed, Version)>> {
    get(http, url, &[], known, timeout).await
}

async fn get(
    http: &reqwest::Client,
    url: &str,
    query: &[(&str, &str)],
    known: Option<&Version>,
    timeout: Duration,
) -> anyhow::Result<Option<(ParsedFeed, Version)>> {
    use reqwest::{StatusCode, header};
    let mut url =
        reqwest::Url::parse(url.trim()).map_err(|_| anyhow!("the address is not valid"))?;
    if !query.is_empty() {
        url.query_pairs_mut().extend_pairs(query);
    }
    // Unpacked here and not by the client: its gzip would be switched on for every client of the
    // program, the trackers' ones too.
    let mut req = http
        .get(url)
        .timeout(timeout)
        .header(header::ACCEPT_ENCODING, "gzip");
    if let Some(v) = known.and_then(|k| k.etag.as_deref()) {
        req = req.header(header::IF_NONE_MATCH, v);
    }
    if let Some(v) = known.and_then(|k| k.modified.as_deref()) {
        req = req.header(header::IF_MODIFIED_SINCE, v);
    }
    let mut resp = req.send().await.map_err(http_error)?;
    let status = resp.status();
    if known.is_some() && status == StatusCode::NOT_MODIFIED {
        return Ok(None);
    }
    if !status.is_success() {
        bail!("the server answered {status}");
    }
    let said = |name: header::HeaderName| {
        let v = resp.headers().get(name)?;
        v.to_str().ok().map(str::to_owned)
    };
    let content_type = said(header::CONTENT_TYPE);
    let version = Version {
        etag: said(header::ETAG),
        modified: said(header::LAST_MODIFIED),
    };
    if resp.content_length().is_some_and(|n| n > MAX_BODY as u64) {
        bail!("the answer is larger than 8 MiB");
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(http_error)? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_BODY {
            bail!("the answer is larger than 8 MiB");
        }
    }
    // by its first bytes: some servers pack without being asked or without saying so
    if body.starts_with(&[0x1f, 0x8b]) {
        body = unpack(&body)?;
    }
    let text = to_utf8(&body, content_type.as_deref());
    let feed = parse(&text).context("could not read the answer")?;
    Ok(Some((feed, version)))
}

fn unpack(packed: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    flate2::read::MultiGzDecoder::new(packed)
        .take(MAX_BODY as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|_| anyhow!("the answer broke off"))?;
    if out.len() > MAX_BODY {
        bail!("the answer is larger than 8 MiB");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-12-07 10:00 UTC, a Monday.
    const MONDAY_10: u64 = 1_796_637_600;

    #[test]
    fn dates() {
        assert_eq!(parse_date("Mon, 07 Dec 2026 10:00:00 GMT"), Some(MONDAY_10));
        assert_eq!(
            parse_date("Mon, 07 Dec 2026 13:00:00 +0300"),
            Some(MONDAY_10)
        );
        assert_eq!(parse_date("2026-12-07T10:00:00Z"), Some(MONDAY_10));
        assert_eq!(parse_date("2026-12-07 10:00:00"), Some(MONDAY_10));
        assert_eq!(parse_date("yesterday"), None);
    }

    #[test]
    fn rss_with_enclosure_magnet_and_entities() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torrent="http://xmlns.ezrss.it/0.1/">
<channel><title>Show &amp; Tell</title>
<item>
  <title>Show.Name.S01E02 &amp; more 1080p</title>
  <link>https://example.org/details/2</link>
  <guid isPermaLink="false">abc-2</guid>
  <pubDate>Mon, 07 Dec 2026 10:00:00 GMT</pubDate>
  <enclosure url="https://example.org/dl/2.torrent" length="1048576" type="application/x-bittorrent"/>
</item>
<item>
  <title><![CDATA[Other <b>thing</b>]]></title>
  <torrent:magnetURI>magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567</torrent:magnetURI>
  <torrent:contentLength>42</torrent:contentLength>
</item>
<item><title>No link at all</title></item>
</channel></rss>"#;
        let f = parse(xml).unwrap();
        assert_eq!(f.title.as_deref(), Some("Show & Tell"));
        assert_eq!(f.items.len(), 2);
        let a = &f.items[0];
        assert_eq!(a.title, "Show.Name.S01E02 & more 1080p");
        assert_eq!(a.link, "https://example.org/dl/2.torrent");
        assert_eq!(a.info_url.as_deref(), Some("https://example.org/details/2"));
        assert_eq!(a.size, Some(1_048_576));
        assert_eq!(a.guid, "abc-2");
        assert_eq!(a.pub_unix, Some(1_796_637_600));
        let b = &f.items[1];
        assert_eq!(b.title, "Other <b>thing</b>");
        assert!(b.link.starts_with("magnet:?xt=urn:btih:0123"));
        assert_eq!(b.size, Some(42));
    }

    #[test]
    fn atom_entries() {
        let xml = r#"<feed xmlns="http://www.w3.org/2005/Atom"><title>Atom feed</title>
<entry><title>Entry one</title><id>urn:1</id>
<link rel="alternate" href="https://example.org/1"/>
<link rel="enclosure" type="application/x-bittorrent" href="https://example.org/1.torrent" length="7"/>
<updated>2026-12-07T10:00:00Z</updated></entry>
<entry><title>Entry two</title><link href="magnet:?xt=urn:btih:aa"/><published>2026-12-06T10:00:00+01:00</published></entry>
</feed>"#;
        let f = parse(xml).unwrap();
        assert_eq!(f.title.as_deref(), Some("Atom feed"));
        assert_eq!(f.items.len(), 2);
        assert_eq!(f.items[0].link, "https://example.org/1.torrent");
        assert_eq!(f.items[0].size, Some(7));
        assert_eq!(f.items[0].pub_unix, Some(1_796_637_600));
        assert_eq!(f.items[1].link, "magnet:?xt=urn:btih:aa");
        assert_eq!(f.items[1].pub_unix, Some(1_796_637_600 - 86_400 - 3600));
    }

    #[test]
    fn torznab_attrs_and_errors() {
        let xml = r#"<rss xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
<item><title>Distro 1.0</title><guid>https://idx/details/9</guid>
<link>http://127.0.0.1:9117/dl/x/?file=1</link><comments>https://idx/details/9</comments>
<size>2000</size>
<torznab:attr name="seeders" value="12"/><torznab:attr name="peers" value="20"/>
<torznab:attr name="magneturl" value="magnet:?xt=urn:btih:bb"/></item>
</channel></rss>"#;
        let f = parse(xml).unwrap();
        let i = &f.items[0];
        assert_eq!(i.link, "magnet:?xt=urn:btih:bb");
        assert_eq!(i.info_url.as_deref(), Some("https://idx/details/9"));
        assert_eq!(
            (i.size, i.seeders, i.leechers),
            (Some(2000), Some(12), Some(8))
        );

        let err =
            parse(r#"<?xml version="1.0"?><error code="100" description="Invalid API Key"/>"#)
                .unwrap_err();
        assert!(err.to_string().contains("Invalid API Key"), "{err}");
        assert!(parse("<html><body>login</body></html>").is_err());
        assert!(parse("").is_err());
    }

    #[test]
    fn sloppy_feeds_still_give_their_items() {
        let xml = "<rss><channel><item><title>A &nbsp;B</title><link>magnet:?xt=urn:btih:cc</link></b></item>\
                   <item><title>Broken";
        let f = parse(xml).unwrap();
        assert_eq!(f.items[0].title, "A  B");
        assert_eq!(f.items[0].link, "magnet:?xt=urn:btih:cc");
    }

    #[test]
    fn a_cyrillic_guid_is_not_a_magnet_and_does_not_panic() {
        assert!(!is_magnet("Сериал-1"));
        assert!(!is_magnet("магнит:?xt=1"));
        assert!(is_magnet("MAGNET:?xt=urn:btih:aa"));
        let xml = "<rss><channel><item><title>Серия 1</title><guid>Сериал-1</guid>\
                   <link>https://example.org/1.torrent</link></item></channel></rss>";
        let f = parse(xml).unwrap();
        assert_eq!(f.items[0].guid, "Сериал-1");
        assert_eq!(f.items[0].link, "https://example.org/1.torrent");
    }

    #[test]
    fn torrent_links_in_the_article_text_and_page_links() {
        let xml = r#"<rss xmlns:content="http://purl.org/rss/1.0/modules/content/"><channel>
<item><title>In the text</title><link>https://site.example/topic/1</link>
<description>&lt;p&gt;Get it: &lt;a href="https://site.example/files/One.torrent?k=1&amp;amp;x=2"&gt;torrent&lt;/a&gt;
or &lt;a href='magnet:?xt=urn:btih:ee&amp;amp;dn=One'&gt;magnet&lt;/a&gt;&lt;/p&gt;</description></item>
<item><title>Only a page</title><link>https://site.example/topic/2</link><description>No links.</description></item>
<item><title>A file link</title><link>https://site.example/get/3.torrent</link></item>
<item><title>Encoded</title><link>https://site.example/topic/4</link>
<content:encoded><![CDATA[<a href="https://cdn.example/4.TORRENT">dl</a>]]></content:encoded></item>
</channel></rss>"#;
        let f = parse(xml).unwrap();
        let a = &f.items[0];
        assert_eq!(
            a.link, "magnet:?xt=urn:btih:ee&dn=One",
            "a magnet in the text wins"
        );
        assert_eq!(
            a.content_links,
            [
                "https://site.example/files/One.torrent?k=1&x=2",
                "magnet:?xt=urn:btih:ee&dn=One"
            ]
        );
        assert_eq!(a.info_url.as_deref(), Some("https://site.example/topic/1"));
        assert!(!a.page_link);
        let b = &f.items[1];
        assert_eq!(b.link, "https://site.example/topic/2");
        assert!(b.page_link, "only the article's own page");
        assert!(!f.items[2].page_link, "the link names a .torrent");
        assert_eq!(f.items[3].link, "https://cdn.example/4.TORRENT");
        assert!(!f.items[3].page_link);
    }

    #[test]
    fn the_items_own_link_beats_links_in_its_text() {
        let xml = r#"<rss xmlns:media="m" xmlns:nyaa="n"><channel>
<item><title>Show 02</title><link>https://site.example/a.torrent</link>
<description>Before it: magnet:?xt=urn:btih:aa and https://site.example/old.torrent </description></item>
<item><title>Show 03</title><media:title>A picture</media:title><link>https://site.example/topic/3</link>
<description>magnet:?xt=urn:btih:bb</description><nyaa:size>1.2 GiB</nyaa:size></item>
<item><media:title>Only this one</media:title><link>magnet:?xt=urn:btih:cc</link></item>
</channel></rss>"#;
        let f = parse(xml).unwrap();
        assert_eq!(f.items[0].link, "https://site.example/a.torrent");
        assert!(!f.items[0].page_link);
        assert_eq!(f.items[1].link, "magnet:?xt=urn:btih:bb", "a page has none");
        assert_eq!(f.items[1].title, "Show 03");
        assert_eq!(f.items[1].size, Some(1_288_490_188));
        assert_eq!(f.items[2].title, "Only this one");
        assert_eq!(size("700 MB"), Some(700 * 1024 * 1024));
        assert_eq!(size("12"), Some(12));
        assert_eq!((size("big"), size("3 apples")), (None, None));
    }

    #[test]
    fn windows_1251_feeds_are_read() {
        let (body, _, _) = encoding_rs::WINDOWS_1251.encode(
            "<?xml version=\"1.0\" encoding=\"windows-1251\"?><rss><channel><item><title>Фильм</title><link>magnet:?xt=urn:btih:dd</link></item></channel></rss>",
        );
        let text = to_utf8(&body, Some("text/xml"));
        assert_eq!(parse(&text).unwrap().items[0].title, "Фильм");
        let text = to_utf8(
            "<rss/>".as_bytes(),
            Some("application/rss+xml; charset=utf-8"),
        );
        assert_eq!(text, "<rss/>");
    }
}
