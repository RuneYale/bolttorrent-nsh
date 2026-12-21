//! Running BoltTorrent's plugin runner (`py/sbnova.py`, ours) under the detected Python: hidden
//! processes on the regular network, killed when dropped, with a time limit.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, bail};
use parking_lot::Mutex;
use tokio::{
    io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, BufReader},
    process::Child,
};

use super::meta::{self, ResultLine};

#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Results taken from one plugin in one search.
const MAX_RESULTS: usize = 10_000;
/// What one plugin may print in one search.
const MAX_PRINTED: u64 = 32 * 1024 * 1024;
/// How much of an output is kept, from its end.
const KEPT: usize = 1024 * 1024;
/// Plugins asked about themselves one by one, at once.
const ASKED_AT_ONCE: usize = 4;

/// The runner's files, written next to each other in the data folder.
const FILES: [(&str, &str); 3] = [
    ("sbnova.py", include_str!("py/sbnova.py")),
    ("helpers.py", include_str!("py/helpers.py")),
    ("novaprinter.py", include_str!("py/novaprinter.py")),
];

/// Writes the runner into `dir` where it is missing or differs; returns sbnova.py's path.
pub fn install_runner(dir: &Path) -> anyhow::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    for (name, text) in FILES {
        let path = dir.join(name);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(text) {
            std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
        }
    }
    Ok(dir.join("sbnova.py"))
}

/// Where the runner and the plugins are.
#[derive(Clone, Debug)]
pub struct Runner {
    pub python: PathBuf,
    pub script: PathBuf,
    pub engines: PathBuf,
    /// Where `download_file` saves .torrent files.
    pub tmp: PathBuf,
    /// How long plugins may take to say what they are.
    pub info_limit: Duration,
}

