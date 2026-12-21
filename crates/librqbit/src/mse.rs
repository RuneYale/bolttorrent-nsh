//! Message Stream Encryption (MSE, also called PE): the obfuscated handshake used by
//! µTorrent, libtorrent (qBittorrent, Deluge), Transmission and others.
//!
//! ```text
//! 1 A->B: Diffie Hellman Ya, PadA
//! 2 B->A: Diffie Hellman Yb, PadB
//! 3 A->B: HASH('req1', S), HASH('req2', SKEY) xor HASH('req3', S),
//!         ENCRYPT(VC, crypto_provide, len(PadC), PadC, len(IA)), ENCRYPT(IA)
//! 4 B->A: ENCRYPT(VC, crypto_select, len(padD), padD), ENCRYPT2(Payload Stream)
//! 5 A->B: ENCRYPT2(Payload Stream)
//! ```
//!
//! The DH group is the 768-bit prime with generator 2, SKEY is the info hash, HASH is SHA-1
//! and ENCRYPT is RC4 keyed with HASH('keyA'|'keyB', S, SKEY) with the first 1024 bytes of
//! the keystream thrown away. ENCRYPT2 is RC4 continuing the same keystream or plaintext,
//! whichever B selected.
//!
//! The connection initiator sends the BitTorrent handshake as the initial payload (IA), as
//! libtorrent does; the receiving side accepts any IA (also none) and hands it on as the
//! first bytes of the stream.

use std::{
    io::IoSliceMut,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};

use anyhow::{Context as _, bail, ensure};
use librqbit_core::hash_id::Id20;
use num_bigint::BigUint;
use serde::{Deserialize, Serialize};
use sha1w::ISha1;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::{
    type_aliases::{BoxAsyncReadVectored, BoxAsyncWrite},
    vectored_traits::AsyncReadVectored,
};

/// The 768-bit MODP prime of the MSE spec (Oakley group 1), big-endian.
const DH_PRIME: [u8; KEY_LEN] = [
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xC9, 0x0F, 0xDA, 0xA2, 0x21, 0x68, 0xC2, 0x34,
    0xC4, 0xC6, 0x62, 0x8B, 0x80, 0xDC, 0x1C, 0xD1, 0x29, 0x02, 0x4E, 0x08, 0x8A, 0x67, 0xCC, 0x74,
    0x02, 0x0B, 0xBE, 0xA6, 0x3B, 0x13, 0x9B, 0x22, 0x51, 0x4A, 0x08, 0x79, 0x8E, 0x34, 0x04, 0xDD,
    0xEF, 0x95, 0x19, 0xB3, 0xCD, 0x3A, 0x43, 0x1B, 0x30, 0x2B, 0x0A, 0x6D, 0xF2, 0x5F, 0x14, 0x37,
    0x4F, 0xE1, 0x35, 0x6D, 0x6D, 0x51, 0xC2, 0x45, 0xE4, 0x85, 0xB5, 0x76, 0x62, 0x5E, 0x7E, 0xC6,
    0xF4, 0x4C, 0x42, 0xE9, 0xA6, 0x3A, 0x36, 0x21, 0x00, 0x00, 0x00, 0x00, 0x00, 0x09, 0x05, 0x63,
];
const KEY_LEN: usize = 96;
const VC: [u8; 8] = [0; 8];
const MAX_PAD: usize = 512;
/// Bytes read past Ya while looking for HASH('req1', S): PadA plus the hash.
const REQ1_SEARCH: usize = MAX_PAD + 20;
/// Bytes read past Yb while looking for ENCRYPT(VC): PadB plus VC.
const VC_SEARCH: usize = MAX_PAD + 8;

pub const CRYPTO_PLAINTEXT: u32 = 0x01;
pub const CRYPTO_RC4: u32 = 0x02;

/// How a session uses protocol encryption.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EncryptionMode {
    /// Connect encrypted first and fall back to plain; accept both, picking RC4 when the
    /// other side offers it.
    #[default]
    Prefer,
    /// Only RC4-encrypted connections, both ways.
    Require,
    /// Connect plain first and fall back to encrypted; accept both, picking plaintext when
    /// the other side offers it.
    Allow,
    /// Never encrypt: plain connections only, encrypted handshakes are refused.
    Off,
}

