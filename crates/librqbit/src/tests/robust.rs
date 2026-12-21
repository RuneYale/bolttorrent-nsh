//! BoltTorrent: what happens to a transfer when something goes wrong in the middle of it: a pause
//! at a bad moment, a file that cannot be read, peers that stay silent, choke or lie.
#![allow(clippy::cast_possible_truncation)]

use std::{
    collections::HashSet,
    net::{Ipv4Addr, SocketAddr},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};

use buffers::ByteBuf;
use librqbit_core::hash_id::Id20;
use peer_binary_protocol::{Handshake, Message, Piece, Request};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream, tcp::OwnedWriteHalf},
};

use crate::{
    AddTorrent, AddTorrentOptions, ConnectionOptions, CreateTorrentOptions, EncryptionMode,
    ListenerMode, ListenerOptions, PeerConnectionOptions, Session, SessionOptions,
    read_buf::ReadBuf,
    type_aliases::BoxAsyncReadVectored,
    storage::{
        BoxStorageFactory, StorageFactory, StorageFactoryExt, TorrentStorage,
        filesystem::FilesystemStorageFactory,
    },
    tests::test_util::create_new_file_with_random_content,
    torrent_state::{ManagedTorrentHandle, ManagedTorrentShared, TorrentMetadata},
};

const PIECE: usize = 16384;

async fn session(dir: &Path) -> Arc<Session> {
    session_with(dir, |_| {}).await
}

async fn session_with(dir: &Path, change: impl FnOnce(&mut SessionOptions)) -> Arc<Session> {
    let mut opts = SessionOptions {
        dht: None,
        disable_trackers: true,
        disable_local_service_discovery: true,
        listen: Some(ListenerOptions {
            mode: ListenerMode::TcpOnly,
            listen_addr: (Ipv4Addr::LOCALHOST, 0).into(),
            ipv4_only: true,
            ..Default::default()
        }),
        ipv4_only: true,
        encryption: EncryptionMode::Off,
        ..Default::default()
    };
    change(&mut opts);
    Session::new_with_opts(dir.to_owned(), opts).await.unwrap()
}

