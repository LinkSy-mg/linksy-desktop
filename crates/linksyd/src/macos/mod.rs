//! What the service needs of macOS. Some files here stand in for a Linux module of the same name
//! (`main.rs` picks them) or for a library that only speaks to Linux desktops (`ksni`,
//! `notify_rust` as `toast`), so the rest of the service is the same code on both.

pub mod finder;
pub mod ksni;
pub mod pasteboard;
pub mod toast;

use std::ffi::{c_int, c_void};
use std::os::fd::{FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use dispatch2::DispatchQueue;
use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSEvent, NSEventModifierFlags, NSEventType, NSModalResponseOK, NSOpenPanel};
use objc2_core_graphics::{CGEvent, CGEventTapLocation, CGPreflightPostEventAccess, CGRequestPostEventAccess, CGSessionCopyCurrentDictionary};
use objc2_foundation::{NSPoint, NSString};

/// AppKit's event loop, which the menu bar icon, the notifications' buttons and the file dialog
/// need on the main thread: it stays here, and `main` runs again on a thread of its own, for
/// which this is None. None too outside a graphical session (over SSH), which has no AppKit.
pub fn main_thread(main: fn() -> ExitCode) -> Option<ExitCode> {
    let here = MainThreadMarker::new().filter(|_| graphical())?;
    let app = NSApplication::sharedApplication(here);
    // In the menu bar, never in the Dock
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    std::thread::spawn(move || {
        // The event loop has no end of its own. ExitCode hides its number: success or not
        std::process::exit(i32::from(main() != ExitCode::SUCCESS))
    });
    app.run();
    Some(ExitCode::SUCCESS)
}

/// Whether this process is in a graphical session, where AppKit works.
fn graphical() -> bool {
    CGSessionCopyCurrentDictionary().is_some()
}

/// Whether what this process says goes nowhere (/dev/null), as launchd and the app start it.
pub fn output_is_lost() -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata("/dev/fd/1").is_ok_and(|m| m.file_type().is_char_device()) && !std::io::IsTerminal::is_terminal(&std::io::stdout())
}

/// Ask this service to stop, as Quit does, when the copy of it that watches it is gone.
pub fn end_with_parent() {
    std::thread::spawn(|| {
        // SAFETY: a queue of its own, one event in and one out, both alive for the call
        unsafe {
            let parent = libc::getppid();
            // launchd's, when it was gone already
            if parent != 1 {
                let queue = libc::kqueue();
                let exit = libc::kevent { ident: parent as usize, filter: libc::EVFILT_PROC, flags: libc::EV_ADD | libc::EV_ONESHOT, fflags: libc::NOTE_EXIT, data: 0, udata: std::ptr::null_mut() };
                let mut heard = exit;
                while libc::kevent(queue, &exit, 1, &mut heard, 1, std::ptr::null()) < 0 {
                    if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                        return;
                    }
                }
            }
            libc::kill(libc::getpid(), libc::SIGTERM);
        }
    });
}

/// Run `work` on the main thread, later.
fn on_main(work: impl FnOnce(MainThreadMarker) + Send + 'static) {
    DispatchQueue::main().exec_async(move || {
        if let Some(main) = MainThreadMarker::new() {
            work(main);
        }
    });
}

