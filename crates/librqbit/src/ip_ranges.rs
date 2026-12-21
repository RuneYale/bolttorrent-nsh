use anyhow::{Context, Result};
use async_compression::tokio::bufread::GzipDecoder;
use futures::TryStreamExt;
use intervaltree::IntervalTree;
use std::iter::empty;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ops::Range;
use std::path::Path;
use std::str::FromStr;
use tokio::io::{AsyncBufRead, AsyncRead};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt},
    io::BufReader,
};
use tokio_util::io::StreamReader;
use tracing::trace;
use url::Url;

struct IntervalTreeWithSize<T> {
    t: IntervalTree<T, ()>,
    len: usize,
}

fn interval_tree<T: Clone + Ord>(it: impl Iterator<Item = Range<T>>) -> IntervalTreeWithSize<T> {
    let mut len = 0;
    let t = IntervalTree::from_iter(it.map(|r| {
        len += 1;
        (r, ())
    }));
    IntervalTreeWithSize { t, len }
}

pub struct IpRanges {
    // We could store only one interval tree, but splitting them takes less memory,
    // as IpAddr is 17 bytes, Ipv4Addr is only 4 bytes (the majority of ranges).
    v4: IntervalTreeWithSize<Ipv4Addr>,
    v6: IntervalTreeWithSize<Ipv6Addr>,
}

impl Default for IpRanges {
    fn default() -> Self {
        Self {
            v4: interval_tree(empty()),
            v6: interval_tree(empty()),
        }
    }
}

impl IpRanges {
    pub fn new(
        v4_ranges: impl IntoIterator<Item = Range<Ipv4Addr>>,
        v6_ranges: impl IntoIterator<Item = Range<Ipv6Addr>>,
    ) -> Self {
        Self {
            v4: interval_tree(v4_ranges.into_iter()),
            v6: interval_tree(v6_ranges.into_iter()),
        }
    }

    pub fn len(&self) -> usize {
        self.v4.len + self.v6.len
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// BoltTorrent: the ranges as a list [`Self::load_from_bytes`] reads, a line for each.
    pub fn to_text(&self) -> String {
        use std::fmt::Write;
        let mut s = String::with_capacity(self.len() * 32);
        for e in self.v4.t.iter() {
            let last = Ipv4Addr::from_bits(e.range.end.to_bits().saturating_sub(1));
            let _ = writeln!(s, "{}-{last}", e.range.start);
        }
        for e in self.v6.t.iter() {
            let last = Ipv6Addr::from_bits(e.range.end.to_bits().saturating_sub(1));
            let _ = writeln!(s, "{}-{last}", e.range.start);
        }
        s
    }

    /// BoltTorrent: reads a list from memory.
    pub async fn load_from_bytes(mut bytes: &[u8]) -> Result<Self> {
        Self::create_from_stream(&mut bytes).await
    }

    /// Loads a list from an http(s) or file:// URL or a local path. The HTTP request uses a
    /// client of its own on the system's routing, never a session's (bound or proxied) client.
    pub async fn load(source: &str) -> Result<Self> {
        let source = source.trim();
        let lower = source.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            let client = reqwest::Client::builder()
                .user_agent(crate::client_name_and_version())
                .build()
                .context("error building HTTP client")?;
            return Self::load_from_url(&client, source).await;
        }
        if lower.starts_with("file://") {
            return Self::load_from_url(&reqwest::Client::new(), source).await;
        }
        Self::load_from_file(source)
            .await
            .with_context(|| format!("error reading {source}"))
    }

    pub async fn load_from_url(client: &reqwest::Client, url: &str) -> Result<Self> {
        let parsed_url = Url::parse(url).context("failed to parse URL")?;

        if parsed_url.scheme() == "file" {
            let path = parsed_url
                .to_file_path()
                .ok()
                .context("failed to convert file URL to path")?;
            return Self::load_from_file(path).await;
        }

        let response = client
            .get(parsed_url)
            .send()
            .await
            .context("error fetching list")?;
        if !response.status().is_success() {
            anyhow::bail!("error fetching list: HTTP {}", response.status());
        }

        let mut reader = StreamReader::new(response.bytes_stream().map_err(std::io::Error::other));
        let bl = Self::create_from_stream(&mut reader).await?;
        Ok(bl)
    }