/// A seeding session with one random file of `pieces` pieces of 16 KiB.
async fn seeder(dir: &Path, pieces: usize) -> (Arc<Session>, ManagedTorrentHandle, bytes::Bytes) {
    std::fs::create_dir_all(dir).unwrap();
    let file = dir.join("data.bin");
    create_new_file_with_random_content(&file, pieces * PIECE);
    let session = session(dir).await;
    let (torrent, handle) = session
        .create_and_serve_torrent(
            &file,
            CreateTorrentOptions {
                piece_length: Some(PIECE as u32),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    handle.wait_until_initialized().await.unwrap();
    (session, handle, torrent.as_bytes().unwrap())
}

/// Adds `torrent` with no peers and waits until it is live.
async fn leech(
    session: &Arc<Session>,
    torrent: &bytes::Bytes,
    out: &Path,
    storage: Option<BoxStorageFactory>,
) -> ManagedTorrentHandle {
    let handle = session
        .add_torrent(
            AddTorrent::from_bytes(torrent.clone()),
            Some(AddTorrentOptions {
                output_folder: Some(out.to_str().unwrap().to_owned()),
                overwrite: true,
                storage_factory: storage,
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    handle.wait_until_initialized().await.unwrap();
    handle
}

fn add_peer(handle: &ManagedTorrentHandle, addr: SocketAddr) {
    handle.live().unwrap().add_peer_if_not_seen(addr).unwrap();
}

/// Waits until `what` holds.
async fn wait_for(name: &str, within: Duration, mut what: impl FnMut() -> bool) {
    let end = Instant::now() + within;
    while !what() {
        assert!(Instant::now() < end, "waited {within:?} for: {name}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A peer played by hand.
struct FakePeer {
    rb: ReadBuf,
    r: BoxAsyncReadVectored,
    w: OwnedWriteHalf,
}

impl FakePeer {
    fn new(stream: TcpStream) -> Self {
        stream.set_nodelay(true).unwrap();
        let (r, w) = stream.into_split();
        Self {
            rb: ReadBuf::new(),
            r: Box::new(r),
            w,
        }
    }

    async fn send_handshake(&mut self, info_hash: Id20) {
        let mut buf = [0u8; 100];
        let len = Handshake::new(info_hash, Id20::new([7; 20])).serialize_unchecked_len(&mut buf);
        self.w.write_all(&buf[..len]).await.unwrap();
    }

    async fn read_handshake(&mut self) {
        let within = Duration::from_secs(5);
        self.rb.read_handshake(&mut self.r, within).await.unwrap();
    }

    /// Connects to a session that has the torrent.
    async fn connect(to: SocketAddr, info_hash: Id20) -> Self {
        Self::connect_from(Ipv4Addr::LOCALHOST, to, info_hash).await
    }

    async fn connect_from(from: Ipv4Addr, to: SocketAddr, info_hash: Id20) -> Self {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind((from, 0).into()).unwrap();
        let mut p = Self::new(socket.connect(to).await.unwrap());
        p.send_handshake(info_hash).await;
        p.read_handshake().await;
        p
    }

    /// Takes the next connection of a session.
    async fn accept(l: &TcpListener, info_hash: Id20) -> Self {
        let mut p = Self::new(l.accept().await.unwrap().0);
        p.read_handshake().await;
        p.send_handshake(info_hash).await;
        p
    }

    async fn send(&mut self, m: Message<'_>) {
        let mut buf = vec![0u8; 64 * 1024];
        let len = m.serialize(&mut buf, &Default::default).unwrap();
        self.w.write_all(&buf[..len]).await.unwrap();
    }

    /// Says that it has all of `pieces` pieces and lets the other side ask for them.
    async fn offer_all(&mut self, pieces: usize) {
        let mut bits = vec![0u8; pieces.div_ceil(8)];
        for i in 0..pieces {
            bits[i / 8] |= 0x80 >> (i % 8);
        }
        self.send(Message::Bitfield(ByteBuf(&bits))).await;
        self.send(Message::Unchoke).await;
    }

    async fn next(&mut self, within: Duration) -> crate::Result<Message<'_>> {
        self.rb.read_message(&mut self.r, within).await
    }

    /// The next request for a block; other messages are skipped.
    async fn next_request(&mut self, within: Duration) -> Request {
        loop {
            if let Message::Request(r) = self.next(within).await.unwrap() {
                return r;
            }
        }
    }

    async fn answer(&mut self, r: &Request, data: &[u8]) {
        let begin = r.index as usize * PIECE + r.begin as usize;
        let block = &data[begin..begin + r.length as usize];
        self.send(Message::Piece(Piece::from_data(r.index, r.begin, block)))
            .await;
    }
}

/// Files on disk whose reads can be made to fail or to wait.
#[derive(Default)]
struct Faults {
    fail_reads: AtomicU32,
    failed: AtomicU32,
    hold_reads: AtomicBool,
    held: AtomicU32,
}

#[derive(Clone)]
struct FaultyFactory(Arc<Faults>);

impl StorageFactory for FaultyFactory {
    type Storage = Faulty;

    fn create(
        &self,
        shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<Faulty> {
        Ok(Faulty {
            faults: self.0.clone(),
            inner: Box::new(FilesystemStorageFactory::default().create(shared, metadata)?),
        })
    }

    fn clone_box(&self) -> BoxStorageFactory {
        self.clone().boxed()
    }
}

struct Faulty {
    faults: Arc<Faults>,
    inner: Box<dyn TorrentStorage>,
}

impl TorrentStorage for Faulty {
    fn init(
        &mut self,
        shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<()> {
        self.inner.init(shared, metadata)
    }

    fn pread_exact(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        if self.faults.hold_reads.load(Ordering::SeqCst) {
            self.faults.held.fetch_add(1, Ordering::SeqCst);
            while self.faults.hold_reads.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        if self.faults.fail_reads.load(Ordering::SeqCst) > 0 {
            self.faults.fail_reads.fetch_sub(1, Ordering::SeqCst);
            self.faults.failed.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("another program uses the file");
        }
        self.inner.pread_exact(file_id, offset, buf)
    }

    fn pwrite_all(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
        self.inner.pwrite_all(file_id, offset, buf)
    }

    fn remove_file(&self, file_id: usize, filename: &Path) -> anyhow::Result<()> {
        self.inner.remove_file(file_id, filename)
    }

    fn remove_directory_if_empty(&self, path: &Path) -> anyhow::Result<()> {
        self.inner.remove_directory_if_empty(path)
    }

    fn ensure_file_length(&self, file_id: usize, length: u64) -> anyhow::Result<()> {
        self.inner.ensure_file_length(file_id, length)
    }

    fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
        Ok(Box::new(Faulty {
            faults: self.faults.clone(),
            inner: self.inner.take()?,
        }))
    }
}

/// A pause while a piece's hash is being checked: the piece is fetched again after the pause.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pause_during_a_hash_check_loses_no_piece() {
    let dir = tempfile::tempdir().unwrap();
    let (seed, _seed_handle, torrent) = seeder(&dir.path().join("s"), 20).await;
    let faults = Arc::new(Faults::default());
    let leech_dir = dir.path().join("l");
    let s = session(&leech_dir).await;
    let handle = leech(
        &s,
        &torrent,
        &leech_dir,
        Some(FaultyFactory(faults.clone()).boxed()),
    )
    .await;

    faults.hold_reads.store(true, Ordering::SeqCst);
    add_peer(&handle, seed.listen_addr().unwrap());
    wait_for("a hash check", Duration::from_secs(20), || {
        faults.held.load(Ordering::SeqCst) > 0
    })
    .await;
    s.pause(&handle).await.unwrap();
    faults.hold_reads.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(200)).await;

    s.unpause(&handle).await.unwrap();
    add_peer(&handle, seed.listen_addr().unwrap());
    tokio::time::timeout(Duration::from_secs(30), handle.wait_until_completed())
        .await
        .expect("a piece was lost in the pause")
        .unwrap();
    assert_eq!(
        std::fs::read(leech_dir.join("data.bin")).unwrap(),
        std::fs::read(dir.path().join("s").join("data.bin")).unwrap()
    );
    s.stop().await;
    seed.stop().await;
}

/// A file another program holds for a moment when a piece is to be checked: the piece is
/// fetched again and the download ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_piece_that_cannot_be_read_back_is_fetched_again() {
    let dir = tempfile::tempdir().unwrap();
    let (seed, _seed_handle, torrent) = seeder(&dir.path().join("s"), 8).await;
    let faults = Arc::new(Faults::default());
    let leech_dir = dir.path().join("l");
    let s = session(&leech_dir).await;
    let handle = leech(
        &s,
        &torrent,
        &leech_dir,
        Some(FaultyFactory(faults.clone()).boxed()),
    )
    .await;
    faults.fail_reads.store(1, Ordering::SeqCst);
    add_peer(&handle, seed.listen_addr().unwrap());
    tokio::time::timeout(Duration::from_secs(60), handle.wait_until_completed())
        .await
        .expect("the piece that could not be read was never fetched again")
        .unwrap();
    assert_eq!(faults.failed.load(Ordering::SeqCst), 1);
    s.stop().await;
    seed.stop().await;
}

/// A choke drops the requests that were not answered (BEP 3): they are made again after the
/// unchoke.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_dropped_by_a_choke_are_made_again() {
    const PIECES: usize = 20;
    let within = Duration::from_secs(3);
    let dir = tempfile::tempdir().unwrap();
    let (seed, seed_handle, torrent) = seeder(&dir.path().join("s"), PIECES).await;
    let data = std::fs::read(dir.path().join("s").join("data.bin")).unwrap();
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let leech_dir = dir.path().join("l");
    let s = session(&leech_dir).await;
    let handle = leech(&s, &torrent, &leech_dir, None).await;
    add_peer(&handle, l.local_addr().unwrap());
    let mut p = FakePeer::accept(&l, seed_handle.info_hash()).await;
    p.offer_all(PIECES).await;
    let mut asked = HashSet::new();
    while asked.len() < PIECES {
        asked.insert(p.next_request(within).await.index);
    }
    p.send(Message::Choke).await;
    p.send(Message::Unchoke).await;
    for _ in 0..PIECES {
        let r = p.next_request(within).await;
        p.answer(&r, &data).await;
    }
    tokio::time::timeout(within, handle.wait_until_completed())
        .await
        .expect("the download did not end")
        .unwrap();
    assert_eq!(std::fs::read(leech_dir.join("data.bin")).unwrap(), data);
    s.stop().await;
    seed.stop().await;
}

/// The pieces a peer was given before it choked us are fetched from another peer, also when
/// the first one stays connected and never unchokes us.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pieces_of_a_choking_peer_come_from_another_one() {
    const PIECES: usize = 20;
    let dir = tempfile::tempdir().unwrap();
    let (seed, seed_handle, torrent) = seeder(&dir.path().join("s"), PIECES).await;
    let data = std::fs::read(dir.path().join("s").join("data.bin")).unwrap();
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let leech_dir = dir.path().join("l");
    let s = session(&leech_dir).await;
    let handle = leech(&s, &torrent, &leech_dir, None).await;
    add_peer(&handle, l.local_addr().unwrap());
    let mut p = FakePeer::accept(&l, seed_handle.info_hash()).await;
    p.offer_all(PIECES).await;
    for _ in 0..PIECES {
        p.next_request(Duration::from_secs(3)).await;
    }
    p.send(Message::Choke).await;
    let chatter = tokio::spawn(async move {
        loop {
            p.send(Message::KeepAlive).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    });
    add_peer(&handle, seed.listen_addr().unwrap());
    tokio::time::timeout(Duration::from_secs(15), handle.wait_until_completed())
        .await
        .expect("the pieces stayed with the peer that chokes us")
        .unwrap();
    assert_eq!(std::fs::read(leech_dir.join("data.bin")).unwrap(), data);
    chatter.abort();
    s.stop().await;
    seed.stop().await;
}

/// A peer with nothing to say stays connected for longer than 10 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_silent_peer_keeps_its_connection() {
    let dir = tempfile::tempdir().unwrap();
    let (seed, seed_handle, _torrent) = seeder(&dir.path().join("s"), 4).await;
    let data = std::fs::read(dir.path().join("s").join("data.bin")).unwrap();
    let mut p = FakePeer::connect(seed.listen_addr().unwrap(), seed_handle.info_hash()).await;
    tokio::time::sleep(Duration::from_secs(13)).await;
    let block = Request {
        index: 1,
        begin: 0,
        length: PIECE as u32,
    };
    p.send(Message::Request(block)).await;
    loop {
        let m = p.next(Duration::from_secs(5)).await;
        if let Message::Piece(piece) = m.expect("the silent peer was dropped") {
            assert_eq!(piece.index, 1);
            let (a, b) = piece.data();
            assert_eq!([a, b].concat(), data[PIECE..2 * PIECE]);
            break;
        }
    }
    seed.stop().await;
}

/// The limit the user set is the one that counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_chosen_limit_for_silent_peers_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let (seed, seed_handle, torrent) = seeder(&dir.path().join("s"), 4).await;
    let leech_dir = dir.path().join("l");
    let s = session_with(&leech_dir, |o| {
        o.connect = Some(ConnectionOptions {
            peer_opts: Some(PeerConnectionOptions {
                read_write_timeout: Some(Duration::from_secs(1)),
                ..Default::default()
            }),
            ..Default::default()
        });
    })
    .await;
    let _handle = leech(&s, &torrent, &leech_dir, None).await;
    let mut p = FakePeer::connect(s.listen_addr().unwrap(), seed_handle.info_hash()).await;
    let start = Instant::now();
    while p.next(Duration::from_secs(8)).await.is_ok() {}
    let after = start.elapsed();
    assert!(after < Duration::from_secs(6), "dropped after {after:?}");
    s.stop().await;
    seed.stop().await;
}
/// A finished torrent dials a peer whose connection broke when a tracker, the DHT or another
/// peer names it again, but not at once and not a peer that has everything.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_seeding_torrent_calls_back_a_peer_that_is_named_again() {
    let dir = tempfile::tempdir().unwrap();
    let (seed, handle, _torrent) = seeder(&dir.path().join("s"), 4).await;
    let soon = Duration::from_millis(300);
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = l.local_addr().unwrap();
    let idle = || {
        let snap = handle
            .live()
            .unwrap()
            .per_peer_stats_snapshot(crate::PeerStatsFilter {
                state: crate::PeerStatsFilterState::All,
            });
        snap.peers[&addr.to_string()].state == "not needed"
    };

    add_peer(&handle, addr);
    let mut p = FakePeer::accept(&l, handle.info_hash()).await;
    p.send(Message::Interested).await;
    drop(p);
    wait_for("the lost peer", Duration::from_secs(5), idle).await;
    add_peer(&handle, addr);
    assert!(
        tokio::time::timeout(soon, l.accept()).await.is_err(),
        "called back at once"
    );
    // A test waits 1 s where the program waits two minutes.
    tokio::time::sleep(Duration::from_secs(1)).await;
    add_peer(&handle, addr);
    let mut p = tokio::time::timeout(
        Duration::from_secs(5),
        FakePeer::accept(&l, handle.info_hash()),
    )
    .await
    .expect("never called back");

    // Now it has everything: there is nothing to give it.
    p.offer_all(4).await;
    p.send(Message::NotInterested).await;
    while p.next(Duration::from_secs(8)).await.is_ok() {}
    wait_for("the seed is let go", Duration::from_secs(5), idle).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    add_peer(&handle, addr);
    assert!(
        tokio::time::timeout(soon, l.accept()).await.is_err(),
        "a seed was called back by a seed"
    );
    seed.stop().await;
}

/// PEX: a bounded number of addresses from a message, and one message a minute.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flood_of_peer_exchange_is_cut() {
    use peer_binary_protocol::extended::{ExtendedMessage, PeerExtendedMessageIds, ut_pex::UtPex};
    let dir = tempfile::tempdir().unwrap();
    let (seed, handle, _torrent) = seeder(&dir.path().join("s"), 4).await;
    let mut p = FakePeer::connect(seed.listen_addr().unwrap(), handle.info_hash()).await;
    for n in 0..3u8 {
        // Port 0: nothing is dialled.
        let addrs = (0..=255u8).map(move |i| SocketAddr::from(([10, 9, n, i], 0)));
        let pex = UtPex::from_addrs(addrs.clone().take(200), addrs.skip(200));
        let mut buf = vec![0u8; 4096];
        let len = Message::Extended(ExtendedMessage::UtPex(pex.as_borrowed()))
            .serialize(&mut buf, &PeerExtendedMessageIds::my)
            .unwrap();
        p.w.write_all(&buf[..len]).await.unwrap();
    }
    let known = || handle.live().unwrap().stats_snapshot().peer_stats.seen;
    wait_for("the first message", Duration::from_secs(5), || known() > 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(known(), 1 + 100);
    seed.stop().await;
}
/// A peer that came in while the torrent was finished is called back, on the port it listens
/// on, when the user chooses more files.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn incoming_peers_are_called_back_after_choosing_more_files() {
    use peer_binary_protocol::extended::{ExtendedMessage, handshake::ExtendedHandshake};
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    for name in ["a.bin", "b.bin"] {
        create_new_file_with_random_content(&src.join(name), 4 * PIECE);
    }
    let torrent = crate::create_torrent(
        &src,
        CreateTorrentOptions {
            piece_length: Some(PIECE as u32),
            ..Default::default()
        },
        &crate::spawn_utils::BlockingSpawner::new(1),
    )
    .await
    .unwrap();
    let leech_dir = dir.path().join("l");
    let s = session(&leech_dir).await;
    let handle = s
        .add_torrent(
            AddTorrent::from_bytes(torrent.as_bytes().unwrap()),
            Some(AddTorrentOptions {
                output_folder: Some(leech_dir.to_str().unwrap().to_owned()),
                overwrite: true,
                // Nothing to fetch: finished at once.
                only_files: Some(vec![]),
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    handle.wait_until_initialized().await.unwrap();

    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let mut p = FakePeer::connect(s.listen_addr().unwrap(), handle.info_hash()).await;
    let mut hs = ExtendedHandshake::new();
    hs.p = Some(l.local_addr().unwrap().port().into());
    p.send(Message::Extended(ExtendedMessage::Handshake(hs)))
        .await;
    p.offer_all(8).await;
    let live = handle.live().unwrap();
    wait_for("the peer", Duration::from_secs(5), || {
        live.stats_snapshot().peer_stats.live_seeders == 1
    })
    .await;
    drop(p);
    wait_for("the peer to leave", Duration::from_secs(5), || {
        live.stats_snapshot().peer_stats.live == 0
    })
    .await;

    s.update_only_files(&handle, &HashSet::from([0]))
        .await
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        FakePeer::accept(&l, handle.info_hash()),
    )
    .await
    .expect("not called back on its listening port");
    s.stop().await;
}
/// A peer that keeps sending bad data is refused, and the others are not.
#[cfg_attr(target_os = "macos", ignore = "macOS has no second loopback address")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_that_sends_bad_data_is_refused() {
    const PIECES: usize = 20;
    let within = Duration::from_secs(5);
    let liar = Ipv4Addr::new(127, 0, 0, 2);
    let dir = tempfile::tempdir().unwrap();
    let (seed, seed_handle, torrent) = seeder(&dir.path().join("s"), PIECES).await;
    let data = std::fs::read(dir.path().join("s").join("data.bin")).unwrap();
    let hash = seed_handle.info_hash();
    let leech_dir = dir.path().join("l");
    let s = session(&leech_dir).await;
    let to = s.listen_addr().unwrap();
    let handle = leech(&s, &torrent, &leech_dir, None).await;
    let garbage = vec![0u8; data.len()];
    for round in 0..3 {
        assert!(!s.is_blocked(liar.into()), "refused after {round} bad pieces");
        let mut p = FakePeer::connect_from(liar, to, hash).await;
        p.offer_all(PIECES).await;
        let r = p.next_request(within).await;
        p.answer(&r, &garbage).await;
        while p.next(within).await.is_ok() {}
        // A good piece from somebody else: the disk works.
        let mut honest = FakePeer::connect(to, hash).await;
        honest.offer_all(PIECES).await;
        let r = honest.next_request(within).await;
        honest.answer(&r, &data).await;
        wait_for("a good piece", within, || {
            handle.stats().progress_bytes >= (round + 1) * PIECE as u64
        })
        .await;
    }
    wait_for("the ban", within, || s.is_blocked(liar.into())).await;
    assert!(!s.is_blocked(Ipv4Addr::LOCALHOST.into()));
    add_peer(&handle, seed.listen_addr().unwrap());
    tokio::time::timeout(Duration::from_secs(30), handle.wait_until_completed())
        .await
        .expect("the download did not end")
        .unwrap();
    assert_eq!(std::fs::read(leech_dir.join("data.bin")).unwrap(), data);
    s.stop().await;
    seed.stop().await;
}
/// A cancelled request that still waits for the upload limit is not answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_requests_are_not_answered() {
    let dir = tempfile::tempdir().unwrap();
    let seed_dir = dir.path().join("s");
    std::fs::create_dir_all(&seed_dir).unwrap();
    let file = seed_dir.join("data.bin");
    create_new_file_with_random_content(&file, 20 * PIECE);
    // Four blocks a second.
    let seed = session_with(&seed_dir, |o| {
        o.ratelimits = crate::limits::LimitsConfig {
            upload_bps: std::num::NonZeroU32::new(4 * PIECE as u32),
            download_bps: None,
        };
    })
    .await;
    let (_torrent, handle) = seed
        .create_and_serve_torrent(
            &file,
            CreateTorrentOptions {
                piece_length: Some(PIECE as u32),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    handle.wait_until_initialized().await.unwrap();
    let block = |index| Request {
        index,
        begin: 0,
        length: PIECE as u32,
    };
    let mut p = FakePeer::connect(seed.listen_addr().unwrap(), handle.info_hash()).await;
    for i in 0..20 {
        p.send(Message::Request(block(i))).await;
    }
    for i in 10..20 {
        p.send(Message::Cancel(block(i))).await;
    }
    // Wanted after all.
    p.send(Message::Request(block(15))).await;
    let mut got = Vec::new();
    while got.last() != Some(&15) {
        let m = p.next(Duration::from_secs(5)).await;
        if let Message::Piece(piece) = m.expect("the block asked for again did not come") {
            got.push(piece.index);
        }
    }
    let cancelled: Vec<u32> = got.into_iter().filter(|i| *i >= 10 && *i != 15).collect();
    assert_eq!(cancelled, Vec::<u32>::new());
    seed.stop().await;
}

/// A seed hears a keep-alive from us in time while pieces from others arrive.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn keep_alives_go_out_while_pieces_arrive() {
    const PIECES: usize = 40;
    let dir = tempfile::tempdir().unwrap();
    let (seed, seed_handle, torrent) = seeder(&dir.path().join("s"), PIECES).await;
    let data = std::fs::read(dir.path().join("s").join("data.bin")).unwrap();
    let hash = seed_handle.info_hash();
    seed.stop().await;
    let leech_dir = dir.path().join("l");
    // With upload slots a peer is choked at first, and hears from us every 4 s.
    let s = session_with(&leech_dir, |o| {
        o.peer_rules = crate::PeerRulesConfig {
            upload_slots_per_torrent: Some(1),
            ..Default::default()
        };
    })
    .await;
    let _handle = leech(&s, &torrent, &leech_dir, None).await;
    let to = s.listen_addr().unwrap();
    let mut quiet = FakePeer::connect(to, hash).await;
    quiet.offer_all(PIECES).await;
    quiet.send(Message::Choke).await;
    let mut slow = FakePeer::connect(to, hash).await;
    slow.offer_all(PIECES).await;
    let sender = tokio::spawn(async move {
        loop {
            let r = slow.next_request(Duration::from_secs(60)).await;
            tokio::time::sleep(Duration::from_millis(250)).await;
            slow.answer(&r, &data).await;
        }
    });
    let heard = tokio::time::timeout(Duration::from_secs(7), async {
        while !matches!(
            quiet.next(Duration::from_secs(30)).await.unwrap(),
            Message::KeepAlive
        ) {}
    })
    .await;
    assert!(heard.is_ok(), "no keep-alive while pieces arrive");
    sender.abort();
    s.stop().await;
}
/// A connection that says nonsense and one that closes early do not hold up the next one, which
/// was waiting for nobody else to connect.
#[tokio::test]
async fn a_failed_handshake_does_not_hold_up_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let (s, torrent, _) = seeder(dir.path(), 2).await;
    let to = s.listen_addr().unwrap();
    let bad = TcpStream::connect(to).await.unwrap();
    let mut good = FakePeer::new(TcpStream::connect(to).await.unwrap());
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(bad);
    tokio::time::sleep(Duration::from_millis(200)).await;
    good.send_handshake(torrent.info_hash()).await;
    good.read_handshake().await;
    let m = good.next(Duration::from_secs(5)).await;
    assert!(m.is_ok(), "{m:?}");
    s.stop().await;
}

/// An HTTP tracker that answers with no peers. Returns its announce URL and the announces it
/// got, each as "event uploaded downloaded left".
async fn tracker() -> (String, Arc<parking_lot::Mutex<Vec<String>>>) {
    use tokio::io::AsyncReadExt;
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let url = format!("http://{}/announce", l.local_addr().unwrap());
    let log = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let asked = log.clone();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = l.accept().await.unwrap();
            let asked = asked.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let query = request.split([' ', '?']).nth(2).unwrap_or_default();
                let field = |name: &str| {
                    let v = query.split('&').find_map(|p| p.strip_prefix(name));
                    v.unwrap_or("-").to_owned()
                };
                asked.lock().push(format!(
                    "{} {} {} {}",
                    field("event="),
                    field("uploaded="),
                    field("downloaded="),
                    field("left=")
                ));
                let body = "d8:intervali1800e5:peers0:e";
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n", body.len());
                let answer = format!("{head}Connection: close\r\n\r\n{body}");
                let _ = s.write_all(answer.as_bytes()).await;
            });
        }
    });
    (url, log)
}

