//! BEP 52 metainfo against libtorrent's test torrents (`test/test_torrents` in libtorrent
//! RC_2_0, kept in `src/resources/test/v2`), with libtorrent's expectations from
//! `test/test_torrent_info.cpp`.

use buffers::ByteBuf;

use crate::torrent_metainfo::{
    TorrentMetaV1Borrowed, ValidatedTorrentMetaV1Info, torrent_from_bytes,
};

macro_rules! fixture {
    ($name:literal) => {
        include_bytes!(concat!("../resources/test/v2/", $name, ".torrent")).as_slice()
    };
}

fn load(
    bytes: &[u8],
) -> crate::Result<(
    TorrentMetaV1Borrowed<'_>,
    ValidatedTorrentMetaV1Info<ByteBuf<'_>>,
)> {
    let t = torrent_from_bytes(bytes).map_err(|_| crate::Error::V2InvalidTorrent)?;
    let mut v = t.info.data.clone().validate()?;
    v.attach_piece_layers(t.piece_layers.as_ref())?;
    Ok((t, v))
}

fn hex(b: &[u8]) -> String {
    hex::encode(b)
}

#[test]
fn v2_single_file_hybrid() {
    let (t, v) = load(fixture!("v2")).unwrap();
    assert_eq!(
        t.info_hash_v2.unwrap().as_string(),
        "597b180c1a170a585dfc5e85d834d69013ceda174b8f357d5bb1a0ca509faf0a"
    );
    // It has v1 pieces too, so it is known by its SHA-1 hash.
    assert_eq!(
        t.info_hash.as_string(),
        "c14199bbec64d0e9e439aa3b6b7639e666b86eca"
    );
    assert!(v.has_v1_hashes());
    let files: Vec<_> = v.iter_file_details().collect();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].filename.to_string(), "test64K");
    assert_eq!(files[0].len, 65536);
    let v2 = v.v2().unwrap();
    assert!(v2.hybrid);
    assert_eq!(
        hex(&v2.files[0].root),
        "60aae9c7b428f87e0713e88229e18f0adf12cd7b22a0dd8a92bb2485eb7af242"
    );
    assert!(v2.has_all_layers());
}

#[test]
fn v2_only_single_file() {
    let (t, v) = load(fixture!("v2_only")).unwrap();
    let v2_hash = t.info_hash_v2.unwrap();
    assert_eq!(
        v2_hash.as_string(),
        "95e04d0c4bad94ab206efa884666fd89777dbe4f7bd9945af1829037a85c6192"
    );
    assert_eq!(t.info_hash, v2_hash.truncate_for_dht());
    assert!(!v.has_v1_hashes());
    assert!(v.info().files.is_none());
    assert_eq!(v.info().length, Some(1048576));
    assert_eq!(v.lengths().total_pieces(), 16);
    let f = &v.v2().unwrap().files[0];
    assert_eq!(
        hex(&f.root),
        "515ea9181744b817744ded9d2e8e9dc6a8450c0b0c52e24b5077f302ffbd9008"
    );
    assert_eq!((f.first_piece, f.num_pieces), (0, 16));
    assert!(f.layer.is_some());
    assert_eq!(f.piece_hash(3).map(|h| h.len()), Some(32));
    assert_eq!(f.piece_hash(16), None);
}

#[test]
fn v2_multipiece_hybrid() {
    let (t, v) = load(fixture!("v2_multipiece_file")).unwrap();
    assert_eq!(
        t.info_hash_v2.unwrap().as_string(),
        "108ac2c3718ce722e6896edc56c4afa98f1d711ecaace7aad74fca418ebd03de"
    );
    assert!(v.v2().unwrap().has_all_layers());
}

