//! Signs a release for the app's own updates (`bolttorrent_services::update`). Runs on the build
//! machine (.github\workflows\release.yml) and, once, where the key is made.
//!
//! ```text
//! bolttorrent-sign keygen <private key file>      makes a key pair; prints only the public half
//! bolttorrent-sign public <private key file>      the public half of a key
//! bolttorrent-sign sign --setup <exe> --version 2.1.0 --out bolttorrent-update.json
//!                    [--changelog CHANGELOG.md] [--changelog-ru CHANGELOG.ru.md] [--key <file>]
//! bolttorrent-sign prepare --setup <exe> --version 2.1.0 --out manifest.json
//!                    [--changelog CHANGELOG.md] [--changelog-ru CHANGELOG.ru.md]
//!                                                what `sign` would sign: needs no key
//! bolttorrent-sign check <bolttorrent-update.json> --setup <exe>
//! bolttorrent-sign notes <changelog> <version>    the changes of one version, for the release page
//! ```
//!
//! The private key comes from `--key`, else from the variable BOLTTORRENT_UPDATE_KEY (base64, as the
//! key file holds it). `sign` checks its own work against the keys built into the app, so a
//! release signed with the wrong key never leaves the build machine. The release workflow does not
//! give the key to this program: it signs what `prepare` wrote with openssl, and `check` looks at
//! the result.

use std::{collections::HashMap, io::Read as _, path::Path};

use anyhow::{Context as _, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use sha2::{Digest as _, Sha256};

use bolttorrent_services::update::manifest::{
    Manifest, Notes, PUBLIC_KEYS, SetupFile, new_key, notes_of, public_of,
};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run(&args) {
        eprintln!("bolttorrent-sign: {e:#}");
        std::process::exit(1);
    }
}

fn run(args: &[String]) -> anyhow::Result<()> {
    let (plain, named) = split(args)?;
    let plain: Vec<&str> = plain.iter().map(String::as_str).collect();
    match plain.as_slice() {
        ["keygen", file] => {
            ensure!(!Path::new(file).exists(), "{file} is there already");
            let (key, public) = new_key()?;
            if let Some(dir) = Path::new(file).parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(file, B64.encode(key)).with_context(|| file.to_string())?;
            println!("{public}");
        }
        ["public", file] => println!("{}", public_of(&read_key(Some(file))?)?),
        [what @ ("sign" | "prepare")] => {
            let need = |k: &str| named.get(k).with_context(|| format!("--{k} is missing"));
            let (setup, version, out) = (need("setup")?, need("version")?, need("out")?);
            let notes = |k: &str| -> anyhow::Result<Vec<String>> {
                let Some(file) = named.get(k) else {
                    return Ok(Vec::new());
                };
                let text = std::fs::read_to_string(file).with_context(|| file.clone())?;
                let notes = notes_of(&text, version);
                ensure!(!notes.is_empty(), "{file} says nothing about {version}");
                Ok(notes)
            };
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs();
            let m = Manifest::new(
                version,
                now,
                measure(setup)?,
                Notes {
                    en: notes("changelog")?,
                    ru: notes("changelog-ru")?,
                },
            );
            if *what == "prepare" {
                std::fs::write(out, m.text()?).with_context(|| out.clone())?;
                println!("{out}: {version}, not signed yet");
                return Ok(());
            }
            let sealed = m.seal(&read_key(named.get("key").map(String::as_str))?)?;
            Manifest::open(&sealed, PUBLIC_KEYS)
                .context("the key is not the one this version of BoltTorrent trusts")?;
            std::fs::write(out, sealed).with_context(|| out.clone())?;
            println!("{out}: {version}, {} bytes, sha256 {}", m.setup.size, m.setup.sha256);
        }
        ["check", file] => {
            let m = Manifest::open(&std::fs::read(file)?, PUBLIC_KEYS)?;
            let setup = named.get("setup").context("--setup is missing")?;
            ensure!(measure(setup)? == m.setup, "{setup} is not the installer it was signed for");
            println!("{file}: {} OK", m.version);
        }
        ["notes", file, version] => {
            let notes = notes_of(&std::fs::read_to_string(file)?, version);
            ensure!(!notes.is_empty(), "{file} says nothing about {version}");
            for n in notes {
                println!("- {n}");
            }
        }
        _ => bail!("what to do? keygen, public, sign, prepare, check or notes (see src/bin/bolttorrent-sign.rs)"),
    }
    Ok(())
}

/// Plain words, and `--name value` pairs.
fn split(args: &[String]) -> anyhow::Result<(Vec<String>, HashMap<String, String>)> {
    let (mut plain, mut named) = (Vec::new(), HashMap::new());
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.strip_prefix("--") {
            Some(name) => {
                let v = it.next().with_context(|| format!("{a} needs a value"))?;
                named.insert(name.to_owned(), v.clone());
            }
            None => plain.push(a.clone()),
        }
    }
    Ok((plain, named))
}

fn read_key(file: Option<&str>) -> anyhow::Result<Vec<u8>> {
    let text = match file {
        Some(f) => std::fs::read_to_string(f).with_context(|| f.to_owned())?,
        None => std::env::var("BOLTTORRENT_UPDATE_KEY")
            .ok()
            .filter(|k| !k.trim().is_empty())
            .context("no key: set BOLTTORRENT_UPDATE_KEY or pass --key <file>")?,
    };
    B64.decode(text.trim()).context("the key is not base64")
}

fn measure(setup: &str) -> anyhow::Result<SetupFile> {
    let mut f = std::fs::File::open(setup).with_context(|| setup.to_owned())?;
    let (mut h, mut size, mut buf) = (Sha256::new(), 0u64, vec![0u8; 1 << 16]);
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        size += n as u64;
    }
    Ok(SetupFile {
        size,
        sha256: hex::encode(h.finalize()),
    })
}