impl Runner {
    fn command(&self, args: &[&str]) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(&self.python);
        // -I: no user site, no PYTHON* variables, no current folder on sys.path (the runner
        // puts its own folder and the plugins' there). -X utf8: text is UTF-8 everywhere.
        cmd.args(["-I", "-X", "utf8"])
            .arg(&self.script)
            .args(args)
            .current_dir(&self.engines)
            .env("BOLTTORRENT_PLUGIN_TMP", &self.tmp)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        // A group of its own, so that `Family` can end what Python starts.
        #[cfg(unix)]
        cmd.process_group(0);
        cmd
    }

    /// Starts Python. What it starts itself ends with it, when the second value is dropped.
    fn start(&self, args: &[&str]) -> anyhow::Result<(Child, Family)> {
        let child = self.command(args).spawn().context("Python didn't start")?;
        let family = Family::of(&child);
        Ok((child, family))
    }

    /// Runs to the end or the time limit.
    async fn output(&self, args: &[&str], limit: Duration) -> anyhow::Result<Output> {
        let (mut child, _family) = self.start(args)?;
        let (out, err) = (Tail::default(), Tail::default());
        let stdout = child.stdout.take().context("no output")?;
        let stderr = child.stderr.take().context("no error output")?;
        let run = async {
            let (_, _, status) = tokio::join!(out.read(stdout), err.read(stderr), child.wait());
            status
        };
        let ok = match tokio::time::timeout(limit, run).await {
            Ok(status) => Some(status?.success()),
            Err(_) => None,
        };
        Ok(Output {
            ok,
            out: out.text(),
            err: err.text(),
            limit,
        })
    }

    /// Each plugin's class attributes, one JSON object per id.
    pub async fn info(&self, ids: &[String]) -> anyhow::Result<Vec<serde_json::Value>> {
        let mut args = vec!["info", path_str(&self.engines)?];
        args.extend(ids.iter().map(String::as_str));
        let done = self.output(&args, self.info_limit).await?;
        let list: Vec<serde_json::Value> = done
            .out
            .lines()
            .filter_map(|l| serde_json::from_str(l.trim()).ok())
            .collect();
        if list.is_empty() {
            return Err(done.error("the plugin runner gave no answer"));
        }
        Ok(list)
    }

    /// The same, with an answer for every plugin: one that hangs, or ends Python, keeps those
    /// after it from being read, so the ones without an answer are asked again, each by itself.
    pub async fn info_each(&self, ids: &[String]) -> Vec<serde_json::Value> {
        let mut list = Vec::new();
        if ids.len() > 1 {
            list = self.info(ids).await.unwrap_or_default();
        }
        let said = |v: &serde_json::Value, id: &str| v.get("id").is_some_and(|x| x == id);
        let mut left: Vec<String> = ids
            .iter()
            .filter(|id| !list.iter().any(|v| said(v, id)))
            .cloned()
            .collect();
        let mut asked = tokio::task::JoinSet::new();
        loop {
            while asked.len() < ASKED_AT_ONCE
                && let Some(id) = left.pop()
            {
                let runner = self.clone();
                asked.spawn(async move {
                    match runner.info(std::slice::from_ref(&id)).await {
                        Ok(mut v) => v.swap_remove(0),
                        Err(e) => serde_json::json!({ "id": id, "error": format!("{e:#}") }),
                    }
                });
            }
            match asked.join_next().await {
                Some(v) => list.extend(v),
                None => return list,
            }
        }
    }

    /// Searches with one plugin; every result goes to `found` as soon as it is printed.
    /// Returns the plugin's error (its last line on stderr) when it failed or found nothing
    /// and complained.
    pub async fn search(
        &self,
        id: &str,
        category: &str,
        query: &str,
        limit: Duration,
        mut found: impl FnMut(ResultLine),
    ) -> anyhow::Result<()> {
        let words: Vec<&str> = query.split_whitespace().collect();
        let mut args = vec!["search", path_str(&self.engines)?, id, category];
        args.extend(words);
        let (mut child, _family) = self.start(&args)?;
        let stdout = child.stdout.take().context("no output")?;
        let stderr = child.stderr.take().context("no error output")?;
        let err = Tail::default();
        let tail = err.clone();
        let mut errors = tokio::spawn(async move { tail.read(stderr).await });
        let mut count = 0;
        let read = async {
            let mut lines = BufReader::new(stdout.take(MAX_PRINTED)).lines();
            while count < MAX_RESULTS {
                let Some(line) = lines.next_line().await? else {
                    break;
                };
                if let Some(r) = meta::parse_line(&line) {
                    count += 1;
                    found(r);
                }
            }
            if count == MAX_RESULTS || lines.get_ref().get_ref().limit() == 0 {
                return Ok(None); // more than enough: it need not end by itself
            }
            child.wait().await.map(Some)
        };
        let status = match tokio::time::timeout(limit, read).await {
            Ok(s) => s?,
            Err(_) => {
                errors.abort();
                bail!("didn't finish in {} s", limit.as_secs());
            }
        };
        let Some(status) = status else {
            errors.abort();
            tracing::warn!("Search plugin {id}: it prints without end and was stopped");
            return Ok(());
        };
        // the last of its errors; a program it left behind may keep them open
        let _ = tokio::time::timeout(Duration::from_secs(2), &mut errors).await;
        errors.abort();
        let (any, err) = (count > 0, err.text());
        if !status.success() || (!any && last_line(&err).is_some()) {
            bail!(
                "{}",
                last_line(&err).unwrap_or("the plugin stopped with an error")
            );
        }
        Ok(())
    }

    /// The plugin's own download of a result: the path of the .torrent it saved, or the magnet
    /// link it found.
    pub async fn download(&self, id: &str, url: &str) -> anyhow::Result<String> {
        let args = ["download", path_str(&self.engines)?, id, url];
        let done = self.output(&args, Duration::from_secs(60)).await?;
        let line = done.out.lines().map(str::trim).rfind(|l| !l.is_empty());
        match line.and_then(downloaded) {
            Some(p) if done.ok == Some(true) => Ok(p),
            _ => Err(done.error("the plugin didn't save the torrent")),
        }
    }
}

/// What a run came to.
struct Output {
    /// Whether it ended well; None when its time ran out.
    ok: Option<bool>,
    out: String,
    err: String,
    limit: Duration,
}

impl Output {
    fn error(&self, unknown: &str) -> anyhow::Error {
        match self.ok {
            None => anyhow::anyhow!("the plugin didn't finish in {} s", self.limit.as_secs()),
            Some(_) => anyhow::anyhow!("{}", last_line(&self.err).unwrap_or(unknown)),
        }
    }
}

/// The end of a program's output: all of it is read, so the program never waits, and a program
/// that prints without end does not fill the memory. What has come is there at any time.
#[derive(Clone, Default)]
struct Tail(Arc<Mutex<Vec<u8>>>);

impl Tail {
    async fn read(&self, mut from: impl AsyncRead + Unpin) {
        let mut buf = vec![0; 16 * 1024];
        while let Ok(n @ 1..) = from.read(&mut buf).await {
            let mut kept = self.0.lock();
            kept.extend_from_slice(&buf[..n]);
            if kept.len() > 2 * KEPT {
                let extra = kept.len() - KEPT;
                kept.drain(..extra);
            }
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock()).into_owned()
    }
}

