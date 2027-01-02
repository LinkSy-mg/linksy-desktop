//! Finish Setup on macOS: Linksy needs nothing from the system there but to start with the Mac.
//! launchd does that, from an agent in the user's own LaunchAgents folder (no password), and
//! starts the service again after a crash.

use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use linksy_i18n::t;

use crate::{Failure, Item, Need, Ui, autostart_off, autostart_off_file};

/// The agent's name, and its file's.
const LABEL: &str = "mg.diary.linksy.linksyd";
const LAUNCHCTL: &str = "/bin/launchctl";

fn agent_file() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join("Library/LaunchAgents").join(format!("{LABEL}.plist"))
}

fn failed() -> String {
    t!("Couldn't turn on starting with your computer.").into()
}

/// What this Mac lacks, right now.
pub fn check(_ui: Ui) -> Vec<Item> {
    // Not when it was turned off, nor when run from the source tree
    autostart()
        .filter(|_| !autostart_off())
        .map(|on| Item {
            id: "autostart",
            title: t!("Ready When You Log In"),
            why: t!("Linksy starts in the background with your computer, so phones can reach it with the window closed."),
            need: if on { Need::Ready } else { Need::SetUp },
        })
        .into_iter()
        .collect()
}

/// macOS's own firewall asks the person by itself, when Linksy first listens.
pub fn firewall_finding() -> Option<linksy_ipc::Finding> {
    None
}

/// macOS lets programs use a phone that no driver of its own holds.
pub fn usb_ready() -> Result<(), String> {
    Ok(())
}

pub fn terminal_command(_items: &[Item]) -> Option<String> {
    None
}

/// Whether the background service starts with every login: None when it isn't installed.
pub fn autostart() -> Option<bool> {
    linksy_host::beside("linksyd").map(|_| agent_file().is_file())
}

/// Start the background service with every login, or not; it goes on running now either way.
pub fn set_autostart(on: bool) -> Result<(), String> {
    let off = autostart_off_file();
    if on {
        let _ = std::fs::remove_file(&off);
        return write_agent().map_err(|_| failed());
    }
    if let Some(dir) = off.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&off, "");
    match std::fs::remove_file(agent_file()) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(t!("Couldn't turn off starting with your computer.").into()),
        _ => Ok(()),
    }
}

/// Turn on the background service at every login, and start it now.
pub fn enable_autostart() -> Result<(), Failure> {
    write_agent().and_then(|()| start_service()).map_err(|_| Failure::Message(failed()))
}

fn write_agent() -> std::io::Result<()> {
    let program = linksy_host::beside("linksyd").ok_or(std::io::ErrorKind::NotFound)?.canonicalize()?;
    let file = agent_file();
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(file, agent(&program))
}

/// Start the service: launchd does where it starts it with every login, else this program.
pub fn start_service() -> std::io::Result<()> {
    // Not for a window pointed at another service: launchd's is the usual one
    if !linksy_ipc::custom_socket() && autostart() == Some(true) {
        // Linksy may have moved since
        write_agent()?;
        launchctl(&["bootout", &service()]);
        for _ in 0..10 {
            // Refused for a moment while launchd still stops the one before
            if launchctl(&["bootstrap", &domain(), &agent_file().to_string_lossy()]) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    let program = linksy_host::beside("linksyd").unwrap_or_else(|| "linksyd".into());
    // Opened as the app it is: started by the window, what macOS lets it do (record the screen,
    // use the pointer) would be given to the window, and asked again once launchd starts it
    let app = program.ancestors().nth(3).filter(|a| a.extension().is_some_and(|e| e == "app"));
    if let Some(app) = app.filter(|_| !linksy_ipc::custom_socket())
        && Command::new("/usr/bin/open").arg("-g").arg(app).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
    {
        return Ok(());
    }
    // A group of its own: it stays when the window it was started from goes
    Command::new(program).process_group(0).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map(|_| ())
}

fn domain() -> String {
    // SAFETY: a plain query
    format!("gui/{}", unsafe { libc::getuid() })
}

fn service() -> String {
    format!("{}/{LABEL}", domain())
}

fn launchctl(args: &[&str]) -> bool {
    Command::new(LAUNCHCTL).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

fn agent(program: &Path) -> String {
    let escape = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    // SuccessfulExit: started again after a crash, never after Quit.
    // Interactive: macOS slows other agents' timers and network down
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LABEL}</string>
	<key>AssociatedBundleIdentifiers</key>
	<string>mg.diary.linksy.Linksy</string>
	<key>ProgramArguments</key>
	<array>
		<string>{}</string>
	</array>
	<key>EnvironmentVariables</key>
	<dict>
		<key>LINKSY_NO_SUPERVISOR</key>
		<string>1</string>
	</dict>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<dict>
		<key>SuccessfulExit</key>
		<false/>
	</dict>
	<key>LimitLoadToSessionType</key>
	<string>Aqua</string>
	<key>ProcessType</key>
	<string>Interactive</string>
</dict>
</plist>
"#,
        escape(&program.to_string_lossy())
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launchd_can_read_the_agent() {
        let file = std::env::temp_dir().join(format!("linksy-agent-{}.plist", std::process::id()));
        std::fs::write(&file, agent(Path::new("/Applications/R&D <1>/Linksy.app/linksyd"))).unwrap();
        let read = |key: &str| {
            let out = Command::new("/usr/bin/plutil").args(["-extract", key, "raw", "-o", "-"]).arg(&file).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        assert_eq!(read("Label"), LABEL);
        assert_eq!(read("ProgramArguments.0"), "/Applications/R&D <1>/Linksy.app/linksyd");
        assert_eq!(read("EnvironmentVariables.LINKSY_NO_SUPERVISOR"), "1");
        assert_eq!(read("KeepAlive.SuccessfulExit"), "false");
        std::fs::remove_file(&file).unwrap();
    }
}
