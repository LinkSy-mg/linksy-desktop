//! This computer's notifications on a phone: what `outbox.rs` does on Linux. macOS shows other
//! programs' notifications to nobody else, so there is nothing to send, and the apps are told so.

use std::sync::OnceLock;

use linksy_core::Fingerprint;
use linksy_ipc::ComputerNotifications;

/// Never set.
pub static OUTBOX: OnceLock<Outbox> = OnceLock::new();

pub enum Outbox {}

impl Outbox {
    pub fn info(&self, _phone: &Fingerprint) -> ComputerNotifications {
        match *self {}
    }

    pub fn set(&self, _phone: Fingerprint, _on: bool) -> Result<(), String> {
        match *self {}
    }

    pub fn mute(&self, _app: &str, _muted: bool) -> Result<(), String> {
        match *self {}
    }
}
