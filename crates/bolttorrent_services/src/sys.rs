//! Shell, power and data-folder locking helpers of the system.

use std::path::{Path, PathBuf};

/// The nearest folder of `path` that exists (the path itself when it does).
pub fn existing(path: &Path) -> Option<PathBuf> {
    let mut p = Some(path);
    while let Some(cur) = p {
        if cur.exists() {
            return Some(cur.to_path_buf());
        }
        p = cur.parent();
    }
    None
}

#[cfg(windows)]
mod imp {
    use std::{os::windows::process::CommandExt, path::Path, process::Command};

    use windows_sys::Win32::{
        Foundation::{
            CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE,
        },
        Storage::FileSystem::GetDiskFreeSpaceExW,
        System::{Power::SetSuspendState, Threading::CreateMutexW},
    };

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn free_space(path: &Path) -> Option<u64> {
        let dir = super::existing(path)?;
        let w = wide(&dir.to_string_lossy());
        let mut free: u64 = 0;
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                w.as_ptr(),
                &mut free,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        (ok != 0).then_some(free)
    }

    /// Opens Explorer on the folder, or with the file selected.
    pub fn reveal(path: &Path) -> std::io::Result<()> {
        let Some(target) = super::existing(path) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Folder not found",
            ));
        };
        let mut cmd = Command::new("explorer.exe");
        if target.is_file() {
            cmd.raw_arg(format!("/select,\"{}\"", target.display()));
        } else {
            cmd.arg(&target);
        }
        cmd.spawn().map(|_| ())
    }

    /// Opens a file with the program Windows associates with it (a playlist in the user's player).
    pub fn shell_open(path: &Path) -> std::io::Result<()> {
        use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
        let (verb, file) = (wide("open"), wide(&path.to_string_lossy()));
        let r = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        // per the docs, a value above 32 means success
        if r as isize > 32 {
            Ok(())
        } else {
            Err(std::io::Error::other(format!("Error code {}", r as isize)))
        }
    }

    /// Sleep, not hibernate: the first argument is "hibernate".
    pub fn sleep() -> bool {
        unsafe { SetSuspendState(false, false, false) }
    }

    pub fn shutdown() -> std::io::Result<()> {
        Command::new("shutdown.exe")
            .args(["/s", "/t", "0"])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map(|_| ())
    }

    /// Windows is signing out, restarting or shutting down: nothing new should be started.
    pub fn windows_is_closing() -> bool {
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SHUTTINGDOWN};
        unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) != 0 }
    }

    pub struct InstanceLock(HANDLE);

    impl Drop for InstanceLock {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    pub fn instance_key(prefix: &str, key: &str) -> String {
        let mut h: u64 = 0xcbf29ce484222325;
        for b in key.bytes() {
            h = (h ^ b as u64).wrapping_mul(0x100000001b3);
        }
        format!("{prefix}-{h:016x}")
    }

    /// Acquires a named Windows local mutex (`Local\<name>`). Returns `None` if already held, also
    /// by a BoltTorrent that runs as administrator and does not let this one open its lock.
    pub fn claim_lock(name: &str) -> anyhow::Result<Option<InstanceLock>> {
        let wide_name = wide(&format!("Local\\{name}"));
        let (handle, status) = unsafe {
            let handle = CreateMutexW(std::ptr::null(), 0, wide_name.as_ptr());
            (handle, GetLastError())
        };
        if handle.is_null() && status == ERROR_ACCESS_DENIED {
            return Ok(None);
        }
        if handle.is_null() {
            return Err(std::io::Error::from_raw_os_error(status as i32).into());
        }
        let lock = InstanceLock(handle);
        Ok((status != ERROR_ALREADY_EXISTS).then_some(lock))
    }

    /// False when another BoltTorrent (old or new window) already uses the same data folder.
    pub fn single_instance(key: &str) -> bool {
        // the same name the first BoltTorrent window uses, so the two never run on one list
        let name = instance_key("bolttorrent", key);
        match claim_lock(&name) {
            Ok(Some(lock)) => {
                // Keep the handle open until the process ends: that is the lock.
                std::mem::forget(lock);
                true
            }
            Ok(None) => false,
            Err(_) => false,
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::{
        fs::File,
        io,
        os::{fd::AsRawFd as _, unix::fs::MetadataExt as _},
        path::{Path, PathBuf},
        process::{Command, Stdio},
    };

    pub fn free_space(path: &Path) -> Option<u64> {
        bolttorrent_core::disk::free_room(&super::existing(path)?)
    }

    /// Runs one of the system's small tools and waits for it: it only hands a request over.
    fn tell(tool: &str, args: &[&std::ffi::OsStr]) -> io::Result<()> {
        let out = Command::new(tool).args(args).stdin(Stdio::null()).output()?;
        if out.status.success() {
            return Ok(());
        }
        let why = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        Err(io::Error::other(why))
    }

    /// Opens Finder on the folder, or with the file selected.
    pub fn reveal(path: &Path) -> io::Result<()> {
        let Some(target) = super::existing(path) else {
            return Err(io::Error::new(io::ErrorKind::NotFound, "Folder not found"));
        };
        if target.is_dir() && target.extension().is_none_or(|e| e != "app") {
            tell("/usr/bin/open", &[target.as_os_str()])
        } else {
            tell("/usr/bin/open", &["-R".as_ref(), target.as_os_str()])
        }
    }

    /// Opens a file with the app macOS associates with it (a playlist in the user's player).
    pub fn shell_open(path: &Path) -> io::Result<()> {
        tell("/usr/bin/open", &[path.as_os_str()])
    }

    pub fn sleep() -> bool {
        tell("/usr/bin/pmset", &["sleepnow".as_ref()]).is_ok()
    }

    /// macOS asks the user once whether BoltTorrent may control System Events.
    pub fn shutdown() -> io::Result<()> {
        let script = "tell application \"System Events\" to shut down";
        tell("/usr/bin/osascript", &["-e".as_ref(), script.as_ref()])
    }

    /// macOS quits the programs first, and says nothing of why.
    pub fn windows_is_closing() -> bool {
        false
    }

    /// The folder for locks and sockets of running copies. Not a temporary one: macOS clears
    /// those of files nobody touched for three days.
    pub fn run_dir() -> PathBuf {
        bolttorrent_core::Config::default_dir().join("run")
    }

    /// A file locked for as long as this lives; the system lets go of it when the process ends.
    pub struct InstanceLock {
        file: File,
        path: PathBuf,
    }

    impl Drop for InstanceLock {
        fn drop(&mut self) {
            // While it is still locked: whoever takes the lock next looks whether the file is
            // still the one at this path (`claim_lock`).
            if same_file(&self.file, &self.path) {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    fn same_file(file: &File, path: &Path) -> bool {
        let (Ok(a), Ok(b)) = (file.metadata(), std::fs::metadata(path)) else {
            return false;
        };
        (a.dev(), a.ino()) == (b.dev(), b.ino())
    }

    pub fn instance_key(prefix: &str, key: &str) -> String {
        let mut h: u64 = 0xcbf29ce484222325;
        for b in key.bytes() {
            h = (h ^ b as u64).wrapping_mul(0x100000001b3);
        }
        format!("{prefix}-{h:016x}")
    }

    /// Takes the lock of this name. None: another process (or another part of this one) has it.
    pub fn claim_lock(name: &str) -> anyhow::Result<Option<InstanceLock>> {
        let dir = run_dir();
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{name}.lock"));
        loop {
            let file = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)?;
            // SAFETY: the File owns the live descriptor.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::WouldBlock {
                    return Ok(None);
                }
                return Err(e.into());
            }
            // The one before may have removed the file between our two steps.
            if same_file(&file, &path) {
                return Ok(Some(InstanceLock { file, path }));
            }
        }
    }

    /// False when another BoltTorrent already uses the same data folder.
    pub fn single_instance(key: &str) -> bool {
        match claim_lock(&instance_key("bolttorrent", key)) {
            Ok(Some(lock)) => {
                // Kept until the process ends: that is the lock.
                std::mem::forget(lock);
                true
            }
            _ => false,
        }
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn a_lock_is_held_by_one_and_leaves_nothing() {
            let name = super::instance_key("test", &format!("lock-{}", std::process::id()));
            let file = super::run_dir().join(format!("{name}.lock"));
            let held = super::claim_lock(&name).unwrap().expect("free");
            assert!(super::claim_lock(&name).unwrap().is_none());
            assert!(file.exists());
            drop(held);
            assert!(!file.exists());
            assert!(super::claim_lock(&name).unwrap().is_some(), "free again");
        }

        #[test]
        fn there_is_room_to_tell_of() {
            let free = super::free_space(&std::env::temp_dir().join("not/there")).unwrap();
            assert!(free > 1 << 20);
        }
    }
}

pub use imp::*;

#[cfg(all(test, windows))]
mod tests {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        Security::{
            ACL, ACL_REVISION, InitializeAcl, InitializeSecurityDescriptor, SECURITY_ATTRIBUTES,
            SECURITY_DESCRIPTOR, SetSecurityDescriptorDacl,
        },
        System::Threading::CreateMutexW,
    };

    /// A BoltTorrent that runs as administrator holds a lock this one may not even open.
    #[test]
    fn a_lock_that_may_not_be_opened_is_held_by_another() {
        let key = format!("denied-{}", std::process::id());
        let name = super::instance_key("bolttorrent", &key);
        let wide: Vec<u16> = format!("Local\\{name}\0").encode_utf16().collect();
        unsafe {
            let mut acl: ACL = std::mem::zeroed();
            let mut sd: SECURITY_DESCRIPTOR = std::mem::zeroed();
            let sd_ptr = (&raw mut sd).cast();
            // an access list with nobody on it
            assert_ne!(InitializeAcl(&mut acl, size_of::<ACL>() as u32, ACL_REVISION), 0);
            assert_ne!(InitializeSecurityDescriptor(sd_ptr, 1), 0);
            assert_ne!(SetSecurityDescriptorDacl(sd_ptr, 1, &acl, 0), 0);
            let attributes = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd_ptr,
                bInheritHandle: 0,
            };
            let held = CreateMutexW(&attributes, 0, wide.as_ptr());
            assert!(!held.is_null());
            assert!(!super::single_instance(&key));
            assert!(matches!(super::claim_lock(&name), Ok(None)));
            CloseHandle(held);
        }
        assert!(super::single_instance(&key), "free again");
    }
}
