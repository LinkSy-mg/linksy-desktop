//! What a phone's deck switches on this Mac besides media, sound and locking: restarting
//! and turning it off, and Wi-Fi. macOS gives other programs no way to turn Do Not Disturb,
//! Bluetooth or the power mode on and off, so those aren't offered (each is `None` here, as
//! on a Linux desktop without them).

use std::sync::OnceLock;
use std::time::Duration;

use tracing::{debug, warn};

/// What this Mac has for each.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Found {
    pub power_off: bool,
    pub wifi: bool,
    pub profiles: Vec<String>,
    pub power_auto: bool,
}

impl Found {
    pub fn dnd(&self) -> bool {
        false
    }

    pub fn bluetooth(&self) -> bool {
        false
    }

    pub fn airplane(&self) -> bool {
        false
    }
}

#[derive(Default)]
pub struct Controls {
    /// The Wi-Fi interface (`en0`), if there is one.
    wifi: OnceLock<Option<String>>,
}

pub fn shared() -> &'static Controls {
    static SHARED: OnceLock<Controls> = OnceLock::new();
    SHARED.get_or_init(Controls::default)
}

impl Controls {
    pub async fn probe(&self) -> Found {
        if self.wifi.get().is_none() {
            let ports = output("networksetup", &["-listallhardwareports"]).await.unwrap_or_default();
            let _ = self.wifi.set(wifi_interface(&ports));
        }
        Found { power_off: true, wifi: self.interface().is_some(), ..Found::default() }
    }

    fn interface(&self) -> Option<&str> {
        self.wifi.get()?.as_deref()
    }

    pub async fn wifi(&self) -> Option<bool> {
        parse_power(&output("networksetup", &["-getairportpower", self.interface()?]).await?)
    }

    pub async fn toggle_wifi(&self) {
        let (Some(interface), Some(on)) = (self.interface(), self.wifi().await) else { return };
        if output("networksetup", &["-setairportpower", interface, if on { "off" } else { "on" }]).await.is_none() {
            debug!("deck: Wi-Fi didn't change");
        }
    }

    /// Restart or turn off the way the Apple menu does: apps are asked to close, and one with
    /// unsaved work can stop it. macOS asks once whether Linksy may control System Events.
    pub async fn power_off(&self, restart: bool) {
        let what = if restart { "restart" } else { "shut down" };
        // Not `output`: the person may take a while to answer macOS's question
        let asked = tokio::process::Command::new("osascript").args(["-e", &format!("tell application \"System Events\" to {what}")]).stdin(std::process::Stdio::null()).output().await;
        match asked {
            Ok(o) if o.status.success() => {}
            Ok(o) => warn!("deck: could not {what}: {}", String::from_utf8_lossy(&o.stderr).trim()),
            Err(e) => warn!("deck: could not {what}: {e}"),
        }
    }

    pub async fn dnd(&self) -> Option<bool> {
        None
    }

    pub async fn set_dnd(&self, _on: bool) -> bool {
        false
    }

    pub async fn toggle_dnd(&self) {}

    pub async fn bluetooth(&self) -> Option<bool> {
        None
    }

    pub async fn toggle_bluetooth(&self) {}

    pub async fn airplane(&self) -> Option<bool> {
        None
    }

    pub async fn toggle_airplane(&self) {}

    pub async fn profile(&self) -> Option<String> {
        None
    }

    pub async fn set_profile(&self, _profile: &str) {}

    pub async fn power_auto(&self) -> Option<bool> {
        None
    }

    pub async fn toggle_power_auto(&self) {}
}

/// What a tool prints, within 5 s (a stuck one is stopped).
async fn output(program: &str, args: &[&str]) -> Option<String> {
    let mut command = tokio::process::Command::new(program);
    command.args(args).env("LC_ALL", "C").stdin(std::process::Stdio::null()).stderr(std::process::Stdio::null()).kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(5), command.output()).await.ok()?.ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `networksetup -listallhardwareports`: the device under the Wi-Fi port.
fn wifi_interface(ports: &str) -> Option<String> {
    let mut lines = ports.lines();
    lines.find(|l| matches!(l.trim(), "Hardware Port: Wi-Fi" | "Hardware Port: AirPort"))?;
    lines.next()?.trim().strip_prefix("Device: ").map(str::to_string)
}

/// `Wi-Fi Power (en0): On`.
fn parse_power(text: &str) -> Option<bool> {
    match text.trim().rsplit_once(": ")?.1 {
        "On" => Some(true),
        "Off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_networksetup_prints() {
        let ports = "\nHardware Port: Ethernet Adapter (en4)\nDevice: en4\nEthernet Address: aa\n\nHardware Port: Wi-Fi\nDevice: en0\nEthernet Address: bb\n\nVLAN Configurations\n";
        assert_eq!(wifi_interface(ports).as_deref(), Some("en0"));
        assert_eq!(wifi_interface("Hardware Port: Ethernet\nDevice: en1\n"), None);
        assert_eq!(parse_power("Wi-Fi Power (en0): On\n"), Some(true));
        assert_eq!(parse_power("Wi-Fi Power (en0): Off\n"), Some(false));
        assert_eq!(parse_power("en9 is not a Wi-Fi interface.\n"), None);
    }
}