/// Files chosen in macOS's own dialog. None when cancelled.
pub async fn pick_files(title: &str) -> Option<Vec<PathBuf>> {
    if !graphical() {
        return None;
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    let title = title.to_string();
    on_main(move |main| {
        let panel = NSOpenPanel::openPanel(main);
        panel.setMessage(Some(&NSString::from_str(&title)));
        panel.setCanChooseFiles(true);
        panel.setCanChooseDirectories(true);
        panel.setAllowsMultipleSelection(true);
        // A menu bar program isn't in front by itself: its dialog would open behind
        #[allow(deprecated)]
        NSApplication::sharedApplication(main).activateIgnoringOtherApps(true);
        let chosen = (panel.runModal() == NSModalResponseOK).then(|| panel.URLs().iter().filter_map(|u| u.path()).map(|p| PathBuf::from(p.to_string())).collect());
        let _ = tx.send(chosen);
    });
    rx.await.ok().flatten()
}

/// Open Linksy's window, or raise the one that is open: macOS does either for an app. False when
/// this service isn't in one.
pub fn open_app(socket: &Path) -> bool {
    let Some(app) = linksy_host::beside("linksy-app").and_then(|p| p.ancestors().find(|d| d.extension().is_some_and(|e| e == "app")).map(Path::to_path_buf)) else { return false };
    let mut cmd = tokio::process::Command::new("open");
    // Pointed at another service, a window of its own
    if socket != linksy_ipc::socket_path() {
        cmd.arg("-n").arg("--env").arg(format!("LINKSY_SOCKET={}", socket.display()));
    }
    cmd.arg(app).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn().is_ok()
}

/// Press and let go a key of the keyboard's media row (`NX_KEYTYPE_*`). False when macOS
/// doesn't allow it yet: it then asks the person, once.
pub fn press_media_key(key: isize) -> bool {
    if !CGPreflightPostEventAccess() {
        CGRequestPostEventAccess();
        return false;
    }
    // Down, then up: what IOKit's own driver sends (NX_SUBTYPE_AUX_CONTROL_BUTTONS)
    for state in [0xa, 0xb] {
        let event = NSEvent::otherEventWithType_location_modifierFlags_timestamp_windowNumber_context_subtype_data1_data2(
            NSEventType::SystemDefined,
            NSPoint::new(0.0, 0.0),
            NSEventModifierFlags(state << 8),
            0.0,
            0,
            None,
            8,
            (key << 16) | ((state as isize) << 8),
            -1,
        );
        let Some(event) = event.and_then(|e| e.CGEvent()) else { return false };
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
    }
    true
}

/// The Mac's name in System Settings ("Sam's MacBook Air").
pub fn computer_name() -> Option<String> {
    Some(tool("/usr/sbin/scutil", &["--get", "ComputerName"]).trim().to_string()).filter(|n| !n.is_empty())
}

/// The default route, as /proc/net/route says it on Linux, for the Connection Doctor.
pub fn route_table() -> String {
    as_proc_route(&tool("/sbin/route", &["-n", "get", "default"]))
}

/// `route -n get default` says `  interface: en0` among the rest.
fn as_proc_route(text: &str) -> String {
    let interface = text.lines().find_map(|l| l.trim().strip_prefix("interface: "));
    interface.map(|i| format!("Iface Destination Gateway Flags RefCnt Use Metric Mask\n{i} 00000000 0 0003 0 0 0 00000000\n")).unwrap_or_default()
}

/// The neighbours this Mac knows, as /proc/net/arp says them on Linux.
pub fn arp_table() -> String {
    as_proc_arp(&tool("/usr/sbin/arp", &["-an"]))
}

/// `arp -an`: `? (192.168.1.40) at aa:bb:cc:dd:ee:ff on en0 …`, `(incomplete)` when nothing answered.
fn as_proc_arp(text: &str) -> String {
    let entries = text.lines().filter_map(|l| {
        let (ip, rest) = l.split_once('(')?.1.split_once(") at ")?;
        Some(format!("{ip} 0x1 {}\n", if rest.starts_with("(incomplete)") { "0x0" } else { "0x2" }))
    });
    std::iter::once("IP HW Flags\n".to_string()).chain(entries).collect()
}

fn tool(program: &str, args: &[&str]) -> String {
    let out = std::process::Command::new(program).args(args).env("LC_ALL", "C").stdin(std::process::Stdio::null()).output();
    out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default()
}

/// A socket that hears of addresses added or removed: the routing one, as netlink's on Linux.
pub fn network_changes() -> std::io::Result<OwnedFd> {
    // SAFETY: a new socket, owned from here on; then flags of a descriptor that is open
    unsafe {
        let fd = libc::socket(libc::PF_ROUTE, libc::SOCK_RAW, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK);
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

/// End a terminal's shell and everything in its session, as `terminal.rs` does through /proc:
/// hung up first, killed two seconds later if still there.
pub fn hang_up(session: i32) {
    fn signal_all(session: i32, signal: i32) {
        // SAFETY: with no buffer it says how many processes there are; then `pids` has that room
        // and some more, for those started meanwhile. The rest only reads and signals
        unsafe {
            let count = libc::proc_listallpids(std::ptr::null_mut(), 0).max(0) as usize;
            let mut pids = vec![0i32; count + 64];
            let filled = libc::proc_listallpids(pids.as_mut_ptr().cast(), size_of_val(&pids[..]) as c_int);
            for pid in pids.into_iter().take(filled.max(0) as usize).filter(|pid| libc::getsid(*pid) == session) {
                libc::kill(pid, signal);
            }
        }
    }
    signal_all(session, libc::SIGHUP);
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(2));
        signal_all(session, libc::SIGKILL);
    });
}

