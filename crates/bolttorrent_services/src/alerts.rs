//! qBittorrent's notifications, e-mail and external programs beyond the older two toggles of
//! `AppSettings` ("notify when a download finishes", "run a program"): the master "Show
//! notifications", "Download added", error notifications, a program on torrent added, the
//! console window, and e-mail on completion. Kept in `alerts.json` in the data folder; the SMTP
//! password only as a DPAPI blob of the current Windows user.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use parking_lot::Mutex;
use bolttorrent_core::{Event, EventKind, TorrentRow};
use serde::{Deserialize, Serialize};

pub use crate::mailer::MailSecurity;
use crate::{
    dpapi,
    files::{self, now_unix},
    mailer::{self, Outgoing},
    programs,
    state::AppState,
};

fn yes() -> bool {
    true
}

/// E-mail on download completion.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Mail {
    pub enabled: bool,
    pub from: String,
    /// One or more addresses, separated by commas or semicolons.
    pub to: String,
    /// "smtp.example.org" or "smtp.example.org:2525".
    pub server: String,
    pub security: MailSecurity,
    pub auth: bool,
    pub username: String,
    /// On disk: the DPAPI blob as hex. To the window: `Some("")` when one is saved, else None;
    /// the window never sees the password or the blob.
    pub password: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Alerts {
    /// qBittorrent's "Show notifications": off silences every Windows notification of
    /// BoltTorrent.
    pub show: bool,
    /// A notification when a torrent is added.
    pub added: bool,
    /// A notification when a torrent stops on an error (files, disk).
    pub io_errors: bool,
    /// A notification when a tracker answers with an error (at most once an hour a torrent).
    pub tracker_errors: bool,
    /// A note in the window when a torrent reaches a new rank by its copies.
    pub ranks: bool,
    /// Started when a torrent is added (the same parameters as on completion).
    pub run_on_added: Option<String>,
    /// qBittorrent's "Show console window" (Windows): a console program gets a window.
    pub console: bool,
    pub mail: Mail,
}

impl Default for Alerts {
    fn default() -> Self {
        Self {
            show: yes(),
            added: false,
            io_errors: false,
            tracker_errors: false,
            ranks: yes(),
            run_on_added: None,
            console: false,
            mail: Mail::default(),
        }
    }
}

/// Where the settings live and how often errors were told.
pub struct AlertStore {
    file: PathBuf,
    data: Mutex<Alerts>,
    /// (info hash, kind) → when it was last told, so a failing tracker is told once an hour.
    told: Mutex<HashMap<(String, u8), u64>>,
}

impl AlertStore {
    pub fn load(data_dir: &Path) -> Self {
        let file = data_dir.join("alerts.json");
        Self {
            data: Mutex::new(files::load(&file)),
            file,
            told: Mutex::new(HashMap::new()),
        }
    }

    pub fn get(&self) -> Alerts {
        self.data.lock().clone()
    }

    /// The settings for the window: the password only says whether one is saved.
    pub fn for_window(&self) -> Alerts {
        let mut a = self.get();
        a.mail.password = a.mail.password.map(|_| String::new());
        a
    }

    /// Keeps the settings. `password`: Some(new) replaces the saved one (empty removes it);
    /// None keeps it. Whatever `next.mail.password` says is ignored.
    pub fn set(&self, mut next: Alerts, password: Option<String>) -> anyhow::Result<()> {
        next.run_on_added = next
            .run_on_added
            .map(|c| c.trim().to_owned())
            .filter(|c| !c.is_empty());
        next.mail.from = next.mail.from.trim().to_owned();
        next.mail.to = next.mail.to.trim().to_owned();
        next.mail.server = next.mail.server.trim().to_owned();
        next.mail.username = next.mail.username.trim().to_owned();
        let mut d = self.data.lock();
        // checked only when it changes: an old line saved before a rule still lets the other
        // alert settings be saved (it is not started, and the journal says why)
        if next.run_on_added != d.run_on_added
            && let Some(p) = &next.run_on_added
        {
            crate::notify::check_program(p).map_err(anyhow::Error::msg)?;
        }
        next.mail.password = match password {
            Some(p) if p.is_empty() => None,
            Some(p) => Some(dpapi::protect(&p)?),
            None => d.mail.password.clone(),
        };
        files::save(&self.file, &next)?;
        *d = next;
        Ok(())
    }