impl EncryptionMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            EncryptionMode::Prefer => "prefer",
            EncryptionMode::Require => "require",
            EncryptionMode::Allow => "allow",
            EncryptionMode::Off => "off",
        }
    }

    /// Whether a plain BitTorrent handshake from a peer is accepted.
    pub(crate) fn accepts_plain(&self) -> bool {
        !matches!(self, EncryptionMode::Require)
    }

    /// Whether an MSE handshake from a peer is accepted.
    pub(crate) fn accepts_mse(&self) -> bool {
        !matches!(self, EncryptionMode::Off)
    }

    /// What we answer to the methods a connecting peer provides; None = no match.
    pub(crate) fn select(&self, provide: u32) -> Option<u32> {
        let rc4 = provide & CRYPTO_RC4 != 0;
        let plain = provide & CRYPTO_PLAINTEXT != 0;
        match self {
            EncryptionMode::Off => None,
            EncryptionMode::Require => rc4.then_some(CRYPTO_RC4),
            EncryptionMode::Prefer if rc4 => Some(CRYPTO_RC4),
            EncryptionMode::Allow if plain => Some(CRYPTO_PLAINTEXT),
            EncryptionMode::Prefer | EncryptionMode::Allow => {
                if rc4 {
                    Some(CRYPTO_RC4)
                } else if plain {
                    Some(CRYPTO_PLAINTEXT)
                } else {
                    None
                }
            }
        }
    }

    /// The handshakes an outgoing connection tries, in order.
    pub(crate) fn outgoing_attempts(&self) -> &'static [OutgoingAttempt] {
        use OutgoingAttempt::*;
        match self {
            EncryptionMode::Prefer => &[Mse(CRYPTO_RC4), Plain],
            EncryptionMode::Require => &[Mse(CRYPTO_RC4)],
            EncryptionMode::Allow => &[Plain, Mse(CRYPTO_RC4 | CRYPTO_PLAINTEXT)],
            EncryptionMode::Off => &[Plain],
        }
    }
}

impl std::str::FromStr for EncryptionMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s.trim().to_ascii_lowercase().as_str() {
            "prefer" => EncryptionMode::Prefer,
            "require" => EncryptionMode::Require,
            "allow" => EncryptionMode::Allow,
            "off" => EncryptionMode::Off,
            other => bail!("unknown encryption mode {other:?}: use prefer, require, allow or off"),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OutgoingAttempt {
    Plain,
    /// An MSE handshake providing these crypto methods.
    Mse(u32),
}

/// RC4 as MSE uses it.
#[derive(Clone)]
pub(crate) struct Rc4 {
    s: [u8; 256],
    i: u8,
    j: u8,
}

impl Rc4 {
    fn new(key: &[u8]) -> Self {
        let mut s = [0u8; 256];
        for (v, i) in s.iter_mut().zip(0u8..=255) {
            *v = i;
        }
        let mut j = 0u8;
        for i in 0..256usize {
            j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
            s.swap(i, usize::from(j));
        }
        Self { s, i: 0, j: 0 }
    }

    /// The MSE cipher: RC4 with the first 1024 bytes of keystream discarded.
    fn new_mse(key: &[u8]) -> Self {
        let mut rc4 = Self::new(key);
        rc4.apply(&mut [0u8; 1024]);
        rc4
    }

    pub(crate) fn apply(&mut self, data: &mut [u8]) {
        for b in data {
            self.i = self.i.wrapping_add(1);
            self.j = self.j.wrapping_add(self.s[self.i as usize]);
            self.s.swap(self.i as usize, self.j as usize);
            let k = self.s[self.s[self.i as usize].wrapping_add(self.s[self.j as usize]) as usize];
            *b ^= k;
        }
    }
}

fn sha1(parts: &[&[u8]]) -> [u8; 20] {
    let mut h = sha1w::Sha1::new();
    for p in parts {
        h.update(p);
    }
    h.finish()
}

/// HASH('req2', SKEY), which the receiving side uses to find the torrent.
pub(crate) fn req2_hash(info_hash: &Id20) -> [u8; 20] {
    sha1(&[b"req2", &info_hash.0])
}

struct DhKeys {
    private: BigUint,
    public: [u8; KEY_LEN],
}

fn to_key_bytes(n: &BigUint) -> [u8; KEY_LEN] {
    let bytes = n.to_bytes_be();
    let mut out = [0u8; KEY_LEN];
    out[KEY_LEN - bytes.len()..].copy_from_slice(&bytes);
    out
}

impl DhKeys {
    fn generate() -> Self {
        // 160 bits of secret, as the spec recommends.
        let mut x = [0u8; 20];
        rand::fill(&mut x[..]);
        Self::from_private(&x)
    }

    fn from_private(x: &[u8]) -> Self {
        let private = BigUint::from_bytes_be(x);
        let p = BigUint::from_bytes_be(&DH_PRIME);
        let public = BigUint::from(2u32).modpow(&private, &p);
        Self {
            public: to_key_bytes(&public),
            private,
        }
    }

