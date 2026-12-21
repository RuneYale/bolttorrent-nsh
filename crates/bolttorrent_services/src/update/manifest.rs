//! `bolttorrent-update.json`: the file every release carries beside its installer. It says which
//! version the release is, what the installer must look like (size, SHA-256) and what is new,
//! signed with Ed25519. `bolttorrent-sign` (src/bin) writes it on the build machine, the app reads
//! it: both through this module, so the two cannot drift apart.
//!
//! The signature is what makes an update trusted. The address it came from is not: whoever can
//! put a file on the release page still cannot make BoltTorrent run it without the private key.

use anyhow::{Context as _, bail, ensure};
use aws_lc_rs::{
    rand::SystemRandom,
    signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use serde::{Deserialize, Serialize};

/// The public halves of the keys releases are signed with, base64. More than one while a key is
/// being replaced: the release that brings the new one is still signed with the old one.
pub const PUBLIC_KEYS: &[&str] = &["8T3QgeFjuCCbjvrOh2Mrfil3uYM21QDWCqQreGclLH4="];

/// The names of the two files on the release page.
pub const MANIFEST_FILE: &str = "bolttorrent-update.json";
pub const SETUP_FILE: &str = "bolttorrent-setup.exe";

const PRODUCT: &str = "bolttorrent";
/// What is signed starts with this, so a signature made for anything else never fits.
const CONTEXT: &[u8] = b"bolttorrent-update-v1\n";
/// The manifest is a few kilobytes; a setup is some 60 MB.
pub const MANIFEST_MAX: usize = 256 * 1024;
const SETUP_MAX: u64 = 512 * 1024 * 1024;

/// `major.minor.patch`, compared as numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u64, pub u64, pub u64);

impl Version {
    /// `2.1.0`, nothing else: releases have no suffixes. What follows `+` or `-` in a build's
    /// own version (`2.1.0+1c39e99`) is not part of it.
    pub fn parse(s: &str) -> Option<Version> {
        let mut it = s.trim().split('.').map(|n| {
            (!n.is_empty() && n.len() <= 9 && n.bytes().all(|b| b.is_ascii_digit()))
                .then(|| n.parse::<u64>().ok())
                .flatten()
        });
        let v = Version(it.next()??, it.next()??, it.next()??);
        it.next().is_none().then_some(v)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub product: String,
    pub version: String,
    /// Unix seconds.
    #[serde(default)]
    pub published: u64,
    pub setup: SetupFile,
    #[serde(default)]
    pub notes: Notes,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SetupFile {
    pub size: u64,
    /// Lower-case hex.
    pub sha256: String,
}

/// What is new, one change a line, in both languages of the window.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct Notes {
    pub en: Vec<String>,
    pub ru: Vec<String>,
}

/// The file as it is: the manifest as text (signed byte for byte) and its signature, in one file
/// so that the two always come from the same release.
#[derive(Serialize, Deserialize)]
struct Envelope {
    manifest: String,
    signature: String,
}

fn signed_bytes(manifest: &str) -> Vec<u8> {
    [CONTEXT, manifest.as_bytes()].concat()
}

impl Manifest {
    pub fn new(version: &str, published: u64, setup: SetupFile, notes: Notes) -> Self {
        Manifest {
            product: PRODUCT.to_owned(),
            version: version.to_owned(),
            published,
            setup,
            notes,
        }
    }

    fn check(&self) -> anyhow::Result<()> {
        ensure!(self.product == PRODUCT, "it is for another program");
        ensure!(
            Version::parse(&self.version).is_some(),
            "its version is not a version"
        );
        ensure!(
            (1..=SETUP_MAX).contains(&self.setup.size),
            "the installer's size makes no sense"
        );
        let sha = &self.setup.sha256;
        ensure!(
            sha.len() == 64 && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "the installer's checksum makes no sense"
        );
        Ok(())
    }

    pub fn number(&self) -> Option<Version> {
        Version::parse(&self.version)
    }

    /// The text that gets signed. The release workflow signs it with openssl, in a job that runs
    /// none of our programs: `CONTEXT` and this text, then both as an `Envelope`.
    pub fn text(&self) -> anyhow::Result<String> {
        self.check()?;
        Ok(serde_json::to_string(self)?)
    }

    /// Signs it: the bytes of `bolttorrent-update.json`. `key` is a PKCS#8 private key.
    pub fn seal(&self, key: &[u8]) -> anyhow::Result<Vec<u8>> {
        let manifest = self.text()?;
        let pair = Ed25519KeyPair::from_pkcs8(key)
            .map_err(|e| anyhow::anyhow!("not an Ed25519 private key: {e}"))?;
        let signature = B64.encode(pair.sign(&signed_bytes(&manifest)));
        Ok(serde_json::to_vec_pretty(&Envelope {
            manifest,
            signature,
        })?)
    }

    /// Reads `bolttorrent-update.json` and takes it only when one of `keys` signed it.
    pub fn open(bytes: &[u8], keys: &[&str]) -> anyhow::Result<Manifest> {
        ensure!(bytes.len() <= MANIFEST_MAX, "the update file is too large");
        let e: Envelope = serde_json::from_slice(bytes).context("the update file is not readable")?;
        let signature = B64
            .decode(e.signature.trim())
            .context("the signature is not readable")?;
        let data = signed_bytes(&e.manifest);
        let signed = keys.iter().any(|k| {
            B64.decode(k).is_ok_and(|k| {
                UnparsedPublicKey::new(&ED25519, k)
                    .verify(&data, &signature)
                    .is_ok()
            })
        });
        if !signed {
            bail!("the signature is not BoltTorrent's");
        }
        let m: Manifest =
            serde_json::from_str(&e.manifest).context("the update file is not readable")?;
        m.check()?;
        Ok(m)
    }
}

/// A new key pair: the private half as PKCS#8, the public one as it goes into `PUBLIC_KEYS`.
pub fn new_key() -> anyhow::Result<(Vec<u8>, String)> {
    let doc = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
        .map_err(|_| anyhow::anyhow!("could not make a key"))?;
    let key = doc.as_ref().to_vec();
    let public = public_of(&key)?;
    Ok((key, public))
}

/// The public half of a PKCS#8 private key.
pub fn public_of(key: &[u8]) -> anyhow::Result<String> {
    let pair = Ed25519KeyPair::from_pkcs8(key)
        .map_err(|e| anyhow::anyhow!("not an Ed25519 private key: {e}"))?;
    Ok(B64.encode(pair.public_key().as_ref()))
}

/// The changes of `version` in a changelog: the lines of its bullets under `## <version>`, with
/// wrapped bullets joined and Markdown's `**` and backticks taken out (the window shows text).
pub fn notes_of(changelog: &str, version: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut inside = false;
    for line in changelog.lines() {
        if let Some(h) = line.strip_prefix("## ") {
            if inside {
                break;
            }
            inside = h.split([' ', '—', '-']).next().map(|v| v.trim_matches(['[', ']'])) == Some(version);
            continue;
        }
        if !inside {
            continue;
        }
        let text = line.trim();
        if let Some(b) = text.strip_prefix("- ").or_else(|| text.strip_prefix("* ")) {
            out.push(b.to_owned());
        } else if line.starts_with(' ')
            && !text.is_empty()
            && let Some(last) = out.last_mut()
        {
            last.push(' ');
            last.push_str(text);
        }
    }
    for l in &mut out {
        *l = l.replace("**", "").replace('`', "");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(version: &str) -> Manifest {
        Manifest::new(
            version,
            1_797_000_000,
            SetupFile {
                size: 60_000_000,
                sha256: "ab".repeat(32),
            },
            Notes {
                en: vec!["One".into()],
                ru: vec!["Раз".into()],
            },
        )
    }

    #[test]
    fn versions_are_numbers() {
        let v = |s| Version::parse(s).unwrap();
        assert!(v("2.1.10") > v("2.1.9") && v("2.10.0") > v("2.9.9") && v("3.0.0") > v("2.99.99"));
        assert_eq!(v(" 2.1.0 "), Version(2, 1, 0));
        for bad in ["", "2", "2.1", "2.1.0.0", "2.1.x", "v2.1.0", "2.1.0-beta", "2..0", "2.1.+1"] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn only_a_signed_manifest_is_taken() {
        let (key, public) = new_key().unwrap();
        let (_, other) = new_key().unwrap();
        let m = manifest("2.2.0");
        let sealed = m.seal(&key).unwrap();
        assert_eq!(Manifest::open(&sealed, &[&public]).unwrap(), m);
        // An older key beside the new one.
        assert!(Manifest::open(&sealed, &[&other, &public]).is_ok());
        assert!(Manifest::open(&sealed, &[&other]).is_err());
        assert!(Manifest::open(&sealed, &[]).is_err());

        // Any change of what was signed breaks it.
        let text = String::from_utf8(sealed.clone()).unwrap();
        let forged = text.replace("2.2.0", "9.9.9");
        assert_ne!(forged, text);
        assert!(Manifest::open(forged.as_bytes(), &[&public]).is_err());
        let swapped = text.replace("abab", "cdcd");
        assert!(Manifest::open(swapped.as_bytes(), &[&public]).is_err());
        assert!(Manifest::open(b"{}", &[&public]).is_err());
        assert!(Manifest::open(b"<html>404</html>", &[&public]).is_err());
    }

    /// The release workflow signs `text` with openssl and puts the envelope together with jq. This
    /// is what its step «Sign» made of the same manifest with a key thrown away since.
    #[test]
    fn what_the_release_workflow_signs_is_taken() {
        let m = manifest("2.2.0");
        let sealed = serde_json::json!({
            "manifest": m.text().unwrap(),
            "signature": "VLCgFObawHdoj8e6153BZerBJyxf0EDIGFElI8zDvQs4O3P8uMD/dsR3ZAokssONzDTFKlxCSnGvvbz+ID+UCA==",
        });
        let public = "ewdGUDT7ASlK9+cjcVcX+Km0z640Q1Xafbg/pAiRKeI=";
        assert_eq!(Manifest::open(sealed.to_string().as_bytes(), &[public]).unwrap(), m);
    }

    #[test]
    fn a_manifest_that_makes_no_sense_is_not_signed() {
        let (key, _) = new_key().unwrap();
        assert!(manifest("2.2").seal(&key).is_err());
        let mut m = manifest("2.2.0");
        m.setup.sha256 = "../../evil".into();
        assert!(m.seal(&key).is_err());
        let mut m = manifest("2.2.0");
        m.setup.size = 0;
        assert!(m.seal(&key).is_err());
        assert!(manifest("2.2.0").seal(b"not a key").is_err());
    }

    #[test]
    fn the_built_in_keys_are_keys() {
        assert!(!PUBLIC_KEYS.is_empty());
        for k in PUBLIC_KEYS {
            assert_eq!(B64.decode(k).unwrap().len(), 32, "{k}");
        }
    }

    #[test]
    fn notes_come_from_the_changelog() {
        let log = "# Changelog\n\n## 2.2.0 — 2027-01-10\n\n### Added\n\n- **Updates**: BoltTorrent\n  updates `itself`\n- Second\n\n## 2.1.0 — 2026-12-16\n\n- Old\n";
        assert_eq!(notes_of(log, "2.2.0"), ["Updates: BoltTorrent updates itself", "Second"]);
        assert_eq!(notes_of(log, "2.1.0"), ["Old"]);
        assert!(notes_of(log, "2.1").is_empty());
        assert!(notes_of(log, "9.0.0").is_empty());
    }
}