    /// Whether `(hash, kind)` may be told now (once per `every` seconds).
    fn may_tell(&self, hash: &str, kind: u8, every: u64, now: u64) -> bool {
        let mut t = self.told.lock();
        let key = (hash.to_owned(), kind);
        if t.get(&key).is_some_and(|&last| (last..last + every).contains(&now)) {
            return false;
        }
        t.insert(key, now);
        true
    }
}

/// The message to send with these settings (`password`: a new one typed in the window, else the
/// saved one).
pub fn outgoing(mail: &Mail, password: Option<&str>) -> anyhow::Result<Outgoing> {
    let (host, port) = mailer::server_and_port(&mail.server, mail.security)?;
    let to = mailer::recipients(&mail.to);
    if mail.from.is_empty() {
        anyhow::bail!("Write the address the mail comes from");
    }
    let login = if mail.auth {
        let pass = match (password, &mail.password) {
            (Some(p), _) => p.to_owned(),
            (None, Some(blob)) if !blob.is_empty() => dpapi::unprotect(blob)?,
            _ => String::new(),
        };
        Some((mail.username.clone(), pass))
    } else {
        None
    };
    Ok(Outgoing {
        from: mail.from.clone(),
        to,
        host,
        port,
        security: mail.security,
        login,
        accept_invalid_certs: false,
    })
}

fn tr(en: &'static str, ru: &'static str) -> &'static str {
    crate::notify::localize(en, ru)
}

fn is_ru() -> bool {
    tr("en", "ru") == "ru"
}

/// Bytes the way people read them ("1.5 GB", "1,5 ГБ").
pub fn size_text(b: u64) -> String {
    let units = if is_ru() {
        ["Б", "КБ", "МБ", "ГБ", "ТБ"]
    } else {
        ["B", "KB", "MB", "GB", "TB"]
    };
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u < units.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    let s = if u == 0 {
        format!("{b}")
    } else {
        format!("{v:.1}")
    };
    let s = if is_ru() { s.replace('.', ",") } else { s };
    format!("{s} {}", units[u])
}

fn span_text(secs: u64) -> String {
    let (d, h, m) = (secs / 86_400, secs % 86_400 / 3600, secs % 3600 / 60);
    let ru = is_ru();
    let mut parts = Vec::new();
    if d > 0 {
        parts.push(format!("{d} {}", if ru { "д" } else { "d" }));
    }
    if h > 0 {
        parts.push(format!("{h} {}", if ru { "ч" } else { "h" }));
    }
    if m > 0 || parts.is_empty() {
        parts.push(format!("{m} {}", if ru { "мин" } else { "min" }));
    }
    parts.join(" ")
}

/// qBittorrent's completion mail, in BoltTorrent's words.
pub fn done_mail(row: &TorrentRow) -> (String, String) {
    let subject = if is_ru() {
        format!("[BoltTorrent] «{}» скачан", row.name)
    } else {
        format!("[BoltTorrent] \"{}\" has finished downloading", row.name)
    };
    let took = row
        .finished_unix
        .unwrap_or_else(now_unix)
        .saturating_sub(row.added_unix);
    let body = if is_ru() {
        format!(
            "Раздача: {}\nРазмер: {}\nПапка: {}\n\nСкачано за {}.\n\nBoltTorrent\n",
            row.name,
            size_text(row.total_bytes),
            row.folder.display(),
            span_text(took)
        )
    } else {
        format!(
            "Torrent name: {}\nTorrent size: {}\nSave path: {}\n\nThe torrent was downloaded in {}.\n\nBoltTorrent\n",
            row.name,
            size_text(row.total_bytes),
            row.folder.display(),
            span_text(took)
        )
    };
    (subject, body)
}

/// Sends the completion mail when it is on; runs on the runtime, never blocks the caller.
pub fn mail_done(state: &Arc<AppState>, row: &TorrentRow) {
    let a = state.alerts.get();
    if !a.mail.enabled || state.background || cfg!(test) {
        return;
    }
    let (subject, body) = done_mail(row);
    let name = row.name.clone();
    state.rt.spawn(async move {
        let sent = match outgoing(&a.mail, None) {
            Ok(o) => mailer::send(&o, &subject, &body).await,
            Err(e) => Err(e),
        };
        match sent {
            Ok(()) => tracing::info!("Sent the e-mail about \"{name}\""),
            Err(e) => tracing::warn!("Could not send the e-mail about \"{name}\": {e:#}"),
        }
    });
}

