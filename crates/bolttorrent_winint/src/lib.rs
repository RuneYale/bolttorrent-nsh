//! Windows integration in the user's own registry hive (HKCU, no admin): start with Windows,
//! `.torrent` and `magnet:` associations, and the notification sender's name. Every function
//! takes the root it works under: the real hive (`Root::user`), a throwaway key of it in tests, or
//! an in-memory registry (`reg::MemReg`) for the installer's tests and sandbox. The app calls them
//! only when the user presses the button; the installer calls the same functions, so a handler the
//! installer turns off is handed back exactly as the app's own «off» does.

pub mod quit;
pub mod reg;

use std::{path::Path, sync::Arc};

use reg::{Hkcu, Reg, Value};

/// The app's AppUserModelID: toasts, taskbar grouping, the jump list, the Start menu shortcut.
pub const APP_ID: &str = "dev.bolttorrent.app";

/// Where the keys go: HKCU\<base> of a registry. The real one is HKCU\Software.
#[derive(Clone)]
pub struct Root {
    base: String,
    reg: Arc<dyn Reg>,
}

impl std::fmt::Debug for Root {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Root").field("base", &self.base).finish()
    }
}

/// The name Windows shows.
pub const APP_NAME: &str = "BoltTorrent";

const PROG_TORRENT: &str = "BoltTorrent.torrent";
const PROG_MAGNET: &str = "BoltTorrent.magnet";
/// The name of the value under the Run key.
pub const RUN_VALUE: &str = "BoltTorrent";

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Assoc {
    pub torrent: bool,
    pub magnet: bool,
}

impl Root {
    /// HKCU\Software of this Windows user.
    pub fn user() -> Self {
        Self::with(Arc::new(Hkcu))
    }

    /// `Software` of another registry (an in-memory one in tests and the installer's sandbox).
    pub fn with(reg: Arc<dyn Reg>) -> Self {
        Self::under("Software", reg)
    }

    /// Another base key: tests use a throwaway key that they delete afterwards.
    pub fn under(base: &str, reg: Arc<dyn Reg>) -> Self {
        Self {
            base: base.to_owned(),
            reg,
        }
    }

    pub fn reg(&self) -> &dyn Reg {
        &*self.reg
    }

    /// A path under the base: `at("Microsoft\\Windows")` is `Software\Microsoft\Windows`.
    pub fn at(&self, path: &str) -> String {
        format!("{}\\{path}", self.base)
    }

    pub fn run_key(&self) -> String {
        self.at("Microsoft\\Windows\\CurrentVersion\\Run")
    }

    /// Where Windows notes what the user switched off in Task Manager › Startup apps.
    pub fn startup_approved_key(&self) -> String {
        self.at("Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run")
    }

    pub fn classes(&self, path: &str) -> String {
        self.at(&format!("Classes\\{path}"))
    }

    fn capabilities(&self) -> String {
        self.at("BoltTorrent\\Capabilities")
    }

    /// The other program's values that registering replaced, put back when unregistering.
    fn prev_assoc(&self) -> String {
        self.at("BoltTorrent\\PrevAssoc")
    }

    /// Every key `set_associations` may write or delete, for a snapshot to put back.
    pub fn association_keys(&self) -> Vec<String> {
        vec![
            self.classes(".torrent"),
            self.classes(PROG_TORRENT),
            self.classes("magnet"),
            self.classes(PROG_MAGNET),
            self.at("BoltTorrent"),
            self.at("RegisteredApplications"),
        ]
    }
}

/// The values of HKCU\Software\Classes\magnet that registering replaces: (key under the
/// class, value name, name kept under PrevAssoc).
const MAGNET_VALUES: [(&str, &str, &str); 4] = [
    ("", "", "magnet"),
    ("", "URL Protocol", "magnet.URL Protocol"),
    ("\\DefaultIcon", "", "magnet.DefaultIcon"),
    ("\\shell\\open\\command", "", "magnet.command"),
];
const PREV_TORRENT: &str = ".torrent";

fn quoted(exe: &Path) -> String {
    format!("\"{}\"", exe.display())
}

fn open_command(exe: &Path) -> String {
    format!("{} \"%1\"", quoted(exe))
}