    /// S, the shared secret, from the other side's public key.
    fn secret(&self, other: &[u8]) -> anyhow::Result<[u8; KEY_LEN]> {
        let p = BigUint::from_bytes_be(&DH_PRIME);
        let y = BigUint::from_bytes_be(other);
        // 1 and p-1 (and anything out of range) would make S guessable.
        ensure!(
            y > BigUint::from(1u32) && y < &p - 1u32,
            "peer sent an invalid Diffie-Hellman key"
        );
        Ok(to_key_bytes(&y.modpow(&self.private, &p)))
    }
}

fn random_pad() -> Vec<u8> {
    let mut pad = vec![0u8; rand::random_range(0..=MAX_PAD)];
    rand::fill(&mut pad[..]);
    pad
}

/// Bytes read from the peer during the handshake, consumed from the front.
struct Incoming<'a> {
    reader: &'a mut BoxAsyncReadVectored,
    buf: Vec<u8>,
    pos: usize,
}

impl<'a> Incoming<'a> {
    fn new(reader: &'a mut BoxAsyncReadVectored, prefix: Vec<u8>) -> Self {
        Self {
            reader,
            buf: prefix,
            pos: 0,
        }
    }

    fn available(&self) -> usize {
        self.buf.len() - self.pos
    }

    /// Reads until at least `n` bytes are buffered.
    async fn fill(&mut self, n: usize) -> anyhow::Result<()> {
        let mut chunk = [0u8; 1024];
        while self.available() < n {
            let got = self
                .reader
                .read(&mut chunk)
                .await
                .context("error reading encryption handshake")?;
            if got == 0 {
                bail!("peer closed the connection during the encryption handshake");
            }
            self.buf.extend_from_slice(&chunk[..got]);
        }
        Ok(())
    }

    async fn take(&mut self, n: usize) -> anyhow::Result<Vec<u8>> {
        self.fill(n).await?;
        let out = self.buf[self.pos..self.pos + n].to_vec();
        self.pos += n;
        Ok(out)
    }

    /// Skips bytes until just past `pattern`, which must end within `within` bytes.
    async fn sync(&mut self, pattern: &[u8], within: usize) -> anyhow::Result<()> {
        loop {
            let window = &self.buf[self.pos..];
            let limit = window.len().min(within);
            if let Some(at) = window[..limit]
                .windows(pattern.len())
                .position(|w| w == pattern)
            {
                self.pos += at + pattern.len();
                return Ok(());
            }
            if limit >= within {
                bail!("encryption handshake: synchronisation pattern not found");
            }
            self.fill(limit + 1).await?;
        }
    }

    fn rest(self) -> Vec<u8> {
        self.buf[self.pos..].to_vec()
    }
}

/// An established connection after the MSE handshake.
pub(crate) struct Established {
    pub reader: BoxAsyncReadVectored,
    pub writer: BoxAsyncWrite,
    /// RC4 protects the payload (as opposed to plaintext after an MSE handshake).
    pub rc4: bool,
}

fn wrap(
    reader: BoxAsyncReadVectored,
    writer: BoxAsyncWrite,
    prefix: Vec<u8>,
    ciphers: Option<(Rc4, Rc4)>,
) -> Established {
    match ciphers {
        Some((decrypt, encrypt)) => Established {
            reader: Box::new(CipherReader::new(reader, prefix, Some(decrypt))),
            writer: Box::new(CipherWriter::new(writer, encrypt)),
            rc4: true,
        },
        None => Established {
            reader: if prefix.is_empty() {
                reader
            } else {
                Box::new(CipherReader::new(reader, prefix, None))
            },
            writer,
            rc4: false,
        },
    }
}

fn single_method(select: u32, allowed: u32) -> anyhow::Result<u32> {
    ensure!(
        (select == CRYPTO_RC4 || select == CRYPTO_PLAINTEXT) && select & allowed != 0,
        "peer selected an encryption method we did not offer ({select:#x})"
    );
    Ok(select)
}

/// The connecting side. `initial_payload` (normally our BitTorrent handshake) is sent
/// encrypted inside the MSE handshake.
pub(crate) async fn initiate(
    mut reader: BoxAsyncReadVectored,
    mut writer: BoxAsyncWrite,
    info_hash: &Id20,
    provide: u32,
    initial_payload: &[u8],
) -> anyhow::Result<Established> {
    initiate_with_keys(
        &mut reader,
        &mut writer,
        DhKeys::generate(),
        info_hash,
        provide,
        initial_payload,
    )
    .await
    .map(|(prefix, ciphers)| wrap(reader, writer, prefix, ciphers))
}

