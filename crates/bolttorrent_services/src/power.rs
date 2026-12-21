//! Power and free-space monitoring for Intake downloads, on Windows and macOS.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use bolttorrent_core::{Kind, PauseReason, SeedState, Snapshot, TorrentRow};
use tokio::{sync::oneshot, task::JoinHandle};

use crate::{ServiceEvent, notify, state::AppState, sys};

pub struct Monitor {
    stop: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

impl Monitor {
    pub fn start(state: &Arc<AppState>) -> Self {
        let (stop, stopped) = oneshot::channel();
        let state = state.clone();
        // The execution state belongs to this OS thread. Both calls must use the same thread.
        let task = state.rt.clone().spawn_blocking(move || {
            state.rt.block_on(run(&state, stopped));
        });
        Self { stop, task }
    }

    pub async fn stop(self) {
        let _ = self.stop.send(());
        if let Err(e) = self.task.await {
            tracing::warn!("Intake power monitor failed: {e}");
        }
    }
}

#[cfg(target_os = "macos")]
#[derive(Default)]
struct Awake(Option<crate::mac::NoSleep>);

#[cfg(target_os = "macos")]
impl Awake {
    fn set(&mut self, awake: bool) {
        if self.0.is_some() == awake {
            return;
        }
        self.0 = awake.then(crate::mac::NoSleep::new).flatten();
        if self.0.is_some() != awake {
            tracing::warn!("Could not ask macOS not to sleep");
        }
    }
}

#[cfg(windows)]
#[derive(Default)]
struct Awake(bool);

#[cfg(windows)]
impl Awake {
    fn set(&mut self, awake: bool) {
        if self.0 == awake {
            return;
        }
        use windows_sys::Win32::System::Power::{
            ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
        };
        let flags = ES_CONTINUOUS | if awake { ES_SYSTEM_REQUIRED } else { 0 };
        if unsafe { SetThreadExecutionState(flags) } == 0 {
            tracing::warn!("Could not change the Windows system sleep request");
        } else {
            self.0 = awake;
        }
    }
}

#[cfg(windows)]
impl Drop for Awake {
    fn drop(&mut self) {
        self.set(false);
    }
}

fn downloading(t: &TorrentRow) -> bool {
    t.kind == Kind::Intake && !t.finished && t.state == SeedState::Downloading
}

/// qBittorrent's power management: no sleep while downloading (`down`) and, if asked, while
/// seeding (`seed`, Air or Intake).
fn stay_awake(down: bool, seed: bool, torrents: &[TorrentRow]) -> bool {
    torrents
        .iter()
        .any(|t| (down && downloading(t)) || (seed && t.state == SeedState::Seeding))
}

async fn run(state: &AppState, mut stopped: oneshot::Receiver<()>) {
    let mut awake = Awake::default();
    let mut snapshots = state.engine.subscribe();
    let mut disk_checks = tokio::time::interval(Duration::from_secs(1));
    disk_checks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut notified = HashSet::new();
    loop {
        let (down, seed) = {
            let s = state.settings.lock();
            (s.keep_awake, s.behaviour.keep_awake_seeding)
        };
        awake.set(stay_awake(
            down,
            seed,
            &snapshots.borrow_and_update().torrents,
        ));
        tokio::select! {
            biased;
            _ = &mut stopped => break,
            _ = state.power_wake.notified() => {}
            _ = disk_checks.tick() => {}
            change = snapshots.changed() => {
                if change.is_err() {
                    break;
                }
                continue;
            }
        }
        let snap = snapshots.borrow().clone();
        let (enabled, min_gb) = {
            let s = state.settings.lock();
            (s.disk_guard, s.disk_guard_min_gb)
        };
        check_disks(state, &snap, enabled, min_gb, &mut notified).await;
    }
}

const GB: u64 = 1 << 30;

fn disk_decision(paused: bool, enabled: bool, free: Option<u64>, min_gb: u32) -> Option<bool> {
    let min = u64::from(min_gb) * GB;
    match (paused, enabled, free) {
        (false, true, Some(free)) if free < min => Some(true),
        (true, false, _) => Some(false),
        (true, true, Some(free)) if free > min + GB => Some(false),
        _ => None,
    }
}

async fn check_disks(
    state: &AppState,
    snap: &Snapshot,
    enabled: bool,
    min_gb: u32,
    notified: &mut HashSet<OsString>,
) {
    let mut volumes = HashMap::new();
    for torrent in &snap.torrents {
        let paused = torrent.pause_reason == Some(PauseReason::DiskGuard);
        if !paused && !(enabled && downloading(torrent)) {
            continue;
        }
        let volume = enabled.then(|| volume_of(&torrent.folder)).flatten();
        let free = volume.as_ref().and_then(|(id, root)| {
            *volumes
                .entry(id.clone())
                .or_insert_with(|| sys::free_space(root))
        });
        let Some(pause) = disk_decision(paused, enabled, free, min_gb) else {
            continue;
        };
        let change = state
            .engine
            .set_disk_guard_paused(&torrent.info_hash, &torrent.folder, pause);
        match change.await {
            Ok(true) if pause => {
                if let Some((id, root)) = volume
                    && notified.insert(id)
                {
                    let volume = root.display().to_string();
                    let volume = if let Some(share) = volume.strip_prefix(r"\\?\UNC\") {
                        format!(r"\\{share}")
                    } else {
                        volume.strip_prefix(r"\\?\").unwrap_or(&volume).to_owned()
                    };
                    notify::on_disk_guard(state, &volume);
                    let _ = state.events.send(ServiceEvent::DiskGuardPaused { volume });
                }
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("Could not apply disk guard to {}: {e:#}", torrent.info_hash),
        }
    }
    let resume_above = (u64::from(min_gb) + 1) * GB;
    notified.retain(|id| {
        enabled
            && volumes
                .get(id)
                .is_some_and(|free| free.is_none_or(|free| free <= resume_above))
    });
}

#[cfg(target_os = "macos")]
fn volume_of(folder: &Path) -> Option<(OsString, PathBuf)> {
    use std::os::unix::{ffi::OsStrExt as _, fs::MetadataExt as _};
    let path = sys::existing(folder)?.canonicalize().ok()?;
    let id = path.metadata().ok()?.dev();
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: all zeros is a valid statfs, the path ends with a 0.
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c_path.as_ptr(), &raw mut s) } != 0 {
        return None;
    }
    // SAFETY: the kernel ends the mount point's name with a 0.
    let mount = unsafe { std::ffi::CStr::from_ptr(s.f_mntonname.as_ptr()) };
    // The user's files are on a volume macOS keeps out of sight: "/" is what he knows.
    let mount = match mount.to_str().ok()? {
        "/System/Volumes/Data" => "/",
        other => other,
    };
    Some((id.to_string().into(), PathBuf::from(mount)))
}

#[cfg(windows)]
fn volume_of(folder: &Path) -> Option<(OsString, PathBuf)> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::{
        GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
    };
    let path = sys::existing(folder)?.canonicalize().ok()?;
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut root = vec![0u16; path.len().max(261)];
    if unsafe { GetVolumePathNameW(path.as_ptr(), root.as_mut_ptr(), root.len() as u32) } == 0 {
        return None;
    }
    let units = |buf: &[u16]| buf.iter().position(|&n| n == 0).unwrap_or(buf.len());
    let mount = OsString::from_wide(&root[..units(&root)]);
    // A drive letter and a mounted folder can refer to the same volume.
    let mut guid = [0u16; 64];
    let id = if unsafe {
        GetVolumeNameForVolumeMountPointW(root.as_ptr(), guid.as_mut_ptr(), guid.len() as u32)
    } != 0
    {
        OsString::from_wide(&guid[..units(&guid)])
    } else {
        mount.clone()
    };
    Some((id.to_ascii_lowercase(), PathBuf::from(mount)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_guard_uses_strict_thresholds_and_waits_for_a_reading() {
        assert_eq!(disk_decision(false, true, Some(2 * GB - 1), 2), Some(true));
        assert_eq!(disk_decision(false, true, Some(2 * GB), 2), None);
        assert_eq!(disk_decision(true, true, Some(3 * GB), 2), None);
        assert_eq!(disk_decision(true, true, Some(3 * GB + 1), 2), Some(false));
        assert_eq!(disk_decision(true, true, None, 2), None);
        assert_eq!(disk_decision(true, false, None, 2), Some(false));
    }

    #[test]
    fn missing_download_folder_uses_its_existing_parent_volume() {
        let dir = tempfile::tempdir().unwrap();
        let (id, root) = volume_of(dir.path()).unwrap();
        assert_eq!(volume_of(&dir.path().join("not-created")).unwrap().0, id);
        assert!(sys::free_space(&root).is_some());
    }
}
