//! The parameters of a WebAPI call: the query string, a url-encoded body or a multipart body
//! (`torrents/add` sends files that way).

use std::collections::HashMap;

/// A file sent in a multipart body.
#[derive(Debug, Clone)]
pub struct Upload {
    pub filename: String,
    pub data: Vec<u8>,
}

#[derive(Debug, Default, Clone)]
pub struct Params {
    fields: HashMap<String, String>,
    pub files: HashMap<String, Vec<Upload>>,
}

impl Params {
    /// The query's pairs, then the body's (a body value wins).
    pub fn parse(query: Option<&str>, content_type: Option<&str>, body: &[u8]) -> Self {
        let mut p = Self::default();
        if let Some(q) = query {
            p.add_urlencoded(q.as_bytes());
        }
        let ctype = content_type.unwrap_or("").to_ascii_lowercase();
        if ctype.starts_with("multipart/form-data") {
            if let Some(boundary) = boundary(content_type.unwrap_or("")) {
                p.add_multipart(&boundary, body);
            }
        } else if !body.is_empty() && !ctype.starts_with("application/json") {
            p.add_urlencoded(body);
        }
        p
    }

    fn add_urlencoded(&mut self, bytes: &[u8]) {
        for (k, v) in url::form_urlencoded::parse(bytes) {
            self.fields.insert(k.into_owned(), v.into_owned());
        }
    }

    fn add_multipart(&mut self, boundary: &str, body: &[u8]) {
        for part in multipart_parts(boundary, body) {
            match part.filename {
                Some(filename) => self.files.entry(part.name).or_default().push(Upload {
                    filename,
                    data: part.data,
                }),
                None => {
                    self.fields
                        .insert(part.name, String::from_utf8_lossy(&part.data).into_owned());
                }
            }
        }
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields.get(key).map(String::as_str)
    }

    pub fn has(&self, key: &str) -> bool {
        self.fields.contains_key(key)
    }

    /// A text value, trimmed; empty counts as missing.
    pub fn text(&self, key: &str) -> Option<&str> {
        self.get(key).map(str::trim).filter(|s| !s.is_empty())
    }

    /// `true`/`false` (also 1/0, any case); None when missing or something else.
    pub fn bool(&self, key: &str) -> Option<bool> {
        match self.get(key)?.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Some(true),
            "false" | "0" | "no" | "off" => Some(false),
            _ => None,
        }
    }

    pub fn i64(&self, key: &str) -> Option<i64> {
        self.get(key)?.trim().parse().ok()
    }

    pub fn f64(&self, key: &str) -> Option<f64> {
        self.get(key)?.trim().parse().ok()
    }
}

fn boundary(content_type: &str) -> Option<String> {
    content_type.split(';').find_map(|part| {
        let (k, v) = part.trim().split_once('=')?;
        k.trim()
            .eq_ignore_ascii_case("boundary")
            .then(|| v.trim().trim_matches('"').to_owned())
    })
}

struct Part {
    name: String,
    filename: Option<String>,
    data: Vec<u8>,
}

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from >= hay.len() {
        return None;
    }
    hay[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

/// The parts of a multipart/form-data body. Malformed parts are skipped.
fn multipart_parts(boundary: &str, body: &[u8]) -> Vec<Part> {
    let delim = format!("--{boundary}");
    let delim = delim.as_bytes();
    let mut out = Vec::new();
    let Some(mut pos) = find(body, delim, 0) else {
        return out;
    };
    loop {
        pos += delim.len();
        if body[pos..].starts_with(b"--") {
            break;
        }
        // the line break after the delimiter
        if body[pos..].starts_with(b"\r\n") {
            pos += 2;
        } else if body[pos..].starts_with(b"\n") {
            pos += 1;
        }
        let Some(head_end) = find(body, b"\r\n\r\n", pos)
            .map(|e| (e, 4))
            .or_else(|| find(body, b"\n\n", pos).map(|e| (e, 2)))
        else {
            break;
        };
        let head = String::from_utf8_lossy(&body[pos..head_end.0]).into_owned();
        let data_start = head_end.0 + head_end.1;
        let Some(next) = find(body, delim, data_start) else {
            break;
        };
        // the line break before the next delimiter belongs to it; a part with nothing in it may
        // have none, and the one above ends its head
        let data = &body[data_start..next];
        let data = data
            .strip_suffix(b"\r\n")
            .or_else(|| data.strip_suffix(b"\n"))
            .unwrap_or(data);
        let (mut name, mut filename) = (None, None);
        for line in head.lines() {
            let Some((k, v)) = line.split_once(':') else {
                continue;
            };
            if !k.trim().eq_ignore_ascii_case("content-disposition") {
                continue;
            }
            for attr in v.split(';').skip(1) {
                let Some((ak, av)) = attr.trim().split_once('=') else {
                    continue;
                };
                let av = av.trim().trim_matches('"').to_owned();
                match ak.trim().to_ascii_lowercase().as_str() {
                    "name" => name = Some(av),
                    "filename" => filename = Some(av),
                    _ => {}
                }
            }
        }
        if let Some(name) = name {
            out.push(Part {
                name,
                filename,
                data: data.to_vec(),
            });
        }
        pos = next;
    }
    out
}

/// `a|b|c` (qBittorrent's list separator), empty items dropped.
pub fn pipe_list(text: &str) -> Vec<String> {
    text.split('|')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_and_urlencoded_body() {
        let p = Params::parse(
            Some("hashes=a%7Cb&x=1"),
            Some("application/x-www-form-urlencoded"),
            b"x=2&name=My+name&enable=true",
        );
        assert_eq!(p.get("hashes"), Some("a|b"));
        assert_eq!(p.get("x"), Some("2"));
        assert_eq!(p.get("name"), Some("My name"));
        assert_eq!(p.bool("enable"), Some(true));
        assert_eq!(pipe_list("a|b||c"), ["a", "b", "c"]);
    }

    #[test]
    fn an_empty_part_is_no_panic() {
        for body in [
            "--X\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n--X--",
            "--X\nContent-Disposition: form-data; name=\"a\"\n\n--X--",
            "--X\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n\r\n--X--\r\n",
        ] {
            let p = Params::parse(None, Some("multipart/form-data; boundary=X"), body.as_bytes());
            assert_eq!(p.get("a"), Some(""), "{body:?}");
        }
        // a boundary cut short, a head without an end
        for body in ["--X", "--X\r\n", "--X\r\nname\r\n\r\n", "--X\r\n\r\n--X", "X--X\r\n\r\n"] {
            Params::parse(None, Some("multipart/form-data; boundary=X"), body.as_bytes());
        }
    }

    #[test]
    fn multipart_fields_and_files() {
        let body = b"--XyZ\r\nContent-Disposition: form-data; name=\"urls\"\r\n\r\nmagnet:?xt=1\nmagnet:?xt=2\r\n--XyZ\r\nContent-Disposition: form-data; name=\"torrents\"; filename=\"a.torrent\"\r\nContent-Type: application/x-bittorrent\r\n\r\nd4:infoe\r\n--XyZ\r\nContent-Disposition: form-data; name=\"paused\"\r\n\r\ntrue\r\n--XyZ--\r\n";
        let p = Params::parse(None, Some("multipart/form-data; boundary=XyZ"), body);
        assert_eq!(p.get("urls"), Some("magnet:?xt=1\nmagnet:?xt=2"));
        assert_eq!(p.bool("paused"), Some(true));
        let f = &p.files["torrents"][0];
        assert_eq!(f.filename, "a.torrent");
        assert_eq!(f.data, b"d4:infoe");
    }
}