fn points_to(command: Option<String>, exe: &Path) -> bool {
    let exe = exe.display().to_string().to_lowercase();
    command.is_some_and(|c| c.to_lowercase().contains(&exe))
}

/// Whether the command starts a BoltTorrent, this copy or another one (the portable one beside the
/// installed one).
fn starts_bolttorrent(command: &str, exe: &Path) -> bool {
    if points_to(Some(command.to_owned()), exe) {
        return true;
    }
    let command = command.trim_start().to_lowercase();
    let program = match command.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or(rest),
        None => command.split_inclusive(".exe").next().unwrap_or(&command),
    };
    let name = program.rsplit(['\\', '/']).next().unwrap_or(program);
    matches!(name, "bolttorrent.exe" | "bolttorrent-classic.exe")
}

// ---- start with Windows ----------------------------------------------------------------------

/// Whether BoltTorrent starts with Windows (any BoltTorrent entry counts, even one for an old path).
/// An entry the user switched off in Task Manager does not.
pub fn autostart(root: &Root) -> bool {
    root.reg.get(&root.run_key(), RUN_VALUE).is_some() && !autostart_refused(root)
}

/// Switched off in Task Manager or in Settings › Apps › Startup: Windows keeps the Run entry and
/// notes the refusal here, with an odd first byte (2 or 6: on, 3 or 7: off).
fn autostart_refused(root: &Root) -> bool {
    matches!(
        root.reg.get_value(&root.startup_approved_key(), RUN_VALUE),
        Some(Value::Raw { data, .. }) if data.first().is_some_and(|b| b % 2 == 1)
    )
}

/// The command under the Run key, if there is one.
pub fn autostart_command(root: &Root) -> Option<String> {
    root.reg.get(&root.run_key(), RUN_VALUE)
}

/// The Run entry's command for `exe`.
pub fn autostart_value(exe: &Path) -> String {
    format!("{} --minimized", quoted(exe))
}

/// Adds `"<exe>" --minimized` to the Run key, or removes it. A refusal noted by Windows goes either
/// way: with it, a new entry would not start.
pub fn set_autostart(root: &Root, on: bool, exe: &Path) -> std::io::Result<()> {
    root.reg
        .delete_value(&root.startup_approved_key(), RUN_VALUE)?;
    if on {
        root.reg
            .set(&root.run_key(), RUN_VALUE, &autostart_value(exe))
    } else {
        root.reg.delete_value(&root.run_key(), RUN_VALUE)
    }
}

// ---- associations --------------------------------------------------------------------------

/// The ProgId the user picked in Windows, which wins over everything else.
fn user_choice(root: &Root, torrent: bool) -> Option<String> {
    let key = if torrent {
        root.at("Microsoft\\Windows\\CurrentVersion\\Explorer\\FileExts\\.torrent\\UserChoice")
    } else {
        root.at("Microsoft\\Windows\\Shell\\Associations\\UrlAssociations\\magnet\\UserChoice")
    };
    root.reg.get(&key, "ProgId")
}

fn command_of(root: &Root, class: &str) -> Option<String> {
    root.reg
        .get_text(&root.classes(&format!("{class}\\shell\\open\\command")), "")
}

/// Whether `.torrent` files and `magnet:` links open in this BoltTorrent now.
pub fn associations(root: &Root, exe: &Path) -> Assoc {
    let ours = |class: &str| points_to(command_of(root, class), exe);
    let exe_name = exe
        .file_name()
        .map(|n| format!("applications\\{}", n.to_string_lossy().to_lowercase()));
    let torrent = match user_choice(root, true) {
        Some(p) if p.eq_ignore_ascii_case(PROG_TORRENT) => ours(PROG_TORRENT),
        Some(p) => exe_name.is_some_and(|n| p.to_lowercase() == n),
        None => {
            root.reg
                .get(&root.classes(".torrent"), "")
                .is_some_and(|p| p.eq_ignore_ascii_case(PROG_TORRENT))
                && ours(PROG_TORRENT)
        }
    };
    let magnet = match user_choice(root, false) {
        Some(p) if p.eq_ignore_ascii_case(PROG_MAGNET) => ours(PROG_MAGNET),
        Some(p) if p.eq_ignore_ascii_case("magnet") => ours("magnet"),
        Some(_) => false,
        None => ours("magnet"),
    };
    Assoc { torrent, magnet }
}

