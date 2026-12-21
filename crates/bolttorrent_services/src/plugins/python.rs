//! Finding Python for the search plugins, never installing it. With a path in the settings only
//! that one counts (quotes around it are dropped, as qBittorrent 5.3 does); otherwise the `py`
//! launcher, `python.exe` on PATH and the installs Windows lists in its registry (PEP 514) are
//! asked in turn, and the Microsoft Store's Python last. Each candidate runs a two-line script that
//! prints its version and its real executable, which the runner then uses directly.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// qBittorrent 5's minimum.
pub const MIN: (u32, u32, u32) = (3, 9, 0);

/// What Python's program is called.
const NAMES: [&str; 2] = if cfg!(windows) {
    ["python.exe", "python3.exe"]
} else {
    ["python3", "python"]
};

const PROBE: &str =
    "import sys;print('.'.join(map(str,sys.version_info[:3])));print(sys.executable)";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub exe: PathBuf,
    pub version: (u32, u32, u32),
}

impl Found {
    pub fn version_text(&self) -> String {
        let (a, b, c) = self.version;
        format!("{a}.{b}.{c}")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Detected {
    Ok(Found),
    /// The newest one found is older than `MIN`.
    TooOld(Found),
    /// Nothing that runs.
    Missing,
    /// The path in the settings doesn't run Python.
    BadPath(String),
}

/// Running a program and looking at files, so tests can pretend.
pub trait Probe {
    /// The program's stdout when it ran and exited with 0.
    fn run(&self, program: &Path, args: &[&str]) -> Option<String>;
    fn is_file(&self, path: &Path) -> bool;
}

/// A path as typed: blanks around it and any pairs of quotes dropped.
pub fn strip_quotes(s: &str) -> String {
    let mut t = s.trim();
    loop {
        let unquoted = ['"', '\'']
            .iter()
            .find_map(|q| t.strip_prefix(*q).and_then(|r| r.strip_suffix(*q)));
        match unquoted {
            Some(inner) if t.len() >= 2 => t = inner.trim(),
            _ => break,
        }
    }
    t.to_owned()
}

/// "3.12.1" → (3, 12, 1); a missing part is 0.
pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let mut it = s.trim().split('.').map(|p| {
        p.chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse::<u32>()
    });
    let major = it.next()?.ok()?;
    let minor = it.next().and_then(Result::ok).unwrap_or(0);
    let patch = it.next().and_then(Result::ok).unwrap_or(0);
    Some((major, minor, patch))
}

/// The probe's two lines.
fn read_probe(out: &str, ran: &Path) -> Option<Found> {
    let mut lines = out.lines().map(str::trim).filter(|l| !l.is_empty());
    let version = parse_version(lines.next()?)?;
    let exe = lines
        .next()
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| ran.to_path_buf());
    Some(Found { exe, version })
}

enum Candidate {
    Exe(PathBuf),
    /// The `py` launcher, asked for Python 3.
    Launcher(PathBuf),
}

fn ask(c: &Candidate, probe: &dyn Probe) -> Option<Found> {
    match c {
        Candidate::Exe(p) => {
            if !probe.is_file(p) {
                return None;
            }
            read_probe(&probe.run(p, &["-c", PROBE])?, p)
        }
        Candidate::Launcher(p) => {
            if !probe.is_file(p) {
                return None;
            }
            read_probe(&probe.run(p, &["-3", "-c", PROBE])?, p)
        }
    }
}

