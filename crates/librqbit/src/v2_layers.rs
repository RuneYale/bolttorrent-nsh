//! BEP 52 piece layers in the session: which torrents still need them, and putting fetched
//! layers into a torrent's metadata and its .torrent bytes (so they are saved with it).

use anyhow::Context;
use buffers::ByteBuf;
use bytes::Bytes;

use crate::torrent_state::TorrentMetadata;

/// A pure v2 torrent with a file whose piece layer is unknown: its pieces can't be checked
/// until the layer comes from a peer. (A hybrid torrent is checked by its v1 hashes.)
pub(crate) fn needs_piece_layers(m: &TorrentMetadata) -> bool {
    m.info
        .v2()
        .is_some_and(|v2| !m.info.has_v1_hashes() && !v2.has_all_layers())
}

/// Takes fetched layers into the metadata (each checked against its root) and rewrites the
/// .torrent bytes with a complete `piece layers` dictionary.
pub(crate) fn apply_piece_layers(
    m: &mut TorrentMetadata,
    layers: Vec<([u8; 32], Vec<[u8; 32]>)>,
) -> anyhow::Result<()> {
    for (root, layer) in layers {
        m.info
            .set_piece_layer(&root, layer)
            .context("a peer sent a bad piece layer")?;
    }
    let all = m.info.v2().map(|v| v.piece_layers()).unwrap_or_default();
    m.torrent_bytes = torrent_bytes_with_piece_layers(&m.torrent_bytes, &m.info_bytes, &all)?;
    Ok(())
}

/// The .torrent file with its `piece layers` replaced. The info dict is copied byte for byte
/// (its hash must not change); the other keys are written back as they were.
pub(crate) fn torrent_bytes_with_piece_layers(
    torrent_bytes: &[u8],
    info_bytes: &[u8],
    layers: &[([u8; 32], Vec<u8>)],
) -> anyhow::Result<Bytes> {
    let top = bencode::dyn_from_bytes::<ByteBuf>(torrent_bytes)
        .map_err(|e| anyhow::anyhow!("error decoding the torrent: {e}"))?;
    let bencode::BencodeValue::Dict(top) = top else {
        anyhow::bail!("a .torrent file must be a dictionary");
    };
    let mut keys: Vec<&[u8]> = top
        .keys()
        .map(|k| k.0)
        .filter(|k| *k != b"info" && *k != b"piece layers")
        .chain([&b"info"[..]])
        .chain((!layers.is_empty()).then_some(&b"piece layers"[..]))
        .collect();
    keys.sort_unstable();

    fn bstr(out: &mut Vec<u8>, b: &[u8]) {
        out.extend_from_slice(format!("{}:", b.len()).as_bytes());
        out.extend_from_slice(b);
    }

    let mut out = Vec::with_capacity(torrent_bytes.len() + 64);
    out.push(b'd');
    for k in keys {
        bstr(&mut out, k);
        match k {
            b"info" => out.extend_from_slice(info_bytes),
            b"piece layers" => {
                out.push(b'd');
                for (root, layer) in layers {
                    bstr(&mut out, root);
                    bstr(&mut out, layer);
                }
                out.push(b'e');
            }
            other => {
                let v = top.get(&ByteBuf(other)).unwrap();
                bencode::bencode_serialize_to_writer(v, &mut out)?;
            }
        }
    }
    out.push(b'e');
    Ok(out.into())
}

#[cfg(test)]
mod tests {
    use librqbit_core::torrent_metainfo::torrent_from_bytes;

    use super::torrent_bytes_with_piece_layers;

    #[test]
    fn piece_layers_are_spliced_in_without_touching_info() {
        let orig =
            include_bytes!("../../librqbit_core/src/resources/test/v2/v2_only.torrent").as_slice();
        let t = torrent_from_bytes(orig).unwrap();
        let info = t.info.raw_bytes.0;
        let layers: Vec<([u8; 32], Vec<u8>)> = t
            .piece_layers
            .as_ref()
            .unwrap()
            .0
            .iter()
            .map(|(k, v)| (k.0.try_into().unwrap(), v.0.to_vec()))
            .collect();
        // Without layers, then with them back: the same file as before.
        let stripped = torrent_bytes_with_piece_layers(orig, info, &[]).unwrap();
        assert!(
            torrent_from_bytes(&stripped)
                .unwrap()
                .piece_layers
                .is_none()
        );
        let again = torrent_bytes_with_piece_layers(&stripped, info, &layers).unwrap();
        assert_eq!(&again[..], orig);
        assert_eq!(torrent_from_bytes(&again).unwrap().info_hash, t.info_hash);
    }
}
