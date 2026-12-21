use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    net::SocketAddr,
    sync::Arc,
};

use bencode::from_bytes;
use buffers::{ByteBuf, ByteBufOwned};
use bytes::Bytes;
use librqbit_core::{
    constants::CHUNK_SIZE,
    hash_id::{Id20, Id32},
    lengths::{ChunkInfo, last_element_size},
    merkle,
    torrent_metainfo::TorrentMetaV1Info,
};
use parking_lot::{Mutex, RwLock};
use peer_binary_protocol::{
    HashRequest, Handshake, Message,
    extended::{
        ExtendedMessage,
        handshake::ExtendedHandshake,
        ut_metadata::{UtMetadata, UtMetadataData},
    },
};
use sha1w::{ISha1, Sha1};
use tokio::sync::mpsc::UnboundedSender;
use tracing::trace;

use crate::{
    peer_connection::{
        PeerConnection, PeerConnectionHandler, PeerConnectionOptions, WriterRequest,
    },
    spawn_utils::BlockingSpawner,
    stream_connect::{ConnectionKind, StreamConnector},
};

/// Hashes asked for in one BEP 52 hash request (libtorrent's limit).
const HASHES_PER_REQUEST: u32 = 512;
/// Hash requests one peer has outstanding at once.
const LAYER_REQUEST_WINDOW: usize = 4;

/// BEP 52: a file whose piece layer we still need, and how to ask for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerNeed {
    pub root: [u8; 32],
    pub num_pieces: u32,
    pub piece_length: u32,
}

impl LayerNeed {
    /// The piece layer filled up to a power of two.
    fn width(&self) -> u32 {
        self.num_pieces.max(1).next_power_of_two()
    }

    /// Hashes per request: the whole layer when it fits in 512, else 512.
    fn per_request(&self) -> u32 {
        self.width().min(HASHES_PER_REQUEST)
    }

    /// The requests that fetch the whole layer.
    fn num_requests(&self) -> u32 {
        self.width() / self.per_request()
    }

    /// Request `i` of the layer: a chunk of hashes with proofs up to the root.
    fn request(&self, i: u32) -> HashRequest {
        let count = self.per_request();
        HashRequest {
            pieces_root: Id32::new(self.root),
            base_layer: merkle::piece_layer_level(self.piece_length),
            index: i * count,
            length: count,
            proof_layers: self.width().trailing_zeros().saturating_sub(1),
        }
    }

    #[cfg(test)]
    fn requests(&self) -> Vec<HashRequest> {
        (0..self.num_requests()).map(|i| self.request(i)).collect()
    }
}

/// The files of a pure v2 info dict that have no piece layer yet.
pub(crate) fn layer_needs(info: &TorrentMetaV1Info<ByteBufOwned>) -> Vec<LayerNeed> {
    if !info.is_v2() || info.has_v1_pieces() {
        return Vec::new();
    }
    let Ok(v) = info.clone().validate() else {
        return Vec::new();
    };
    let Some(v2) = v.v2() else {
        return Vec::new();
    };
    let mut needs: Vec<LayerNeed> = v2
        .missing_layers()
        .map(|f| LayerNeed {
            root: f.root,
            num_pieces: f.num_pieces,
            piece_length: v2.piece_length,
        })
        .collect();
    needs.sort_by_key(|n| n.root);
    needs.dedup_by_key(|n| n.root);
    needs
}

/// What a peer gave us: the info dict and, for a v2 torrent, the piece layers it lacked.
#[derive(Debug, Clone)]
pub struct FetchedMetainfo {
    pub info: TorrentMetaV1Info<ByteBufOwned>,
    pub info_bytes: ByteBufOwned,
    pub piece_layers: Vec<([u8; 32], Vec<[u8; 32]>)>,
}