async fn initiate_with_keys(
    reader: &mut BoxAsyncReadVectored,
    writer: &mut BoxAsyncWrite,
    keys: DhKeys,
    info_hash: &Id20,
    provide: u32,
    initial_payload: &[u8],
) -> anyhow::Result<(Vec<u8>, Option<(Rc4, Rc4)>)> {
    let ia_len = u16::try_from(initial_payload.len()).context("initial payload is too long")?;

    let mut out = keys.public.to_vec();
    out.extend_from_slice(&random_pad());
    writer.write_all(&out).await.context("error writing Ya")?;

    let mut incoming = Incoming::new(reader, Vec::new());
    let yb = incoming.take(KEY_LEN).await?;
    let s = keys.secret(&yb)?;
    let skey = &info_hash.0;

    let mut encrypt = Rc4::new_mse(&sha1(&[b"keyA", &s, skey]));
    let mut decrypt = Rc4::new_mse(&sha1(&[b"keyB", &s, skey]));

    let req2 = req2_hash(info_hash);
    let req3 = sha1(&[b"req3", &s]);
    let mut out = sha1(&[b"req1", &s]).to_vec();
    out.extend(req2.iter().zip(req3.iter()).map(|(a, b)| a ^ b));
    let mut secret = VC.to_vec();
    secret.extend_from_slice(&provide.to_be_bytes());
    secret.extend_from_slice(&0u16.to_be_bytes()); // len(PadC)
    secret.extend_from_slice(&ia_len.to_be_bytes());
    secret.extend_from_slice(initial_payload);
    encrypt.apply(&mut secret);
    out.extend_from_slice(&secret);
    writer.write_all(&out).await.context("error writing step 3")?;
    writer.flush().await.context("error writing step 3")?;

    // B's VC is the first 8 bytes of its keystream.
    let mut vc = VC;
    decrypt.apply(&mut vc);
    incoming.sync(&vc, VC_SEARCH).await?;
    let mut head = incoming.take(4 + 2).await?;
    decrypt.apply(&mut head);
    let select = single_method(
        u32::from_be_bytes([head[0], head[1], head[2], head[3]]),
        provide,
    )?;
    let pad_d = u16::from_be_bytes([head[4], head[5]]) as usize;
    ensure!(pad_d <= MAX_PAD, "peer sent a padding that is too long");
    let mut pad = incoming.take(pad_d).await?;
    decrypt.apply(&mut pad);

    let mut rest = incoming.rest();
    if select == CRYPTO_RC4 {
        decrypt.apply(&mut rest);
        Ok((rest, Some((decrypt, encrypt))))
    } else {
        Ok((rest, None))
    }
}

/// What the receiving side learned from an MSE handshake.
pub(crate) struct Accepted {
    pub established: Established,
    pub info_hash: Id20,
}

/// The receiving side. `prefix` holds the bytes already read from the connection (the
/// start of Ya). `find_torrent` maps HASH('req2', SKEY) to the info hash of a torrent we
/// serve; `select` picks the crypto method from what the peer provides. The peer's initial
/// payload is returned as the first bytes of the reader.
pub(crate) async fn respond(
    mut reader: BoxAsyncReadVectored,
    mut writer: BoxAsyncWrite,
    prefix: Vec<u8>,
    find_torrent: impl Fn(&[u8; 20]) -> Option<Id20>,
    select: impl Fn(u32) -> Option<u32>,
) -> anyhow::Result<Accepted> {
    let (info_hash, prefix, ciphers) = respond_with_keys(
        &mut reader,
        &mut writer,
        prefix,
        DhKeys::generate(),
        find_torrent,
        select,
    )
    .await?;
    Ok(Accepted {
        established: wrap(reader, writer, prefix, ciphers),
        info_hash,
    })
}

