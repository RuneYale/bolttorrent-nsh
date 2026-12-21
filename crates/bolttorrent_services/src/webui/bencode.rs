//! Just enough bencode to read what the engine does not hand out about a .torrent file: the
//! piece hashes (`torrents/pieceHashes`).

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<Value>),
    Dict(Vec<(Vec<u8>, Value)>),
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Dict(items) => items
                .iter()
                .find(|(k, _)| k == key.as_bytes())
                .map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Bytes(b) => Some(b),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Value::Int(i) => out.extend_from_slice(format!("i{i}e").as_bytes()),
            Value::Bytes(b) => {
                out.extend_from_slice(format!("{}:", b.len()).as_bytes());
                out.extend_from_slice(b);
            }
            Value::List(l) => {
                out.push(b'l');
                for v in l {
                    v.encode(out);
                }
                out.push(b'e');
            }
            Value::Dict(d) => {
                out.push(b'd');
                let mut items: Vec<_> = d.iter().collect();
                items.sort_by(|a, b| a.0.cmp(&b.0));
                for (k, v) in items {
                    Value::Bytes(k.clone()).encode(out);
                    v.encode(out);
                }
                out.push(b'e');
            }
        }
    }
}

const MAX_DEPTH: usize = 64;

pub fn parse(data: &[u8]) -> Option<Value> {
    let mut pos = 0;
    let v = value(data, &mut pos, 0)?;
    Some(v)
}

fn value(d: &[u8], pos: &mut usize, depth: usize) -> Option<Value> {
    if depth > MAX_DEPTH {
        return None;
    }
    match *d.get(*pos)? {
        b'i' => {
            let end = d[*pos..].iter().position(|&c| c == b'e')? + *pos;
            let n = std::str::from_utf8(&d[*pos + 1..end]).ok()?.parse().ok()?;
            *pos = end + 1;
            Some(Value::Int(n))
        }
        b'l' => {
            *pos += 1;
            let mut list = Vec::new();
            while *d.get(*pos)? != b'e' {
                list.push(value(d, pos, depth + 1)?);
            }
            *pos += 1;
            Some(Value::List(list))
        }
        b'd' => {
            *pos += 1;
            let mut items = Vec::new();
            while *d.get(*pos)? != b'e' {
                let Value::Bytes(k) = value(d, pos, depth + 1)? else {
                    return None;
                };
                let v = value(d, pos, depth + 1)?;
                items.push((k, v));
            }
            *pos += 1;
            Some(Value::Dict(items))
        }
        b'0'..=b'9' => {
            let colon = d[*pos..].iter().position(|&c| c == b':')? + *pos;
            let len: usize = std::str::from_utf8(&d[*pos..colon]).ok()?.parse().ok()?;
            let start = colon + 1;
            let end = start.checked_add(len)?;
            let bytes = d.get(start..end)?.to_vec();
            *pos = end;
            Some(Value::Bytes(bytes))
        }
        _ => None,
    }
}

/// The SHA-1 of each piece, in hex.
pub fn piece_hashes(torrent: &[u8]) -> Option<Vec<String>> {
    let root = parse(torrent)?;
    let pieces = root.get("info")?.get("pieces")?.bytes()?;
    Some(
        pieces
            .chunks(20)
            .map(|c| c.iter().map(|b| format!("{b:02x}")).collect())
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_piece_hashes() {
        let info = Value::Dict(vec![
            (b"name".to_vec(), Value::Bytes(b"a.bin".to_vec())),
            (b"length".to_vec(), Value::Int(5)),
            (b"piece length".to_vec(), Value::Int(16384)),
            (b"pieces".to_vec(), Value::Bytes(vec![0xab; 40])),
        ]);
        let root = Value::Dict(vec![
            (b"info".to_vec(), info),
            (
                b"url-list".to_vec(),
                Value::List(vec![Value::Bytes(b"http://ws/".to_vec())]),
            ),
        ]);
        let mut bytes = Vec::new();
        root.encode(&mut bytes);
        let hashes = piece_hashes(&bytes).unwrap();
        assert_eq!(hashes.len(), 2);
        assert_eq!(hashes[0], "ab".repeat(20));
        assert!(parse(b"l1:a").is_none());
        assert!(parse(b"999999999999999999999:a").is_none());
    }
}
