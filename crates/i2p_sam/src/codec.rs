//! I2P's encodings: Base64 with its own alphabet (`-` and `~` for `+` and `/`), lower-case
//! Base32 without padding for `.b32.i2p` names, and destinations.
//!
//! A destination is 256 bytes of public key, 128 bytes of signing key and a certificate (type,
//! a 2-byte length, the payload): 387 bytes or more. Its SHA-256 hash is the 32-byte form that
//! compact tracker answers and I2P PEX carry, and in Base32 the `.b32.i2p` name.

use std::sync::LazyLock;

use anyhow::{Context, bail};
use data_encoding::{Encoding, Specification};

static I2P_B64: LazyLock<Encoding> = LazyLock::new(|| {
    let mut spec = Specification::new();
    spec.symbols
        .push_str("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-~");
    spec.padding = Some('=');
    spec.encoding().expect("valid I2P Base64 alphabet")
});

static I2P_B32: LazyLock<Encoding> = LazyLock::new(|| {
    let mut spec = Specification::new();
    spec.symbols.push_str("abcdefghijklmnopqrstuvwxyz234567");
    spec.encoding().expect("valid I2P Base32 alphabet")
});

/// The shortest destination: keys and an empty certificate.
pub const MIN_DESTINATION_LEN: usize = 387;
/// What we take at most (the I2P spec's "reasonable maximum" is 475).
const MAX_DESTINATION_LEN: usize = 1024;

pub fn b64_encode(bytes: &[u8]) -> String {
    I2P_B64.encode(bytes)
}

/// Decodes I2P Base64; a value whose `=` padding was cut off is taken too.
pub fn b64_decode(text: &str) -> anyhow::Result<Vec<u8>> {
    let text = text.trim();
    if let Ok(v) = I2P_B64.decode(text.as_bytes()) {
        return Ok(v);
    }
    let mut padded = text.trim_end_matches('=').to_owned();
    while !padded.len().is_multiple_of(4) {
        padded.push('=');
    }
    I2P_B64.decode(padded.as_bytes()).context("not I2P Base64")
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    let digest = crypto_hash::digest(crypto_hash::Algorithm::SHA256, bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest[..32]);
    out
}

/// `<base32 of the hash>.b32.i2p`
pub fn b32_name(hash: &[u8; 32]) -> String {
    format!("{}.b32.i2p", I2P_B32.encode(hash))
}

/// The hash a `.b32.i2p` name stands for.
pub fn hash_of_b32_name(name: &str) -> Option<[u8; 32]> {
    let name = name.trim().to_ascii_lowercase();
    let base = name.strip_suffix(".b32.i2p")?;
    if base.len() != 52 {
        return None;
    }
    let bytes = I2P_B32.decode(base.as_bytes()).ok()?;
    bytes.try_into().ok()
}

/// A shorter form of a b32 name for tables: the first 8 and last 4 characters before
/// `.b32.i2p`.
pub fn short_b32(hash: &[u8; 32]) -> String {
    let base = I2P_B32.encode(hash);
    format!("{}…{}.b32.i2p", &base[..8], &base[base.len() - 4..])
}

/// The length of the destination at the start of `bytes` (a destination, or a private key,
/// which starts with one), if it is there whole.
pub fn destination_len(bytes: &[u8]) -> Option<usize> {
    if bytes.len() < MIN_DESTINATION_LEN {
        return None;
    }
    let cert_len = u16::from_be_bytes([bytes[385], bytes[386]]) as usize;
    let len = MIN_DESTINATION_LEN + cert_len;
    (len <= bytes.len() && len <= MAX_DESTINATION_LEN).then_some(len)
}

/// A whole I2P destination (binary).
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Destination(Vec<u8>);

impl std::fmt::Debug for Destination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Destination({})", self.b32())
    }
}

impl Destination {
    pub fn from_bytes(bytes: Vec<u8>) -> anyhow::Result<Self> {
        match destination_len(&bytes) {
            Some(len) if len == bytes.len() => Ok(Self(bytes)),
            _ => bail!("not an I2P destination ({} bytes)", bytes.len()),
        }
    }

