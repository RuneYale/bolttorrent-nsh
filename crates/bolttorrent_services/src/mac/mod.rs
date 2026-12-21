//! What macOS does for BoltTorrent where Windows has its registry, toasts and DPAPI: opening at
//! login, the `.torrent` and `magnet:` handlers, no sleep while downloading, secrets behind the
//! login keychain. Notifications are in `toast`.

pub mod toast;

use std::{
    ffi::c_void,
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{OnceLock, mpsc},
    time::Duration,
};

use anyhow::{Context as _, bail, ensure};
use block2::RcBlock;
use objc2::rc::{Retained, autoreleasepool};
use objc2_app_kit::NSWorkspace;
use objc2_foundation::{NSActivityOptions, NSBundle, NSError, NSProcessInfo, NSString, NSURL};
use objc2_service_management::{SMAppService, SMAppServiceStatus};
use objc2_uniform_type_identifiers::UTType;

use crate::Assoc;

/// `BoltTorrent.app`, when this process runs from it (not a build started by its path).
pub fn bundle() -> Option<PathBuf> {
    autoreleasepool(|_| {
        let bundle = NSBundle::mainBundle();
        bundle.bundleIdentifier()?;
        let path = PathBuf::from(bundle.bundlePath().to_string());
        path.extension().is_some_and(|e| e == "app").then_some(path)
    })
}

fn own_app() -> anyhow::Result<PathBuf> {
    bundle().context("This copy of BoltTorrent does not run from BoltTorrent.app")
}

// ---- open at login --------------------------------------------------------------------------

/// Whether macOS opens BoltTorrent at login (System Settings → General → Login Items shows the
/// same switch, so it is asked every time).
pub fn autostart() -> bool {
    bundle().is_some()
        && autoreleasepool(|_| {
            // SAFETY: a plain query of the app's own service.
            unsafe { SMAppService::mainAppService().status() == SMAppServiceStatus::Enabled }
        })
}

pub fn set_autostart(on: bool) -> anyhow::Result<()> {
    own_app()?;
    autoreleasepool(|_| {
        // SAFETY: registers or removes this app itself, nothing else.
        unsafe {
            let service = SMAppService::mainAppService();
            if on {
                service
                    .registerAndReturnError()
                    .map_err(|e| anyhow::anyhow!("{}", e.localizedDescription()))?;
                if service.status() == SMAppServiceStatus::RequiresApproval {
                    SMAppService::openSystemSettingsLoginItems();
                    bail!("allow BoltTorrent in System Settings → General → Login Items");
                }
            } else if service.status() != SMAppServiceStatus::NotRegistered {
                service
                    .unregisterAndReturnError()
                    .map_err(|e| anyhow::anyhow!("{}", e.localizedDescription()))?;
            }
        }
        Ok(())
    })
}

// ---- .torrent files and magnet links ---------------------------------------------------------

const MAGNET: &str = "magnet:?xt=urn:btih:0000000000000000000000000000000000000000";

fn torrent_type() -> Option<Retained<UTType>> {
    UTType::typeWithFilenameExtension(&NSString::from_str("torrent"))
}

fn path_of(url: &NSURL) -> Option<PathBuf> {
    Some(PathBuf::from(url.path()?.to_string()))
}

/// The app that opens .torrent files now, and the one for magnet links.
fn handlers() -> (Option<PathBuf>, Option<PathBuf>) {
    autoreleasepool(|_| {
        let ws = NSWorkspace::sharedWorkspace();
        let torrent = torrent_type()
            .and_then(|t| ws.URLForApplicationToOpenContentType(&t))
            .and_then(|u| path_of(&u));
        let magnet = NSURL::URLWithString(&NSString::from_str(MAGNET))
            .and_then(|u| ws.URLForApplicationToOpenURL(&u))
            .and_then(|u| path_of(&u));
        (torrent, magnet)
    })
}

fn same_app(a: &Path, b: &Path) -> bool {
    let full = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_owned());
    full(a) == full(b)
}

pub fn associations() -> Assoc {
    let Some(own) = bundle() else {
        return Assoc::default();
    };
    let (torrent, magnet) = handlers();
    let ours = |p: Option<PathBuf>| p.is_some_and(|p| same_app(&p, &own));
    Assoc {
        torrent: ours(torrent),
        magnet: ours(magnet),
    }
}

/// The apps that opened them before BoltTorrent did: «off» hands them back.
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Before {
    torrent: Option<PathBuf>,
    magnet: Option<PathBuf>,
}