/// Finds Python: `configured` (the settings' path, may be empty), the PATH, and the installs
/// listed in the registry.
pub fn detect_with(
    configured: &str,
    path_env: Option<&OsStr>,
    registry: &[PathBuf],
    probe: &dyn Probe,
) -> Detected {
    let configured = strip_quotes(configured);
    if !configured.is_empty() {
        let p = PathBuf::from(&configured);
        // A folder means the python.exe in it.
        let exe = if probe.is_file(&p) {
            p
        } else {
            p.join(NAMES[0])
        };
        let launcher = exe
            .file_stem()
            .is_some_and(|s| s.eq_ignore_ascii_case("py"));
        let c = if launcher {
            Candidate::Launcher(exe)
        } else {
            Candidate::Exe(exe)
        };
        return match ask(&c, probe) {
            Some(f) if f.version >= MIN => Detected::Ok(f),
            Some(f) => Detected::TooOld(f),
            None => Detected::BadPath(configured),
        };
    }
    let dirs: Vec<PathBuf> = path_env
        .map(|p| std::env::split_paths(p).collect())
        .unwrap_or_default();
    let mut list: Vec<Candidate> = Vec::new();
    if let Some(py) = dirs
        .iter()
        .map(|d| d.join("py.exe"))
        .find(|p| probe.is_file(p))
    {
        list.push(Candidate::Launcher(py));
    }
    let mut store: Vec<Candidate> = Vec::new();
    for d in &dirs {
        // The Microsoft Store's stand-ins `python.exe` and `python3.exe` only open the Store. A
        // name with the version is there only when that version is installed.
        if d.to_string_lossy()
            .to_ascii_lowercase()
            .trim_end_matches('\\')
            .ends_with("microsoft\\windowsapps")
        {
            let named = |minor: u32| Candidate::Exe(d.join(format!("python3.{minor}.exe")));
            store.extend((MIN.1..40).rev().map(named));
            continue;
        }
        for name in NAMES {
            list.push(Candidate::Exe(d.join(name)));
        }
    }
    list.extend(registry.iter().cloned().map(Candidate::Exe));
    list.extend(store);
    let mut old: Option<Found> = None;
    for c in &list {
        match ask(c, probe) {
            Some(f) if f.version >= MIN => return Detected::Ok(f),
            Some(f) if old.as_ref().is_none_or(|o| f.version > o.version) => old = Some(f),
            _ => {}
        }
    }
    old.map_or(Detected::Missing, Detected::TooOld)
}

/// How long a program may take to say which Python it is.
const ANSWER_LIMIT: Duration = Duration::from_secs(15);

