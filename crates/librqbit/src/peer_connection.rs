use std::{
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    Error, Result,
    mse::{self, OutgoingAttempt},
    session::CheckedIncomingConnection,
    stream_connect::ConnectionKind,
};
use buffers::{ByteBuf, ByteBufOwned};
use futures::TryFutureExt;
use librqbit_core::{
    hash_id::Id20,
    lengths::{ChunkInfo, ValidPieceIndex},
    peer_id::try_decode_peer_id,
};
use parking_lot::RwLock;
use peer_binary_protocol::{
    Handshake, MAX_MSG_LEN, Message,
    extended::{
        ExtendedMessage, PeerExtendedMessageIds, handshake::ExtendedHandshake,
        ut_metadata::UtMetadata, ut_pex::UtPex,
    },
    serialize_piece_preamble,
};
use serde::{Deserialize, Serialize};
use serde_with::serde_as;
use tokio::time::timeout;
use tracing::{Instrument, debug, trace, trace_span};

use crate::{
    read_buf::ReadBuf,
    spawn_utils::BlockingSpawner,
    stream_connect::StreamConnector,
    type_aliases::{BoxAsyncReadVectored, BoxAsyncWrite},
};

pub trait PeerConnectionHandler {
    fn on_connected(&self, _connection_time: Duration) {}
    fn should_send_bitfield(&self) -> bool;
    fn serialize_bitfield_message_to_buf(&self, buf: &mut [u8]) -> anyhow::Result<usize>;
    /// BoltTorrent: the length of the torrent's bitfield. A megabyte (8 million pieces) while the
    /// torrent is not known yet.
    fn bitfield_len(&self) -> usize {
        1024 * 1024
    }
    /// `encrypted`: the connection's payload is RC4-encrypted (MSE).
    fn on_handshake(
        &self,
        handshake: Handshake,
        ckind: ConnectionKind,
        encrypted: bool,
    ) -> anyhow::Result<()>;
    fn on_extended_handshake(
        &self,
        extended_handshake: &ExtendedHandshake<ByteBuf>,
    ) -> anyhow::Result<()>;
    async fn on_received_message(&self, msg: Message<'_>) -> anyhow::Result<()>;
    fn should_transmit_have(&self, id: ValidPieceIndex) -> bool;
    fn on_uploaded_bytes(&self, bytes: u32);
    fn read_chunk(&self, chunk: &ChunkInfo, buf: &mut [u8]) -> anyhow::Result<()>;
    fn update_my_extended_handshake(
        &self,
        _handshake: &mut ExtendedHandshake<ByteBuf>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    fn client_name_and_version(&self) -> &str {
        crate::client_name_and_version()
    }
    /// BoltTorrent upload slots: the peer is unchoked as soon as it connects (rqbit's way).
    fn unchoke_at_start(&self) -> bool {
        true
    }
    /// BoltTorrent upload slots: we choke this peer. It may stay silent while it waits for a
    /// slot, so it gets a longer read timeout, and keep-alives often enough that a peer with
    /// a short timeout (rqbit's 10 s) keeps the connection.
    fn choked_by_us(&self) -> bool {
        false
    }
    /// BoltTorrent: how long the peer may stay silent when the user set no limit, now that
    /// nothing came for `waited`. `None`: as long as for a handshake.
    fn silence_limit(&self, _waited: Duration) -> Option<Duration> {
        None
    }
    /// BoltTorrent: a request for `chunk` taken at choke epoch `epoch` may still be served (we
    /// did not choke the peer since: a choke discards outstanding requests; and the peer did
    /// not cancel it).
    fn upload_still_wanted(&self, _epoch: u32, _chunk: &ChunkInfo) -> bool {
        true
    }
    /// BoltTorrent: a queued chunk request was dropped instead of sent.
    fn on_upload_dropped(&self, _chunk: &ChunkInfo) {}
    /// BoltTorrent: a BEP 52 `hashes` or `hash reject` we queued was written.
    fn on_bep52_reply_sent(&self) {}
}

/// BoltTorrent: how long a peer we choke may stay silent (libtorrent sends keep-alives every
/// two minutes at most).
const CHOKED_READ_TIMEOUT: Duration = Duration::from_secs(150);
/// BoltTorrent: keep-alives to a peer we choke.
const CHOKED_KEEP_ALIVE: Duration = Duration::from_secs(4);
/// BoltTorrent: keep-alives to any other peer. Peers may close a connection that was silent for
/// two minutes (BEP 3, libtorrent does), so one every two minutes comes too late.
const KEEP_ALIVE: Duration = Duration::from_secs(60);
/// BoltTorrent: least time to open a stream to an I2P peer.
const I2P_CONNECT_TIMEOUT: Duration = Duration::from_secs(120);
/// BoltTorrent: least read and write timeout over I2P.
const I2P_READ_WRITE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub enum WriterRequest {
    Message(Message<'static>),
    UtMetadata(UtMetadata<ByteBufOwned>),
    UtPex(UtPex<ByteBufOwned>),
    /// A chunk to send, with the choke epoch the request was taken at (BoltTorrent).
    ReadChunkRequest(ChunkInfo, u32),
    /// BoltTorrent: send our extended handshake again (a value in it, such as `reqq`, changed).
    ExtendedHandshakeUpdate,
    Disconnect(anyhow::Result<()>),
    /// BoltTorrent: an extended message with the peer's id for it and a ready bencoded body
    /// (I2P PEX).
    ExtendedRaw(u8, Vec<u8>),
}

#[serde_as]
#[derive(Default, Debug, Copy, Clone, Serialize, Deserialize, Eq, PartialEq)]
pub struct PeerConnectionOptions {
    #[serde_as(as = "Option<serde_with::DurationSeconds>")]
    pub connect_timeout: Option<Duration>,

    #[serde_as(as = "Option<serde_with::DurationSeconds>")]
    pub read_write_timeout: Option<Duration>,

    #[serde_as(as = "Option<serde_with::DurationSeconds>")]
    pub keep_alive_interval: Option<Duration>,

    /// The most chunk requests to keep outstanding per peer (default 128, and
    /// never more than the peer's reqq). A newly needed piece, such as the
    /// one at a stream's read position after a seek, is requested only after
    /// those, so a smaller window makes streams react faster to seeks.
    pub max_request_window: Option<usize>,
}

pub(crate) struct PeerConnection<H> {
    handler: H,
    addr: SocketAddr,
    info_hash: Id20,
    peer_id: Id20,
    options: PeerConnectionOptions,
    /// BoltTorrent: the user chose `options.read_write_timeout`: it is the limit for a silent
    /// peer too.
    silence_limit_set: bool,
    spawner: BlockingSpawner,
    connector: Arc<StreamConnector>,
    /// BEP 52: a hybrid torrent also accepts incoming peers of its v2 swarm (the v2 hash
    /// truncated to 20 bytes) and answers them with that hash.
    alt_info_hash: Option<Id20>,
}

#[cfg(not(feature = "miri"))]
pub(crate) async fn with_timeout<T>(
    name: &'static str,
    timeout_value: Duration,
    fut: impl std::future::Future<Output = Result<T>>,
) -> crate::Result<T> {
    match timeout(timeout_value, fut).await {
        Ok(v) => v,
        Err(_) => Err(Error::Timeout(name)),
    }
}

#[cfg(feature = "miri")]
pub(crate) async fn with_timeout<T>(
    _name: &'static str,
    _timeout_value: Duration,
    fut: impl std::future::Future<Output = Result<T>>,
) -> crate::Result<T> {
    fut.await
}

struct OutgoingHandshake {
    read: BoxAsyncReadVectored,
    write: BoxAsyncWrite,
    read_buf: ReadBuf,
    write_buf: Box<[u8; MAX_MSG_LEN]>,
    handshake: Handshake,
    encrypted: bool,
}

struct ManagePeerArgs {
    handshake_supports_extended: bool,
    read_buf: ReadBuf,
    write_buf: Box<[u8; MAX_MSG_LEN]>,
    read: BoxAsyncReadVectored,
    write: BoxAsyncWrite,
    outgoing_chan: tokio::sync::mpsc::UnboundedReceiver<WriterRequest>,
    have_broadcast: tokio::sync::broadcast::Receiver<ValidPieceIndex>,
}

impl<H: PeerConnectionHandler> PeerConnection<H> {
    pub fn new(
        addr: SocketAddr,
        info_hash: Id20,
        peer_id: Id20,
        handler: H,
        options: Option<PeerConnectionOptions>,
        spawner: BlockingSpawner,
        connector: Arc<StreamConnector>,
    ) -> Self {
        let mut options = options.unwrap_or_default();
        let silence_limit_set = options.read_write_timeout.is_some();
        if crate::i2p::is_i2p_addr(&addr) {
            // BoltTorrent: an I2P stream takes long to open (tunnels, a lease set lookup) and
            // every round trip crosses several hops.
            options.connect_timeout = Some(
                options
                    .connect_timeout
                    .unwrap_or_default()
                    .max(I2P_CONNECT_TIMEOUT),
            );
            options.read_write_timeout = Some(
                options
                    .read_write_timeout
                    .unwrap_or_default()
                    .max(I2P_READ_WRITE_TIMEOUT),
            );
        }
        // BoltTorrent: I2P peers see our I2P peer ID, never the one IP peers see.
        let peer_id = if crate::i2p::is_i2p_addr(&addr) {
            connector.i2p_peer_id().unwrap_or(peer_id)
        } else {
            peer_id
        };
        PeerConnection {
            handler,
            addr,
            info_hash,
            peer_id,
            spawner,
            options,
            silence_limit_set,
            connector,
            alt_info_hash: None,
        }
    }

    /// See `alt_info_hash`.
    pub fn with_alt_info_hash(mut self, alt: Option<Id20>) -> Self {
        self.alt_info_hash = alt;
        self
    }

    // By the time this is called:
    // read_buf should start with valuable data. The handshake should be removed from it.
    pub async fn manage_peer_incoming(
        &self,
        outgoing_chan: tokio::sync::mpsc::UnboundedReceiver<WriterRequest>,
        mut incoming: CheckedIncomingConnection,
        have_broadcast: tokio::sync::broadcast::Receiver<ValidPieceIndex>,
    ) -> Result<()> {
        use tokio::io::AsyncWriteExt;

        let rwtimeout = self
            .options
            .read_write_timeout
            .unwrap_or_else(|| Duration::from_secs(10));

        let their_hash = incoming.handshake.info_hash;
        if their_hash != self.info_hash && Some(their_hash) != self.alt_info_hash {
            return Err(Error::WrongInfoHash);
        }

        if incoming.handshake.peer_id == self.peer_id {
            return Err(Error::ConnectingToOurselves);
        }

        trace!(
            "incoming connection: id={:?}",
            try_decode_peer_id(incoming.handshake.peer_id)
        );

        let mut write_buf = Box::new([0u8; MAX_MSG_LEN]);
        let my_handshake = Handshake::new(their_hash, self.peer_id);
        let hlen = my_handshake.serialize_unchecked_len(&mut *write_buf);
        with_timeout(
            "writing handshake",
            rwtimeout,
            incoming
                .writer
                .write_all(&write_buf[..hlen])
                .map_err(Error::WriteHandshake),
        )
        .await?;

        // What the peer supports is in the peer's handshake, not in ours.
        let handshake_supports_extended = incoming.handshake.supports_extended();

        self.handler
            .on_handshake(incoming.handshake, incoming.kind, incoming.encrypted)
            .map_err(Error::Anyhow)?;

        self.manage_peer(ManagePeerArgs {
            handshake_supports_extended,
            read_buf: incoming.read_buf,
            write_buf,
            read: incoming.reader,
            write: incoming.writer,
            outgoing_chan,
            have_broadcast,
        })
        .await
    }

    /// Connects and exchanges handshakes the ways the session's encryption mode allows, in
    /// its order: a handshake that fails on an open connection is retried the next way on a
    /// new connection (an encrypted one in plain or the other way round). A failed connect
    /// is not retried.
    pub async fn manage_peer_outgoing(
        &self,
        outgoing_chan: tokio::sync::mpsc::UnboundedReceiver<WriterRequest>,
        have_broadcast: tokio::sync::broadcast::Receiver<ValidPieceIndex>,
    ) -> Result<()> {
        let rwtimeout = self
            .options
            .read_write_timeout
            .unwrap_or_else(|| Duration::from_secs(10));

        let connect_timeout = self
            .options
            .connect_timeout
            .unwrap_or_else(|| Duration::from_secs(10));

        // BoltTorrent: no MSE over I2P (as libtorrent), the stream is encrypted end to end.
        let attempts: &[OutgoingAttempt] = if crate::i2p::is_i2p_addr(&self.addr) {
            &[OutgoingAttempt::Plain]
        } else {
            self.connector.encryption().outgoing_attempts()
        };
        for (n, attempt) in attempts.iter().copied().enumerate() {
            let now = Instant::now();
            let (ckind, read, write) = with_timeout(
                "connecting",
                connect_timeout,
                self.connector.connect(self.addr),
            )
            .await?;
            self.handler.on_connected(now.elapsed());
            let span = trace_span!("", kind=%ckind);
            let est = match self
                .handshake_outgoing(attempt, read, write, rwtimeout)
                .instrument(span.clone())
                .await
            {
                Ok(est) => est,
                Err(e) if n + 1 < attempts.len() => {
                    debug!(addr=?self.addr, ?attempt, "handshake failed, trying the next way: {e:#}");
                    continue;
                }
                Err(e) => return Err(e),
            };
            return async move {
                let OutgoingHandshake {
                    read,
                    write,
                    read_buf,
                    write_buf,
                    handshake: h,
                    encrypted,
                } = est;
                let handshake_supports_extended = h.supports_extended();
                trace!(
                    peer_id=?h.peer_id,
                    decoded_id=?try_decode_peer_id(h.peer_id),
                    encrypted,
                    "connected",
                );
                if h.info_hash != self.info_hash {
                    return Err(Error::WrongInfoHash);
                }

                if h.peer_id == self.peer_id {
                    return Err(Error::ConnectingToOurselves);
                }

                self.handler
                    .on_handshake(h, ckind, encrypted)
                    .map_err(Error::Anyhow)?;

                self.manage_peer(ManagePeerArgs {
                    handshake_supports_extended,
                    read_buf,
                    write_buf,
                    read,
                    write,
                    outgoing_chan,
                    have_broadcast,
                })
                .await
            }
            .instrument(span)
            .await;
        }
        Err(Error::ConnectDisabled)
    }

    /// Sends our handshake and reads the peer's, encrypted or not.
    async fn handshake_outgoing(
        &self,
        attempt: OutgoingAttempt,
        mut read: BoxAsyncReadVectored,
        mut write: BoxAsyncWrite,
        rwtimeout: Duration,
    ) -> Result<OutgoingHandshake> {
        use tokio::io::AsyncWriteExt;

        let mut write_buf = Box::new([0u8; MAX_MSG_LEN]);
        let handshake = Handshake::new(self.info_hash, self.peer_id);
        let hsz = handshake.serialize_unchecked_len(&mut *write_buf);
        let encrypted = match attempt {
            OutgoingAttempt::Plain => {
                with_timeout(
                    "writing",
                    rwtimeout,
                    write
                        .write_all(&write_buf[..hsz])
                        .map_err(Error::WriteHandshake),
                )
                .await?;
                false
            }
            OutgoingAttempt::Mse(provide) => {
                // Our BitTorrent handshake travels as the initial payload.
                let est = with_timeout(
                    "encryption handshake",
                    rwtimeout,
                    mse::initiate(read, write, &self.info_hash, provide, &write_buf[..hsz])
                        .map_err(Error::Anyhow),
                )
                .await?;
                read = est.reader;
                write = est.writer;
                est.rc4
            }
        };

        let mut read_buf = ReadBuf::new();
        let h = read_buf.read_handshake(&mut read, rwtimeout).await?;
        Ok(OutgoingHandshake {
            read,
            write,
            read_buf,
            write_buf,
            handshake: h,
            encrypted,
        })
    }

    /// Our extended handshake (BEP 10), as sent when the connection starts and again when a
    /// value in it changes (BoltTorrent: the request cap, `reqq`).
    fn serialize_my_extended_handshake(&self, buf: &mut [u8]) -> Result<usize> {
        let mut my_extended = ExtendedHandshake::new();
        // An empty name (anonymous mode) is not sent at all.
        let name = self.handler.client_name_and_version();
        my_extended.v = (!name.is_empty()).then_some(ByteBuf(name.as_bytes()));
        // BoltTorrent: an I2P peer has no IP (its stand-in address means nothing to it).
        my_extended.yourip = (!crate::i2p::is_i2p_addr(&self.addr)).then(|| self.addr.ip().into());
        self.handler
            .update_my_extended_handshake(&mut my_extended)
            .map_err(Error::Anyhow)?;
        let my_extended = Message::Extended(ExtendedMessage::Handshake(my_extended));
        trace!("sending extended handshake: {:?}", &my_extended);
        Ok(my_extended.serialize(buf, &Default::default)?)
    }

    async fn manage_peer(&self, args: ManagePeerArgs) -> Result<()> {
        let ManagePeerArgs {
            handshake_supports_extended,
            mut read_buf,
            mut write_buf,
            mut read,
            mut write,
            mut outgoing_chan,
            mut have_broadcast,
        } = args;

        use tokio::io::AsyncWriteExt;

        let rwtimeout = self
            .options
            .read_write_timeout
            .unwrap_or_else(|| Duration::from_secs(10));
        read_buf.allow_bitfield(self.handler.bitfield_len());

        let extended_handshake: RwLock<Option<PeerExtendedMessageIds>> = RwLock::new(None);
        let extended_handshake_ref = &extended_handshake;
        let supports_extended = handshake_supports_extended;

        if supports_extended {
            let esz = self.serialize_my_extended_handshake(&mut *write_buf)?;
            with_timeout(
                "writing extended handshake",
                rwtimeout,
                write.write_all(&write_buf[..esz]).map_err(Error::Write),
            )
            .await?;
        }

        let writer = async move {
            let keep_alive_interval = self
                .options
                .keep_alive_interval
                .unwrap_or(KEEP_ALIVE);

            if self.handler.should_send_bitfield() {
                // BoltTorrent: that of a torrent with over 147,000 pieces does not fit the
                // buffer, and every connection ended here.
                let mut long = Vec::new();
                let needed = 5 + self.handler.bitfield_len();
                let buf = if needed > write_buf.len() {
                    long.resize(needed, 0);
                    &mut long[..]
                } else {
                    &mut write_buf[..]
                };
                let len = self
                    .handler
                    .serialize_bitfield_message_to_buf(buf)
                    .map_err(Error::Anyhow)?;
                // A slow line may need its time for a long one.
                let mut rest = &buf[..len];
                while !rest.is_empty() {
                    let (part, next) = rest.split_at(rest.len().min(MAX_MSG_LEN));
                    with_timeout(
                        "writing bitfield",
                        rwtimeout,
                        write.write_all(part).map_err(Error::Write),
                    )
                    .await?;
                    rest = next;
                }
                trace!("sent bitfield");
            }

            if self.handler.unchoke_at_start() {
                let len = Message::Unchoke.serialize(&mut *write_buf, &Default::default)?;
                with_timeout(
                    "writing",
                    rwtimeout,
                    write.write_all(&write_buf[..len]).map_err(Error::Write),
                )
                .await?;
                trace!("sent unchoke");
            }

            let mut broadcast_closed = false;
            // BoltTorrent: rqbit counted the keep-alive time anew after every piece we got but
            // did not tell this peer about, so during a fast download a seed heard nothing.
            let mut last_sent = tokio::time::Instant::now();

            loop {
                let req = loop {
                    let keep_alive_at = last_sent
                        + if self.handler.choked_by_us() {
                            keep_alive_interval.min(CHOKED_KEEP_ALIVE)
                        } else {
                            keep_alive_interval
                        };
                    break tokio::select! {
                        r = have_broadcast.recv(), if !broadcast_closed => match r {
                            Ok(id) => {
                                if self.handler.should_transmit_have(id) {
                                     WriterRequest::Message(Message::Have(id.get()))
                                } else {
                                    continue
                                }
                            },
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                                broadcast_closed = true;
                                debug!("broadcast channel closed, will not poll it anymore");
                                continue
                            },
                            _ => continue
                        },
                        r = outgoing_chan.recv() => match r {
                            Some(msg) => msg,
                            None => {
                                return Err(Error::TorrentIsNotLive);
                            }
                        },
                        _ = tokio::time::sleep_until(keep_alive_at) => {
                            WriterRequest::Message(Message::KeepAlive)
                        }
                    };
                };

                tokio::task::yield_now().await;

                let mut uploaded_add = None;
                let bep52_reply = matches!(
                    req,
                    WriterRequest::Message(Message::Hashes(_) | Message::HashReject(_))
                );

                trace!("about to send: {:?}", &req);
                let ext_msg_ids = &|| {
                    extended_handshake_ref
                        .read()
                        .as_ref()
                        .map(|e| *e)
                        .unwrap_or_default()
                };

                let len = match req {
                    WriterRequest::Message(msg) => msg.serialize(&mut *write_buf, ext_msg_ids)?,
                    WriterRequest::UtMetadata(utm) => {
                        Message::Extended(ExtendedMessage::UtMetadata(utm.as_borrowed()))
                            .serialize(&mut *write_buf, ext_msg_ids)?
                    }
                    WriterRequest::UtPex(ut_pex) => {
                        Message::Extended(ExtendedMessage::UtPex(ut_pex.as_borrowed()))
                            .serialize(&mut *write_buf, ext_msg_ids)?
                    }
                    WriterRequest::ReadChunkRequest(chunk, epoch) => {
                        // BoltTorrent: we choked the peer since it asked: the request is void.
                        if !self.handler.upload_still_wanted(epoch, &chunk) {
                            trace!(?chunk, "request voided by a choke or a cancel, not sent");
                            self.handler.on_upload_dropped(&chunk);
                            continue;
                        }
                        #[allow(unused_mut)]
                        let mut skip_reading_for_e2e_tests = false;

                        #[cfg(test)]
                        {
                            use tracing::warn;
                            // This is poor-mans fault injection for running e2e tests.
                            use crate::tests::test_util::TestPeerMetadata;
                            let tpm = TestPeerMetadata::from_peer_id(self.peer_id);
                            use rand::RngExt;
                            if rand::rng().random_bool(tpm.disconnect_probability()) {
                                return Err(Error::TestDisconnect);
                            }

                            #[allow(clippy::cast_possible_truncation)]
                            let sleep_ms = (rand::rng().random::<f64>()
                                * (tpm.max_random_sleep_ms as f64))
                                as u64;
                            if sleep_ms > 0 {
                                tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                            }

                            if rand::rng().random_bool(tpm.bad_data_probability()) {
                                warn!(
                                    "will NOT actually read the data to simulate a malicious peer that sends garbage"
                                );
                                write_buf.fill(0);
                                skip_reading_for_e2e_tests = true;
                            }
                        }

                        // this whole section is an optimization
                        let preamble_len = serialize_piece_preamble(&chunk, &mut *write_buf);
                        let full_len = preamble_len + chunk.size as usize;
                        if !skip_reading_for_e2e_tests {
                            self.spawner
                                .block_in_place_with_semaphore_sized(u64::from(chunk.size), || {
                                    self.handler
                                        .read_chunk(&chunk, &mut write_buf[preamble_len..full_len])
                                })
                                .await
                                .map_err(Error::ReadChunk)?;
                        }

                        uploaded_add = Some(chunk.size);
                        full_len
                    }
                    WriterRequest::ExtendedRaw(msg_id, body) => {
                        // length, 20 (extended), the peer's id for the message, the body
                        let total = 4 + 2 + body.len();
                        if total > write_buf.len() {
                            debug!("extended message too large ({total} bytes), not sent");
                            continue;
                        }
                        let len = u32::try_from(2 + body.len()).unwrap_or(u32::MAX);
                        write_buf[..4].copy_from_slice(&len.to_be_bytes());
                        write_buf[4] = 20;
                        write_buf[5] = msg_id;
                        write_buf[6..total].copy_from_slice(&body);
                        total
                    }
                    WriterRequest::ExtendedHandshakeUpdate => {
                        // BEP 10: a handshake may be sent again to update its values.
                        if !supports_extended {
                            continue;
                        }
                        self.serialize_my_extended_handshake(&mut *write_buf)?
                    }
                    WriterRequest::Disconnect(res) => {
                        trace!("disconnect requested, closing writer");
                        match res {
                            Ok(()) => return Err(Error::Disconnect),
                            Err(e) => return Err(Error::DisconnectWithSource(e)),
                        }
                    }
                };

                with_timeout(
                    "writing",
                    rwtimeout,
                    write.write_all(&write_buf[..len]).map_err(Error::Write),
                )
                .await?;
                last_sent = tokio::time::Instant::now();

                if let Some(uploaded_add) = uploaded_add {
                    self.handler.on_uploaded_bytes(uploaded_add)
                }
                if bep52_reply {
                    self.handler.on_bep52_reply_sent();
                }
            }

            // For type inference.
            #[allow(unreachable_code)]
            Ok::<_, Error>(())
        };

        let reader = async move {
            // The timeout follows the choke state during the wait: a peer we choke while a
            // read is pending gets the choked grace, not the normal timeout.
            // rqbit cut off a peer that was silent for 10 s, though a peer with nothing to say
            // sends a keep-alive every minute or two.
            let read_timeout = |waited: Duration| {
                let limit = match self.handler.silence_limit(waited) {
                    Some(limit) if !self.silence_limit_set => limit.max(rwtimeout),
                    _ => rwtimeout,
                };
                if self.handler.choked_by_us() {
                    limit.max(CHOKED_READ_TIMEOUT)
                } else {
                    limit
                }
            };
            loop {
                let message = read_buf
                    .read_message_with(&mut read, &read_timeout, rwtimeout)
                    .await?;
                trace!("received: {:?}", &message);

                tokio::task::yield_now().await;

                if let Message::Extended(ExtendedMessage::Handshake(h)) = &message {
                    *extended_handshake_ref.write() = Some(h.peer_extended_messages());
                    self.handler
                        .on_extended_handshake(h)
                        .map_err(Error::Anyhow)?;
                } else {
                    self.handler
                        .on_received_message(message)
                        .await
                        .map_err(Error::Anyhow)?;
                }
            }

            // For type inference.
            #[allow(unreachable_code)]
            Ok::<_, Error>(())
        };

        tokio::select! {
            r = reader => {
                if let Err(e) = r.as_ref() {
                    trace!("reader finished with error: {e:#}");
                } else {
                    trace!("reader finished without error");
                }
                r
            }
            r = writer => {
                if let Err(e) = r.as_ref() {
                    trace!("writer finished with error: {e:#}");
                } else {
                    trace!("writer finished without error");
                }
                r
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{stream_connect::StreamConnectorArgs, vectored_traits::AsyncReadVectoredIntoCompat};

    /// More pieces than the message buffers hold bits for.
    const BITS: usize = 35_000;

    struct Handler(tokio::sync::mpsc::UnboundedSender<usize>);

    impl PeerConnectionHandler for &'_ Handler {
        fn should_send_bitfield(&self) -> bool {
            true
        }
        fn serialize_bitfield_message_to_buf(&self, buf: &mut [u8]) -> anyhow::Result<usize> {
            let bits = vec![0xffu8; BITS];
            Ok(Message::Bitfield(ByteBuf(&bits)).serialize(buf, &Default::default)?)
        }
        fn bitfield_len(&self) -> usize {
            BITS
        }
        fn on_handshake(&self, _: Handshake, _: ConnectionKind, _: bool) -> anyhow::Result<()> {
            Ok(())
        }
        fn on_extended_handshake(&self, _: &ExtendedHandshake<ByteBuf>) -> anyhow::Result<()> {
            Ok(())
        }
        async fn on_received_message(&self, msg: Message<'_>) -> anyhow::Result<()> {
            if let Message::Bitfield(b) = msg {
                let _ = self.0.send(b.as_ref().iter().map(|b| b.count_ones() as usize).sum());
            }
            Ok(())
        }
        fn should_transmit_have(&self, _: ValidPieceIndex) -> bool {
            false
        }
        fn on_uploaded_bytes(&self, _: u32) {}
        fn read_chunk(&self, _: &ChunkInfo, _: &mut [u8]) -> anyhow::Result<()> {
            Ok(())
        }
    }

    /// Two peers of a torrent with 280,000 pieces tell each other what they have.
    #[tokio::test]
    async fn bitfields_longer_than_the_buffers_are_exchanged() {
        let (a, b) = tokio::io::duplex(4096);
        let (seen_tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let handler = Handler(seen_tx);
        let connector = Arc::new(StreamConnector::new(StreamConnectorArgs {
            enable_tcp: true,
            ..Default::default()
        })
        .await
        .unwrap());
        let (have_tx, _) = tokio::sync::broadcast::channel(1);
        let mut queues = Vec::new();
        let mut peer = |stream: tokio::io::DuplexStream| {
            let (r, w) = tokio::io::split(stream);
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            queues.push(tx);
            let args = ManagePeerArgs {
                handshake_supports_extended: false,
                read_buf: ReadBuf::new(),
                write_buf: Box::new([0u8; MAX_MSG_LEN]),
                read: Box::new(r.into_vectored_compat()),
                write: Box::new(w),
                outgoing_chan: rx,
                have_broadcast: have_tx.subscribe(),
            };
            let conn = PeerConnection::new(
                ([127, 0, 0, 1], 1).into(),
                Id20::new([1; 20]),
                Id20::new([2; 20]),
                &handler,
                None,
                BlockingSpawner::new(1),
                connector.clone(),
            );
            async move { conn.manage_peer(args).await }
        };
        let (a, b) = (peer(a), peer(b));
        let both = async {
            for _ in 0..2 {
                assert_eq!(seen.recv().await, Some(BITS * 8));
            }
        };
        tokio::select! {
            r = a => panic!("{r:?}"),
            r = b => panic!("{r:?}"),
            r = timeout(Duration::from_secs(10), both) => r.unwrap(),
        }
    }
}