/// "Send test e-mail": with the settings as the window has them now (`password`: one typed
/// there, else the saved one). Returns whom it went to.
pub async fn test_mail(mail: Mail, password: Option<String>) -> anyhow::Result<String> {
    let o = outgoing(&mail, password.as_deref())?;
    let (subject, body) = if is_ru() {
        (
            "[BoltTorrent] Проверка почты".to_owned(),
            "Это проверочное письмо BoltTorrent. Если вы его читаете, письма о готовых загрузках дойдут.\n".to_owned(),
        )
    } else {
        (
            "[BoltTorrent] Test e-mail".to_owned(),
            "This is a test e-mail from BoltTorrent. If you can read it, mails about finished downloads will arrive.\n".to_owned(),
        )
    };
    mailer::send(&o, &subject, &body).await?;
    Ok(o.to.join(", "))
}

/// An event the alerts care about: a notification and the "on added" program, as set.
pub fn on_event(state: &Arc<AppState>, e: &Event) {
    if state.background || cfg!(test) {
        return;
    }
    let a = state.alerts.get();
    let hash = e.info_hash.clone().unwrap_or_default();
    let name = e.name.clone().unwrap_or_default();
    match e.kind {
        EventKind::Added => {
            if a.show && a.added {
                crate::notify::show(
                    state,
                    tr("Torrent added", "Раздача добавлена"),
                    name.clone(),
                );
            }
            if let Some(p) = a.run_on_added.as_deref()
                && !programs::refused(&state.engine, &hash, p)
            {
                let snap = state.engine.snapshot();
                if let Some(row) = snap.torrents.iter().find(|t| t.info_hash == hash) {
                    let v = programs::Values::of(&state.engine, row);
                    match programs::run(p, &v, a.console) {
                        Ok(()) => tracing::info!("Started the \"on added\" program for \"{name}\""),
                        Err(e) => tracing::warn!(
                            "Could not start the \"on added\" program for \"{name}\": {e}"
                        ),
                    }
                } else {
                    tracing::warn!(
                        "The \"on added\" program was not started for \"{name}\": \
                         the torrent is not in the list any more"
                    );
                }
            }
        }
        EventKind::TorrentError => {
            if a.show && a.io_errors && state.alerts.may_tell(&hash, 2, 600, now_unix()) {
                crate::notify::show(
                    state,
                    tr("Torrent error", "Ошибка раздачи"),
                    format!("{name}: {}", e.text),
                );
            }
        }
        EventKind::TrackerError
            if a.show && a.tracker_errors && state.alerts.may_tell(&hash, 3, 3600, now_unix()) =>
        {
            crate::notify::show(
                state,
                tr("Tracker error", "Ошибка трекера"),
                format!("{name}: {}", e.text),
            );
        }
        _ => {}
    }
}

impl crate::Services {
    pub fn alerts(&self) -> Alerts {
        self.state.alerts.for_window()
    }

    /// Keeps the settings; Windows knows BoltTorrent as a sender while any notification is on.
    pub fn set_alerts(&self, next: Alerts, password: Option<String>) -> anyhow::Result<()> {
        self.state.alerts.set(next, password)?;
        crate::notify::sync_sender(&self.state);
        let _ = self
            .state
            .events
            .send(crate::ServiceEvent::AppSettingsChanged);
        Ok(())
    }