/// Fetches the info dict from one peer (ut_metadata), then the missing BEP 52 piece layers.
/// The layers are shared by every peer asked for this torrent (`layers`); when they already
/// hold the info dict, only the layers are fetched.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn read_metainfo_from_peer(
    addr: SocketAddr,
    peer_id: Id20,
    info_hash: Id20,
    layers: Arc<SharedLayers>,
    peer_connection_options: Option<PeerConnectionOptions>,
    spawner: BlockingSpawner,
    connector: Arc<StreamConnector>,
    client_name_and_version: String,
) -> anyhow::Result<TorrentAndInfoBytes> {
    let (result_tx, result_rx) =
        tokio::sync::oneshot::channel::<Result<TorrentAndInfoBytes, bencode::DeserializeError>>();
    let (writer_tx, writer_rx) = tokio::sync::mpsc::unbounded_channel::<WriterRequest>();
    let handler = Handler {
        addr,
        info_hash,
        writer_tx,
        result_tx: Mutex::new(Some(result_tx)),
        locked: RwLock::new(None),
        layers,
        mine: Mutex::new(HashSet::new()),
        client_name_and_version,
    };
    let connection = PeerConnection::new(
        addr,
        info_hash,
        peer_id,
        handler,
        peer_connection_options,
        spawner,
        connector,
    );

    let result_reader = result_rx;
    let (_, brx) = tokio::sync::broadcast::channel(1);
    let connection_runner = async move { connection.manage_peer_outgoing(writer_rx, brx).await };

    tokio::select! {
        result = result_reader => Ok(result??),
        whatever = connection_runner => match whatever {
            Ok(_) => anyhow::bail!("connection runner completed first"),
            Err(e) => Err(e.into())
        }
    }
}

#[derive(Default)]
struct HandlerLocked {
    metadata_size: u32,
    total_pieces: usize,
    buffer: Vec<u8>,
    received_pieces: Vec<bool>,
}

