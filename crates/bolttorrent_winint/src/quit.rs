//! Asking one running BoltTorrent to quit, by its process. `bolttorrent.exe --do quit` reaches the one
//! that has the default data folder open; a copy started with a config of its own, or one that has
//! put its launch pipe away, is not found that way. So each BoltTorrent waits on a named event that
//! carries its process id, and the installer sets it.

/// The event's name in the user's session.
#[cfg(windows)]
fn name(pid: u32) -> Vec<u16> {
    format!("Local\\BoltTorrent-quit-{pid}")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

/// Calls `quit` once when somebody asks this process to quit. False when Windows gave no event:
/// then only `--do quit` reaches it.
#[cfg(windows)]
pub fn listen(quit: impl FnOnce() + Send + 'static) -> bool {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, WAIT_OBJECT_0},
        System::Threading::{CreateEventW, INFINITE, WaitForSingleObject},
    };
    let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, name(std::process::id()).as_ptr()) };
    if event.is_null() {
        return false;
    }
    // a handle is only a number to this process: the thread owns it from here on
    let event = event as usize;
    std::thread::Builder::new()
        .name("bolttorrent-quit".into())
        .spawn(move || {
            let event = event as windows_sys::Win32::Foundation::HANDLE;
            let asked = unsafe { WaitForSingleObject(event, INFINITE) } == WAIT_OBJECT_0;
            if asked {
                quit();
            }
            unsafe { CloseHandle(event) };
        })
        .is_ok()
}

/// Asks the BoltTorrent with this process id to quit. False when it does not listen (an older
/// version, the classic window) or may not be asked (it runs as administrator).
#[cfg(windows)]
pub fn ask(pid: u32) -> bool {
    use windows_sys::Win32::{
        Foundation::CloseHandle,
        System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent},
    };
    unsafe {
        let event = OpenEventW(EVENT_MODIFY_STATE, 0, name(pid).as_ptr());
        if event.is_null() {
            return false;
        }
        let set = SetEvent(event) != 0;
        CloseHandle(event);
        set
    }
}

#[cfg(not(windows))]
pub fn listen(_quit: impl FnOnce() + Send + 'static) -> bool {
    false
}

#[cfg(not(windows))]
pub fn ask(_pid: u32) -> bool {
    false
}

#[cfg(all(test, windows))]
mod tests {
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn the_process_that_listens_is_asked() {
        let own = std::process::id();
        assert!(!super::ask(own), "nobody listens yet");
        let (tx, rx) = mpsc::channel();
        assert!(super::listen(move || tx.send(()).unwrap()));
        assert!(rx.recv_timeout(Duration::from_millis(50)).is_err(), "not before it is asked");
        assert!(super::ask(own));
        rx.recv_timeout(Duration::from_secs(10)).expect("it was asked");
    }
}