#[test]
fn v2_pure_multi_file_gets_pad_files() {
    let (t, v) = load(fixture!("v2_multiple_files")).unwrap();
    assert!(!v.has_v1_hashes());
    assert_eq!(t.info_hash, t.info_hash_v2.unwrap().truncate_for_dht());
    let files: Vec<_> = v.iter_file_details().collect();
    let real: Vec<_> = files.iter().filter(|f| !f.attrs().padding).collect();
    assert_eq!(
        real.iter()
            .map(|f| f.filename.to_string())
            .collect::<Vec<_>>(),
        ["stress_test0", "stress_test1", "stress_test2"]
    );
    // stress_test0 is a whole number of pieces, stress_test1 isn't: one pad, none at the end.
    let pads: Vec<_> = files
        .iter()
        .filter(|f| f.attrs().padding)
        .map(|f| f.len)
        .collect();
    assert_eq!(pads, [1048576 - 200]);
    let v2 = v.v2().unwrap();
    assert_eq!(
        v2.files
            .iter()
            .map(|f| (f.first_piece, f.num_pieces))
            .collect::<Vec<_>>(),
        [(0, 1000), (1000, 1001), (2001, 1001)]
    );
    assert!(v2.has_all_layers());
    assert_eq!(v.lengths().total_pieces(), 3002);
    assert_eq!(v2.file_for_piece(1500).unwrap().file_index, 1);
    // A multi-file torrent keeps its name as the folder.
    assert_eq!(v.name().as_deref(), Some("test"));
}

#[test]
fn v2_hybrid_torrents() {
    for bytes in [fixture!("v2_hybrid"), fixture!("v2_hybrid-missing-tailpad")] {
        let (t, v) = load(bytes).unwrap();
        assert!(t.info_hash_v2.is_some());
        assert!(v.has_v1_hashes());
        let v2 = v.v2().unwrap();
        assert!(v2.hybrid && v2.has_all_layers());
        assert_eq!(v2.files.len(), 9);
    }
    let (t, _) = load(fixture!("v2_hybrid")).unwrap();
    assert_eq!(
        t.info_hash.as_string(),
        "514c76c1f27ec61ca8b37851bcd1cbf0b26cf120"
    );
    assert_eq!(
        t.info_hash_v2.unwrap().as_string(),
        "518fbaf39b37020c896e8768a967da6d76bbd5ef7a02c761021b65a72c6cfa11"
    );
}

#[test]
fn v2_hybrid_with_empty_files() {
    for bytes in [
        fixture!("empty-files-1"),
        fixture!("empty-files-2"),
        fixture!("empty-files-3"),
        fixture!("empty-files-4"),
        fixture!("empty-files-5"),
    ] {
        let (_, v) = load(bytes).unwrap();
        let v2 = v.v2().unwrap();
        assert_eq!(v2.files.len(), 2);
        assert!(v2.has_all_layers());
    }
}

#[test]
fn v2_missing_piece_layers_are_allowed() {
    // As with a magnet link, the layers then come from peers.
    let (_, v) = load(fixture!("v2_no_piece_layers")).unwrap();
    assert!(!v.v2().unwrap().has_all_layers());
    let (_, v) = load(fixture!("v2_incomplete_piece_layer")).unwrap();
    assert!(!v.v2().unwrap().has_all_layers());
    let (_, v) = load(fixture!("v2_identical_files")).unwrap();
    assert!(v.v2().unwrap().has_all_layers());
    let (_, v) = load(fixture!("v2_symlinks")).unwrap();
    assert!(v.v2().is_some());
}

