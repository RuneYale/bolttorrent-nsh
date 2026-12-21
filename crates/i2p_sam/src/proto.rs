//! SAM v3 lines: `WORD WORD KEY=VALUE KEY="quoted value"`, one per line.

use anyhow::bail;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Longest line we read (a reply with a destination is under 1 KiB).
const MAX_LINE: usize = 64 * 1024;

/// A parsed SAM line.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Line {
    /// The leading words, e.g. `["HELLO", "REPLY"]`.
    pub words: Vec<String>,
    pub args: Vec<(String, String)>,
}

impl Line {
    pub fn parse(text: &str) -> Self {
        let mut line = Line::default();
        for token in tokenize(text) {
            match token.split_once('=') {
                Some((k, v)) if !k.is_empty() => line.args.push((k.to_owned(), v.to_owned())),
                _ => line.words.push(token),
            }
        }
        line
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.args
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }

    /// Whether the line starts with these words (case-insensitive).
    pub fn is(&self, first: &str, second: &str) -> bool {
        self.words.len() >= 2
            && self.words[0].eq_ignore_ascii_case(first)
            && self.words[1].eq_ignore_ascii_case(second)
    }

    /// Fails unless this is the expected reply with `RESULT=OK`.
    pub fn expect_ok(&self, first: &str, second: &str) -> anyhow::Result<()> {
        if !self.is(first, second) {
            bail!(
                "the SAM bridge answered \"{}\" instead of {first} {second}",
                self.words.join(" ")
            );
        }
        match self.get("RESULT") {
            Some(r) if r.eq_ignore_ascii_case("OK") => Ok(()),
            Some(r) => match self.get("MESSAGE") {
                Some(m) if !m.is_empty() => bail!("{r}: {m}"),
                _ => bail!("{r}"),
            },
            None => bail!("the SAM bridge's answer has no RESULT"),
        }
    }

    /// The RESULT of a reply, if any.
    pub fn result(&self) -> Option<&str> {
        self.get("RESULT")
    }
}

/// Splits on spaces; a value in double quotes keeps its spaces (`\"` and `\\` inside).
fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => quoted = !quoted,
            '\\' if quoted => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            ' ' | '\t' if !quoted => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

/// A value for a command, quoted when it has spaces or quotes.
pub fn quote(value: &str) -> String {
    if value.is_empty() || value.contains([' ', '\t', '"', '\\']) {
        let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    } else {
        value.to_owned()
    }
}

/// Reads one line, byte by byte: what follows it on a stream socket is the peer's data and
/// must stay in the socket.
pub async fn read_line<R: AsyncReadExt + Unpin>(r: &mut R) -> std::io::Result<String> {
    let mut buf = Vec::with_capacity(128);
    loop {
        let b = r.read_u8().await?;
        if b == b'\n' {
            break;
        }
        if buf.len() >= MAX_LINE {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "SAM line too long",
            ));
        }
        buf.push(b);
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    String::from_utf8(buf)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "SAM line is not UTF-8"))
}

pub async fn write_line<W: AsyncWriteExt + Unpin>(w: &mut W, line: &str) -> std::io::Result<()> {
    let mut data = Vec::with_capacity(line.len() + 1);
    data.extend_from_slice(line.as_bytes());
    data.push(b'\n');
    w.write_all(&data).await?;
    w.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_replies() {
        let l = Line::parse("HELLO REPLY RESULT=OK VERSION=3.1");
        assert!(l.is("hello", "reply"));
        assert_eq!(l.get("VERSION"), Some("3.1"));
        l.expect_ok("HELLO", "REPLY").unwrap();

        // Base64 padding stays in the value: only the first '=' splits.
        let l = Line::parse("SESSION STATUS RESULT=OK DESTINATION=abc~-==");
        assert_eq!(l.get("destination"), Some("abc~-=="));

        let l = Line::parse(r#"SESSION STATUS RESULT=I2P_ERROR MESSAGE="tunnel \"build\" failed""#);
        let e = l.expect_ok("SESSION", "STATUS").unwrap_err();
        assert_eq!(e.to_string(), r#"I2P_ERROR: tunnel "build" failed"#);

        let l = Line::parse("STREAM STATUS RESULT=CANT_REACH_PEER");
        assert_eq!(
            l.expect_ok("STREAM", "STATUS").unwrap_err().to_string(),
            "CANT_REACH_PEER"
        );
        assert!(
            Line::parse("NAMING REPLY RESULT=OK")
                .expect_ok("STREAM", "STATUS")
                .is_err()
        );
        assert!(
            Line::parse("STREAM STATUS")
                .expect_ok("STREAM", "STATUS")
                .is_err()
        );

        let l = Line::parse("  PING   12345 ");
        assert_eq!(l.words, vec!["PING", "12345"]);
    }

    #[test]
    fn quotes_values_that_need_it() {
        assert_eq!(quote("abc"), "abc");
        assert_eq!(quote("a b"), "\"a b\"");
        assert_eq!(quote(r#"a"b"#), r#""a\"b""#);
        let l = Line::parse(&format!("X Y K={}", quote(r#"a "b" \c"#)));
        assert_eq!(l.get("K"), Some(r#"a "b" \c"#));
    }

    #[tokio::test]
    async fn reads_a_line_and_leaves_the_rest() {
        let data = b"STREAM STATUS RESULT=OK\r\n\x13BitTorrent".to_vec();
        let mut r = &data[..];
        assert_eq!(read_line(&mut r).await.unwrap(), "STREAM STATUS RESULT=OK");
        assert_eq!(r, b"\x13BitTorrent");
        let mut empty: &[u8] = b"no newline";
        assert!(read_line(&mut empty).await.is_err());
    }
}