async fn respond_with_keys(
    reader: &mut BoxAsyncReadVectored,
    writer: &mut BoxAsyncWrite,
    prefix: Vec<u8>,
    keys: DhKeys,
    find_torrent: impl Fn(&[u8; 20]) -> Option<Id20>,
    select: impl Fn(u32) -> Option<u32>,
) -> anyhow::Result<(Id20, Vec<u8>, Option<(Rc4, Rc4)>)> {
    let mut incoming = Incoming::new(reader, prefix);
    let ya = incoming.take(KEY_LEN).await?;
    let s = keys.secret(&ya)?;

    let mut out = keys.public.to_vec();
    out.extend_from_slice(&random_pad());
    writer.write_all(&out).await.context("error writing Yb")?;
    writer.flush().await.context("error writing Yb")?;

    incoming.sync(&sha1(&[b"req1", &s]), REQ1_SEARCH).await?;
    let masked = incoming.take(20).await?;
    let req3 = sha1(&[b"req3", &s]);
    let mut req2 = [0u8; 20];
    for (i, b) in req2.iter_mut().enumerate() {
        *b = masked[i] ^ req3[i];
    }
    let info_hash = find_torrent(&req2).context("encrypted connection for an unknown torrent")?;
    let skey = &info_hash.0;
    let mut decrypt = Rc4::new_mse(&sha1(&[b"keyA", &s, skey]));
    let mut encrypt = Rc4::new_mse(&sha1(&[b"keyB", &s, skey]));

    let mut head = incoming.take(8 + 4 + 2).await?;
    decrypt.apply(&mut head);
    ensure!(head[..8] == VC, "encryption handshake: bad verification constant");
    let provide = u32::from_be_bytes([head[8], head[9], head[10], head[11]]);
    let pad_c = u16::from_be_bytes([head[12], head[13]]) as usize;
    ensure!(pad_c <= MAX_PAD, "peer sent a padding that is too long");
    let mut pad = incoming.take(pad_c).await?;
    decrypt.apply(&mut pad);
    let mut ia_len = incoming.take(2).await?;
    decrypt.apply(&mut ia_len);
    let ia_len = u16::from_be_bytes([ia_len[0], ia_len[1]]) as usize;
    let mut ia = incoming.take(ia_len).await?;
    decrypt.apply(&mut ia);

    let chosen = select(provide).with_context(|| {
        format!("no common encryption method (peer provides {provide:#x})")
    })?;

    let mut answer = VC.to_vec();
    answer.extend_from_slice(&chosen.to_be_bytes());
    answer.extend_from_slice(&0u16.to_be_bytes()); // len(padD)
    encrypt.apply(&mut answer);
    writer.write_all(&answer).await.context("error writing step 4")?;
    writer.flush().await.context("error writing step 4")?;

    let mut rest = incoming.rest();
    if chosen == CRYPTO_RC4 {
        decrypt.apply(&mut rest);
        ia.extend_from_slice(&rest);
        Ok((info_hash, ia, Some((decrypt, encrypt))))
    } else {
        ia.extend_from_slice(&rest);
        Ok((info_hash, ia, None))
    }
}

/// Whether the first bytes of an incoming connection are a plain BitTorrent handshake.
/// Needs at least 20 bytes to tell.
pub(crate) fn looks_like_plain_handshake(first: &[u8]) -> bool {
    first.len() >= 20 && first[0] == 19 && &first[1..20] == b"BitTorrent protocol"
}