pub fn set_associations(data_dir: &Path, want: Assoc) -> anyhow::Result<()> {
    let own = own_app()?;
    let file = data_dir.join("handlers-before.json");
    let mut before: Before = std::fs::read(&file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let has = associations();
    let (torrent, magnet) = handlers();
    let mut changes: Vec<(bool, PathBuf)> = Vec::new();
    for (is_torrent, want, has, now, kept) in [
        (true, want.torrent, has.torrent, torrent, &mut before.torrent),
        (false, want.magnet, has.magnet, magnet, &mut before.magnet),
    ] {
        match (want, has) {
            (true, false) => {
                *kept = now;
                changes.push((is_torrent, own.clone()));
            }
            (false, true) => {
                let other = kept.take().filter(|p| p.exists()).or_else(|| another(is_torrent, &own));
                let Some(other) = other else {
                    bail!(
                        "no other app on this Mac opens {}",
                        if is_torrent { ".torrent files" } else { "magnet links" }
                    );
                };
                changes.push((is_torrent, other));
            }
            _ => {}
        }
    }
    for (is_torrent, app) in changes {
        set_handler(is_torrent, &app)?;
    }
    let _ = std::fs::write(&file, serde_json::to_vec_pretty(&before)?);
    Ok(())
}

/// Some other app that can open them.
fn another(is_torrent: bool, own: &Path) -> Option<PathBuf> {
    autoreleasepool(|_| {
        let ws = NSWorkspace::sharedWorkspace();
        let apps = if is_torrent {
            ws.URLsForApplicationsToOpenContentType(&*torrent_type()?)
        } else {
            let url = NSURL::URLWithString(&NSString::from_str(MAGNET))?;
            ws.URLsForApplicationsToOpenURL(&url)
        };
        apps.to_vec()
            .iter()
            .filter_map(|u| path_of(u))
            .find(|p| !same_app(p, own))
    })
}

fn set_handler(is_torrent: bool, app: &Path) -> anyhow::Result<()> {
    let app = app.to_str().context("The app's path is not valid Unicode")?;
    let (tx, rx) = mpsc::channel::<Option<String>>();
    autoreleasepool(|_| {
        let ws = NSWorkspace::sharedWorkspace();
        let url = NSURL::fileURLWithPath(&NSString::from_str(app));
        let done = RcBlock::new(move |e: *mut NSError| {
            // SAFETY: null, or an error alive during the call.
            let e = unsafe { e.as_ref() };
            let _ = tx.send(e.map(|e| e.localizedDescription().to_string()));
        });
        if is_torrent {
            let kind = torrent_type().context("macOS does not know .torrent files")?;
            ws.setDefaultApplicationAtURL_toOpenContentType_completionHandler(
                &url,
                &kind,
                Some(&done),
            );
        } else {
            ws.setDefaultApplicationAtURL_toOpenURLsWithScheme_completionHandler(
                &url,
                &NSString::from_str("magnet"),
                Some(&done),
            );
        }
        anyhow::Ok(())
    })?;
    // macOS may ask the user first.
    match rx.recv_timeout(Duration::from_secs(60)) {
        Ok(None) => Ok(()),
        Ok(Some(why)) => bail!(why),
        Err(_) => bail!("macOS did not answer"),
    }
}

// ---- an alert --------------------------------------------------------------------------------

/// How an [`alert`] looks.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Alert {
    Stop,
    Caution,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFUserNotificationDisplayAlert(
        timeout: f64,
        flags: usize,
        icon: *const c_void,
        sound: *const c_void,
        localization: *const c_void,
        header: *const c_void,
        message: *const c_void,
        default_button: *const c_void,
        alternate_button: *const c_void,
        other_button: *const c_void,
        response: *mut usize,
    ) -> i32;
}

/// Says something before there is a window or after it, and waits for the answer: true when the
/// user pressed `other` rather than `ok`, the button of Return. The system draws it, so the
/// window's own event loop can still begin afterwards.
pub fn alert(kind: Alert, title: &str, text: &str, ok: &str, other: Option<&str>) -> bool {
    const ALTERNATE: usize = 1;
    let [title, text, ok] = [title, text, ok].map(NSString::from_str);
    let other = other.map(NSString::from_str);
    let mut response = 0;
    // SAFETY: NSString is toll-free bridged to the CFString the call reads, and all of them live
    // until it returns.
    let status = unsafe {
        CFUserNotificationDisplayAlert(
            0.,
            match kind {
                Alert::Stop => 0,
                Alert::Caution => 2,
            },
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            Retained::as_ptr(&title).cast(),
            Retained::as_ptr(&text).cast(),
            Retained::as_ptr(&ok).cast(),
            other.as_ref().map_or(std::ptr::null(), |o| Retained::as_ptr(o).cast()),
            std::ptr::null(),
            &raw mut response,
        )
    };
    status == 0 && response & 3 == ALTERNATE
}