/// The programs a plugin starts: they end with it. (On Windows ending a program leaves those it
/// started; a job object takes them along. Elsewhere they share a process group.)
#[cfg(windows)]
struct Family(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: a job handle may be used and closed from any thread.
#[cfg(windows)]
unsafe impl Send for Family {}
#[cfg(windows)]
unsafe impl Sync for Family {}

#[cfg(windows)]
impl Family {
    fn of(child: &Child) -> Self {
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        // SAFETY: a job without a name or attributes; the limits outlive the call that reads
        // them; the child's handle is alive while `child` is.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let set = !job.is_null()
                && SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    (&raw const limits).cast(),
                    size_of_val(&limits) as u32,
                ) != 0;
            if let Some(process) = child.raw_handle()
                && !(set && AssignProcessToJobObject(job, process) != 0)
            {
                tracing::debug!("Search plugins: what a plugin starts may outlive it");
            }
            Self(job)
        }
    }
}

#[cfg(windows)]
impl Drop for Family {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: our own handle, closed once.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
        }
    }
}

#[cfg(unix)]
struct Family(Option<i32>);

#[cfg(unix)]
impl Family {
    fn of(child: &Child) -> Self {
        Self(child.id().and_then(|id| i32::try_from(id).ok()))
    }
}

#[cfg(unix)]
impl Drop for Family {
    fn drop(&mut self) {
        if let Some(group) = self.0.filter(|g| *g > 1) {
            // SAFETY: the group this child was started as the leader of; with nobody left in it
            // the call only fails.
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
    }
}

fn path_str(p: &Path) -> anyhow::Result<&str> {
    p.to_str()
        .context("the data folder's path isn't valid Unicode")
}

/// The last line a plugin wrote to stderr: a Python traceback ends with the error itself.
pub fn last_line(err: &str) -> Option<&str> {
    err.lines().map(str::trim).rfind(|l| !l.is_empty())
}

/// "<path> <url>": the path may hold spaces, so the url is taken off the end when what is
/// left is a file; otherwise the first word, as qBittorrent reads it. Instead of a path it may
/// be a magnet link.
pub fn downloaded(line: &str) -> Option<String> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    if let Some((path, _url)) = line.rsplit_once(' ')
        && Path::new(path).is_file()
    {
        return Some(path.to_owned());
    }
    let first = line.split(' ').next().unwrap_or(line);
    let magnet = first
        .get(..8)
        .is_some_and(|s| s.eq_ignore_ascii_case("magnet:?"));
    (magnet || Path::new(first).is_file()).then(|| first.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_a_download_printed() {
        let dir = tempfile::tempdir().unwrap();
        let spaced = dir.path().join("a b.torrent");
        std::fs::write(&spaced, b"d").unwrap();
        let line = format!("{} https://e/x.torrent", spaced.display());
        assert_eq!(downloaded(&line), Some(spaced.display().to_string()));
        let plain = dir.path().join("c.torrent");
        std::fs::write(&plain, b"d").unwrap();
        assert_eq!(
            downloaded(&format!("{} https://e/x y", plain.display())),
            Some(plain.display().to_string())
        );
        assert_eq!(downloaded("C:\\nope.torrent https://e"), None);
        assert_eq!(downloaded(""), None);
        // LimeTorrents' way: the magnet it found on the page
        let magnet = "magnet:?xt=urn:btih:aa&dn=x";
        assert_eq!(downloaded(&format!("{magnet} https://e/x")).as_deref(), Some(magnet));
        assert_eq!(downloaded("раздача https://e/x"), None);
        assert_eq!(
            last_line("Traceback\n  File x\nValueError: bad\n\n"),
            Some("ValueError: bad")
        );
    }

    #[test]
    fn the_runner_is_written_once() {
        let dir = tempfile::tempdir().unwrap();
        let script = install_runner(dir.path()).unwrap();
        assert!(script.ends_with("sbnova.py"));
        for (name, _) in FILES {
            assert!(dir.path().join(name).is_file());
        }
        std::fs::write(dir.path().join("helpers.py"), "changed").unwrap();
        install_runner(dir.path()).unwrap();
        let back = std::fs::read_to_string(dir.path().join("helpers.py")).unwrap();
        assert!(back.contains("def retrieve_url"));
    }
}
