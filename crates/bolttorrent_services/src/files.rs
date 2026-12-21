//! Small JSON files in the data folder (rss.json, indexers.json, schedule.json), ids and time.

use std::{
    collections::HashSet,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use parking_lot::Mutex;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// FNV-1a: stable across runs, which item ids need (an item keeps its id on every refresh).
pub fn fnv(parts: &[&str]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for (i, p) in parts.iter().enumerate() {
        if i > 0 {
            h = (h ^ 0x1f).wrapping_mul(0x100000001b3);
        }
        for b in p.bytes() {
            h = (h ^ u64::from(b)).wrapping_mul(0x100000001b3);
        }
    }
    h
}

/// A fresh short id for a feed or a rule.
pub fn new_id(seed: &str) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let h = fnv(&[seed, &nanos.to_string(), &n.to_string()]);
    format!("{:012x}", h & 0xffff_ffff_ffff)
}

/// The previous good version of `path`, kept by `save`.
fn backup_of(path: &Path) -> PathBuf {
    path.with_extension("json.bak")
}

/// A name for a damaged file that no earlier one has: `x.json.bad-<unix time>[-n]`.
fn bad_name(path: &Path) -> PathBuf {
    let stamp = now_unix();
    let mut n = 0u32;
    loop {
        let ext = if n == 0 {
            format!("json.bad-{stamp}")
        } else {
            format!("json.bad-{stamp}-{n}")
        };
        let p = path.with_extension(ext);
        if !p.exists() {
            return p;
        }
        n += 1;
    }
}

/// Files that are there and could not be read: `save` leaves them alone, as what it would write
/// began as the default and not as what they hold.
static UNREAD: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);

/// How often a file that some other program holds is tried.
const READ_TRIES: u32 = 10;

/// A file's bytes, or None when there is none. One that a backup or an antivirus holds for a
/// moment is tried again for about a second.
fn read(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let mut tries = 1;
    loop {
        match std::fs::read(path) {
            Ok(bytes) => return Ok(Some(bytes)),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
                return Ok(None);
            }
            Err(e) if tries == READ_TRIES => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
        tries += 1;
    }
}

/// `read` at the start: None also for a file that could not be read. It is then not written over
/// until it was read (`writable`), as what the program knows began as the default.
fn read_at_start(path: &Path) -> Option<Vec<u8>> {
    match read(path) {
        Ok(bytes) => {
            if let Some(unread) = &mut *UNREAD.lock() {
                unread.remove(path);
            }
            bytes
        }
        Err(e) => {
            tracing::error!(
                "{} could not be read ({e}): it is left as it is until BoltTorrent starts again",
                path.display()
            );
            let mut unread = UNREAD.lock();
            unread.get_or_insert_default().insert(path.to_owned());
            None
        }
    }
}

/// Whether a file may be written: not when the start could not read it.
pub fn writable(path: &Path) -> anyhow::Result<()> {
    if UNREAD.lock().as_ref().is_some_and(|u| u.contains(path)) {
        anyhow::bail!(
            "{} could not be read when BoltTorrent started. Start it again, so that nothing in the file is lost",
            path.display()
        );
    }
    Ok(())
}

/// Reads a file; a missing one gives the default. A damaged one is set aside under a name of
/// its own (`.bad-<time>`, so a second damage never overwrites the first), and the previous
/// good version `save` kept (`.bak`) is read instead when there is one. One that cannot be read
/// gives the default too, and is not written over until it was read.
pub fn load<T: DeserializeOwned + Default>(path: &Path) -> T {
    let Some(bytes) = read_at_start(path) else {
        return T::default();
    };
    match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            let bad = bad_name(path);
            let archived = bolttorrent_core::disk::rename_noreplace(path, &bad);
            match &archived {
                Ok(()) => tracing::warn!(
                    "{} is damaged ({e}); kept as {}",
                    path.display(),
                    bad.display()
                ),
                Err(err) => tracing::warn!(
                    "{} is damaged ({e}); could not set it aside: {err}",
                    path.display()
                ),
            }
            let bak = backup_of(path);
            match std::fs::read(&bak)
                .ok()
                .and_then(|b| serde_json::from_slice::<T>(&b).ok().map(|value| (value, b)))
            {
                Some((v, bytes)) => {
                    tracing::warn!("{}: read the previous version {}", path.display(), bak.display());
                    // put it back in place, so the next start reads it even before a save
                    if archived.is_ok()
                        && let Err(e) = bolttorrent_core::store::write_atomic(path, &bytes)
                    {
                        tracing::warn!("Could not restore {}: {e}", path.display());
                    }
                    v
                }
                None => {
                    tracing::warn!("{}: no previous version, started anew", path.display());
                    T::default()
                }
            }
        }
    }
}

/// The part of `v` a `T` can be read from: a value it refuses is left out by itself, down to
/// one key of a group or one line of a list. `wrap` puts a part into its place in the whole.
/// Every key of `T` and of its groups must be optional.
fn readable<T: DeserializeOwned>(v: &Value, wrap: &dyn Fn(Value) -> Value) -> Option<Value> {
    let reads = |v: &Value| T::deserialize(wrap(v.clone())).is_ok();
    if reads(v) {
        return Some(v.clone());
    }
    let rest = match v {
        Value::Object(m) => Value::Object(
            m.iter()
                .filter_map(|(k, v)| {
                    let in_place = |v| wrap(Value::Object([(k.clone(), v)].into_iter().collect()));
                    Some((k.clone(), readable::<T>(v, &in_place)?))
                })
                .collect(),
        ),
        Value::Array(list) => Value::Array(
            list.iter()
                .filter_map(|v| readable::<T>(v, &|v| wrap(Value::Array(vec![v]))))
                .collect(),
        ),
        _ => return None,
    };
    reads(&rest).then_some(rest)
}