/// Whether BoltTorrent's own handler classes name `exe` (registered, even when Windows keeps another
/// program as the user's choice). The installer keeps such a registration on update and repair.
pub fn registered(root: &Root, exe: &Path) -> Assoc {
    Assoc {
        torrent: points_to(command_of(root, PROG_TORRENT), exe),
        magnet: points_to(command_of(root, PROG_MAGNET), exe),
    }
}

fn write_class(
    root: &Root,
    class: &str,
    title: &str,
    exe: &Path,
    url: bool,
) -> std::io::Result<()> {
    let reg = root.reg();
    reg.set(&root.classes(class), "", title)?;
    if url {
        reg.set(&root.classes(class), "URL Protocol", "")?;
    }
    reg.set(
        &root.classes(&format!("{class}\\DefaultIcon")),
        "",
        &format!("{},0", quoted(exe)),
    )?;
    reg.set(
        &root.classes(&format!("{class}\\shell\\open\\command")),
        "",
        &open_command(exe),
    )
}

/// Remembers another program's `.torrent` handler before BoltTorrent takes its place. When BoltTorrent
/// is already the handler the memory stays; with no handler there is nothing to give back.
fn remember_torrent(root: &Root) -> std::io::Result<()> {
    let (reg, prev) = (root.reg(), root.prev_assoc());
    let key = root.classes(".torrent");
    match (reg.get_text(&key, ""), reg.get_value(&key, "")) {
        (Some(p), _) if p == PROG_TORRENT => Ok(()),
        (Some(p), Some(v)) if !p.is_empty() => reg.set_value(&prev, PREV_TORRENT, &v),
        _ => reg.delete_value(&prev, PREV_TORRENT),
    }
}

/// Gives `.torrent` back to the program it had before, if BoltTorrent still has it; otherwise the
/// current handler stays. The memory goes either way.
fn restore_torrent(root: &Root) -> std::io::Result<()> {
    let (reg, prev) = (root.reg(), root.prev_assoc());
    let key = root.classes(".torrent");
    if reg.get(&key, "").is_some_and(|p| p == PROG_TORRENT) {
        match reg.get_value(&prev, PREV_TORRENT) {
            Some(v) => reg.set_value(&key, "", &v)?,
            None => reg.delete_value(&key, "")?,
        }
    }
    reg.delete_value(&prev, PREV_TORRENT)
}

/// Remembers another program's `magnet:` handler (its name, URL Protocol, icon and command)
/// before BoltTorrent writes its own over it. When another copy of BoltTorrent has the links now,
/// what that one remembered stays.
fn remember_magnet(root: &Root, exe: &Path) -> std::io::Result<()> {
    let (reg, prev) = (root.reg(), root.prev_assoc());
    let command = command_of(root, "magnet");
    if command.as_deref().is_some_and(|c| starts_bolttorrent(c, exe)) {
        return Ok(());
    }
    for (sub, name, kept) in MAGNET_VALUES {
        match command
            .as_ref()
            .and_then(|_| reg.get_value(&root.classes(&format!("magnet{sub}")), name))
        {
            Some(v) => reg.set_value(&prev, kept, &v)?,
            None => reg.delete_value(&prev, kept)?,
        }
    }
    Ok(())
}

/// Puts the other program's `magnet:` handler back, or removes BoltTorrent's when there was none.
/// A handler that is not BoltTorrent's now is left alone. The memory goes either way, unless
/// another copy of BoltTorrent has the links: it will need it.
fn restore_magnet(root: &Root, exe: &Path) -> std::io::Result<()> {
    let (reg, prev) = (root.reg(), root.prev_assoc());
    let command = command_of(root, "magnet");
    if points_to(command.clone(), exe) {
        if reg.get_value(&prev, "magnet.command").is_some() {
            for (sub, name, kept) in MAGNET_VALUES {
                let key = root.classes(&format!("magnet{sub}"));
                match reg.get_value(&prev, kept) {
                    Some(v) => reg.set_value(&key, name, &v)?,
                    None => reg.delete_value(&key, name)?,
                }
            }
            reg.delete_if_empty(&root.classes("magnet\\DefaultIcon"))?;
        } else {
            reg.delete_tree(&root.classes("magnet"))?;
        }
    } else if command.is_some_and(|c| starts_bolttorrent(&c, exe)) {
        return Ok(());
    }
    for (_, _, kept) in MAGNET_VALUES {
        reg.delete_value(&prev, kept)?;
    }
    Ok(())
}