/// Reads the first bytes of an incoming connection, enough to tell a plain handshake from
/// an encrypted one.
pub(crate) async fn read_first_bytes(
    reader: &mut BoxAsyncReadVectored,
    timeout: Duration,
) -> anyhow::Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    tokio::time::timeout(timeout, async {
        while buf.len() < 20 {
            let n = reader.read(&mut chunk).await?;
            if n == 0 {
                bail!("peer disconnected before the handshake");
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Ok(())
    })
    .await
    .context("timeout reading the first bytes of the handshake")??;
    Ok(buf)
}

/// Gives back bytes already read (decrypted) before the rest of the stream, and decrypts
/// the stream with RC4 when set.
pub(crate) struct CipherReader {
    inner: BoxAsyncReadVectored,
    prefix: Vec<u8>,
    prefix_pos: usize,
    cipher: Option<Rc4>,
}

impl CipherReader {
    fn new(inner: BoxAsyncReadVectored, prefix: Vec<u8>, cipher: Option<Rc4>) -> Self {
        Self {
            inner,
            prefix,
            prefix_pos: 0,
            cipher,
        }
    }

    /// Plain bytes followed by the plain stream.
    pub(crate) fn with_prefix(inner: BoxAsyncReadVectored, prefix: Vec<u8>) -> Self {
        Self::new(inner, prefix, None)
    }

    fn prefix_left(&self) -> &[u8] {
        &self.prefix[self.prefix_pos..]
    }
}

impl AsyncRead for CipherReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let left = this.prefix_left();
        if !left.is_empty() {
            let n = left.len().min(buf.remaining());
            buf.put_slice(&left[..n]);
            this.prefix_pos += n;
            return Poll::Ready(Ok(()));
        }
        let before = buf.filled().len();
        std::task::ready!(Pin::new(&mut this.inner).poll_read(cx, buf))?;
        if let Some(cipher) = this.cipher.as_mut() {
            cipher.apply(&mut buf.filled_mut()[before..]);
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncReadVectored for CipherReader {
    fn poll_read_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        vec: &mut [IoSliceMut<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if !this.prefix_left().is_empty() {
            let mut copied = 0;
            for slice in vec.iter_mut() {
                let left = &this.prefix[this.prefix_pos..];
                if left.is_empty() {
                    break;
                }
                let n = left.len().min(slice.len());
                slice[..n].copy_from_slice(&left[..n]);
                this.prefix_pos += n;
                copied += n;
            }
            return Poll::Ready(Ok(copied));
        }
        let Some(cipher) = this.cipher.as_mut() else {
            return Pin::new(&mut this.inner).poll_read_vectored(cx, vec);
        };
        // Into one slice through a ReadBuf: a vectored read may advance the caller's
        // slices (uTP's does), and the bytes to decrypt would be lost track of.
        let Some(first) = vec.iter_mut().find(|s| !s.is_empty()) else {
            return Poll::Ready(Ok(0));
        };
        let mut buf = tokio::io::ReadBuf::new(&mut first[..]);
        std::task::ready!(Pin::new(&mut this.inner).poll_read(cx, &mut buf))?;
        let n = buf.filled().len();
        cipher.apply(&mut first[..n]);
        Poll::Ready(Ok(n))
    }
}

/// Encrypts everything written with RC4.
///
/// A write is encrypted once, buffered, and reported as written only when all of it has
/// reached the inner writer. If that takes more than one poll, the caller must poll again
/// with the same buffer (as `write_all` does): the keystream has already moved on.
pub(crate) struct CipherWriter {
    inner: BoxAsyncWrite,
    cipher: Rc4,
    pending: Vec<u8>,
    pending_pos: usize,
    accepted: usize,
}

impl CipherWriter {
    fn new(inner: BoxAsyncWrite, cipher: Rc4) -> Self {
        Self {
            inner,
            cipher,
            pending: Vec::new(),
            pending_pos: 0,
            accepted: 0,
        }
    }

    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        while self.pending_pos < self.pending.len() {
            let n = std::task::ready!(
                Pin::new(&mut self.inner).poll_write(cx, &self.pending[self.pending_pos..])
            )?;
            if n == 0 {
                return Poll::Ready(Err(std::io::ErrorKind::WriteZero.into()));
            }
            self.pending_pos += n;
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for CipherWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if this.pending_pos == this.pending.len() {
            if buf.is_empty() {
                return Poll::Ready(Ok(0));
            }
            this.pending.clear();
            this.pending.extend_from_slice(buf);
            this.cipher.apply(&mut this.pending);
            this.pending_pos = 0;
            this.accepted = buf.len();
        }
        std::task::ready!(this.poll_drain(cx))?;
        Poll::Ready(Ok(this.accepted))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(this.poll_drain(cx))?;
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(this.poll_drain(cx))?;
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use parking_lot::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::vectored_traits::{AsyncReadVectoredExt, AsyncReadVectoredIntoCompat};

    fn hex(s: &str) -> Vec<u8> {
        hex::decode(s).unwrap()
    }

    #[test]
    fn rc4_known_vectors() {
        for (key, plain, cipher) in [
            ("Key", "Plaintext", "bbf316e8d940af0ad3"),
            ("Wiki", "pedia", "1021bf0420"),
            ("Secret", "Attack at dawn", "45a01f645fc35b383552544b9bf5"),
        ] {
            let mut data = plain.as_bytes().to_vec();
            Rc4::new(key.as_bytes()).apply(&mut data);
            assert_eq!(data, hex(cipher), "key {key}");
        }
        // The MSE variant is the plain one 1024 bytes later.
        let mut long = vec![0u8; 1024 + 16];
        Rc4::new(b"k").apply(&mut long);
        let mut tail = vec![0u8; 16];
        Rc4::new_mse(b"k").apply(&mut tail);
        assert_eq!(tail, long[1024..]);
    }

    #[test]
    fn dh_prime_is_the_768_bit_group_and_keys_agree() {
        let p = BigUint::from_bytes_be(&DH_PRIME);
        assert_eq!(p.bits(), 768);
        // 2^x for a small x is known exactly.
        let small = DhKeys::from_private(&[10]);
        assert_eq!(BigUint::from_bytes_be(&small.public), BigUint::from(1024u32));
        let a = DhKeys::generate();
        let b = DhKeys::generate();
        assert_eq!(a.public.len(), KEY_LEN);
        assert_eq!(a.secret(&b.public).unwrap(), b.secret(&a.public).unwrap());
        // Degenerate keys are refused.
        assert!(a.secret(&to_key_bytes(&BigUint::from(1u32))).is_err());
        assert!(a.secret(&to_key_bytes(&(&p - 1u32))).is_err());
        assert!(a.secret(&DH_PRIME).is_err());
    }

    #[test]
    fn modes_select_and_order() {
        use EncryptionMode::*;
        let both = CRYPTO_RC4 | CRYPTO_PLAINTEXT;
        assert_eq!(Prefer.select(both), Some(CRYPTO_RC4));
        assert_eq!(Prefer.select(CRYPTO_PLAINTEXT), Some(CRYPTO_PLAINTEXT));
        assert_eq!(Allow.select(both), Some(CRYPTO_PLAINTEXT));
        assert_eq!(Allow.select(CRYPTO_RC4), Some(CRYPTO_RC4));
        assert_eq!(Require.select(both), Some(CRYPTO_RC4));
        assert_eq!(Require.select(CRYPTO_PLAINTEXT), None);
        assert_eq!(Off.select(both), None);
        assert_eq!(Prefer.select(0), None);
        assert!(!Require.accepts_plain() && Prefer.accepts_plain());
        assert!(!Off.accepts_mse() && Allow.accepts_mse());
        assert_eq!(
            Prefer.outgoing_attempts(),
            &[OutgoingAttempt::Mse(CRYPTO_RC4), OutgoingAttempt::Plain]
        );
        assert_eq!(Off.outgoing_attempts(), &[OutgoingAttempt::Plain]);
        for m in [Prefer, Require, Allow, Off] {
            assert_eq!(m.as_str().parse::<EncryptionMode>().unwrap(), m);
            assert_eq!(serde_json::to_string(&m).unwrap(), format!("\"{}\"", m.as_str()));
        }
        assert!("maybe".parse::<EncryptionMode>().is_err());
    }

    /// Records what one side puts on the wire.
    struct Tap {
        inner: BoxAsyncWrite,
        seen: Arc<Mutex<Vec<u8>>>,
    }

    impl AsyncWrite for Tap {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            let n = std::task::ready!(Pin::new(&mut self.inner).poll_write(cx, buf))?;
            self.seen.lock().extend_from_slice(&buf[..n]);
            Poll::Ready(Ok(n))
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }
        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    /// Reads vectored like uTP does: the slices passed in are advanced past what was read.
    struct Advancing<R>(R);

    impl<R: AsyncRead + Unpin> AsyncRead for Advancing<R> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }

    impl<R: AsyncRead + Unpin> AsyncReadVectored for Advancing<R> {
        fn poll_read_vectored(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            vec: &mut [IoSliceMut<'_>],
        ) -> Poll<std::io::Result<usize>> {
            let Some(first) = vec.iter_mut().find(|s| !s.is_empty()) else {
                return Poll::Ready(Ok(0));
            };
            let n = {
                let mut buf = tokio::io::ReadBuf::new(&mut first[..]);
                std::task::ready!(Pin::new(&mut self.0).poll_read(cx, &mut buf))?;
                buf.filled().len()
            };
            first.advance(n);
            Poll::Ready(Ok(n))
        }
    }

    type Pipe = (BoxAsyncReadVectored, BoxAsyncWrite);
    type Seen = Arc<Mutex<Vec<u8>>>;

    /// Two connected ends; the bytes each one writes are recorded.
    fn pipes() -> (Pipe, Pipe, Seen, Seen) {
        let (a, b) = tokio::io::duplex(1500);
        let (ar, aw) = tokio::io::split(a);
        let (br, bw) = tokio::io::split(b);
        let (seen_a, seen_b) = (Arc::default(), Arc::default());
        (
            (
                Box::new(ar.into_vectored_compat()),
                Box::new(Tap {
                    inner: Box::new(aw),
                    seen: Arc::clone(&seen_a),
                }),
            ),
            (
                Box::new(Advancing(br)),
                Box::new(Tap {
                    inner: Box::new(bw),
                    seen: Arc::clone(&seen_b),
                }),
            ),
            seen_a,
            seen_b,
        )
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    async fn handshake(
        provide: u32,
        mode: EncryptionMode,
        ia: &[u8],
    ) -> anyhow::Result<(Established, Accepted, Seen, Seen)> {
        let ((ar, aw), (mut br, bw), seen_a, seen_b) = pipes();
        let info_hash = Id20::new([7; 20]);
        let other = Id20::new([9; 20]);
        let initiator = initiate(ar, aw, &info_hash, provide, ia);
        // B reads the first bytes before deciding, as the session does.
        let responder = async move {
            let first = read_first_bytes(&mut br, Duration::from_secs(5)).await?;
            assert!(!looks_like_plain_handshake(&first));
            respond(
                br,
                bw,
                first,
                |req2| {
                    [other, info_hash]
                        .into_iter()
                        .find(|h| req2_hash(h) == *req2)
                },
                |p| mode.select(p),
            )
            .await
        };
        let (a, b) = tokio::join!(initiator, responder);
        Ok((a?, b?, seen_a, seen_b))
    }

    async fn exchange(a: &mut Established, b: &mut Established) {
        // Bigger than the pipe, in both directions at once, read vectored on one side.
        let big: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
        let send_a = async {
            a.writer.write_all(&big).await.unwrap();
            a.writer.flush().await.unwrap();
        };
        let recv_b = async {
            let mut got = vec![0u8; big.len()];
            let mut filled = 0;
            while filled < got.len() {
                let half = (got.len() - filled) / 2;
                let (x, y) = got[filled..].split_at_mut(half);
                let mut slices = [IoSliceMut::new(x), IoSliceMut::new(y)];
                let n = b.reader.read_vectored(&mut slices).await.unwrap();
                assert!(n > 0);
                filled += n;
            }
            got
        };
        let ((), got) = tokio::join!(send_a, recv_b);
        assert_eq!(got, big);
        let send_b = async {
            b.writer.write_all(b"pong").await.unwrap();
            b.writer.flush().await.unwrap();
        };
        let recv_a = async {
            let mut got = [0u8; 4];
            a.reader.read_exact(&mut got).await.unwrap();
            got
        };
        let ((), got) = tokio::join!(send_b, recv_a);
        assert_eq!(&got, b"pong");
    }

    #[tokio::test]
    async fn rc4_handshake_carries_the_initial_payload_and_hides_the_stream() {
        let ia = b"\x13BitTorrent protocol-initial-payload";
        let (mut a, accepted, seen_a, seen_b) =
            handshake(CRYPTO_RC4, EncryptionMode::Prefer, ia).await.unwrap();
        assert_eq!(accepted.info_hash, Id20::new([7; 20]));
        let mut b = accepted.established;
        assert!(a.rc4 && b.rc4);
        let mut got = vec![0u8; ia.len()];
        b.reader.read_exact(&mut got).await.unwrap();
        assert_eq!(&got[..], &ia[..]);
        exchange(&mut a, &mut b).await;
        let (seen_a, seen_b) = (seen_a.lock().clone(), seen_b.lock().clone());
        assert!(!contains(&seen_a, b"BitTorrent protocol"));
        assert!(!contains(&seen_a, &[7; 20]), "the info hash never travels in clear");
        assert!(!contains(&seen_b, b"pong"));
    }

    #[tokio::test]
    async fn plaintext_can_be_selected_after_the_handshake() {
        let both = CRYPTO_RC4 | CRYPTO_PLAINTEXT;
        let (mut a, accepted, _, seen_b) =
            handshake(both, EncryptionMode::Allow, b"hello").await.unwrap();
        let mut b = accepted.established;
        assert!(!a.rc4 && !b.rc4);
        let mut got = [0u8; 5];
        b.reader.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hello");
        exchange(&mut a, &mut b).await;
        assert!(contains(&seen_b.lock(), b"pong"), "payload is plain as selected");
    }

    #[tokio::test]
    async fn handshake_without_initial_payload() {
        let (mut a, accepted, _, _) = handshake(CRYPTO_RC4, EncryptionMode::Require, b"")
            .await
            .unwrap();
        let mut b = accepted.established;
        exchange(&mut a, &mut b).await;
    }

    #[tokio::test]
    async fn refusals() {
        // No common method.
        assert!(
            handshake(CRYPTO_PLAINTEXT, EncryptionMode::Require, b"x")
                .await
                .is_err()
        );
        // Unknown torrent.
        let ((ar, aw), (br, bw), _, _) = pipes();
        let unknown = Id20::new([1; 20]);
        let (a, b) = tokio::join!(
            initiate(ar, aw, &unknown, CRYPTO_RC4, b""),
            respond(br, bw, Vec::new(), |_| None, Some)
        );
        assert!(b.is_err());
        assert!(a.is_err(), "the initiator sees the connection drop");
    }

    #[tokio::test]
    async fn plain_handshake_is_recognised_and_replayed() {
        let mut h = vec![19u8];
        h.extend_from_slice(b"BitTorrent protocol");
        h.extend_from_slice(&[0u8; 48]);
        let (a, b) = tokio::io::duplex(256);
        let (_, mut aw) = tokio::io::split(a);
        let (br, _bw) = tokio::io::split(b);
        aw.write_all(&h).await.unwrap();
        let mut br: BoxAsyncReadVectored = Box::new(br.into_vectored_compat());
        let first = read_first_bytes(&mut br, Duration::from_secs(5))
            .await
            .unwrap();
        assert!(looks_like_plain_handshake(&first));
        let mut r = CipherReader::with_prefix(br, first);
        let mut got = vec![0u8; h.len()];
        r.read_exact(&mut got).await.unwrap();
        assert_eq!(got, h);
    }
}
