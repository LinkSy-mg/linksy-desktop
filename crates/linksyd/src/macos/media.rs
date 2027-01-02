//! This Mac's players for a phone's deck. macOS has no MPRIS: what is playing is kept to
//! Apple's own programs, so it isn't sent to phones, and a phone's player isn't shown in
//! Control Center. The deck's media buttons press the keyboard's media keys, which go to
//! whatever is playing. macOS asks once to allow that, under Accessibility.

use linksy_core::MediaCommand;
use tracing::debug;

pub async fn press(command: MediaCommand) {
    // NX_KEYTYPE_PLAY, _NEXT and _PREVIOUS of IOKit's ev_keymap.h
    let key = match command {
        MediaCommand::Play | MediaCommand::Pause | MediaCommand::PlayPause => 16,
        MediaCommand::Next => 17,
        MediaCommand::Previous => 18,
        MediaCommand::Seek { .. } => return,
    };
    if !crate::macos::press_media_key(key) {
        debug!("media keys aren't allowed yet (System Settings, Privacy & Security, Accessibility)");
    }
}