    pub async fn load_from_file<P: AsRef<Path>>(path: P) -> Result<Self> {
        let mut file = tokio::fs::File::open(path).await?;
        Self::create_from_stream(&mut file).await
    }

    async fn create_from_stream(reader: &mut (dyn AsyncRead + Unpin + Send)) -> Result<Self> {
        let mut peek_bytes = [0u8; 2];
        let mut reader = tokio::io::BufReader::new(reader);

        // Peek the first bytes by filling buffer
        let buffer = reader.fill_buf().await?;
        if buffer.len() >= 2 {
            peek_bytes.copy_from_slice(&buffer[0..2]);
        } else {
            anyhow::bail!("content too short: not enough data to determine compression");
        }

        // Check for Gzip magic bytes
        let is_gzip = peek_bytes == [0x1F, 0x8B];

        if is_gzip {
            trace!("detected gzip stream, decompressing");
            Self::create_from_decoded_stream(&mut BufReader::new(GzipDecoder::new(reader))).await
        } else {
            trace!("plain text file detected.");
            Self::create_from_decoded_stream(&mut reader).await
        }
    }

    async fn create_from_decoded_stream(
        reader: &mut (dyn AsyncBufRead + Unpin + Send),
    ) -> Result<Self> {
        let mut v4 = Vec::new();
        let mut v6 = Vec::new();
        // BoltTorrent: not endless.
        let reader = &mut BufReader::new(reader.take(MAX_LIST as u64));

        let mut line = String::new();

        while read_line_lossy(reader, &mut line).await? {
            match parse_ip_range(&line) {
                Some(IpRange::V4(r)) => {
                    v4.push(r);
                }
                Some(IpRange::V6(r)) => {
                    v6.push(r);
                }
                None => {
                    tracing::debug!(line, "couldn't parse line");
                }
            }
            line.clear();
        }

        Ok(Self::new(v4, v6))
    }

    pub fn has(&self, ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(a) => self.v4.t.query_point(a).next().is_some(),
            IpAddr::V6(a) => self.v6.t.query_point(a).next().is_some(),
        }
    }
}

/// BoltTorrent: the most of a list that is read (unpacked).
const MAX_LIST: usize = 256 * 1024 * 1024;
/// BoltTorrent: the most of a line that is read.
const MAX_LINE: usize = 64 * 1024;

/// BoltTorrent: the next line; false at the end. Many lists hold names that are not UTF-8, and
/// `read_line` refused the whole list for one of them.
async fn read_line_lossy(
    reader: &mut (dyn AsyncBufRead + Unpin + Send),
    line: &mut String,
) -> Result<bool> {
    let mut bytes = Vec::new();
    let n = reader
        .take(MAX_LINE as u64)
        .read_until(b'\n', &mut bytes)
        .await?;
    if n == MAX_LINE {
        anyhow::bail!("this is not a list of addresses: a line is longer than {MAX_LINE} bytes");
    }
    line.push_str(&String::from_utf8_lossy(&bytes));
    Ok(n > 0)
}

#[derive(Debug, PartialEq, Eq)]
enum IpRange {
    V4(Range<Ipv4Addr>),
    V6(Range<Ipv6Addr>),
}

impl IpRange {
    /// From the first to the last address, both included.
    fn new(first: IpAddr, last: IpAddr) -> Option<Self> {
        match (first, last) {
            (IpAddr::V4(a), IpAddr::V4(b)) if a <= b => {
                let end = Ipv4Addr::from_bits(b.to_bits().saturating_add(1));
                Some(IpRange::V4(a..end))
            }
            (IpAddr::V6(a), IpAddr::V6(b)) if a <= b => {
                let end = Ipv6Addr::from_bits(b.to_bits().saturating_add(1));
                Some(IpRange::V6(a..end))
            }
            _ => None,
        }
    }
}

/// An address; the numbers of an IPv4 one may have leading zeros (eMule's lists write
/// `001.002.004.000`).
fn parse_ip(s: &str) -> Option<IpAddr> {
    let s = s.trim();
    if let Ok(ip) = IpAddr::from_str(s) {
        return Some(ip);
    }
    let mut octets = [0u8; 4];
    let mut parts = s.split('.');
    for octet in &mut octets {
        let part = parts.next().filter(|p| p.len() <= 3)?;
        *octet = part.parse::<u8>().ok()?;
    }
    parts.next().is_none().then_some(IpAddr::from(octets))
}