/// What a tracker hears of a seed that is paused and of a download that is removed: true
/// numbers to the end, and "completed" as soon as the download is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trackers_are_told_true_numbers() {
    const PIECES: usize = 10;
    let size = PIECES * PIECE;
    let dir = tempfile::tempdir().unwrap();
    let with_trackers = |o: &mut SessionOptions| {
        o.disable_trackers = false;
        o.tracker_options.stop_timeout = Duration::from_secs(3);
    };
    let (url, said) = tracker().await;
    let said = || said.lock().clone();

    let seed_dir = dir.path().join("s");
    std::fs::create_dir_all(&seed_dir).unwrap();
    let file = seed_dir.join("data.bin");
    create_new_file_with_random_content(&file, size);
    let seed = session_with(&seed_dir, with_trackers).await;
    let (torrent, seed_handle) = seed
        .create_and_serve_torrent(
            &file,
            CreateTorrentOptions {
                piece_length: Some(PIECE as u32),
                trackers: vec![url],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let within = Duration::from_secs(10);
    wait_for("the seed's start", within, || said().len() == 1).await;
    assert_eq!(said()[0], "started 0 0 0");

    let leech_dir = dir.path().join("l");
    let s = session_with(&leech_dir, with_trackers).await;
    let handle = leech(&s, &torrent.as_bytes().unwrap(), &leech_dir, None).await;
    wait_for("the download's start", within, || said().len() == 2).await;
    assert_eq!(said()[1], format!("started 0 0 {size}"));
    add_peer(&handle, seed.listen_addr().unwrap());
    wait_for("the end of the download", within, || said().len() == 3).await;
    assert_eq!(said()[2], format!("completed 0 {size} 0"));

    seed.pause(&seed_handle).await.unwrap();
    wait_for("the seed's stop", within, || said().len() == 4).await;
    assert_eq!(said()[3], format!("stopped {size} 0 0"));
    s.delete(handle.id().into(), false).await.unwrap();
    wait_for("the download's stop", within, || said().len() == 5).await;
    assert_eq!(said()[4], format!("stopped 0 {size} 0"));

    // The seed goes on: counted from the new "started".
    seed.unpause(&seed_handle).await.unwrap();
    wait_for("the seed's second start", within, || said().len() == 6).await;
    assert_eq!(said()[5], "started 0 0 0");
    s.stop().await;
    seed.stop().await;
}