    /// From Base64, with or without the `.i2p` that trackers append.
    pub fn from_b64(text: &str) -> anyhow::Result<Self> {
        let text = text.trim();
        let text = if text.len() > 4 && text[text.len() - 4..].eq_ignore_ascii_case(".i2p") {
            &text[..text.len() - 4]
        } else {
            text
        };
        Self::from_bytes(b64_decode(text)?)
    }

    /// The destination at the start of a private key (Base64, as SAM gives it).
    pub fn from_private_b64(private: &str) -> anyhow::Result<Self> {
        let bytes = b64_decode(private)?;
        let len = destination_len(&bytes).context("not an I2P private key")?;
        ensure_longer(&bytes, len)?;
        Ok(Self(bytes[..len].to_vec()))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    pub fn to_b64(&self) -> String {
        b64_encode(&self.0)
    }

    pub fn hash(&self) -> [u8; 32] {
        sha256(&self.0)
    }

    pub fn b32(&self) -> String {
        b32_name(&self.hash())
    }
}

/// A private key holds more than the destination (its private keys follow).
fn ensure_longer(bytes: &[u8], dest_len: usize) -> anyhow::Result<()> {
    if bytes.len() <= dest_len {
        bail!("an I2P private key is longer than its destination");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn sample_destination(seed: u8) -> Vec<u8> {
        let mut d: Vec<u8> = (0..384).map(|i| (i as u8).wrapping_mul(seed)).collect();
        // Key certificate: type 5, 4 bytes (Ed25519 signing, ElGamal crypto).
        d.extend_from_slice(&[5, 0, 4, 0, 7, 0, 0]);
        d
    }

    #[test]
    fn base64_uses_the_i2p_alphabet() {
        let bytes = [0xfb, 0xff, 0xfe];
        let text = b64_encode(&bytes);
        assert_eq!(text, "-~~-");
        assert_eq!(b64_decode(&text).unwrap(), bytes);
        // Standard Base64 characters for the same bytes are refused.
        assert!(b64_decode("+//+").is_err());
        // Missing padding is accepted.
        assert_eq!(b64_decode("AQ").unwrap(), [1]);
        assert_eq!(b64_decode("AQ==").unwrap(), [1]);
    }

    #[test]
    fn destinations_round_trip_and_hash_to_b32() {
        let raw = sample_destination(3);
        assert_eq!(destination_len(&raw), Some(391));
        let dest = Destination::from_bytes(raw.clone()).unwrap();
        let b64 = dest.to_b64();
        assert_eq!(b64.len(), 524);
        assert_eq!(Destination::from_b64(&b64).unwrap(), dest);
        assert_eq!(Destination::from_b64(&format!("{b64}.i2p")).unwrap(), dest);
        assert_eq!(Destination::from_b64(&format!("{b64}.I2P")).unwrap(), dest);

        let name = dest.b32();
        assert!(name.ends_with(".b32.i2p"));
        assert_eq!(name.len(), 52 + 8);
        assert_eq!(hash_of_b32_name(&name), Some(dest.hash()));
        assert_eq!(hash_of_b32_name(&name.to_uppercase()), Some(dest.hash()));
        assert_eq!(hash_of_b32_name("tracker.i2p"), None);
        assert!(short_b32(&dest.hash()).ends_with(".b32.i2p"));
        assert!(short_b32(&dest.hash()).starts_with(&name[..8]));

        // A truncated or padded destination is refused.
        assert!(Destination::from_bytes(raw[..390].to_vec()).is_err());
        let mut longer = raw.clone();
        longer.push(0);
        assert!(Destination::from_bytes(longer).is_err());
    }

    #[test]
    fn known_sha256() {
        // SHA-256("abc")
        assert_eq!(
            data_encoding::HEXLOWER.encode(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn destination_from_private_key() {
        let mut private = sample_destination(7);
        let dest = Destination::from_bytes(private.clone()).unwrap();
        private.extend_from_slice(&[9u8; 256 + 32]);
        let text = b64_encode(&private);
        assert_eq!(Destination::from_private_b64(&text).unwrap(), dest);
        // A bare destination is not a private key.
        assert!(Destination::from_private_b64(&dest.to_b64()).is_err());
        assert!(Destination::from_private_b64("AAAA").is_err());
    }
}