// ---- no nap, no sleep ------------------------------------------------------------------------

/// Keeps macOS from slowing BoltTorrent down while its window is closed (App Nap), for as long
/// as it runs. The Mac itself may still go to sleep.
pub fn no_nap() {
    let held = NSProcessInfo::processInfo().beginActivityWithOptions_reason(
        NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
        &NSString::from_str("BoltTorrent transfers torrents in the background"),
    );
    std::mem::forget(held);
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionCreateWithName(
        kind: *const c_void,
        level: u32,
        name: *const c_void,
        id: *mut u32,
    ) -> i32;
    fn IOPMAssertionRelease(id: u32) -> i32;
}

/// While it lives, the Mac does not go to sleep by itself (its display may). Activity Monitor and
/// `pmset -g assertions` show it under BoltTorrent's name.
pub struct NoSleep(u32);

impl NoSleep {
    pub fn new() -> Option<Self> {
        const ON: u32 = 255;
        let kind = NSString::from_str("PreventUserIdleSystemSleep");
        let name = NSString::from_str("BoltTorrent is transferring torrents");
        let mut id = 0;
        // SAFETY: NSString is toll-free bridged to the CFString the call reads.
        let status = unsafe {
            IOPMAssertionCreateWithName(
                Retained::as_ptr(&kind).cast(),
                ON,
                Retained::as_ptr(&name).cast(),
                &raw mut id,
            )
        };
        (status == 0).then_some(Self(id))
    }
}

impl Drop for NoSleep {
    fn drop(&mut self) {
        // SAFETY: an assertion of ours, released once.
        unsafe { IOPMAssertionRelease(self.0) };
    }
}

// ---- secrets ---------------------------------------------------------------------------------

/// The key that encrypts saved passwords: 32 random bytes in the user's login keychain, so the
/// files in the data folder are of no use to another user or on another Mac.
///
/// Kept by Apple's `security` tool and read back through it: macOS ties an item to the program
/// that made it, and would ask for the user's password again after every update of BoltTorrent.
pub fn secret_key() -> anyhow::Result<[u8; 32]> {
    static KEY: OnceLock<[u8; 32]> = OnceLock::new();
    if let Some(key) = KEY.get() {
        return Ok(*key);
    }
    let key = if cfg!(test) {
        [7; 32] // no test touches the user's keychain
    } else if let Some(key) = read_key()? {
        key
    } else {
        let fresh: [u8; 32] = rand::random();
        // On stdin: arguments can be seen by every program.
        let mut child = Command::new("/usr/bin/security")
            .arg("-i")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            writeln!(
                stdin,
                "add-generic-password -s BoltTorrent -a secrets -l BoltTorrent \
                 -D \"encryption key\" -w {}",
                hex::encode(fresh)
            )?;
        }
        child.wait()?;
        let kept = read_key()?.context("The login keychain did not keep BoltTorrent's key")?;
        ensure!(kept == fresh, "The login keychain holds another key of BoltTorrent");
        kept
    };
    Ok(*KEY.get_or_init(|| key))
}

/// None: there is no such item yet.
fn read_key() -> anyhow::Result<Option<[u8; 32]>> {
    /// `errSecItemNotFound`, as the tool's exit code.
    const NOT_FOUND: i32 = 44;
    let out = Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", "BoltTorrent", "-a", "secrets", "-w"])
        .stdin(Stdio::null())
        .output()?;
    if out.status.code() == Some(NOT_FOUND) {
        return Ok(None);
    }
    ensure!(
        out.status.success(),
        "The login keychain could not be read: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let key = hex::decode(text.trim())
        .ok()
        .and_then(|b| <[u8; 32]>::try_from(b).ok())
        .context("BoltTorrent's key in the login keychain is damaged")?;
    Ok(Some(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_is_no_app() {
        assert!(bundle().is_none());
        assert!(!autostart());
        assert!(set_autostart(true).is_err());
        assert_eq!(associations(), Assoc::default());
    }

    #[test]
    fn macos_takes_the_request_not_to_sleep() {
        let held = NoSleep::new().expect("an assertion");
        let list = || {
            let out = Command::new("/usr/bin/pmset").args(["-g", "assertions"]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let ours = format!("pid {}(", std::process::id());
        assert!(list().lines().any(|l| l.contains(&ours) && l.contains("BoltTorrent")));
        drop(held);
        assert!(!list().contains(&ours));
    }
}