#[test]
fn v2_invalid_torrents_are_rejected() {
    let bad: &[(&str, &[u8])] = &[
        (
            "v2_mismatching_metadata",
            fixture!("v2_mismatching_metadata"),
        ),
        ("v2_bad_file_alignment", fixture!("v2_bad_file_alignment")),
        ("v2_no_power2_piece", fixture!("v2_no_power2_piece")),
        ("v2_piece_size", fixture!("v2_piece_size")),
        ("v2_invalid_piece_layer", fixture!("v2_invalid_piece_layer")),
        (
            "v2_invalid_piece_layer_root",
            fixture!("v2_invalid_piece_layer_root"),
        ),
        (
            "v2_unknown_piece_layer_entry",
            fixture!("v2_unknown_piece_layer_entry"),
        ),
        (
            "v2_invalid_piece_layer_size",
            fixture!("v2_invalid_piece_layer_size"),
        ),
        (
            "v2_non_multiple_piece_layer",
            fixture!("v2_non_multiple_piece_layer"),
        ),
        (
            "v2_piece_layer_invalid_file_hash",
            fixture!("v2_piece_layer_invalid_file_hash"),
        ),
        (
            "v2_same_root_multi_piece",
            fixture!("v2_same_root_multi_piece"),
        ),
        ("v2_zero_root", fixture!("v2_zero_root")),
        ("v2_zero_root_small", fixture!("v2_zero_root_small")),
        ("v2_large_offset", fixture!("v2_large_offset")),
        ("v2_empty_filename", fixture!("v2_empty_filename")),
        ("v2_invalid_file", fixture!("v2_invalid_file")),
    ];
    let mut accepted = Vec::new();
    for (name, bytes) in bad {
        if load(bytes).is_ok() {
            accepted.push(*name);
        }
    }
    assert!(
        accepted.is_empty(),
        "accepted invalid torrents: {accepted:?}"
    );
}

#[test]
fn v2_reserialize_info_keeps_hash() {
    use crate::torrent_metainfo::TorrentMetaV1Info;
    for bytes in [
        fixture!("v2_only"),
        fixture!("v2_hybrid"),
        fixture!("empty-files-2"),
    ] {
        let t = torrent_from_bytes(bytes).unwrap();
        let mut out = Vec::new();
        bencode::bencode_serialize_to_writer(&t.info.data, &mut out).unwrap();
        assert_eq!(out, t.info.raw_bytes.0, "info dict round trip");
        let again: TorrentMetaV1Info<ByteBuf> = bencode::from_bytes(&out).unwrap();
        assert_eq!(again, t.info.data);
    }
}

/// A pure v2 torrent can declare any number of pieces (no pieces string bounds it): one file
/// of (2^31 - 1) * 16 KiB with 16 KiB pieces must be refused when validated, before anything
/// is sized by its piece count (libtorrent's `max_pieces`).
fn huge_v2(pieces: u64) -> Vec<u8> {
    let length = pieces * 16384;
    let mut b = format!("d4:infod9:file treed1:ad0:d6:lengthi{length}e11:pieces root32:").into_bytes();
    b.extend_from_slice(&[7u8; 32]);
    b.extend_from_slice(b"eee12:meta versioni2e4:name1:a12:piece lengthi16384eee");
    b
}

#[test]
fn v2_too_many_pieces_is_refused() {
    let bytes = huge_v2((1 << 31) - 1);
    assert!(bytes.len() < 200);
    let t = torrent_from_bytes(&bytes).unwrap();
    assert!(matches!(
        t.info.data.clone().validate(),
        Err(crate::Error::BadTorrentTooManyPieces)
    ));
    // libtorrent's limit itself is fine, one more piece is not.
    let max = crate::torrent_metainfo::MAX_PIECES as u64;
    let ok = huge_v2(max);
    assert!(torrent_from_bytes(&ok).unwrap().info.data.clone().validate().is_ok());
    let over = huge_v2(max + 1);
    assert!(matches!(
        torrent_from_bytes(&over).unwrap().info.data.clone().validate(),
        Err(crate::Error::BadTorrentTooManyPieces)
    ));
}

/// A v1 torrent is bounded by its pieces string (20 bytes a piece, inside the metadata size
/// cap), so the v2 piece cap does not apply: one with more than `MAX_PIECES` pieces loads.
#[test]
fn v1_above_the_v2_piece_cap_still_loads() {
    let pieces = crate::torrent_metainfo::MAX_PIECES as u64 + 1;
    let length = pieces * 16384;
    let n = usize::try_from(pieces * 20).unwrap();
    let mut b = format!("d4:infod6:lengthi{length}e4:name1:a12:piece lengthi16384e6:pieces{n}:")
        .into_bytes();
    b.resize(b.len() + n, 3u8);
    b.extend_from_slice(b"ee");
    let t = torrent_from_bytes(&b).unwrap();
    let v = t.info.data.clone().validate().unwrap();
    assert_eq!(u64::from(v.lengths().total_pieces()), pieces);
}