/// Registers or removes BoltTorrent for `.torrent` and `magnet:`; what belongs to other programs
/// stays. The handlers BoltTorrent replaces are kept under HKCU\Software\BoltTorrent\PrevAssoc and
/// put back when BoltTorrent is removed. When Windows keeps another program as the user's choice,
/// BoltTorrent is listed in "Open with" and in Default apps, where the user can pick it.
pub fn set_associations(root: &Root, exe: &Path, want: Assoc) -> std::io::Result<()> {
    let reg = root.reg();
    let caps = root.capabilities();
    if want.torrent {
        remember_torrent(root)?;
        write_class(root, PROG_TORRENT, "Torrent file", exe, false)?;
        reg.set(&root.classes(".torrent"), "", PROG_TORRENT)?;
        reg.set(
            &root.classes(".torrent"),
            "Content Type",
            "application/x-bittorrent",
        )?;
        reg.set(&root.classes(".torrent\\OpenWithProgids"), PROG_TORRENT, "")?;
        reg.set(
            &format!("{caps}\\FileAssociations"),
            ".torrent",
            PROG_TORRENT,
        )?;
    } else {
        restore_torrent(root)?;
        reg.delete_value(&root.classes(".torrent\\OpenWithProgids"), PROG_TORRENT)?;
        reg.delete_if_empty(&root.classes(".torrent\\OpenWithProgids"))?;
        reg.delete_tree(&root.classes(PROG_TORRENT))?;
        reg.delete_value(&format!("{caps}\\FileAssociations"), ".torrent")?;
    }
    if want.magnet {
        remember_magnet(root, exe)?;
        write_class(root, "magnet", "URL:Magnet link", exe, true)?;
        write_class(root, PROG_MAGNET, "URL:Magnet link", exe, true)?;
        reg.set(&format!("{caps}\\URLAssociations"), "magnet", PROG_MAGNET)?;
    } else {
        restore_magnet(root, exe)?;
        reg.delete_tree(&root.classes(PROG_MAGNET))?;
        reg.delete_value(&format!("{caps}\\URLAssociations"), "magnet")?;
    }
    let registered = root.at("RegisteredApplications");
    if want.torrent || want.magnet {
        reg.set(&caps, "ApplicationName", APP_NAME)?;
        reg.set(
            &caps,
            "ApplicationDescription",
            "Torrent client: seeds through your VPN, downloads on the regular network",
        )?;
        reg.set(&registered, "BoltTorrent", &caps)?;
    } else {
        reg.delete_tree(&caps)?;
        reg.delete_if_empty(&root.prev_assoc())?;
        reg.delete_if_empty(&root.at("BoltTorrent"))?;
        reg.delete_value(&registered, "BoltTorrent")?;
    }
    Ok(())
}

/// Tells Explorer to read the associations again (icons, "Open with").
pub fn refresh_shell() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};
        SHChangeNotify(
            SHCNE_ASSOCCHANGED as i32,
            SHCNF_IDLIST,
            std::ptr::null(),
            std::ptr::null(),
        );
    }
}

// ---- notifications -------------------------------------------------------------------------

/// Windows shows notifications of an app that is not installed only when its id has a name in
/// the registry; without it they are dropped silently.
pub fn set_notifications(
    root: &Root,
    on: bool,
    app_id: &str,
    icon: Option<&Path>,
) -> std::io::Result<()> {
    let key = root.classes(&format!("AppUserModelId\\{app_id}"));
    if on {
        root.reg.set(&key, "DisplayName", APP_NAME)?;
        if let Some(icon) = icon {
            root.reg.set(&key, "IconUri", &icon.display().to_string())?;
        }
        Ok(())
    } else {
        root.reg.delete_tree(&key)
    }
}