/// Lock the screen now, as Control-Command-Q does. The call is login.framework's, which
/// Apple doesn't document: looked up, so a macOS without it only makes this fail.
pub fn lock_screen() -> bool {
    const LOGIN: &std::ffi::CStr = c"/System/Library/PrivateFrameworks/login.framework/Versions/Current/login";
    // SAFETY: loads a system library, never unloaded; the function takes nothing and
    // returns an int, 0 when it locked
    unsafe {
        let library = libc::dlopen(LOGIN.as_ptr(), libc::RTLD_LAZY);
        if library.is_null() {
            return false;
        }
        let lock = libc::dlsym(library, c"SACLockScreenImmediate".as_ptr());
        if lock.is_null() {
            return false;
        }
        std::mem::transmute::<*mut c_void, extern "C" fn() -> c_int>(lock)() == 0
    }
}

/// The account's picture, as macOS keeps it in the user's directory record (JPEG).
pub fn account_picture() -> Option<Vec<u8>> {
    let user = std::env::var("USER").ok()?;
    hex_dump(&tool("/usr/bin/dscl", &[".", "-read", &format!("/Users/{user}"), "JPEGPhoto"]))
}

/// `JPEGPhoto:` and then the bytes in hexadecimal, in groups of four.
fn hex_dump(text: &str) -> Option<Vec<u8>> {
    let digits: Vec<u8> = text.strip_prefix("JPEGPhoto:")?.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    digits.chunks(2).map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok().filter(|_| pair.len() == 2)).collect::<Option<Vec<u8>>>().filter(|b| !b.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cable's tests (`usb.rs`) run over a socket pair, which `bluetooth.rs` lets them on Linux.
    impl crate::usb::CableOut for tokio::net::unix::OwnedWriteHalf {
        fn end(&mut self) {}
    }

    #[test]
    fn routes_and_neighbours_read_as_on_linux() {
        use crate::doctor::{Arp, arp_of, default_interface, is_vpn};
        let vpn = default_interface(&as_proc_route("   route to: default\n    gateway: 10.0.0.1\n  interface: utun4\n"));
        assert!(vpn.as_deref() == Some("utun4") && is_vpn("utun4") && !is_vpn("en0"));
        assert_eq!(default_interface(&as_proc_route("route: writing to routing socket: not in table\n")), None);
        let table = as_proc_arp("? (192.168.1.40) at aa:bb:cc:dd:ee:ff on en0 ifscope [ethernet]\n? (192.168.1.41) at (incomplete) on en0 ifscope [ethernet]\n");
        for (last, answer) in [(40, Arp::Answers), (41, Arp::Silent), (42, Arp::Silent)] {
            assert_eq!(arp_of(&table, std::net::Ipv4Addr::new(192, 168, 1, last)), answer);
        }
    }

    #[test]
    fn reads_the_picture_dscl_prints() {
        assert_eq!(hex_dump("JPEGPhoto:\n ffd8ffe0 00104a46 49\n"), Some(vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49]));
        assert_eq!(hex_dump("No such key: JPEGPhoto\n"), None);
        assert_eq!(hex_dump("JPEGPhoto:\n fff\n"), None);
    }
}
