//! The user's registry hive (HKCU) behind a trait: `Hkcu` is the real one, `MemReg` an in-memory
//! copy for tests and for the installer's sandbox (`bolttorrent-setup --root`), which can keep itself
//! in a JSON file. Paths are relative to HKCU (`Software\...`); names and paths compare without
//! regard to case, as in Windows.

use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::Mutex,
};

use serde::{Deserialize, Serialize};

/// REG_SZ, REG_EXPAND_SZ, REG_DWORD: the kinds `Value` names.
pub const REG_SZ: u32 = 1;
pub const REG_EXPAND_SZ: u32 = 2;
pub const REG_DWORD: u32 = 4;

/// A value as the registry keeps it. Kinds other than a string and a DWORD are kept as raw
/// bytes, so a snapshot of another program's key puts back exactly what was there.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Value {
    Str(String),
    Dword(u32),
    Raw { kind: u32, data: Vec<u8> },
}

/// What the integration and the installer need from the registry. A missing key or value is
/// never an error for the deleting calls.
pub trait Reg: Send + Sync {
    fn get_value(&self, path: &str, name: &str) -> Option<Value>;
    /// Creates the key (and its parents) when it is missing.
    fn set_value(&self, path: &str, name: &str, value: &Value) -> io::Result<()>;
    fn delete_value(&self, path: &str, name: &str) -> io::Result<()>;
    fn create_key(&self, path: &str) -> io::Result<()>;
    fn exists(&self, path: &str) -> bool;
    /// Deletes the key with everything under it.
    fn delete_tree(&self, path: &str) -> io::Result<()>;
    fn value_names(&self, path: &str) -> Vec<String>;
    fn subkeys(&self, path: &str) -> Vec<String>;

    /// A string value (REG_SZ only, as `RRF_RT_REG_SZ` reads it).
    fn get(&self, path: &str, name: &str) -> Option<String> {
        match self.get_value(path, name) {
            Some(Value::Str(s)) => Some(s),
            _ => None,
        }
    }

    /// A string of either kind, as it is written: `%ProgramFiles%` in a REG_EXPAND_SZ stays.
    fn get_text(&self, path: &str, name: &str) -> Option<String> {
        match self.get_value(path, name)? {
            Value::Str(s) => Some(s),
            Value::Raw {
                kind: REG_EXPAND_SZ,
                data,
            } => {
                let units: Vec<u16> = data
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| u16::from_le_bytes(*b))
                    .take_while(|u| *u != 0)
                    .collect();
                Some(String::from_utf16_lossy(&units))
            }
            _ => None,
        }
    }

    fn set(&self, path: &str, name: &str, value: &str) -> io::Result<()> {
        self.set_value(path, name, &Value::Str(value.to_owned()))
    }

    fn get_dword(&self, path: &str, name: &str) -> Option<u32> {
        match self.get_value(path, name) {
            Some(Value::Dword(v)) => Some(v),
            _ => None,
        }
    }

    fn set_dword(&self, path: &str, name: &str, value: u32) -> io::Result<()> {
        self.set_value(path, name, &Value::Dword(value))
    }

    /// Deletes the key only when nothing is left in it.
    fn delete_if_empty(&self, path: &str) -> io::Result<()> {
        if self.exists(path) && self.value_names(path).is_empty() && self.subkeys(path).is_empty()
        {
            self.delete_tree(path)?;
        }
        Ok(())
    }
}

// ---- snapshots: what a key held, to put it back -------------------------------------------------

/// A key with its values and subkeys.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyTree {
    pub values: Vec<(String, Value)>,
    pub subkeys: Vec<(String, KeyTree)>,
}

/// The key at `path` as it is now; `None` when there is no such key.
pub fn snapshot(reg: &dyn Reg, path: &str) -> Option<KeyTree> {
    if !reg.exists(path) {
        return None;
    }
    let values = reg
        .value_names(path)
        .into_iter()
        .filter_map(|n| reg.get_value(path, &n).map(|v| (n, v)))
        .collect();
    let subkeys = reg
        .subkeys(path)
        .into_iter()
        .filter_map(|s| snapshot(reg, &format!("{path}\\{s}")).map(|t| (s, t)))
        .collect();
    Some(KeyTree { values, subkeys })
}

/// Puts the key at `path` back as `tree` says: deleted first, then written again (or left
/// deleted when there was no key).
pub fn restore(reg: &dyn Reg, path: &str, tree: Option<&KeyTree>) -> io::Result<()> {
    reg.delete_tree(path)?;
    if let Some(t) = tree {
        write_tree(reg, path, t)?;
    }
    Ok(())
}