impl HandlerLocked {
    fn new(metadata_size: u32) -> anyhow::Result<Self> {
        if metadata_size > 32 * 1024 * 1024 {
            anyhow::bail!("metadata size {} is too big", metadata_size);
        }
        let buffer = vec![0u8; metadata_size as usize];
        let total_pieces: usize = (metadata_size as u64)
            .div_ceil(CHUNK_SIZE as u64)
            .try_into()?;
        let received_pieces = vec![false; total_pieces];
        Ok(Self {
            metadata_size,
            received_pieces,
            buffer,
            total_pieces,
        })
    }
    fn piece_size(&self, index: u32) -> usize {
        if index as usize == self.total_pieces - 1 {
            last_element_size(self.metadata_size as u64, CHUNK_SIZE as u64)
                .try_into()
                .unwrap()
        } else {
            CHUNK_SIZE as usize
        }
    }
    fn record_piece(
        &mut self,
        d: &UtMetadataData<ByteBuf>,
        info_hash: &Id20,
    ) -> anyhow::Result<bool> {
        let piece = d.piece();
        if piece as usize >= self.total_pieces {
            anyhow::bail!("wrong index");
        }
        let offset = (piece * CHUNK_SIZE) as usize;
        let size = self.piece_size(piece);
        if d.len() != size {
            anyhow::bail!(
                "expected length of piece {} to be {}, but got {}",
                piece,
                size,
                d.len()
            );
        }
        if self.received_pieces[piece as usize] {
            anyhow::bail!("already received piece {}", piece);
        }
        d.copy_to_slice(&mut self.buffer[offset..offset + d.len()]);
        self.received_pieces[piece as usize] = true;

        if self.received_pieces.iter().all(|p| *p) {
            // check metadata: SHA-1 (v1, hybrid), or SHA-256 truncated to 20 bytes (BEP 52,
            // a torrent known only by its v2 hash).
            let mut hash = Sha1::new();
            hash.update(&self.buffer);
            if hash.finish() != info_hash.0
                && merkle::sha256(&self.buffer)[..20] != info_hash.0[..]
            {
                anyhow::bail!("info checksum invalid");
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

pub type TorrentAndInfoBytes = FetchedMetainfo;

/// One hash request of a layer: the file's root and the request's number in the layer.
type ChunkId = ([u8; 32], u32);

/// BEP 52 piece layers being fetched for one torrent, shared by every peer asked. Nothing is
/// sized by the torrent's piece count up front: a chunk of hashes is stored when a peer has
/// proven it, and each peer keeps only a few requests outstanding.
pub(crate) struct SharedLayers {
    state: Mutex<Option<LayerFetch>>,
}

impl SharedLayers {
    /// With `known`, the info dict is there already and only the layers are wanted.
    pub(crate) fn new(known: Option<(TorrentMetaV1Info<ByteBufOwned>, ByteBufOwned)>) -> Self {
        Self {
            state: Mutex::new(known.map(|(info, bytes)| LayerFetch::new(info, bytes))),
        }
    }

    fn has_info(&self) -> bool {
        self.state.lock().is_some()
    }
}

struct LayerFetch {
    info: TorrentMetaV1Info<ByteBufOwned>,
    info_bytes: ByteBufOwned,
    needs: HashMap<[u8; 32], LayerNeed>,
    /// Requests not proven yet.
    missing: BTreeSet<ChunkId>,
    /// Peers asking for each request now.
    in_flight: HashMap<ChunkId, u32>,
    /// root -> request number -> the proven hashes of the request (up to the file's end).
    got: HashMap<[u8; 32], BTreeMap<u32, Vec<[u8; 32]>>>,
    /// The result went to a caller.
    finished: bool,
}

impl LayerFetch {
    fn new(info: TorrentMetaV1Info<ByteBufOwned>, info_bytes: ByteBufOwned) -> Self {
        let needs = layer_needs(&info);
        let missing = needs
            .iter()
            .flat_map(|n| (0..n.num_requests()).map(move |i| (n.root, i)))
            .collect();
        Self {
            info,
            info_bytes,
            needs: needs.into_iter().map(|n| (n.root, n)).collect(),
            missing,
            in_flight: HashMap::new(),
            got: HashMap::new(),
            finished: false,
        }
    }

    /// The next request for a peer that already asks for `mine`: one nobody asks for, else
    /// (at the end) one another peer asks for too.
    fn pick(&self, mine: &HashSet<ChunkId>) -> Option<ChunkId> {
        let free = |c: &&ChunkId| !mine.contains(*c);
        self.missing
            .iter()
            .filter(free)
            .find(|c| self.in_flight.get(*c).copied().unwrap_or(0) == 0)
            .or_else(|| self.missing.iter().find(free))
            .copied()
    }

    fn release(&mut self, c: &ChunkId) {
        if let Some(n) = self.in_flight.get_mut(c) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                self.in_flight.remove(c);
            }
        }
    }

    /// Takes a peer's answer to request `c`.
    fn on_hashes(&mut self, c: ChunkId, req: &HashRequest, hashes: &[[u8; 32]]) -> anyhow::Result<()> {
        let need = *self
            .needs
            .get(&c.0)
            .ok_or_else(|| anyhow::anyhow!("hashes for a file we did not ask about"))?;
        if *req != need.request(c.1) {
            anyhow::bail!("hashes for another request than ours");
        }
        let base = merkle::verify_hashes(
            &c.0,
            need.width() as usize,
            req.index,
            req.length,
            hashes,
        )
        .ok_or_else(|| anyhow::anyhow!("the peer's piece layer hashes do not prove out"))?;
        if self.missing.remove(&c) {
            let keep = (need.num_pieces.saturating_sub(req.index) as usize).min(base.len());
            self.got
                .entry(c.0)
                .or_default()
                .insert(c.1, base[..keep].to_vec());
        }
        Ok(())
    }

    fn done(&self) -> bool {
        self.missing.is_empty()
    }

    /// The info dict with the layers fetched (once: later calls give None).
    fn take_result(&mut self) -> Option<anyhow::Result<FetchedMetainfo>> {
        if self.finished || !self.done() {
            return None;
        }
        self.finished = true;
        let mut piece_layers = Vec::new();
        let mut got = std::mem::take(&mut self.got);
        for (root, need) in &self.needs {
            let layer: Vec<[u8; 32]> = got
                .remove(root)
                .unwrap_or_default()
                .into_values()
                .flatten()
                .collect();
            if layer.len() != need.num_pieces as usize {
                return Some(Err(anyhow::anyhow!("a piece layer is incomplete")));
            }
            piece_layers.push((*root, layer));
        }
        piece_layers.sort_by_key(|(r, _)| *r);
        Some(Ok(FetchedMetainfo {
            info: self.info.clone(),
            info_bytes: self.info_bytes.clone(),
            piece_layers,
        }))
    }
}

struct Handler {
    addr: SocketAddr,
    info_hash: Id20,
    writer_tx: UnboundedSender<WriterRequest>,
    result_tx: Mutex<
        Option<
            tokio::sync::oneshot::Sender<Result<TorrentAndInfoBytes, bencode::DeserializeError>>,
        >,
    >,
    locked: RwLock<Option<HandlerLocked>>,
    layers: Arc<SharedLayers>,
    /// Layer requests this peer has outstanding.
    mine: Mutex<HashSet<ChunkId>>,
    client_name_and_version: String,
}

impl Drop for Handler {
    fn drop(&mut self) {
        let mine = std::mem::take(&mut *self.mine.lock());
        if let Some(fetch) = self.layers.state.lock().as_mut() {
            for c in &mine {
                fetch.release(c);
            }
        }
    }
}

impl Handler {
    fn send_result(
        &self,
        r: Result<TorrentAndInfoBytes, bencode::DeserializeError>,
    ) -> anyhow::Result<()> {
        self.result_tx
            .lock()
            .take()
            .ok_or_else(|| anyhow::anyhow!("oneshot is consumed"))?
            .send(r)
            .map_err(|_| anyhow::anyhow!("torrent info deserialized, but consumer closed"))
    }

    /// Hands the result over when every layer is there, else keeps this peer's window of
    /// layer requests full.
    fn pump_layers(&self) -> anyhow::Result<()> {
        let mut g = self.layers.state.lock();
        let Some(fetch) = g.as_mut() else {
            return Ok(());
        };
        if fetch.done() {
            let result = fetch.take_result();
            drop(g);
            return match result {
                Some(r) => self.send_result(Ok(r?)),
                None => Ok(()),
            };
        }
        let mut mine = self.mine.lock();
        let mut out = Vec::new();
        while mine.len() < LAYER_REQUEST_WINDOW {
            let Some(c) = fetch.pick(&mine) else {
                break;
            };
            mine.insert(c);
            *fetch.in_flight.entry(c).or_default() += 1;
            out.push(fetch.needs[&c.0].request(c.1));
        }
        drop(mine);
        drop(g);
        for r in out {
            self.writer_tx
                .send(WriterRequest::Message(Message::HashRequest(r)))?;
        }
        Ok(())
    }

    fn on_hashes(&self, req: &HashRequest, hashes: &[[u8; 32]]) -> anyhow::Result<()> {
        {
            let mut g = self.layers.state.lock();
            let fetch = g
                .as_mut()
                .ok_or_else(|| anyhow::anyhow!("hashes we did not ask for"))?;
            let need = fetch
                .needs
                .get(&req.pieces_root.0)
                .ok_or_else(|| anyhow::anyhow!("hashes for a file we did not ask about"))?;
            let c = (req.pieces_root.0, req.index / need.per_request());
            if !self.mine.lock().remove(&c) {
                anyhow::bail!("hashes we did not ask for");
            }
            fetch.release(&c);
            fetch.on_hashes(c, req, hashes)?;
        }
        self.pump_layers()
    }
}

impl PeerConnectionHandler for Handler {
    fn should_send_bitfield(&self) -> bool {
        false
    }

    fn serialize_bitfield_message_to_buf(&self, _buf: &mut [u8]) -> anyhow::Result<usize> {
        Ok(0)
    }

    fn on_handshake(
        &self,
        handshake: Handshake,
        _kind: ConnectionKind,
        _encrypted: bool,
    ) -> anyhow::Result<()> {
        if !handshake.supports_extended() {
            anyhow::bail!(
                "this peer does not support extended handshaking, which is a prerequisite to download metadata"
            )
        }
        Ok(())
    }

    async fn on_received_message(&self, msg: Message<'_>) -> anyhow::Result<()> {
        trace!("{}: received message: {:?}", self.addr, msg);

        match msg {
            Message::Extended(ExtendedMessage::UtMetadata(UtMetadata::Data(utdata))) => {
                let Some(piece_ready) = self
                    .locked
                    .write()
                    .as_mut()
                    .map(|l| l.record_piece(&utdata, &self.info_hash))
                    .transpose()?
                else {
                    return Ok(());
                };
                if piece_ready {
                    let buf = Bytes::from(self.locked.write().take().unwrap().buffer);
                    let info = from_bytes::<TorrentMetaV1Info<ByteBuf>>(&buf)
                        .map(|i| {
                            use clone_to_owned::CloneToOwned;
                            i.clone_to_owned(Some(&buf))
                        })
                        .map_err(|e| {
                            trace!("error deserializing TorrentMetaV1Info: {e:#}");
                            e.into_kind()
                        });
                    match info {
                        Ok(info) => {
                            {
                                // The info dict is checked against the info hash: another
                                // peer's copy, if one came first, is the same.
                                let mut g = self.layers.state.lock();
                                if g.is_none() {
                                    *g = Some(LayerFetch::new(info, ByteBufOwned(buf)));
                                }
                            }
                            self.pump_layers()?;
                        }
                        Err(e) => self.send_result(Err(e))?,
                    }
                }
            }
            Message::Hashes(h) => self.on_hashes(&h.request, &h.hashes)?,
            Message::HashReject(r) => {
                anyhow::bail!("the peer refused to send piece layer hashes ({r:?})")
            }
            _ => {}
        }
        Ok(())
    }

    fn on_uploaded_bytes(&self, _bytes: u32) {}

    fn read_chunk(&self, _chunk: &ChunkInfo, _buf: &mut [u8]) -> anyhow::Result<()> {
        anyhow::bail!("the peer is not supposed to be requesting chunks")
    }

    fn on_extended_handshake(
        &self,
        extended_handshake: &ExtendedHandshake<ByteBuf>,
    ) -> anyhow::Result<()> {
        self.writer_tx
            .send(WriterRequest::Message(Message::Unchoke))?;
        self.writer_tx
            .send(WriterRequest::Message(Message::Interested))?;

        // The info dict is known: only piece layers are wanted.
        if self.layers.has_info() {
            return self.pump_layers();
        }

        let metadata_size = match extended_handshake.metadata_size {
            Some(metadata_size) => metadata_size,
            None => anyhow::bail!("peer does not have metadata_size"),
        };

        if extended_handshake.m.ut_metadata.is_none() {
            anyhow::bail!("peer does not support ut_metadata");
        }

        let inner = HandlerLocked::new(metadata_size)?;
        let total_pieces = inner.total_pieces;

        self.locked.write().replace(inner);

        for i in 0..total_pieces {
            self.writer_tx
                .send(WriterRequest::Message(Message::Extended(
                    ExtendedMessage::UtMetadata(UtMetadata::Request(i.try_into()?)),
                )))?;
        }
        Ok(())
    }

    fn should_transmit_have(&self, _id: librqbit_core::lengths::ValidPieceIndex) -> bool {
        false
    }

    fn client_name_and_version(&self) -> &str {
        &self.client_name_and_version
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use librqbit_core::merkle::{self, PieceTree};

    use super::{LayerFetch, LayerNeed};

    #[test]
    fn layer_requests_cover_the_layer() {
        let small = LayerNeed {
            root: [1; 32],
            num_pieces: 3,
            piece_length: 65536,
        };
        let r = small.requests();
        assert_eq!(r.len(), 1);
        assert_eq!((r[0].base_layer, r[0].index, r[0].length, r[0].proof_layers), (2, 0, 4, 1));

        let big = LayerNeed {
            root: [2; 32],
            num_pieces: 1001,
            piece_length: 1 << 20,
        };
        let r = big.requests();
        assert_eq!(r.len(), 2);
        assert_eq!(r[1].index, 512);
        assert!(r.iter().all(|r| r.length == 512 && r.proof_layers == 9 && r.base_layer == 6));
    }

    /// A pure v2 info dict of one file of `pieces` 16 KiB pieces with this piece layer.
    fn v2_info(layer: &[[u8; 32]]) -> (
        librqbit_core::torrent_metainfo::TorrentMetaV1Info<buffers::ByteBufOwned>,
        buffers::ByteBufOwned,
    ) {
        use clone_to_owned::CloneToOwned;
        let root = merkle::root_from_piece_layer(layer, 16384);
        let length = layer.len() as u64 * 16384;
        let mut b = format!("d9:file treed1:ad0:d6:lengthi{length}e11:pieces root32:").into_bytes();
        b.extend_from_slice(&root);
        b.extend_from_slice(b"eee12:meta versioni2e4:name1:a12:piece lengthi16384ee");
        let bytes = bytes::Bytes::from(b);
        let info: librqbit_core::torrent_metainfo::TorrentMetaV1Info<buffers::ByteBuf> =
            bencode::from_bytes(&bytes).unwrap();
        (info.clone_to_owned(Some(&bytes)), buffers::ByteBufOwned(bytes))
    }

    #[test]
    fn layers_are_fetched_lazily_in_a_window_and_shared() {
        // 2000 pieces: four requests of 512 hashes, nothing allocated for the layer up front.
        let layer: Vec<[u8; 32]> = (0..2000u32).map(|i| merkle::sha256(&i.to_be_bytes())).collect();
        let tree = PieceTree::new(&layer, 16384);
        let (info, bytes) = v2_info(&layer);
        let mut fetch = LayerFetch::new(info, bytes);
        assert_eq!(fetch.missing.len(), 4);
        assert!(fetch.got.is_empty());

        // Two peers: the second gets the requests the first does not ask for.
        let mut a = HashSet::new();
        let mut b = HashSet::new();
        for _ in 0..2 {
            let c = fetch.pick(&a).unwrap();
            a.insert(c);
            *fetch.in_flight.entry(c).or_default() += 1;
        }
        let c = fetch.pick(&b).unwrap();
        assert!(!a.contains(&c));
        b.insert(c);
        *fetch.in_flight.entry(c).or_default() += 1;

        // Answers prove out against the root; a wrong one does not.
        let root = fetch.needs.keys().next().copied().unwrap();
        let need = fetch.needs[&root];
        let mut all: Vec<_> = (0..4).map(|i| (root, i)).collect();
        all.sort();
        let req = need.request(0);
        let mut bad = tree
            .get_hashes(req.base_layer, req.index, req.length, req.proof_layers)
            .unwrap();
        bad[3][0] ^= 1;
        assert!(fetch.on_hashes((root, 0), &req, &bad).is_err());
        for (r, i) in all {
            let req = need.request(i);
            let hashes = tree
                .get_hashes(req.base_layer, req.index, req.length, req.proof_layers)
                .unwrap();
            fetch.on_hashes((r, i), &req, &hashes).unwrap();
        }
        assert!(fetch.done());
        let got = fetch.take_result().unwrap().unwrap();
        assert_eq!(got.piece_layers, vec![(root, layer)]);
        // Only one caller gets the result.
        assert!(fetch.take_result().is_none());
    }
}