/// `a-b`, with or without spaces.
fn parse_from_to(s: &str) -> Option<IpRange> {
    let (first, last) = s.split_once('-')?;
    IpRange::new(parse_ip(first)?, parse_ip(last)?)
}

/// `a-b`, `a/24` or a single address.
fn parse_addresses(s: &str) -> Option<IpRange> {
    if let Some(range) = parse_from_to(s) {
        return Some(range);
    }
    let Some((ip, prefix)) = s.split_once('/') else {
        let ip = parse_ip(s)?;
        return IpRange::new(ip, ip);
    };
    let prefix: u32 = prefix.trim().parse().ok()?;
    match parse_ip(ip)? {
        IpAddr::V4(ip) => {
            let host = u32::MAX.checked_shr(prefix).unwrap_or(0);
            let first = ip.to_bits() & !host;
            let last = Ipv4Addr::from_bits(first | host);
            (prefix <= 32).then(|| IpRange::new(Ipv4Addr::from_bits(first).into(), last.into()))?
        }
        IpAddr::V6(ip) => {
            let host = u128::MAX.checked_shr(prefix).unwrap_or(0);
            let first = ip.to_bits() & !host;
            let last = Ipv6Addr::from_bits(first | host);
            (prefix <= 128).then(|| IpRange::new(Ipv6Addr::from_bits(first).into(), last.into()))?
        }
    }
}