pub fn notifications(root: &Root, app_id: &str) -> bool {
    root.reg
        .exists(&root.classes(&format!("AppUserModelId\\{app_id}")))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::reg::MemReg;

    /// A fresh `Software\BoltTorrentTest\<n>` path of the real hive for one test.
    #[cfg(windows)]
    pub fn scratch_base() -> String {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        format!(
            "Software\\BoltTorrentTest\\{}-{}-{nanos}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        )
    }

    /// HKCU\Software\BoltTorrentTest\<random>, deleted when the test ends, even on failure.
    #[cfg(windows)]
    struct Scratch(Root, String);

    #[cfg(windows)]
    impl Scratch {
        fn new() -> Self {
            let base = scratch_base();
            Self(Root::under(&base, Arc::new(Hkcu)), base)
        }
    }

    #[cfg(windows)]
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = Hkcu.delete_tree(&self.1);
            let _ = Hkcu.delete_if_empty("Software\\BoltTorrentTest");
        }
    }

    /// Each scenario runs on the real hive (a throwaway key) and on the in-memory one, which
    /// must behave the same for the installer's tests to mean anything.
    fn on_both(scenario: fn(&Root)) {
        scenario(&Root::with(Arc::new(MemReg::new())));
        #[cfg(windows)]
        {
            let s = Scratch::new();
            scenario(&s.0);
        }
    }

    #[test]
    fn start_with_windows() {
        on_both(|r| {
            let exe = Path::new("C:\\Apps\\BoltTorrent\\bolttorrent.exe");
            assert!(!autostart(r));
            set_autostart(r, true, exe).unwrap();
            assert!(autostart(r));
            assert_eq!(
                r.reg().get(&r.run_key(), RUN_VALUE).unwrap(),
                "\"C:\\Apps\\BoltTorrent\\bolttorrent.exe\" --minimized"
            );
            set_autostart(r, false, exe).unwrap();
            assert!(!autostart(r));
            set_autostart(r, false, exe).unwrap();
        });
    }

    /// Task Manager leaves the Run entry and writes its own note beside it.
    #[test]
    fn a_start_refused_in_task_manager_is_off_until_it_is_turned_on_here() {
        on_both(|r| {
            let exe = Path::new("C:\\Apps\\BoltTorrent\\bolttorrent.exe");
            let note = |first: u8| {
                let mut data = vec![0u8; 12];
                data[0] = first;
                let v = Value::Raw { kind: 3, data };
                r.reg()
                    .set_value(&r.startup_approved_key(), RUN_VALUE, &v)
                    .unwrap();
            };
            set_autostart(r, true, exe).unwrap();
            note(2);
            assert!(autostart(r));
            note(3);
            assert!(!autostart(r), "Windows does not start it");
            set_autostart(r, true, exe).unwrap();
            assert!(autostart(r), "turned on again here");
            note(3);
            set_autostart(r, false, exe).unwrap();
            assert_eq!(r.reg().get_value(&r.startup_approved_key(), RUN_VALUE), None);
        });
    }

    const BOTH: Assoc = Assoc {
        torrent: true,
        magnet: true,
    };

    #[test]
    fn a_second_copy_of_bolttorrent_keeps_what_the_first_one_replaced() {
        on_both(|r| {
            let portable = Path::new("D:\\Tools\\bolttorrent.exe");
            let installed = Path::new("C:\\Apps\\BoltTorrent\\bolttorrent.exe");
            let qbt = "\"C:\\qbt\\qbittorrent.exe\" \"%1\"";
            let command = r.classes("magnet\\shell\\open\\command");
            r.reg().set(&command, "", qbt).unwrap();
            set_associations(r, portable, BOTH).unwrap();
            set_associations(r, installed, BOTH).unwrap();
            assert_eq!(associations(r, installed), BOTH);
            set_associations(r, installed, Assoc::default()).unwrap();
            assert_eq!(command_of(r, "magnet").as_deref(), Some(qbt));

            // the links go to the portable one: removing the installed one leaves them there, and
            // the portable one still knows whom it replaced
            set_associations(r, installed, BOTH).unwrap();
            set_associations(r, portable, BOTH).unwrap();
            set_associations(r, installed, Assoc::default()).unwrap();
            assert!(points_to(command_of(r, "magnet"), portable));
            set_associations(r, portable, Assoc::default()).unwrap();
            assert_eq!(command_of(r, "magnet").as_deref(), Some(qbt));
            assert!(!r.reg().exists(&r.at("BoltTorrent")), "nothing is left");
        });
    }

    #[test]
    fn a_handler_with_a_variable_in_its_path_comes_back_as_it_was() {
        on_both(|r| {
            let exe = Path::new("C:\\Apps\\BoltTorrent\\bolttorrent.exe");
            let text = "\"%ProgramFiles%\\qBittorrent\\qbittorrent.exe\" \"%1\"\0";
            let theirs = Value::Raw {
                kind: reg::REG_EXPAND_SZ,
                data: text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
            };
            let command = r.classes("magnet\\shell\\open\\command");
            r.reg().set_value(&command, "", &theirs).unwrap();
            set_associations(r, exe, BOTH).unwrap();
            assert_eq!(associations(r, exe), BOTH);
            set_associations(r, exe, Assoc::default()).unwrap();
            assert_eq!(r.reg().get_value(&command, ""), Some(theirs));
        });
    }

    #[test]
    fn which_commands_start_a_bolttorrent() {
        let exe = Path::new("C:\\Apps\\BT\\bolttorrent.exe");
        for (command, ours) in [
            ("\"C:\\Apps\\BT\\bolttorrent.exe\" \"%1\"", true),
            ("\"D:\\x y\\BoltTorrent.exe\" \"%1\"", true),
            ("D:\\x\\bolttorrent.exe %1", true),
            ("\"C:\\bolttorrent.exe\\qbittorrent.exe\" \"%1\"", false),
            ("\"C:\\Program Files\\qBittorrent\\qbittorrent.exe\" \"%1\"", false),
            ("", false),
        ] {
            assert_eq!(starts_bolttorrent(command, exe), ours, "{command}");
        }
    }

    #[test]
    fn associations_on_off_and_other_programs() {
        on_both(|r| {
            let reg = r.reg();
            let exe = Path::new("C:\\Apps\\BoltTorrent\\bolttorrent.exe");
            assert_eq!(associations(r, exe), Assoc::default());

            let both = Assoc {
                torrent: true,
                magnet: true,
            };
            set_associations(r, exe, both).unwrap();
            assert_eq!(associations(r, exe), both);
            assert_eq!(registered(r, exe), both);
            assert_eq!(
                command_of(r, "magnet").unwrap(),
                "\"C:\\Apps\\BoltTorrent\\bolttorrent.exe\" \"%1\""
            );
            assert_eq!(
                reg.get(&r.classes("magnet"), "URL Protocol").as_deref(),
                Some("")
            );
            assert_eq!(
                reg.get(&r.at("RegisteredApplications"), "BoltTorrent").unwrap(),
                r.capabilities()
            );
            // another copy of BoltTorrent elsewhere is not "this" BoltTorrent
            assert_eq!(
                associations(r, Path::new("D:\\Other\\bolttorrent.exe")),
                Assoc::default()
            );

            // a choice the user made in Windows wins
            let choice = r
                .at("Microsoft\\Windows\\Shell\\Associations\\UrlAssociations\\magnet\\UserChoice");
            reg.set(&choice, "ProgId", "qBittorrent.magnet").unwrap();
            assert!(!associations(r, exe).magnet);
            reg.set(&choice, "ProgId", PROG_MAGNET).unwrap();
            assert!(associations(r, exe).magnet);

            // a .torrent key shared with another program keeps that program's parts
            reg.set(
                &r.classes(".torrent\\OpenWithProgids"),
                "qBittorrent.File.Torrent",
                "",
            )
            .unwrap();
            let magnet_only = Assoc {
                torrent: false,
                magnet: true,
            };
            set_associations(r, exe, magnet_only).unwrap();
            assert_eq!(associations(r, exe), magnet_only);
            assert!(
                reg.get(
                    &r.classes(".torrent\\OpenWithProgids"),
                    "qBittorrent.File.Torrent"
                )
                .is_some()
            );
            assert!(reg.get(&r.classes(".torrent"), "").is_none());
            assert!(!reg.exists(&r.classes(PROG_TORRENT)));

            set_associations(r, exe, Assoc::default()).unwrap();
            assert!(!reg.exists(&r.classes("magnet")));
            assert!(!reg.exists(&r.capabilities()));
            assert!(reg.get(&r.at("RegisteredApplications"), "BoltTorrent").is_none());
        });
    }

    #[test]
    fn a_magnet_handler_of_another_program_is_left_alone() {
        on_both(|r| {
            let exe = Path::new("C:\\Apps\\BoltTorrent\\bolttorrent.exe");
            r.reg()
                .set(
                    &r.classes("magnet\\shell\\open\\command"),
                    "",
                    "\"C:\\qbt\\qbittorrent.exe\" \"%1\"",
                )
                .unwrap();
            set_associations(r, exe, Assoc::default()).unwrap();
            assert!(command_of(r, "magnet").unwrap().contains("qbittorrent"));
        });
    }

    #[test]
    fn handlers_replaced_by_bolttorrent_are_given_back() {
        on_both(|r| {
            let reg = r.reg();
            let exe = Path::new("C:\\Apps\\BoltTorrent\\bolttorrent.exe");
            let qbt_cmd = "\"C:\\qbt\\qbittorrent.exe\" \"%1\"";
            reg.set(&r.classes(".torrent"), "", "qBittorrent.File.Torrent")
                .unwrap();
            reg.set(&r.classes("magnet"), "", "URL:Magnet link").unwrap();
            reg.set(&r.classes("magnet"), "URL Protocol", "").unwrap();
            reg.set(&r.classes("magnet\\shell\\open\\command"), "", qbt_cmd)
                .unwrap();
            let both = Assoc {
                torrent: true,
                magnet: true,
            };
            set_associations(r, exe, both).unwrap();
            // registering twice keeps the other program's values, not BoltTorrent's own
            set_associations(r, exe, both).unwrap();
            assert_eq!(associations(r, exe), both);
            let prev = r.prev_assoc();
            assert_eq!(
                reg.get(&prev, PREV_TORRENT).as_deref(),
                Some("qBittorrent.File.Torrent")
            );
            assert_eq!(reg.get(&prev, "magnet.command").as_deref(), Some(qbt_cmd));
            assert!(reg.get(&prev, "magnet.DefaultIcon").is_none());

            set_associations(r, exe, Assoc::default()).unwrap();
            assert_eq!(
                reg.get(&r.classes(".torrent"), "").as_deref(),
                Some("qBittorrent.File.Torrent")
            );
            assert_eq!(command_of(r, "magnet").as_deref(), Some(qbt_cmd));
            assert_eq!(
                reg.get(&r.classes("magnet"), "URL Protocol").as_deref(),
                Some("")
            );
            assert!(
                !reg.exists(&r.classes("magnet\\DefaultIcon")),
                "BoltTorrent's icon went with it"
            );
            assert!(!reg.exists(&prev), "nothing is remembered any more");
            assert!(!reg.exists(&r.at("BoltTorrent")));

            // another program took .torrent after BoltTorrent: unregistering leaves it alone
            set_associations(r, exe, both).unwrap();
            reg.set(&r.classes(".torrent"), "", "Other.Torrent").unwrap();
            set_associations(
                r,
                exe,
                Assoc {
                    torrent: false,
                    magnet: true,
                },
            )
            .unwrap();
            assert_eq!(
                reg.get(&r.classes(".torrent"), "").as_deref(),
                Some("Other.Torrent")
            );
            assert!(reg.get(&prev, PREV_TORRENT).is_none());
            set_associations(r, exe, Assoc::default()).unwrap();
        });
    }

    #[test]
    fn notification_sender() {
        on_both(|r| {
            assert!(!notifications(r, "dev.bolttorrent.test"));
            set_notifications(
                r,
                true,
                "dev.bolttorrent.test",
                Some(Path::new("C:\\x\\icon.png")),
            )
            .unwrap();
            assert!(notifications(r, "dev.bolttorrent.test"));
            set_notifications(r, false, "dev.bolttorrent.test", None).unwrap();
            assert!(!notifications(r, "dev.bolttorrent.test"));
        });
    }
}
