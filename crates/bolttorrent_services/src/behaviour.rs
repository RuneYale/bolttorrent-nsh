//! The window's part of qBittorrent's Options → Behaviour and Advanced: confirmations, the
//! speeds in the title, the lock of the window (its password kept only as a PBKDF2 hash),
//! staying awake while seeding, how long quitting may take, how often the window refreshes and
//! the log file. Kept in `window.json` under `behaviour`; a file without it reads as before.

use pbkdf2::pbkdf2_hmac;
use serde::{Deserialize, Serialize};
use sha2::Sha512;

use crate::log_file::LogFileSettings;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct WindowBehaviour {
    /// Ask before removing torrents (the remove dialog). On, as it always was.
    pub confirm_remove: bool,
    /// Ask before quitting while torrents are downloading or seeding. Off: quitting from the
    /// window or the tray quits at once, as before (`--do quit` never asks).
    pub confirm_exit: bool,
    /// Ask before checking files again.
    pub confirm_recheck: bool,
    /// The window's title (the taskbar) says the speeds: "[↓ 1,2 МБ/с ↑ 300 КБ/с] BoltTorrent".
    pub speed_in_title: bool,
    /// The lock's password as `pbkdf2-sha512:<rounds>:<salt hex>:<key hex>`; None: no lock.
    pub lock_hash: Option<String>,
    /// Keep the computer awake while something seeds too (the download case is
    /// `AppSettings::keep_awake`).
    pub keep_awake_seeding: bool,
    /// The most quitting may wait for the sessions to close, seconds; None: as long as it
    /// takes (qBittorrent's "-1").
    pub shutdown_timeout_secs: Option<u32>,
    /// How often the window takes the engine's figures, milliseconds (the engine sends two a
    /// second; a longer interval skips some).
    pub refresh_ms: u32,
    pub log_file: LogFileSettings,
    /// What to do about new versions of BoltTorrent (`update`).
    pub updates: crate::update::UpdateMode,
}

pub const DEFAULT_REFRESH_MS: u32 = 500;

impl Default for WindowBehaviour {
    fn default() -> Self {
        Self {
            confirm_remove: true,
            confirm_exit: false,
            confirm_recheck: false,
            speed_in_title: false,
            lock_hash: None,
            keep_awake_seeding: false,
            shutdown_timeout_secs: None,
            refresh_ms: DEFAULT_REFRESH_MS,
            log_file: LogFileSettings::default(),
            updates: Default::default(),
        }
    }
}

impl WindowBehaviour {
    /// Within bounds: refresh 500 ms … 1 min, timeout 1 s … 1 h, a lock hash that verifies.
    pub fn tidied(mut self) -> anyhow::Result<Self> {
        self.refresh_ms = self.refresh_ms.clamp(DEFAULT_REFRESH_MS, 60_000);
        self.shutdown_timeout_secs = self.shutdown_timeout_secs.map(|s| s.clamp(1, 3600));
        if let Some(h) = &self.lock_hash {
            anyhow::ensure!(
                parse_hash(h).is_some(),
                "The lock's password is not a known hash"
            );
        }
        self.log_file = self.log_file.tidied();
        Ok(self)
    }
}

impl crate::Services {
    /// Pauses or resumes the session of `kind` (or both); see `Engine::pause_session`.
    pub async fn pause_session(
        &self,
        kind: Option<bolttorrent_core::Kind>,
        paused: bool,
    ) -> anyhow::Result<usize> {
        self.state.engine.pause_session(kind, paused).await
    }

    /// Whether the session of `kind` (or either) is paused; see `Engine::session_paused`.
    pub fn session_paused(&self, kind: Option<bolttorrent_core::Kind>) -> bool {
        self.state.engine.session_paused(kind)
    }

    /// Whether files are being moved or deleted; see `Engine::moves_running`.
    pub fn moves_running(&self) -> bool {
        self.state.engine.moves_running()
    }

    /// Quitting waits only for the move that runs; see `Engine::hold_new_moves`.
    pub fn hold_new_moves(&self) {
        self.state.engine.hold_new_moves();
    }

