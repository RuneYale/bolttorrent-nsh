//! "Run external program" on torrent added and on torrent finished, with qBittorrent's
//! parameters: %N name, %L category, %G tags, %F content path, %R root path, %D save path,
//! %C number of files, %Z size, %T current tracker, %I info hash v1, %J info hash v2, %K torrent
//! ID, and BoltTorrent's older %H (the info hash).
//!
//! The command line is split into the program and its arguments first and the values go in
//! after, so a value stays inside its argument whatever it holds (spaces, quotes, `&`); putting
//! quotes around a parameter, as qBittorrent's help advises, works the same.

use bolttorrent_core::TorrentRow;

use crate::notify::{check_program, split_command};

/// What the parameters stand for, for one torrent.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Values {
    pub name: String,
    pub category: String,
    /// Separated by commas, as qBittorrent writes them.
    pub tags: String,
    pub content_path: String,
    pub root_path: String,
    pub save_path: String,
    pub files: usize,
    pub size: u64,
    pub tracker: String,
    pub hash_v1: String,
    pub hash_v2: String,
    pub id: String,
}

impl Values {
    /// From the snapshot's row and what the engine knows of the files and trackers.
    pub fn of(engine: &bolttorrent_core::Engine, row: &TorrentRow) -> Self {
        let pv = engine.program_values(&row.info_hash).unwrap_or_default();
        let save = row.folder.display().to_string();
        let hash = row.info_hash.to_ascii_lowercase();
        // BoltTorrent's torrents are v1 (or hybrid, known by their v1 hash): v2 is "-"
        let (v1, v2) = if hash.len() == 64 {
            ("-".to_owned(), hash.clone())
        } else {
            (hash.clone(), "-".to_owned())
        };
        let id = if hash.len() == 64 {
            hash[..40].to_owned()
        } else {
            hash.clone()
        };
        Self {
            name: row.name.clone(),
            category: row.category.clone().unwrap_or_default(),
            tags: row.tags.join(","),
            content_path: if pv.content_path.as_os_str().is_empty() {
                save.clone()
            } else {
                pv.content_path.display().to_string()
            },
            root_path: pv
                .root_path
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            save_path: save,
            files: pv.files,
            size: row.total_bytes,
            tracker: pv.tracker.unwrap_or_default(),
            hash_v1: v1,
            hash_v2: v2,
            id,
        }
    }
}