fn parse_ip_range(line: &str) -> Option<IpRange> {
    let line = line.trim();
    if line.starts_with('#') || line.is_empty() {
        return None;
    }

    // eMule's ipfilter.dat: "a - b , access level , name"; a level over 127 lets them through.
    // Or addresses alone.
    let mut fields = line.split(',');
    if let Some(range) = fields.next().and_then(parse_addresses) {
        let level = fields.next().and_then(|l| l.trim().parse::<u32>().ok());
        return (level.unwrap_or(0) <= 127).then_some(range);
    }
    // P2P (PeerGuardian): "name:a-b". The name may have colons, and so do IPv6 addresses.
    line.match_indices(':')
        .find_map(|(i, _)| parse_from_to(&line[i + 1..]))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use crate::tests::test_util::setup_test_logging;

    use super::*;
    use async_compression::tokio::write::GzipEncoder;
    use tokio::io::AsyncWriteExt;

    const LIST: &[u8] = br#"
    # test
    local:192.168.1.1-192.168.1.255
    localv6:2001:db8::1-2001:db8::ffff
    "#;

    #[tokio::test]
    async fn test_list_gzipped() -> Result<()> {
        let mut gzipped_list = Vec::new();
        {
            let mut encoder = GzipEncoder::new(&mut gzipped_list);
            encoder.write_all(LIST).await.unwrap();
            encoder.flush().await.unwrap();
            encoder.shutdown().await.unwrap();
        }
        let list = IpRanges::create_from_stream(&mut Cursor::new(gzipped_list)).await?;
        assert!(list.has("192.168.1.1".parse().unwrap()));
        assert!(!list.has("8.8.8.8".parse().unwrap()));

        Ok(())
    }

    #[tokio::test]
    async fn test_list_plaintext() -> Result<()> {
        let list = IpRanges::create_from_stream(&mut Cursor::new(LIST)).await?;
        assert!(list.has("192.168.1.1".parse().unwrap()));
        assert!(!list.has("8.8.8.8".parse().unwrap()));

        Ok(())
    }

    #[tokio::test]
    async fn test_list_from_plaintext_file() -> Result<()> {
        // Create a temporary file
        let mut temp_file = tokio::fs::File::create("temp_list.txt").await?;
        tokio::io::AsyncWriteExt::write_all(&mut temp_file, LIST).await?;
        // the write goes on in the background until it is flushed
        tokio::io::AsyncWriteExt::flush(&mut temp_file).await?;
        drop(temp_file); // Close the file

        // Load the list from the file
        let list = IpRanges::load_from_file("temp_list.txt").await?;

        // Verify the list
        assert!(list.has("192.168.1.1".parse().unwrap()));
        assert!(!list.has("8.8.8.8".parse().unwrap()));
        assert!(list.has("2001:db8::1".parse().unwrap()));
        assert!(!list.has("2001:4860:4860::8888".parse().unwrap()));

        // Clean up the temporary file
        tokio::fs::remove_file("temp_list.txt").await?;

        Ok(())
    }

    #[test]
    fn every_kind_of_line_is_read() {
        let v4 = |line: &str, first: &str, after: &str| {
            let want = IpRange::V4(first.parse().unwrap()..after.parse().unwrap());
            assert_eq!(parse_ip_range(line), Some(want), "{line}");
        };
        v4("Some: name - x:1.2.4.0-1.2.4.255", "1.2.4.0", "1.2.5.0");
        v4(
            "001.002.004.000 - 001.002.004.255 , 000 , Some name",
            "1.2.4.0",
            "1.2.5.0",
        );
        v4("1.2.4.0-1.2.4.9", "1.2.4.0", "1.2.4.10");
        v4("1.2.4.7/24", "1.2.4.0", "1.2.5.0");
        v4("1.2.4.7", "1.2.4.7", "1.2.4.8");
        assert!(matches!(parse_ip_range("0.0.0.0/0"), Some(IpRange::V4(_))));
        let v6 = |line: &str| {
            let want = IpRange::V6("2001:db8::".parse().unwrap()..("2001:db8::1:0".parse().unwrap()));
            assert_eq!(parse_ip_range(line), Some(want), "{line}");
        };
        v6("name:2001:db8::-2001:db8::ffff");
        v6("2001:db8:: - 2001:db8::ffff , 100 , name");
        v6("2001:db8::/112");
        for none in [
            "",
            "# 1.2.3.4",
            "name",
            "name:",
            "1.2.3",
            "1.2.3.4.5",
            "1.2.3.256",
            "1.2.3.9-1.2.3.4",
            "1.2.3.4/33",
            // eMule lets these through.
            "001.002.004.000 - 001.002.004.255 , 128 , friends",
        ] {
            assert_eq!(parse_ip_range(none), None, "{none}");
        }
    }

    /// One name in Latin-1 does not refuse the list, and the list written out again is the same.
    #[tokio::test]
    async fn a_list_with_odd_bytes_is_read_and_written_again() {
        let list = b"Universit\xe9:1.2.4.0-1.2.4.255\r\nv6:2001:db8::1-2001:db8::2\r\n10.0.0.0/8";
        let list = IpRanges::load_from_bytes(list).await.unwrap();
        assert_eq!(list.len(), 3);
        let again = IpRanges::load_from_bytes(list.to_text().as_bytes()).await.unwrap();
        for list in [list, again] {
            assert_eq!(list.len(), 3);
            for (ip, has) in [
                ("1.2.4.255", true),
                ("1.2.5.0", false),
                ("10.255.255.255", true),
                ("11.0.0.0", false),
                ("2001:db8::2", true),
                ("2001:db8::3", false),
            ] {
                assert_eq!(list.has(ip.parse().unwrap()), has, "{ip}");
            }
        }
        assert!(IpRanges::load_from_bytes(&[b'a'; 100_000]).await.is_err());
    }

    #[test]
    fn test_list_empty() {
        let list = IpRanges::default();
        assert!(!list.has("127.0.0.1".parse().unwrap()));
        assert!(!list.has("::1".parse().unwrap()));
    }

    #[test]
    fn test_manual_ranges() {
        // Add IPv4 range
        let start_v4: Ipv4Addr = "192.168.0.0".parse().unwrap();
        let end_v4: Ipv4Addr = "192.168.255.255".parse().unwrap();
        let ipv4_range = start_v4..end_v4;

        // Add IPv6 range
        let start_v6: Ipv6Addr = "2001:db8::".parse().unwrap();
        let end_v6: Ipv6Addr = "2001:db8::ffff".parse().unwrap();
        let ipv6_range = start_v6..end_v6;

        let list = IpRanges::new(Some(ipv4_range), Some(ipv6_range));
        // Test IPv4 addresses
        assert!(list.has("192.168.1.1".parse().unwrap()));
        assert!(!list.has("10.0.0.1".parse().unwrap()));

        // Test IPv6 addresses
        assert!(list.has("2001:db8::1".parse().unwrap()));
        assert!(!list.has("2001:db9::1".parse().unwrap()));
    }

    #[ignore]
    #[tokio::test]
    async fn test_list_real_url() {
        setup_test_logging();
        let client = reqwest::Client::new();
        let _ = IpRanges::load_from_url(&client, "https://raw.githubusercontent.com/Naunter/BT_BlockLists/refs/heads/master/bt_blocklists.gz")
            .await
            .unwrap();
    }
}