/// What can be read of a JSON object, and the object without the values that cannot. None when
/// all of it can.
pub fn by_parts<T: DeserializeOwned + Default>(bytes: &[u8]) -> (T, Option<Value>) {
    if bytes.trim_ascii().is_empty() {
        return (T::default(), None);
    }
    if let Ok(v) = serde_json::from_slice(bytes) {
        return (v, None);
    }
    let rest = serde_json::from_slice::<Value>(bytes)
        .ok()
        .filter(Value::is_object)
        .and_then(|v| readable::<T>(&v, &|v| v))
        .unwrap_or_else(|| Value::Object(Default::default()));
    (T::deserialize(&rest).unwrap_or_default(), Some(rest))
}

/// Reads a file of settings by its parts: one bad value must not take the others with it. The
/// damaged file is kept as `.bad-<time>` (returned, to tell the user) and replaced by what
/// could be read of it, so that the next save has something to write into.
pub fn load_by_parts<T: DeserializeOwned + Default>(path: &Path) -> (T, Option<PathBuf>) {
    let Some(bytes) = read_at_start(path) else {
        return (T::default(), None);
    };
    let (value, rest) = by_parts(&bytes);
    let Some(rest) = rest else {
        return (value, None);
    };
    let bad = bad_name(path);
    let kept = std::fs::write(&bad, &bytes)
        .map_err(anyhow::Error::from)
        .and_then(|()| bolttorrent_core::store::save_json(path, &rest));
    match kept {
        Ok(()) => {
            tracing::warn!("{} is damaged; kept as {}", path.display(), bad.display());
            (value, Some(bad))
        }
        Err(e) => {
            tracing::warn!("{} is damaged; could not set it aside: {e:#}", path.display());
            (value, None)
        }
    }
}

/// Use the same durable replacement and validated previous generation as the torrent list.
pub fn save<T: Serialize + DeserializeOwned>(path: &Path, value: &T) -> anyhow::Result<()> {
    writable(path)?;
    bolttorrent_core::store::save_json_with_backup(path, value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_stable_or_fresh_as_needed() {
        assert_eq!(fnv(&["a", "b"]), fnv(&["a", "b"]));
        assert_ne!(fnv(&["ab", ""]), fnv(&["a", "b"]));
        assert_ne!(new_id("x"), new_id("x"));
        assert_eq!(new_id("x").len(), 12);
    }

    /// Held by another program at the start: nothing is written over it, not even later.
    #[cfg(windows)]
    #[test]
    fn a_file_that_could_not_be_read_is_never_written_over() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.json");
        assert!(load::<Vec<u32>>(&path).is_empty(), "no file yet");
        save(&path, &vec![1u32, 2]).unwrap();
        let hold = || {
            let mut o = std::fs::File::options();
            o.read(true).share_mode(0).open(&path).unwrap()
        };
        let held = hold();
        assert!(load::<Vec<u32>>(&path).is_empty());
        drop(held);
        for _ in 0..3 {
            let e = save(&path, &Vec::<u32>::new()).unwrap_err();
            assert!(e.to_string().contains("could not be read"), "{e}");
        }
        // the next start reads it, and then it is saved again
        assert_eq!(load::<Vec<u32>>(&path), [1, 2]);
        save(&path, &vec![3u32]).unwrap();
        // held for a moment only
        let held = hold();
        let free = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            drop(held);
        });
        assert_eq!(load::<Vec<u32>>(&path), [3]);
        free.join().unwrap();

        // `window.json`, which is read by its parts, the same
        std::fs::write(&path, b"{}").unwrap();
        let held = hold();
        type Any = serde_json::Map<String, Value>;
        assert_eq!(load_by_parts::<Any>(&path), (Any::new(), None));
        drop(held);
        let write = || crate::state::update_window_json(&path, |m| m.clear());
        assert!(write().is_err());
        load_by_parts::<Any>(&path);
        write().unwrap();
    }

    #[test]
    fn a_damaged_file_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.json");
        std::fs::write(&path, b"{not json").unwrap();
        let v: Vec<u32> = load(&path);
        assert!(v.is_empty());
        let bads = |dir: &Path| {
            std::fs::read_dir(dir)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().starts_with("x.json.bad-"))
                .count()
        };
        assert_eq!(bads(dir.path()), 1);
        save(&path, &vec![1u32, 2]).unwrap();
        assert_eq!(load::<Vec<u32>>(&path), vec![1, 2]);
        save(&path, &vec![3u32]).unwrap();
        // the version before is kept
        assert_eq!(load::<Vec<u32>>(&dir.path().join("x.json.bak")), vec![1, 2]);
        // a file of zeros (an unclean shutdown): set aside next to the first one, and the
        // previous good version comes back
        std::fs::write(&path, [0u8; 100]).unwrap();
        assert_eq!(load::<Vec<u32>>(&path), vec![1, 2]);
        assert_eq!(bads(dir.path()), 2);
        assert_eq!(load::<Vec<u32>>(&path), vec![1, 2], "put back in place");
        for bad in [b"[1,".as_slice(), b"{}", &[0u8; 100]] {
            std::fs::write(&path, bad).unwrap();
            save(&path, &vec![4u32]).unwrap();
            assert_eq!(load::<Vec<u32>>(&dir.path().join("x.json.bak")), vec![1, 2]);
        }
    }
}
