# Linksy on macOS

The service, the command line and the GTK app run on macOS, from the same code as on Linux.
What belongs to the system (the clipboard, notifications, the menu bar, sound, the screen…) goes
through Apple's frameworks instead of D-Bus and Linux's tools.

Work in progress: there is no official download yet.

## Build and install

```sh
brew install rust gtk4 libadwaita adwaita-icon-theme gstreamer
scripts/package-macos.sh --install      # ~/Applications/Linksy.app
```

`scripts/package-macos.sh` alone leaves the app in `dist/`; `--debug` makes an unoptimized one, much
faster. The app is signed to run on this Mac only, and uses Homebrew's GTK and GStreamer.

macOS asks for its permissions the first time each is needed, under System Settings, Privacy &
Security: Local Network (to find devices), Notifications, Screen Recording and Accessibility (to
share this screen, be controlled, or be a phone's touchpad), Camera and Microphone.

A new build is a new program to macOS, which may ask again. If Linksy is ticked under Screen Recording
or Accessibility and still not allowed, remove it from the list with the − button, then allow it again.

The tests expect English. On a Mac in another language, run them with `LANGUAGE=en`:

```sh
LANGUAGE=en cargo test -p linksyd -p linksy -p linksy-core -p linksy-ipc -p linksy-app -p linksy-screen -p linksy-setup
```

## A disk image to hand around

`scripts/package-macos.sh --dmg` makes an app with GTK and GStreamer in it, and a `.dmg` of it: the
Mac it goes to needs neither Homebrew nor a build. It runs on the macOS it was made on and later.
`.github/workflows/macos-dmg.yml` makes them on macOS 15, for Apple and for Intel processors, and
`scripts/test-macos-app.sh` checks that it runs with Homebrew out of reach.

It isn't signed with an Apple developer account, so macOS blocks the first opening until it is
allowed under System Settings, Privacy & Security, Open Anyway.

## What works

| Feature | macOS | How |
|---|---|---|
| Discovery, pairing, files and folders, resume | Yes | The same core |
| Away from home | Yes | Its bridges are on `::1`: macOS has no `127.0.0.2` |
| Clipboard: text, images, files, Sync Clipboard | Yes | The pasteboard, looked at twice a second while a device gets it. What password managers mark as concealed never goes by itself |
| Notifications with their buttons, the Inbox, replies, codes | Yes | Notification Center, from the installed app. Run from a build folder: notices without buttons |
| Menu bar icon | Yes | The same menu as the tray's |
| Terminal, deck commands, gauges | Yes | No processor temperature: reading it needs root |
| Deck: volume, mute, microphone, sound output, lock, restart, turn off, Wi-Fi | Yes | CoreAudio, `networksetup`, System Events |
| Deck: play, next, previous | Yes | Presses the media keys |
| This Mac's screen on a phone, controlling it, the phone as touchpad and keyboard | Yes | AVFoundation, VideoToolbox's encoder, Quartz events. The main screen only |
| Another device's screen here | Yes | |
| This Mac's camera and microphone on another device | Yes | |
| A phone's files | In the app and, to read, in Finder | Mounted with WebDAV; macOS writes only to servers with locks. When the phone is gone, Finder can wait half a minute for it |
| Phones over the USB cable | Yes | |
| Lock when away, starting at login | Yes | A launchd agent in `~/Library/LaunchAgents` |

## What doesn't, and why

- **The phone as a webcam, a microphone or a second display.** Programs only see a virtual camera
  from a system extension, and a virtual microphone from an audio driver, both signed with an Apple
  developer account; there is no public way to add a display.
- **What's playing here on the phone, and the phone's player in Control Center.** macOS keeps what is
  playing to its own programs.
- **This Mac's notifications on the phone.** No program may read another's.
- **Do Not Disturb, Bluetooth, airplane mode and power modes on the deck.** No public way to set them.
- **Handover** (evdev and uinput), **Bluetooth** (BlueZ), **Wi-Fi Direct** (NetworkManager) and **the
  Qt app** (KDE Plasma).
- **Update Now.** There is no macOS release to update to yet.

## Tried, and not yet

On a MacBook Pro (M1 Pro, macOS 26), with an Android phone, with two services on one Mac, and with
`crates/linksy-core/examples/fake_phone.rs`:

- **Tried:** discovery and pairing, files and folders, sending the clipboard, the terminal, the deck's
  list and gauges, a phone's files in Finder, this screen on the phone, the phone as touchpad, the
  window (French and English, light and dark, wide and narrow).
- **By the tests only:** away from home, what is copied and password managers.
- **Not yet:** a click on a notification's buttons, each entry of the menu bar, the deck's lock,
  restart, turn off, Wi-Fi and media keys, lock when away, the USB cable, this Mac's camera and
  microphone on another device, a login with the agent on, and a Mac with an Intel processor.

## In the code

The Linux code is as it was; macOS's is in files of its own:

- `crates/linksyd/src/macos/`: stand-ins for the Linux modules of the same name (`volume`, `stats`,
  `controls`, `media`, `outbox`) and for the libraries that only speak to Linux desktops (`ksni`, and
  `notify_rust` as `toast`), the pasteboard and Finder.
- `crates/linksy-screen/src/macos.rs`: the screen, the pointer and the keyboard, for `portal.rs`.
- `crates/linksy-setup/src/macos.rs`: starting with the Mac.
- `data/macos/`: the app's and its service's `Info.plist`.

Settings, paired devices and logs are where they are on Linux (`~/.local/share/linksy`,
`~/.config/linksy`, `~/.local/state/linksy`). The service's socket is in `/tmp/linksy-<uid>`.

`linksy-handover` and `linksy-qt` don't build on macOS: name the crates to build with `-p`, as
`scripts/package-macos.sh` does.