    /// Sends a test e-mail with the settings as given; the answer says to whom.
    pub async fn send_test_mail(
        &self,
        mail: Mail,
        password: Option<String>,
    ) -> anyhow::Result<String> {
        let saved = self.state.alerts.get().mail.password;
        let mail = Mail {
            password: saved,
            ..mail
        };
        test_mail(mail, password.filter(|p| !p.is_empty())).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_files_and_defaults() {
        let a: Alerts = serde_json::from_str("{}").unwrap();
        assert_eq!(a, Alerts::default());
        assert!(a.show && !a.added && !a.mail.enabled);
        assert_eq!(a.mail.security, MailSecurity::None);
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn the_password_is_kept_encrypted_and_never_shown() {
        let dir = tempfile::tempdir().unwrap();
        let store = AlertStore::load(dir.path());
        let mut a = Alerts::default();
        a.mail.enabled = true;
        a.mail.username = " me ".into();
        a.mail.password = Some("ignored".into());
        store.set(a.clone(), Some("hunter2 secret".into())).unwrap();
        let text = std::fs::read_to_string(dir.path().join("alerts.json")).unwrap();
        assert!(
            !text.contains("hunter2") && !text.contains("ignored"),
            "{text}"
        );
        assert_eq!(store.for_window().mail.password.as_deref(), Some(""));
        assert_eq!(store.get().mail.username, "me");
        // None keeps it, across a restart
        store.set(store.for_window(), None).unwrap();
        let store = AlertStore::load(dir.path());
        let blob = store.get().mail.password.unwrap();
        assert_eq!(dpapi::unprotect(&blob).unwrap(), "hunter2 secret");
        let mut m = store.get().mail;
        m.auth = true;
        m.server = "smtp.example.org".into();
        m.from = "a@example.org".into();
        let o = outgoing(&m, None).unwrap();
        assert_eq!(o.login, Some(("me".into(), "hunter2 secret".into())));
        assert_eq!(
            outgoing(&m, Some("typed")).unwrap().login.unwrap().1,
            "typed"
        );
        // an empty one removes it
        store.set(store.for_window(), Some(String::new())).unwrap();
        assert_eq!(store.for_window().mail.password, None);
        // a shell as the "on added" program is refused
        let bad = Alerts {
            run_on_added: Some("cmd /c x".into()),
            ..Alerts::default()
        };
        assert!(store.set(bad, None).is_err());
    }

    #[test]
    fn an_old_refused_hook_still_lets_other_alerts_be_saved() {
        let dir = tempfile::tempdir().unwrap();
        // saved before the rule that refuses it
        std::fs::write(
            dir.path().join("alerts.json"),
            r#"{"run_on_added": "env notify.exe %N", "added": false}"#,
        )
        .unwrap();
        let store = AlertStore::load(dir.path());
        assert_eq!(store.get().run_on_added.as_deref(), Some("env notify.exe %N"));
        // another setting changes: saved, the old line kept as it is
        let mut a = store.for_window();
        a.added = true;
        store.set(a.clone(), None).unwrap();
        assert!(store.get().added);
        assert_eq!(store.get().run_on_added.as_deref(), Some("env notify.exe %N"));
        // a new line is checked
        a.run_on_added = Some("busybox sh x".into());
        assert!(store.set(a.clone(), None).is_err());
        a.run_on_added = Some("notify.exe %N".into());
        store.set(a, None).unwrap();
        assert_eq!(store.get().run_on_added.as_deref(), Some("notify.exe %N"));
    }

    #[test]
    fn an_error_is_told_once_in_a_while() {
        let dir = tempfile::tempdir().unwrap();
        let store = AlertStore::load(dir.path());
        assert!(store.may_tell("h", 3, 3600, 1000));
        assert!(!store.may_tell("h", 3, 3600, 2000));
        assert!(store.may_tell("h", 2, 3600, 2000), "another kind");
        assert!(store.may_tell("h", 3, 3600, 4601));
    }

    #[test]
    fn the_completion_mail_says_what_qbittorrent_says() {
        let row = TorrentRow {
            name: "Ubuntu 26.04".into(),
            total_bytes: 5 * 1024 * 1024 * 1024 + 512 * 1024 * 1024,
            folder: PathBuf::from("D:\\Downloads"),
            added_unix: 1000,
            finished_unix: Some(1000 + 2 * 3600 + 5 * 60),
            ..Default::default()
        };
        let (s, b) = done_mail(&row);
        assert_eq!(s, "[BoltTorrent] \"Ubuntu 26.04\" has finished downloading");
        assert!(b.contains("Torrent name: Ubuntu 26.04"), "{b}");
        assert!(b.contains("Torrent size: 5.5 GB"), "{b}");
        assert!(b.contains("Save path: D:\\Downloads"), "{b}");
        assert!(b.contains("downloaded in 2 h 5 min"), "{b}");
    }

    #[tokio::test]
    async fn a_test_mail_goes_to_every_recipient() {
        let f = crate::mailer::fake::serve(None).await;
        let mail = Mail {
            enabled: true,
            from: "bolttorrent@example.org".into(),
            to: "me@example.org, you@example.org".into(),
            server: format!("127.0.0.1:{}", f.port),
            security: MailSecurity::None,
            auth: false,
            ..Default::default()
        };
        let to = test_mail(mail, None).await.unwrap();
        assert_eq!(to, "me@example.org, you@example.org");
        let mut g = None;
        for _ in 0..200 {
            g = f.got.lock().clone();
            if g.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let g = g.unwrap();
        assert_eq!(g.rcpt.len(), 2);
        assert!(g.data.contains("Test e-mail"), "{}", g.data);
        assert!(g.data.contains("Message-ID: <"), "{}", g.data);
        assert!(g.auth.is_none());
    }
}