/// `s` with the parameters replaced in one pass: a value that itself holds "%N" stays as it is;
/// an unknown `%X` and a lone `%` stay too.
pub fn fill(s: &str, v: &Values) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        let value: Option<String> = match after.as_bytes().first() {
            Some(b'N') => Some(v.name.clone()),
            Some(b'L') => Some(v.category.clone()),
            Some(b'G') => Some(v.tags.clone()),
            Some(b'F') => Some(v.content_path.clone()),
            Some(b'R') => Some(v.root_path.clone()),
            Some(b'D') => Some(v.save_path.clone()),
            Some(b'C') => Some(v.files.to_string()),
            Some(b'Z') => Some(v.size.to_string()),
            Some(b'T') => Some(v.tracker.clone()),
            Some(b'I') => Some(v.hash_v1.clone()),
            Some(b'J') => Some(v.hash_v2.clone()),
            Some(b'K') | Some(b'H') => Some(v.id.clone()),
            _ => None,
        };
        match value {
            Some(val) => {
                out.push_str(&val);
                rest = &after[1..];
            }
            None => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// A command line that `check_program` refuses (one saved before the rule, or written into
/// the file by hand) is not started. The first time each such line comes up it is written into
/// the journal as the torrent's error, with the reason and how to rewrite it; later times only
/// into the log. True when it was refused.
pub(crate) fn refused(engine: &bolttorrent_core::Engine, hash: &str, template: &str) -> bool {
    static TOLD: std::sync::LazyLock<parking_lot::Mutex<std::collections::HashSet<String>>> =
        std::sync::LazyLock::new(Default::default);
    let Err(why) = check_program(template) else {
        return false;
    };
    tracing::warn!("Did not start the program {template:?}: {why}");
    if TOLD.lock().insert(template.trim().to_owned()) {
        let head = crate::notify::localize(
            "The program set in Settings was not started",
            "Программа из настроек не запущена",
        );
        engine.note_torrent_problem(hash, &format!("{head}: {why}"));
    }
    true
}

/// The program and its arguments with the parameters filled in.
pub fn build(template: &str, v: &Values) -> Option<(String, Vec<String>)> {
    let mut parts = split_command(template.trim()).into_iter();
    let program = parts.next().filter(|p| !p.is_empty())?;
    Some((fill(&program, v), parts.map(|a| fill(&a, v)).collect()))
}

/// Starts the program and does not wait for it. Without `console` a console program gets no
/// window (qBittorrent's "Show console window" off); a program with a window of its own shows
/// it either way. The values also come as environment variables (BOLTTORRENT_NAME,
/// BOLTTORRENT_FOLDER = the save path, BOLTTORRENT_HASH, BOLTTORRENT_CONTENT, BOLTTORRENT_CATEGORY,
/// BOLTTORRENT_TAGS).
pub fn run(template: &str, v: &Values, console: bool) -> std::io::Result<()> {
    check_program(template).map_err(std::io::Error::other)?;
    let Some((program, args)) = build(template, v) else {
        return Err(std::io::Error::other("The command line is empty"));
    };
    let mut cmd = std::process::Command::new(&program);
    // An app is a folder: `open` starts it. With `--args` an app gets arguments as they are; a
    // lone file or folder is opened in it, which is what people mean by "IINA.app" "%F".
    if cfg!(target_os = "macos") && program.trim_end_matches('/').ends_with(".app") {
        cmd = std::process::Command::new("/usr/bin/open");
        cmd.arg("-a").arg(&program);
        if !matches!(args.as_slice(), [] | [_]) || args.iter().any(|a| !a.starts_with('/')) {
            cmd.arg("--args");
        }
    }
    cmd.args(args)
        .env("BOLTTORRENT_NAME", &v.name)
        .env("BOLTTORRENT_FOLDER", &v.save_path)
        .env("BOLTTORRENT_HASH", &v.id)
        .env("BOLTTORRENT_CONTENT", &v.content_path)
        .env("BOLTTORRENT_CATEGORY", &v.category)
        .env("BOLTTORRENT_TAGS", &v.tags)
        .stdin(std::process::Stdio::null());
    if !console {
        cmd.stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        cmd.creation_flags(
            CREATE_NEW_PROCESS_GROUP
                | if console {
                    CREATE_NEW_CONSOLE
                } else {
                    CREATE_NO_WINDOW
                },
        );
    }
    cmd.spawn().map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_line_is_told_once_in_the_journal() {
        use bolttorrent_core::{Config, Engine, EventKind, SystemProbe};
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            data_dir: Some(dir.path().into()),
            ..Config::default()
        };
        let probe = std::sync::Arc::new(SystemProbe::new(config.interface.clone()));
        let engine =
            Engine::start_offline(config, probe, tokio::runtime::Handle::current()).unwrap();
        let line = "xargs notify-for-the-journal-test %N";
        assert!(refused(&engine, "abc", line));
        assert!(refused(&engine, "abc", line));
        assert!(!refused(&engine, "abc", "notify.exe %N"));
        let told: Vec<_> = engine
            .events()
            .into_iter()
            .filter(|e| e.kind == EventKind::TorrentError && e.text.contains("xargs"))
            .collect();
        assert_eq!(told.len(), 1, "{told:?}");
        // the reason and how to rewrite it
        let how = if cfg!(target_os = "macos") {
            "BOLTTORRENT_NAME"
        } else {
            ".cmd/.bat"
        };
        assert!(told[0].text.contains(how), "{}", told[0].text);
    }

    fn values() -> Values {
        Values {
            name: "Show S01E02".into(),
            category: "TV".into(),
            tags: "hd,show".into(),
            content_path: "D:\\Down loads\\Show S01E02".into(),
            root_path: "D:\\Down loads\\Show S01E02".into(),
            save_path: "D:\\Down loads".into(),
            files: 3,
            size: 1_073_741_824,
            tracker: "udp://tracker.example:1337/announce".into(),
            hash_v1: "0123456789abcdef0123456789abcdef01234567".into(),
            hash_v2: "-".into(),
            id: "0123456789abcdef0123456789abcdef01234567".into(),
        }
    }

    #[test]
    fn every_qbittorrent_parameter() {
        let v = values();
        let (p, args) = build(
            r#"notify.exe "%N" %L %G "%F" "%R" "%D" %C %Z %T %I %J %K %H"#,
            &v,
        )
        .unwrap();
        assert_eq!(p, "notify.exe");
        assert_eq!(
            args,
            [
                "Show S01E02",
                "TV",
                "hd,show",
                "D:\\Down loads\\Show S01E02",
                "D:\\Down loads\\Show S01E02",
                "D:\\Down loads",
                "3",
                "1073741824",
                "udp://tracker.example:1337/announce",
                "0123456789abcdef0123456789abcdef01234567",
                "-",
                "0123456789abcdef0123456789abcdef01234567",
                "0123456789abcdef0123456789abcdef01234567",
            ]
        );
    }

    #[test]
    fn values_stay_inside_their_argument_quoted_or_not() {
        let mut v = values();
        v.name = "Bad \" & del x %F".into();
        // unquoted %N with spaces in the name is still one argument
        let (_, args) = build("x.exe %N --dir=%D \"%N\" 100% %%N %X %", &v).unwrap();
        assert_eq!(
            args,
            [
                "Bad \" & del x %F",
                "--dir=D:\\Down loads",
                "Bad \" & del x %F",
                "100%",
                "%Bad \" & del x %F",
                "%X",
                "%"
            ]
        );
        assert!(build("   ", &v).is_none());
        // the program's own path may hold a parameter
        let (p, _) = build(r#""%D\tools\done.exe""#, &v).unwrap();
        assert_eq!(p, "D:\\Down loads\\tools\\done.exe");
    }

    #[test]
    fn shells_are_still_refused() {
        assert!(run("cmd /c echo %N", &values(), false).is_err());
        assert!(run("", &values(), false).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn the_program_starts_hidden_and_gets_the_values() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("added.cmd");
        std::fs::write(
            &script,
            "@echo off\r\n\
             >\"%~dp0out.txt\" echo %~1\r\n\
             >>\"%~dp0out.txt\" echo %~2\r\n\
             >>\"%~dp0out.txt\" echo %BOLTTORRENT_CONTENT%\r\n\
             >>\"%~dp0out.txt\" echo %BOLTTORRENT_TAGS%\r\n",
        )
        .unwrap();
        let file = dir.path().join("out.txt");
        let template = format!("\"{}\" \"%N\" %C", script.display());
        run(&template, &values(), false).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut text = String::new();
        while std::time::Instant::now() < deadline {
            text = std::fs::read_to_string(&file).unwrap_or_default();
            if text.lines().count() >= 4 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(
            text.lines().collect::<Vec<_>>(),
            ["Show S01E02", "3", "D:\\Down loads\\Show S01E02", "hd,show"]
        );
    }
}