/// A program's stdout when it ends well within the limit (it prints little: the pipe holds it).
fn answer(mut cmd: std::process::Command, limit: Duration) -> Option<String> {
    use std::io::Read as _;
    let mut child = cmd.stdout(std::process::Stdio::piped()).spawn().ok()?;
    let until = Instant::now() + limit;
    let status = loop {
        match child.try_wait().ok()? {
            Some(status) => break status,
            None if Instant::now() >= until => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    let mut out = Vec::new();
    let pipe = child.stdout.take()?;
    pipe.take(64 * 1024).read_to_end(&mut out).ok()?;
    status
        .success()
        .then(|| String::from_utf8_lossy(&out).into_owned())
}

/// The real machine: processes without a window.
pub struct System;

impl Probe for System {
    fn run(&self, program: &Path, args: &[&str]) -> Option<String> {
        let mut cmd = std::process::Command::new(program);
        cmd.args(args)
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            cmd.creation_flags(super::run::CREATE_NO_WINDOW);
        }
        answer(cmd, ANSWER_LIMIT)
    }

    fn is_file(&self, path: &Path) -> bool {
        // Without Apple's command line tools their `python3` only offers to install them.
        if cfg!(target_os = "macos") && path.starts_with("/usr/bin") && !developer_tools() {
            return false;
        }
        path.is_file()
    }
}

/// Apple's command line tools (or Xcode) are installed.
fn developer_tools() -> bool {
    static THERE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *THERE.get_or_init(|| {
        std::process::Command::new("/usr/bin/xcode-select")
            .arg("-p")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
}

/// Detects on this computer.
pub fn detect(configured: &str) -> Detected {
    let path = std::env::var_os("PATH");
    let mut reg = registry_pythons();
    // The launcher is often in Windows' folder without being on PATH.
    let mut path_dirs: Vec<PathBuf> = path
        .as_deref()
        .map(|p| std::env::split_paths(p).collect())
        .unwrap_or_default();
    if let Some(w) = std::env::var_os("WINDIR") {
        path_dirs.push(PathBuf::from(w));
    }
    if let Some(l) = std::env::var_os("LOCALAPPDATA") {
        path_dirs.push(PathBuf::from(l).join("Programs\\Python\\Launcher"));
    }
    // An app started from the Dock has only the system's folders on its PATH.
    if cfg!(target_os = "macos") {
        path_dirs.splice(
            0..0,
            [
                "/opt/homebrew/bin",
                "/usr/local/bin",
                "/Library/Frameworks/Python.framework/Versions/Current/bin",
            ]
            .map(PathBuf::from),
        );
    }
    let joined = std::env::join_paths(path_dirs).ok();
    reg.dedup();
    detect_with(configured, joined.as_deref(), &reg, &System)
}

/// The python.exe of every install listed under Software\Python (PEP 514), the user's first.
#[cfg(windows)]
pub fn registry_pythons() -> Vec<PathBuf> {
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_WOW64_32KEY, KEY_WOW64_64KEY,
    };
    let mut out = Vec::new();
    for (hive, view) in [
        (HKEY_CURRENT_USER, 0),
        (HKEY_LOCAL_MACHINE, KEY_WOW64_64KEY),
        (HKEY_LOCAL_MACHINE, KEY_WOW64_32KEY),
    ] {
        for company in reg::subkeys(hive, view, "Software\\Python") {
            if company.eq_ignore_ascii_case("PyLauncher") {
                continue;
            }
            let base = format!("Software\\Python\\{company}");
            let mut tags = reg::subkeys(hive, view, &base);
            // Newest first: "3.13" before "3.9".
            tags.sort_by_key(|t| std::cmp::Reverse(parse_version(t)));
            for tag in tags {
                let key = format!("{base}\\{tag}\\InstallPath");
                let exe = reg::string(hive, view, &key, "ExecutablePath")
                    .map(PathBuf::from)
                    .or_else(|| {
                        reg::string(hive, view, &key, "")
                            .map(|d| PathBuf::from(d).join("python.exe"))
                    });
                if let Some(exe) = exe
                    && !out.contains(&exe)
                {
                    out.push(exe);
                }
            }
        }
    }
    out
}

#[cfg(not(windows))]
pub fn registry_pythons() -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(windows)]
mod reg {
    use windows_sys::Win32::{
        Foundation::ERROR_SUCCESS,
        System::Registry::{
            HKEY, KEY_READ, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW,
        },
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn open(hive: HKEY, view: u32, path: &str) -> Option<HKEY> {
        let p = wide(path);
        let mut key: HKEY = std::ptr::null_mut();
        let r = unsafe { RegOpenKeyExW(hive, p.as_ptr(), 0, KEY_READ | view, &mut key) };
        (r == ERROR_SUCCESS).then_some(key)
    }

    pub fn subkeys(hive: HKEY, view: u32, path: &str) -> Vec<String> {
        let Some(key) = open(hive, view, path) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut i = 0;
        loop {
            let mut buf = [0u16; 256];
            let mut len = buf.len() as u32;
            let r = unsafe {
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
            };
            if r != ERROR_SUCCESS {
                break;
            }
            out.push(String::from_utf16_lossy(&buf[..len as usize]));
            i += 1;
        }
        unsafe { RegCloseKey(key) };
        out
    }

    pub fn string(hive: HKEY, view: u32, path: &str, name: &str) -> Option<String> {
        let key = open(hive, view, path)?;
        let n = wide(name);
        let name_ptr = if name.is_empty() {
            std::ptr::null()
        } else {
            n.as_ptr()
        };
        let mut buf = vec![0u16; 1024];
        let mut len = (buf.len() * 2) as u32;
        let r = unsafe {
            RegGetValueW(
                key,
                std::ptr::null(),
                name_ptr,
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut len,
            )
        };
        unsafe { RegCloseKey(key) };
        if r != ERROR_SUCCESS {
            return None;
        }
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let s = String::from_utf16_lossy(&buf[..end]);
        (!s.trim().is_empty()).then(|| s.trim().to_owned())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    /// Programs that "exist" and what each prints.
    struct Fake(HashMap<PathBuf, Option<String>>);

    impl Fake {
        fn new(list: &[(&str, Option<&str>)]) -> Self {
            Fake(
                list.iter()
                    .map(|(p, o)| (PathBuf::from(p), o.map(str::to_owned)))
                    .collect(),
            )
        }
    }

    impl Probe for Fake {
        fn run(&self, program: &Path, args: &[&str]) -> Option<String> {
            assert!(args.contains(&"-c"));
            self.0.get(program).cloned().flatten()
        }
        fn is_file(&self, path: &Path) -> bool {
            self.0.contains_key(path)
        }
    }

    fn path(dirs: &[&str]) -> std::ffi::OsString {
        std::env::join_paths(dirs).unwrap()
    }

    #[test]
    fn quotes_and_versions() {
        assert_eq!(
            strip_quotes("  \"C:\\Py 3\\python.exe\" "),
            "C:\\Py 3\\python.exe"
        );
        assert_eq!(strip_quotes("'\"C:\\x.exe\"'"), "C:\\x.exe");
        assert_eq!(strip_quotes("\""), "\"");
        assert_eq!(strip_quotes("C:\\a\"b"), "C:\\a\"b");
        assert_eq!(parse_version("3.12.1"), Some((3, 12, 1)));
        assert_eq!(parse_version("3.13.0rc1"), Some((3, 13, 0)));
        assert_eq!(parse_version("3"), Some((3, 0, 0)));
        assert_eq!(parse_version("x"), None);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_folders_of_path_are_asked_and_an_old_python_is_told() {
        let fake = Fake::new(&[
            ("/a/python3", Some("3.8.10\n/a/python3\n")),
            ("/b/python3", Some("3.13.1\n/b/python3\n")),
        ]);
        let p = path(&["/a", "/b"]);
        assert!(matches!(
            detect_with("", Some(&p), &[], &fake),
            Detected::Ok(f) if f.version == (3, 13, 1)
        ));
        let p = path(&["/a"]);
        assert!(matches!(
            detect_with("", Some(&p), &[], &fake),
            Detected::TooOld(f) if f.version == (3, 8, 10)
        ));
        assert!(matches!(
            detect_with("/b", Some(&p), &[], &fake),
            Detected::Ok(f) if f.version == (3, 13, 1)
        ));
        assert_eq!(
            detect_with(" '/c/python3' ", Some(&p), &[], &fake),
            Detected::BadPath("/c/python3".into())
        );
    }

    #[cfg(windows)]
    #[test]
    fn the_configured_path_is_the_only_one_asked() {
        let fake = Fake::new(&[
            (
                "C:\\Py39\\python.exe",
                Some("3.9.13\nC:\\Py39\\python.exe\n"),
            ),
            (
                "C:\\Py38\\python.exe",
                Some("3.8.10\nC:\\Py38\\python.exe\n"),
            ),
            (
                "C:\\Other\\python.exe",
                Some("3.12.0\nC:\\Other\\python.exe\n"),
            ),
        ]);
        let p = path(&["C:\\Other"]);
        match detect_with("\"C:\\Py39\\python.exe\"", Some(&p), &[], &fake) {
            Detected::Ok(f) => assert_eq!(f.version, (3, 9, 13)),
            d => panic!("{d:?}"),
        }
        // A folder is enough.
        assert!(matches!(
            detect_with("C:\\Py39", Some(&p), &[], &fake),
            Detected::Ok(_)
        ));
        assert!(matches!(
            detect_with("C:\\Py38\\python.exe", Some(&p), &[], &fake),
            Detected::TooOld(f) if f.version == (3, 8, 10)
        ));
        assert_eq!(
            detect_with(" 'C:\\Nope\\python.exe' ", Some(&p), &[], &fake),
            Detected::BadPath("C:\\Nope\\python.exe".into())
        );
    }

    #[cfg(windows)]
    #[test]
    fn the_launcher_then_path_then_registry() {
        // The launcher answers with the real python.exe, which is then used directly.
        let fake = Fake::new(&[
            (
                "C:\\Windows\\py.exe",
                Some("3.13.1\nC:\\Py313\\python.exe\n"),
            ),
            (
                "C:\\Py312\\python.exe",
                Some("3.12.4\nC:\\Py312\\python.exe\n"),
            ),
        ]);
        let p = path(&["C:\\Py312", "C:\\Windows"]);
        assert_eq!(
            detect_with("", Some(&p), &[], &fake),
            Detected::Ok(Found {
                exe: "C:\\Py313\\python.exe".into(),
                version: (3, 13, 1)
            })
        );
        // No launcher: PATH; the Store's stand-in is skipped.
        let fake = Fake::new(&[
            (
                "C:\\U\\AppData\\Local\\Microsoft\\WindowsApps\\python.exe",
                Some("3.14.0\nX\n"),
            ),
            (
                "C:\\Py37\\python.exe",
                Some("3.7.9\nC:\\Py37\\python.exe\n"),
            ),
            (
                "C:\\Py311\\python.exe",
                Some("3.11.2\nC:\\Py311\\python.exe\n"),
            ),
        ]);
        let p = path(&["C:\\U\\AppData\\Local\\Microsoft\\WindowsApps", "C:\\Py37"]);
        // Only an old one on PATH; the registry has a good one.
        assert_eq!(
            detect_with("", Some(&p), &["C:\\Py311\\python.exe".into()], &fake),
            Detected::Ok(Found {
                exe: "C:\\Py311\\python.exe".into(),
                version: (3, 11, 2)
            })
        );
        assert!(matches!(
            detect_with("", Some(&p), &[], &fake),
            Detected::TooOld(f) if f.version == (3, 7, 9)
        ));
        // Only the Store's own: its versioned name is a real one, after everything else.
        let store = "C:\\U\\AppData\\Local\\Microsoft\\WindowsApps";
        let real = format!("{store}\\python3.12.exe");
        let fake = Fake::new(&[
            (&format!("{store}\\python.exe"), None),
            (&real, Some("3.12.10\nC:\\Store\\python.exe\n")),
            ("C:\\Py311\\python.exe", Some("3.11.2\nC:\\Py311\\python.exe\n")),
        ]);
        let p = path(&[store]);
        assert!(matches!(
            detect_with("", Some(&p), &[], &fake),
            Detected::Ok(f) if f.version == (3, 12, 10)
        ));
        assert!(matches!(
            detect_with("", Some(&p), &["C:\\Py311\\python.exe".into()], &fake),
            Detected::Ok(f) if f.version == (3, 11, 2)
        ));
        // A python.exe that doesn't run is no Python.
        let fake = Fake::new(&[("C:\\Broken\\python.exe", None)]);
        let p = path(&["C:\\Broken"]);
        assert_eq!(detect_with("", Some(&p), &[], &fake), Detected::Missing);
        assert_eq!(detect_with("", None, &[], &fake), Detected::Missing);
    }

    #[test]
    #[cfg(windows)]
    fn a_program_that_does_not_answer_is_given_up() {
        use std::os::windows::process::CommandExt as _;
        let cmd = |line: &str| {
            let mut c = std::process::Command::new("cmd.exe");
            c.args(["/d", "/c", line]).stdin(std::process::Stdio::null());
            c.creation_flags(crate::plugins::run::CREATE_NO_WINDOW);
            c
        };
        let long = Duration::from_secs(20);
        assert_eq!(answer(cmd("echo hi"), long).as_deref(), Some("hi\r\n"));
        assert_eq!(answer(cmd("exit 1"), long), None);
        let t = Instant::now();
        let wait = cmd("ping -n 30 127.0.0.1 >nul");
        assert_eq!(answer(wait, Duration::from_millis(300)), None);
        assert!(t.elapsed() < long);
    }

    #[test]
    #[cfg(windows)]
    fn the_registry_can_be_read() {
        // Whatever is installed here: the call must not fail, and what it lists ends in .exe.
        for p in registry_pythons() {
            assert!(
                p.to_string_lossy().to_lowercase().ends_with(".exe"),
                "{p:?}"
            );
        }
    }
}