    /// Start paused, Mark-of-the-Web and the Advanced options the engine honours.
    pub async fn set_engine_behaviour(
        &self,
        behaviour: bolttorrent_core::behaviour::Behaviour,
    ) -> anyhow::Result<()> {
        self.state.engine.set_behaviour(behaviour).await
    }
}

const ROUNDS: u32 = 100_000;
const KEY_LEN: usize = 64;

/// The password as a salted PBKDF2-HMAC-SHA512 hash (qBittorrent keeps its WebUI password
/// the same way); the password itself is never kept.
pub fn hash_password(password: &str) -> String {
    let salt: [u8; 16] = rand::random();
    hash_with(password, &salt, ROUNDS)
}

fn hash_with(password: &str, salt: &[u8], rounds: u32) -> String {
    let mut key = [0u8; KEY_LEN];
    pbkdf2_hmac::<Sha512>(password.as_bytes(), salt, rounds, &mut key);
    format!(
        "pbkdf2-sha512:{rounds}:{}:{}",
        hex::encode(salt),
        hex::encode(key)
    )
}

fn parse_hash(h: &str) -> Option<(u32, Vec<u8>, Vec<u8>)> {
    let mut parts = h.split(':');
    if parts.next()? != "pbkdf2-sha512" {
        return None;
    }
    let rounds: u32 = parts.next()?.parse().ok().filter(|&r| r > 0)?;
    let salt = hex::decode(parts.next()?).ok()?;
    let key = hex::decode(parts.next()?).ok()?;
    (parts.next().is_none() && !salt.is_empty() && key.len() == KEY_LEN)
        .then_some((rounds, salt, key))
}

/// Whether `password` is the one `hash` was made from (compared in constant time).
pub fn verify_password(hash: &str, password: &str) -> bool {
    let Some((rounds, salt, key)) = parse_hash(hash) else {
        return false;
    };
    let mut got = [0u8; KEY_LEN];
    pbkdf2_hmac::<Sha512>(password.as_bytes(), &salt, rounds, &mut got);
    got.iter()
        .zip(key.iter())
        .fold(0u8, |d, (a, b)| d | (a ^ b))
        == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_is_kept_as_a_salted_hash_and_verified() {
        let h = hash_password("correct horse");
        assert!(h.starts_with("pbkdf2-sha512:100000:"));
        assert!(!h.contains("correct horse"));
        assert!(verify_password(&h, "correct horse"));
        assert!(!verify_password(&h, "Correct horse"));
        // Fewer rounds keep the rest quick; the format carries them.
        let quick = hash_with("пароль", b"0123456789abcdef", 10);
        assert!(verify_password(&quick, "пароль"));
        assert!(!verify_password(&quick, ""));
        // A new salt each time: the same password, another hash.
        let salt = |h: &str| h.split(':').nth(2).unwrap().to_owned();
        let again = hash_password("correct horse");
        assert_ne!(salt(&h), salt(&again));
        for bad in [
            "",
            "plain",
            "pbkdf2-sha512:0:00:00",
            "pbkdf2-sha512:10:zz:00",
            "md5:1:00:00",
        ] {
            assert!(!verify_password(bad, "x"), "{bad}");
        }
    }

    #[test]
    fn old_files_read_as_before_and_values_are_tidied() {
        let b: WindowBehaviour = serde_json::from_str("{}").unwrap();
        assert_eq!(b, WindowBehaviour::default());
        assert!(b.confirm_remove && !b.confirm_exit && b.lock_hash.is_none());
        let t = WindowBehaviour {
            refresh_ms: 10,
            shutdown_timeout_secs: Some(0),
            ..Default::default()
        }
        .tidied()
        .unwrap();
        assert_eq!((t.refresh_ms, t.shutdown_timeout_secs), (500, Some(1)));
        let bad = WindowBehaviour {
            lock_hash: Some("secret".into()),
            ..Default::default()
        };
        assert!(bad.tidied().is_err());
    }
}