fn write_tree(reg: &dyn Reg, path: &str, tree: &KeyTree) -> io::Result<()> {
    reg.create_key(path)?;
    for (n, v) in &tree.values {
        reg.set_value(path, n, v)?;
    }
    for (s, t) in &tree.subkeys {
        write_tree(reg, &format!("{path}\\{s}"), t)?;
    }
    Ok(())
}

// ---- the real hive ----------------------------------------------------------------------------

/// HKEY_CURRENT_USER.
#[derive(Clone, Copy, Debug, Default)]
pub struct Hkcu;

#[cfg(windows)]
mod hkcu {
    use std::io;

    use windows_sys::Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS},
        System::Registry::{
            HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE, RRF_NOEXPAND,
            RRF_RT_ANY, RegCloseKey, RegCreateKeyExW, RegDeleteKeyValueW, RegDeleteKeyW,
            RegDeleteTreeW, RegEnumKeyExW, RegEnumValueW, RegGetValueW, RegOpenKeyExW,
            RegSetValueExW,
        },
    };

    use super::{REG_DWORD, REG_SZ, Value};

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn check(status: u32) -> io::Result<()> {
        if status == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(status as i32))
        }
    }

    fn name_ptr(w: &[u16]) -> *const u16 {
        // an empty name means the key's default value
        if w.len() <= 1 {
            std::ptr::null()
        } else {
            w.as_ptr()
        }
    }

    fn utf16(bytes: &[u8]) -> String {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        let end = units.iter().position(|&c| c == 0).unwrap_or(units.len());
        String::from_utf16_lossy(&units[..end])
    }

    pub fn get_value(path: &str, name: &str) -> Option<Value> {
        let (p, n) = (wide(path), wide(name));
        let mut kind: u32 = 0;
        let mut len: u32 = 0;
        unsafe {
            let r = RegGetValueW(
                HKEY_CURRENT_USER,
                p.as_ptr(),
                name_ptr(&n),
                RRF_RT_ANY | RRF_NOEXPAND,
                &mut kind,
                std::ptr::null_mut(),
                &mut len,
            );
            if r != ERROR_SUCCESS {
                return None;
            }
            // a few spare bytes: a string may grow between the two calls
            let mut buf = vec![0u8; len as usize + 8];
            let mut len = buf.len() as u32;
            let r = RegGetValueW(
                HKEY_CURRENT_USER,
                p.as_ptr(),
                name_ptr(&n),
                RRF_RT_ANY | RRF_NOEXPAND,
                &mut kind,
                buf.as_mut_ptr().cast(),
                &mut len,
            );
            if r != ERROR_SUCCESS {
                return None;
            }
            buf.truncate(len as usize);
            Some(match kind {
                REG_SZ => Value::Str(utf16(&buf)),
                REG_DWORD if buf.len() >= 4 => {
                    Value::Dword(u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]))
                }
                _ => Value::Raw { kind, data: buf },
            })
        }
    }

    fn open(path: &str, access: u32, create: bool) -> io::Result<HKEY> {
        let p = wide(path);
        let mut key: HKEY = std::ptr::null_mut();
        unsafe {
            if create {
                check(RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    p.as_ptr(),
                    0,
                    std::ptr::null(),
                    REG_OPTION_NON_VOLATILE,
                    access,
                    std::ptr::null(),
                    &mut key,
                    std::ptr::null_mut(),
                ))?;
            } else {
                check(RegOpenKeyExW(HKEY_CURRENT_USER, p.as_ptr(), 0, access, &mut key))?;
            }
        }
        Ok(key)
    }

    pub fn set_value(path: &str, name: &str, value: &Value) -> io::Result<()> {
        let n = wide(name);
        let (kind, data): (u32, Vec<u8>) = match value {
            Value::Str(s) => (
                REG_SZ,
                wide(s).iter().flat_map(|c| c.to_le_bytes()).collect(),
            ),
            Value::Dword(v) => (REG_DWORD, v.to_le_bytes().to_vec()),
            Value::Raw { kind, data } => (*kind, data.clone()),
        };
        let key = open(path, KEY_WRITE, true)?;
        unsafe {
            let r = RegSetValueExW(
                key,
                name_ptr(&n),
                0,
                kind,
                data.as_ptr(),
                data.len() as u32,
            );
            RegCloseKey(key);
            check(r)
        }
    }

    pub fn create_key(path: &str) -> io::Result<()> {
        let key = open(path, KEY_WRITE, true)?;
        unsafe { RegCloseKey(key) };
        Ok(())
    }

    pub fn exists(path: &str) -> bool {
        match open(path, KEY_READ, false) {
            Ok(key) => {
                unsafe { RegCloseKey(key) };
                true
            }
            Err(_) => false,
        }
    }

    pub fn delete_tree(path: &str) -> io::Result<()> {
        let p = wide(path);
        let r = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, p.as_ptr()) };
        if r == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        check(r)?;
        // RegDeleteTree empties the key; the key itself goes with RegDeleteKey
        let r = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, p.as_ptr()) };
        if r == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            check(r)
        }
    }

    pub fn delete_value(path: &str, name: &str) -> io::Result<()> {
        let (p, n) = (wide(path), wide(name));
        let r = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, p.as_ptr(), name_ptr(&n)) };
        if r == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            check(r)
        }
    }

    /// Value names (`values`) or subkey names of a key; none when it cannot be opened.
    pub fn names(path: &str, values: bool) -> Vec<String> {
        let Ok(key) = open(path, KEY_READ, false) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut i = 0u32;
        loop {
            // names are at most 16 383 characters (values) or 255 (keys)
            let mut buf = vec![0u16; 16_384];
            let mut len = buf.len() as u32;
            let r = unsafe {
                if values {
                    RegEnumValueW(
                        key,
                        i,
                        buf.as_mut_ptr(),
                        &mut len,
                        std::ptr::null(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                } else {
                    RegEnumKeyExW(
                        key,
                        i,
                        buf.as_mut_ptr(),
                        &mut len,
                        std::ptr::null(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                }
            };
            if r == ERROR_NO_MORE_ITEMS {
                break;
            }
            if r != ERROR_SUCCESS && r != ERROR_MORE_DATA {
                break;
            }
            out.push(String::from_utf16_lossy(&buf[..len as usize]));
            i += 1;
        }
        unsafe { RegCloseKey(key) };
        out
    }
}

#[cfg(windows)]
impl Reg for Hkcu {
    fn get_value(&self, path: &str, name: &str) -> Option<Value> {
        hkcu::get_value(path, name)
    }
    fn set_value(&self, path: &str, name: &str, value: &Value) -> io::Result<()> {
        hkcu::set_value(path, name, value)
    }
    fn delete_value(&self, path: &str, name: &str) -> io::Result<()> {
        hkcu::delete_value(path, name)
    }
    fn create_key(&self, path: &str) -> io::Result<()> {
        hkcu::create_key(path)
    }
    fn exists(&self, path: &str) -> bool {
        hkcu::exists(path)
    }
    fn delete_tree(&self, path: &str) -> io::Result<()> {
        hkcu::delete_tree(path)
    }
    fn value_names(&self, path: &str) -> Vec<String> {
        hkcu::names(path, true)
    }
    fn subkeys(&self, path: &str) -> Vec<String> {
        hkcu::names(path, false)
    }
}

#[cfg(not(windows))]
impl Reg for Hkcu {
    fn get_value(&self, _: &str, _: &str) -> Option<Value> {
        None
    }
    fn set_value(&self, _: &str, _: &str, _: &Value) -> io::Result<()> {
        Err(io::Error::other("Only on Windows"))
    }
    fn delete_value(&self, _: &str, _: &str) -> io::Result<()> {
        Ok(())
    }
    fn create_key(&self, _: &str) -> io::Result<()> {
        Err(io::Error::other("Only on Windows"))
    }
    fn exists(&self, _: &str) -> bool {
        false
    }
    fn delete_tree(&self, _: &str) -> io::Result<()> {
        Ok(())
    }
    fn value_names(&self, _: &str) -> Vec<String> {
        Vec::new()
    }
    fn subkeys(&self, _: &str) -> Vec<String> {
        Vec::new()
    }
}

// ---- an in-memory hive ------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct MemKey {
    /// The path as it was first written (the map's key is lower case).
    path: String,
    /// lower-case name → (name as written, value)
    values: BTreeMap<String, (String, Value)>,
}

#[derive(Default)]
struct MemState {
    keys: BTreeMap<String, MemKey>,
    /// Writes under this path (lower case) fail, for tests of what a failed write leaves.
    fail_under: Option<String>,
}

/// A registry in memory. `MemReg::file` keeps it in a JSON file after every change, so the
/// installer's sandbox remembers what an earlier run wrote.
#[derive(Default)]
pub struct MemReg {
    state: Mutex<MemState>,
    file: Option<PathBuf>,
}

fn norm(path: &str) -> String {
    path.trim_matches('\\').to_lowercase()
}

impl MemReg {
    pub fn new() -> Self {
        Self::default()
    }

    /// A registry kept in `file` (read now if it exists).
    pub fn file(file: &Path) -> io::Result<Self> {
        let mut keys = BTreeMap::new();
        if file.exists() {
            let text = std::fs::read_to_string(file)?;
            let saved: BTreeMap<String, BTreeMap<String, Value>> =
                serde_json::from_str(&text).map_err(io::Error::other)?;
            for (path, values) in saved {
                keys.insert(
                    norm(&path),
                    MemKey {
                        path: path.clone(),
                        values: values
                            .into_iter()
                            .map(|(n, v)| (n.to_lowercase(), (n, v)))
                            .collect(),
                    },
                );
            }
        }
        Ok(Self {
            state: Mutex::new(MemState {
                keys,
                fail_under: None,
            }),
            file: Some(file.to_owned()),
        })
    }

    /// From now on every write under `path` fails (none: writes work again).
    pub fn fail_writes_under(&self, path: Option<&str>) {
        self.lock().fail_under = path.map(norm);
    }

    /// Every key and value, sorted: for tests that compare a whole hive before and after.
    pub fn dump(&self) -> BTreeMap<String, BTreeMap<String, Value>> {
        let s = self.lock();
        s.keys
            .values()
            .map(|k| {
                (
                    k.path.to_lowercase(),
                    k.values
                        .iter()
                        .map(|(lower, (_, v))| (lower.clone(), v.clone()))
                        .collect(),
                )
            })
            .collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MemState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn writable(state: &MemState, path: &str) -> io::Result<()> {
        if let Some(f) = &state.fail_under {
            let p = norm(path);
            if p == *f || p.starts_with(&format!("{f}\\")) {
                // ERROR_ACCESS_DENIED
                return Err(io::Error::from_raw_os_error(5));
            }
        }
        Ok(())
    }

    fn save(&self, state: &MemState) -> io::Result<()> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        let out: BTreeMap<String, BTreeMap<String, Value>> = state
            .keys
            .values()
            .map(|k| {
                (
                    k.path.clone(),
                    k.values.values().map(|(n, v)| (n.clone(), v.clone())).collect(),
                )
            })
            .collect();
        let text = serde_json::to_string_pretty(&out).map_err(io::Error::other)?;
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(file, text)
    }

    fn create_in(state: &mut MemState, path: &str) {
        let trimmed = path.trim_matches('\\');
        let mut at = String::new();
        for part in trimmed.split('\\') {
            if !at.is_empty() {
                at.push('\\');
            }
            at.push_str(part);
            state.keys.entry(at.to_lowercase()).or_insert_with(|| MemKey {
                path: at.clone(),
                values: BTreeMap::new(),
            });
        }
    }
}

impl Reg for MemReg {
    fn get_value(&self, path: &str, name: &str) -> Option<Value> {
        let s = self.lock();
        s.keys
            .get(&norm(path))?
            .values
            .get(&name.to_lowercase())
            .map(|(_, v)| v.clone())
    }

    fn set_value(&self, path: &str, name: &str, value: &Value) -> io::Result<()> {
        let mut s = self.lock();
        Self::writable(&s, path)?;
        Self::create_in(&mut s, path);
        let key = s.keys.get_mut(&norm(path)).expect("created above");
        key.values
            .insert(name.to_lowercase(), (name.to_owned(), value.clone()));
        self.save(&s)
    }

    fn delete_value(&self, path: &str, name: &str) -> io::Result<()> {
        let mut s = self.lock();
        // as in Windows: a value that is not there is "not found" before any access check
        let there = s
            .keys
            .get(&norm(path))
            .is_some_and(|k| k.values.contains_key(&name.to_lowercase()));
        if !there {
            return Ok(());
        }
        Self::writable(&s, path)?;
        if let Some(key) = s.keys.get_mut(&norm(path)) {
            key.values.remove(&name.to_lowercase());
        }
        self.save(&s)
    }

    fn create_key(&self, path: &str) -> io::Result<()> {
        let mut s = self.lock();
        Self::writable(&s, path)?;
        Self::create_in(&mut s, path);
        self.save(&s)
    }

    fn exists(&self, path: &str) -> bool {
        self.lock().keys.contains_key(&norm(path))
    }

    fn delete_tree(&self, path: &str) -> io::Result<()> {
        let mut s = self.lock();
        let p = norm(path);
        if !s.keys.contains_key(&p) {
            return Ok(());
        }
        Self::writable(&s, path)?;
        let below = format!("{p}\\");
        s.keys.retain(|k, _| *k != p && !k.starts_with(&below));
        self.save(&s)
    }

    fn value_names(&self, path: &str) -> Vec<String> {
        let s = self.lock();
        s.keys
            .get(&norm(path))
            .map(|k| k.values.values().map(|(n, _)| n.clone()).collect())
            .unwrap_or_default()
    }

    fn subkeys(&self, path: &str) -> Vec<String> {
        let s = self.lock();
        let below = format!("{}\\", norm(path));
        s.keys
            .iter()
            .filter(|(k, _)| k.starts_with(&below) && !k[below.len()..].contains('\\'))
            .map(|(_, v)| v.path.rsplit('\\').next().unwrap_or_default().to_owned())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trees_round_trip(reg: &dyn Reg, base: &str) {
        let k = format!("{base}\\Classes\\magnet");
        reg.set(&k, "", "URL:Magnet link").unwrap();
        reg.set(&k, "URL Protocol", "").unwrap();
        reg.set_dword(&k, "EditFlags", 2).unwrap();
        reg.set_value(
            &k,
            "Blob",
            &Value::Raw {
                kind: 3,
                data: vec![1, 2, 3],
            },
        )
        .unwrap();
        reg.set(&format!("{k}\\shell\\open\\command"), "", "\"q.exe\" \"%1\"")
            .unwrap();
        let before = snapshot(reg, &k).unwrap();
        reg.delete_tree(&k).unwrap();
        assert!(!reg.exists(&k));
        restore(reg, &k, Some(&before)).unwrap();
        assert_eq!(snapshot(reg, &k).as_ref(), Some(&before));
        assert_eq!(reg.get_dword(&k, "EditFlags"), Some(2));
        assert_eq!(
            reg.get(&format!("{k}\\shell\\open\\command"), "").as_deref(),
            Some("\"q.exe\" \"%1\"")
        );
        // a key that was not there is not there after a restore either
        restore(reg, &format!("{base}\\Nothing"), None).unwrap();
        assert!(!reg.exists(&format!("{base}\\Nothing")));
    }

    #[test]
    fn memory_snapshots_restore_everything() {
        let reg = MemReg::new();
        trees_round_trip(&reg, "Software\\T");
    }

    #[test]
    fn memory_keys_ignore_case_and_list_children() {
        let reg = MemReg::new();
        reg.set("Software\\A\\B", "Name", "v").unwrap();
        assert_eq!(reg.get("software\\a\\b", "NAME").as_deref(), Some("v"));
        assert!(reg.exists("Software\\A"));
        assert_eq!(reg.subkeys("Software\\A"), vec!["B".to_owned()]);
        assert_eq!(reg.value_names("Software\\A\\B"), vec!["Name".to_owned()]);
        reg.delete_value("Software\\A\\B", "name").unwrap();
        reg.delete_if_empty("Software\\A\\B").unwrap();
        assert!(!reg.exists("Software\\A\\B"));
        assert!(reg.exists("Software\\A"));
    }

    #[test]
    fn memory_registry_keeps_itself_in_a_file() {
        let dir = std::env::temp_dir().join(format!(
            "bolttorrent-memreg-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let file = dir.join("registry.json");
        {
            let reg = MemReg::file(&file).unwrap();
            reg.set("Software\\BoltTorrent", "X", "1").unwrap();
            reg.set_dword("Software\\BoltTorrent", "N", 7).unwrap();
        }
        let again = MemReg::file(&file).unwrap();
        assert_eq!(again.get("Software\\BoltTorrent", "x").as_deref(), Some("1"));
        assert_eq!(again.get_dword("Software\\BoltTorrent", "N"), Some(7));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn memory_writes_can_be_made_to_fail() {
        let reg = MemReg::new();
        reg.fail_writes_under(Some("Software\\Locked"));
        assert!(reg.set("Software\\Locked\\X", "", "v").is_err());
        assert!(reg.set("Software\\Open", "", "v").is_ok());
        reg.fail_writes_under(None);
        assert!(reg.set("Software\\Locked\\X", "", "v").is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn real_snapshots_restore_everything() {
        let base = crate::tests::scratch_base();
        trees_round_trip(&Hkcu, &base);
        Hkcu.delete_tree(&base).unwrap();
        let _ = Hkcu.delete_if_empty("Software\\BoltTorrentTest");
    }
}
