//! Universal clipboard: text, images and files shared by a paired device land on this
//! clipboard right away. Wayland only lets the focused app set the clipboard, so the copy
//! goes through the desktop's clipboard tool (wl-copy, xclip or xsel), which can.
//!
//! Sync Clipboard, a switch per device that is off until turned on: each new text copied
//! here goes to that device by itself, and what it sends lands here without a notice.
//! Never by itself: files and images, more than [`MAX_CLIPBOARD`], what its application
//! marked as secret (password managers do), what a device or Linksy put here, and anything
//! from away unless everything is allowed from away for that device.
//!
//! Hearing each copy takes the compositor's data-control protocol (`wl-paste --watch`:
//! KDE, wlroots, niri) or an X server (XFixes; GNOME shows its clipboard to XWayland too).
//! Nothing watches while no device that gets it is around.

// macOS has one clipboard, without tools: each of these asks `macos::pasteboard` first
#![cfg_attr(target_os = "macos", allow(dead_code, unreachable_code))]

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use linksy_core::{Event, Fingerprint, Link, MAX_CLIPBOARD, Node};
use linksy_i18n::t;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

mod x11;

pub static SYNC: OnceLock<SyncPrefs> = OnceLock::new();

/// The type applications put beside a password they copy (KeePassXC, Bitwarden, KDE's
/// own): clipboard managers keep such text out of their history, and it stays here.
const SECRET: &str = "x-kde-passwordManagerHint";
/// Copied files: their paths come as text too, but nobody copied that text.
const FILES: &str = "text/uri-list";

/// What [`run`] hears besides the node's events.
pub(crate) enum Note {
    /// The clipboard changed, or was read again: its text, when that may go to devices.
    Copied(Option<String>),
    /// A device's switch was turned on or off.
    Switched(Fingerprint, bool),
    /// A text didn't reach a device after all.
    Unsent(Fingerprint, u64),
    /// What watched the clipboard stopped by itself.
    WatchEnded,
    /// A device that gets this clipboard came a moment ago.
    Came,
}

/// How long a device that just came has to send what was copied on it, before it is sent
/// what was copied here: with something new on both, the one arriving says so first.
const ITS_TURN: Duration = Duration::from_millis(500);

#[derive(Clone, Default, Serialize, Deserialize)]
struct Prefs {
    /// The devices this clipboard is kept in sync with.
    #[serde(default)]
    devices: HashSet<Fingerprint>,
    /// Devices that asked for this clipboard while their switch was off: said once.
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    asked: HashSet<Fingerprint>,
    /// Devices to tell, when they next connect, that their switch went off.
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    untold: HashSet<Fingerprint>,
}

/// Each device's Sync Clipboard switch.
pub struct SyncPrefs {
    path: PathBuf,
    prefs: Mutex<Prefs>,
    notes: mpsc::UnboundedSender<Note>,
    heard: Mutex<Option<mpsc::UnboundedReceiver<Note>>>,
}

impl SyncPrefs {
    pub fn load(path: PathBuf) -> Self {
        let prefs = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let (notes, heard) = mpsc::unbounded_channel();
        Self { path, prefs: Mutex::new(prefs), notes, heard: Mutex::new(Some(heard)) }
    }

    fn prefs(&self) -> std::sync::MutexGuard<'_, Prefs> {
        self.prefs.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(&self, prefs: &Prefs) -> Result<(), String> {
        let bytes = serde_json::to_vec(prefs).map_err(|e| e.to_string())?;
        linksy_core::identity::write_private(&self.path, &bytes).map_err(|e| format!("could not save: {e}"))
    }

    pub fn on(&self, device: &Fingerprint) -> bool {
        self.prefs().devices.contains(device)
    }

    pub fn info(&self, device: &Fingerprint) -> linksy_ipc::ClipboardSync {
        linksy_ipc::ClipboardSync { on: self.on(device), watches: can_watch() }
    }

    pub fn set(&self, device: Fingerprint, on: bool) -> Result<(), String> {
        let mut prefs = self.prefs();
        let mut next = prefs.clone();
        let changed = if on { next.devices.insert(device) } else { next.devices.remove(&device) };
        if !changed {
            return Ok(());
        }
        if on { next.untold.remove(&device) } else { next.untold.insert(device) };
        // Not on unless it is kept: it would be off again at the next start
        self.save(&next)?;
        *prefs = next;
        let _ = self.notes.send(Note::Switched(device, on));
        Ok(())
    }

    /// Paired anew, or no longer: nothing about the device is kept.
    pub fn forget(&self, device: &Fingerprint) {
        let mut prefs = self.prefs();
        if prefs.devices.remove(device) | prefs.asked.remove(device) | prefs.untold.remove(device) {
            if let Err(e) = self.save(&prefs) {
                warn!("{e}");
            }
            let _ = self.notes.send(Note::Switched(*device, false));
        }
    }

    /// Whether to say that `device` asks for this clipboard: its switch is off, and it
    /// wasn't said before.
    fn first_ask(&self, device: &Fingerprint) -> bool {
        let mut prefs = self.prefs();
        if prefs.devices.contains(device) || !prefs.asked.insert(*device) {
            return false;
        }
        let _ = self.save(&prefs);
        true
    }

    fn untold(&self, device: &Fingerprint) -> bool {
        self.prefs().untold.contains(device)
    }

    fn told(&self, device: &Fingerprint) {
        let mut prefs = self.prefs();
        if prefs.untold.remove(device) {
            let _ = self.save(&prefs);
        }
    }
}

/// Whether this clipboard is kept in sync with `device`.
pub fn synced(device: &Fingerprint) -> bool {
    SYNC.get().is_some_and(|s| s.on(device))
}

pub async fn run(node: Node, notifications: bool) {
    let Some(sync) = SYNC.get() else { return };
    let Some(mut notes) = sync.heard.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
    let mut events = node.subscribe();
    let (outgoing, queue) = mpsc::unbounded_channel();
    tokio::spawn(send_all(node.clone(), queue, sync.notes.clone()));
    let mut seen = Seen::default();
    let mut watch: Option<Watch> = None;
    loop {
        tokio::select! {
            note = notes.recv() => match note {
                Some(Note::Copied(Some(text))) => {
                    let mark = hash(&text);
                    if own(mark) {
                        continue;
                    }
                    let text: Arc<str> = text.into();
                    for to in targets(&node, sync) {
                        if seen.news(to, mark) {
                            let _ = outgoing.send((to, text.clone(), mark));
                        }
                    }
                }
                Some(Note::Copied(None)) => {}
                Some(Note::Switched(id, on)) => {
                    if !on {
                        seen.0.remove(&id);
                    }
                    tell(&node, sync, id);
                    attend(&node, sync, &mut watch, on);
                }
                Some(Note::Unsent(id, mark)) => seen.unsent(id, mark),
                Some(Note::WatchEnded) => watch = None,
                Some(Note::Came) => attend(&node, sync, &mut watch, true),
                None => break,
            },
            event = events.recv() => match event {
                Ok(Event::Clipboard { from, text }) => {
                    seen.news(from.id, hash(&text));
                    // In sync, it's just there to paste, as if it had been copied here
                    let quiet = sync.on(&from.id);
                    let from = from.name;
                    tokio::task::spawn_blocking(move || {
                        let copied = copy_text(&text);
                        match &copied {
                            Ok(()) => info!("copied clipboard from {from}"),
                            Err(e) => debug!("copy failed: {e}"),
                        }
                        #[cfg(unix)]
                        if notifications && !(quiet && copied.is_ok()) {
                            announce(&from, &text, copied.is_ok());
                        }
                    });
                }
                Ok(Event::ClipboardFile { from, path }) => {
                    let from = from.name;
                    tokio::task::spawn_blocking(move || {
                        let copied = copy_file(&path);
                        match &copied {
                            // Not its name: logs leave out what people share
                            Ok(()) => info!("copied a file from {from}"),
                            Err(e) => warn!("copying a file from {from} failed: {e}"),
                        }
                        #[cfg(unix)]
                        if notifications {
                            let body = match (copied.is_ok(), image_type(&path)) {
                                (true, Some(_)) => t!("Image ready to paste").to_string(),
                                (true, None) => t!("{name} ready to paste", name = file_name(&path)),
                                (false, _) => t!("Couldn't copy {name}", name = file_name(&path)),
                            };
                            let _ = crate::notify::base(&t!("Copied from {device}", device = from), &body).show();
                        }
                    });
                }
                // The switch here decides, not the asking: a device that asks while it is
                // off is said once, with a button that turns it on
                Ok(Event::ClipboardWatch { from, on }) => {
                    let synced = sync.on(&from.id);
                    #[cfg(unix)]
                    if on && notifications && sync.first_ask(&from.id) {
                        offer(sync, from);
                    }
                    attend(&node, sync, &mut watch, on && synced);
                }
                Ok(event @ (Event::Connected { .. } | Event::DeviceFound { .. })) => {
                    let (device, connected) = match event {
                        Event::Connected { device } => (device, true),
                        Event::DeviceFound { device, .. } => (device, false),
                        _ => continue,
                    };
                    if connected {
                        tell(&node, sync, device.id);
                    }
                    if sync.on(&device.id) {
                        let notes = sync.notes.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(ITS_TURN).await;
                            let _ = notes.send(Note::Came);
                        });
                    }
                }
                Ok(Event::DeviceUpdated { device }) => attend(&node, sync, &mut watch, sync.on(&device.id)),
                Ok(Event::Disconnected { .. } | Event::DeviceLost { .. }) => attend(&node, sync, &mut watch, false),
                Ok(Event::Paired { device }) => sync.forget(&device.id),
                Ok(_) | Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => break,
            },
        }
        #[cfg(not(target_os = "linux"))]
        let _ = notifications;
    }
}

/// What each device last got from here or sent here, so nothing goes twice or back.
#[derive(Default)]
struct Seen(HashMap<Fingerprint, u64>);

impl Seen {
    /// Whether this text is news to `device`, which has it from now on.
    fn news(&mut self, device: Fingerprint, mark: u64) -> bool {
        self.0.insert(device, mark) != Some(mark)
    }

    /// It didn't get there after all.
    fn unsent(&mut self, device: Fingerprint, mark: u64) {
        if self.0.get(&device) == Some(&mark) {
            self.0.remove(&device);
        }
    }
}

/// Watch the clipboard while a device that gets it is around, and only then. `read`: one
/// just came, which may not have what's here now.
fn attend(node: &Node, sync: &SyncPrefs, watch: &mut Option<Watch>, read: bool) {
    if targets(node, sync).is_empty() {
        *watch = None;
        return;
    }
    match watch {
        Some(watch) if read => watch.refresh(&sync.notes),
        Some(_) => {}
        // Starting says what's here now. On GNOME it may have to wait for XWayland to start.
        None => *watch = tokio::task::block_in_place(|| Watch::start(&sync.notes)),
    }
}

/// The devices that get what's copied here now.
fn targets(node: &Node, sync: &SyncPrefs) -> Vec<Fingerprint> {
    node.devices().iter().filter(|d| d.trusted && sync.on(&d.device.id) && goes(d.connected, d.nearby, d.away, d.away_all)).map(|d| d.device.id).collect()
}

/// Whether a device whose switch is on gets what's copied here now: connected (from away
/// only with everything allowed from away), or seen on this network, where sending is
/// what connects.
fn goes(connected: bool, nearby: bool, away: bool, away_all: bool) -> bool {
    if connected { !away || away_all } else { nearby }
}

/// Whether the clipboard may go over this link by itself.
fn over(link: Option<Link>, away_all: bool) -> bool {
    link.is_some_and(|l| l != Link::Away || away_all)
}

/// One after the other, so two copies in a row arrive in that order.
async fn send_all(node: Node, mut queue: mpsc::UnboundedReceiver<(Fingerprint, Arc<str>, u64)>, notes: mpsc::UnboundedSender<Note>) {
    while let Some(first) = queue.recv().await {
        // Copied again while the last one was on its way: each device only needs the newest
        let mut newest = vec![first];
        while let Ok(next) = queue.try_recv() {
            newest.retain(|(to, ..)| *to != next.0);
            newest.push(next);
        }
        for (to, text, mark) in newest {
            if let Err(e) = send(&node, &to, &text).await {
                debug!("the clipboard didn't go to {to}: {e}");
                let _ = notes.send(Note::Unsent(to, mark));
            }
        }
    }
}

async fn send(node: &Node, to: &Fingerprint, text: &str) -> Result<(), String> {
    if node.link(to).is_none() {
        node.reach(to).await.map_err(|e| e.to_string())?;
    }
    // Reaching it may have gone through the relay
    let away_all = node.devices().iter().any(|d| d.device.id == *to && d.away_all);
    if !over(node.link(to), away_all) {
        return Err("it is away from home".into());
    }
    node.send_clipboard(to, text).await.map_err(|e| e.to_string())
}

/// Tell a connected device what its switch says, so it can send what's copied there and
/// take what comes from here quietly: on, each time it connects; off, once.
fn tell(node: &Node, sync: &'static SyncPrefs, id: Fingerprint) {
    let on = sync.on(&id);
    if node.link(&id).is_none() || !(on || sync.untold(&id)) {
        return;
    }
    let node = node.clone();
    tokio::spawn(async move {
        match node.watch_clipboard(&id, on).await {
            Ok(()) if !on => sync.told(&id),
            Ok(()) => {}
            Err(e) => debug!("{id} wasn't told about its clipboard switch: {e}"),
        }
    });
}

/// "{device} asks for what you copy", with a button that turns its switch on.
#[cfg(unix)]
fn offer(sync: &'static SyncPrefs, device: linksy_core::DeviceInfo) {
    tokio::task::spawn_blocking(move || {
        let body = t!("Turn on Sync Clipboard, on {device}'s page in Linksy, and the text you copy here is ready to paste there.", device = device.name);
        let mut n = crate::notify::base(&t!("{device} asks for what you copy", device = device.name), &body);
        n.action("on", t!("Turn On"));
        match n.show() {
            Ok(handle) => crate::notify::wait_for_action(handle, |action| {
                if action == "on"
                    && let Err(e) = sync.set(device.id, true)
                {
                    debug!("{e}");
                }
            }),
            Err(e) => debug!("notification failed: {e}"),
        }
    });
}

fn hash(text: &str) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// What Linksy itself put on this clipboard lately (a device's text, a code from a
/// message): hearing it come back is not a new copy.
static OWN: Mutex<Vec<(u64, Instant)>> = Mutex::new(Vec::new());

fn wrote(text: &str) {
    let mut own = OWN.lock().unwrap_or_else(|e| e.into_inner());
    if own.len() == 8 {
        own.remove(0);
    }
    own.push((hash(text), Instant::now()));
}

/// Whether this is what Linksy put here. Once something else was copied, the same text
/// copied again is the person's doing.
fn own(mark: u64) -> bool {
    let mut own = OWN.lock().unwrap_or_else(|e| e.into_inner());
    if own.iter().any(|(o, _)| *o == mark) {
        return true;
    }
    own.retain(|(_, at)| at.elapsed() < Duration::from_secs(2));
    false
}

/// Whether a clipboard holding these types is text that may go to another device by
/// itself.
fn may_sync(types: &[&str]) -> bool {
    let has = |t: &str| types.iter().any(|x| x.eq_ignore_ascii_case(t));
    !has(SECRET) && !has(FILES) && types.iter().any(|t| *t == "UTF8_STRING" || t.starts_with("text/plain"))
}

fn fits(text: &str) -> bool {
    !text.is_empty() && text.len() <= MAX_CLIPBOARD
}

/// How this desktop lets Linksy hear each copy without being focused.
#[derive(Clone, Copy, Debug, PartialEq)]
enum How {
    /// The compositor's data-control protocol, through `wl-paste --watch`.
    DataControl,
    /// The X server, XWayland included.
    X11,
}

fn how() -> Option<How> {
    static HOW: OnceLock<Option<How>> = OnceLock::new();
    *HOW.get_or_init(|| {
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        choose(wayland, wayland && data_control(), &desktop, x_server(std::env::var("DISPLAY").ok().as_deref()))
    })
}

fn choose(wayland: bool, data_control: bool, desktop: &str, x_server: bool) -> Option<How> {
    if data_control {
        return Some(How::DataControl);
    }
    // Without data-control, only GNOME is known to show X programs what Wayland ones copy
    let through_x = !wayland || desktop.to_ascii_uppercase().contains("GNOME");
    (through_x && x_server).then_some(How::X11)
}

/// Whether this desktop lets Linksy see clipboard changes without being focused.
pub fn can_watch() -> bool {
    #[cfg(target_os = "macos")]
    return true;
    how().is_some()
}

fn data_control() -> bool {
    let Ok(mut child) = Command::new("wl-paste").args(["--watch", "true"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else {
        return false;
    };
    // Unsupported, it quits at once; supported, it keeps running.
    // Schrödinger's clipboard: we only know by waiting.
    let until = Instant::now() + Duration::from_millis(400);
    while Instant::now() < until {
        if let Ok(Some(_)) = child.try_wait() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    true
}

/// Whether there is an X server to connect to. Looked for, not tried: on GNOME, the first
/// program to connect is what starts XWayland.
fn x_server(display: Option<&str>) -> bool {
    let Some(display) = display.filter(|d| !d.is_empty()) else { return false };
    match display.strip_prefix(':').or_else(|| display.strip_prefix("unix:")) {
        Some(number) => Path::new("/tmp/.X11-unix").join(format!("X{}", number.split('.').next().unwrap_or(number))).exists(),
        None => true,
    }
}

/// Hearing each copy, for as long as it is kept.
enum Watch {
    DataControl { child: Child, ending: Arc<AtomicBool> },
    X11(#[allow(dead_code)] x11::Watch),
    #[cfg(target_os = "macos")]
    Mac(#[allow(dead_code)] crate::macos::pasteboard::Watch),
}

impl Watch {
    fn start(notes: &mpsc::UnboundedSender<Note>) -> Option<Self> {
        #[cfg(target_os = "macos")]
        return Some(Watch::Mac(crate::macos::pasteboard::Watch::start(notes.clone())));
        let started = match how()? {
            How::DataControl => watch_data_control(notes.clone()),
            How::X11 => x11::Watch::start(notes.clone()).map(Watch::X11),
        };
        started.map_err(|e| debug!("the clipboard isn't watched: {e}")).ok()
    }

    /// Read the clipboard again now.
    fn refresh(&self, notes: &mpsc::UnboundedSender<Note>) {
        match self {
            Watch::X11(x) => x.refresh(),
            #[cfg(target_os = "macos")]
            Watch::Mac(_) => drop(notes.send(Note::Copied(read_text()))),
            Watch::DataControl { .. } => {
                let notes = notes.clone();
                tokio::task::spawn_blocking(move || {
                    let _ = notes.send(Note::Copied(read_text()));
                });
            }
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        if let Watch::DataControl { child, ending } = self {
            ending.store(true, Ordering::Relaxed);
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// The types the clipboard holds now, when they are text that may go by itself.
fn sendable_now() -> bool {
    paste(None).and_then(|types| String::from_utf8(types).ok()).is_some_and(|types| may_sync(&types.lines().map(str::trim).collect::<Vec<_>>()))
}

/// The clipboard's text now, when it may go to another device by itself.
fn read_text() -> Option<String> {
    #[cfg(target_os = "macos")]
    return crate::macos::pasteboard::sendable_text();
    if !sendable_now() {
        return None;
    }
    let text = String::from_utf8(paste_up_to(Some("text"), MAX_CLIPBOARD)?).ok().filter(|t| fits(t))?;
    // Still the clipboard that was checked
    sendable_now().then_some(text)
}

/// `wl-paste --watch`: what's there now, then each change, as text and a NUL.
fn watch_data_control(notes: mpsc::UnboundedSender<Note>) -> Result<Watch, String> {
    // wl-paste says itself what's marked as secret, from 2.3 on: that isn't even read
    let script = format!("[ \"$CLIPBOARD_STATE\" = sensitive ] || head -c {}; printf '\\0'", MAX_CLIPBOARD + 1);
    let mut child = Command::new("wl-paste")
        .args(["--type", "text", "--watch", "sh", "-c", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("wl-paste: {e}"))?;
    let out = child.stdout.take().ok_or("wl-paste: no output")?;
    let ending = Arc::new(AtomicBool::new(false));
    let ended = ending.clone();
    std::thread::spawn(move || {
        let mut out = BufReader::new(out);
        let mut buf = Vec::new();
        while matches!(out.read_until(0, &mut buf), Ok(n) if n > 0) {
            if buf.last() == Some(&0) {
                buf.pop();
            }
            // Older versions don't say what's secret, and none says what's a copied file:
            // it goes only if it is what the clipboard holds once its types were looked at
            let heard = String::from_utf8(std::mem::take(&mut buf)).ok().filter(|t| fits(t));
            let text = heard.filter(|t| read_text().as_deref() == Some(t.as_str()));
            if notes.send(Note::Copied(text)).is_err() {
                break;
            }
        }
        if !ended.load(Ordering::Relaxed) {
            debug!("clipboard watch ended");
            let _ = notes.send(Note::WatchEnded);
        }
    });
    Ok(Watch::DataControl { child, ending })
}

/// A clipboard tool: wl-clipboard comes with the Flatpak, xclip and xsel are the computer's.
fn tool(program: &str) -> Command {
    if program.starts_with("wl-") { Command::new(program) } else { linksy_host::command(program, &[]) }
}

/// A tool that puts something on the clipboard: on X11 it stays in the background to hand
/// it over, so nothing may end it with Linksy.
fn copier(program: &str) -> Command {
    if program.starts_with("wl-") { Command::new(program) } else { linksy_host::detached(program, &[]) }
}

/// The tools that put things on this session's clipboard and are installed, in the order
/// to try (from the Flatpak, starting one always works, so it's checked first).
fn copiers<'a>(wayland: &'a [(&'a str, &'a [&'a str])], x11: &'a [(&'a str, &'a [&'a str])]) -> Vec<&'a (&'a str, &'a [&'a str])> {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        return wayland.iter().collect();
    }
    x11.iter().filter(|(cmd, _)| linksy_host::installed(cmd)).collect()
}

/// What's on this computer's clipboard, for Send Clipboard in the tray.
pub enum Copied {
    Text(String),
    Files(Vec<PathBuf>),
    Png(Vec<u8>),
}

#[cfg(target_os = "macos")]
pub use crate::macos::pasteboard::read as read_local;

/// Reads the clipboard once, as the app's Send Clipboard does. `wl-paste` can do that even
/// on GNOME, where it can't watch; X11 through xclip.
#[cfg(target_os = "linux")]
pub fn read_local() -> Option<Copied> {
    let types = String::from_utf8(paste(None)?).ok()?;
    let has = |t: &str| types.lines().any(|l| l.trim() == t);
    if has("text/uri-list") {
        let list = String::from_utf8(paste(Some("text/uri-list"))?).ok()?;
        let files: Vec<PathBuf> = list.lines().filter_map(|l| l.trim().strip_prefix("file://")).map(|p| PathBuf::from(crate::media::percent_decode(p))).collect();
        if !files.is_empty() {
            return Some(Copied::Files(files));
        }
    }
    if has("image/png") {
        return paste(Some("image/png")).map(Copied::Png);
    }
    let text = String::from_utf8(paste(Some("text"))?).ok()?;
    (!text.is_empty()).then_some(Copied::Text(text))
}

/// Put what is on this clipboard on `to`'s: the text, one small copied file or an image.
/// Handover uses it, so what was copied here can be pasted there as the keyboard and mouse
/// change hands. Several or big files are left alone: that would start a transfer nobody
/// asked for.
pub async fn follow(node: &Node, to: &linksy_core::DeviceInfo) {
    const SMALL: u64 = 10 << 20;
    let can_file = to.features.iter().any(|f| f == "clipboard_file");
    let Some(copied) = tokio::task::spawn_blocking(read_local).await.ok().flatten() else { return };
    let sent = match copied {
        Copied::Text(text) => node.send_clipboard(&to.id, &text).await,
        Copied::Files(paths) if paths.len() == 1 && can_file && std::fs::metadata(&paths[0]).is_ok_and(|m| m.is_file() && m.len() <= SMALL) => {
            node.send_clipboard_file(&to.id, paths[0].clone()).await.map(|_| ())
        }
        Copied::Png(png) if can_file => {
            let dir = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")));
            let Some(path) = dir.map(|d| d.join("linksy").join("Clipboard image.png")) else { return };
            if std::fs::create_dir_all(path.parent().unwrap()).and_then(|()| std::fs::write(&path, png)).is_err() {
                return;
            }
            node.send_clipboard_file(&to.id, path).await.map(|_| ())
        }
        _ => return,
    };
    if let Err(e) = sent {
        debug!("the clipboard didn't follow to {}: {e}", to.name);
    }
}

/// Whether X11 or Wayland has the tool [`paste`] reads with.
pub fn can_paste() -> bool {
    #[cfg(target_os = "macos")]
    return true;
    if std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return linksy_host::installed("xclip");
    }
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("wl-paste").is_file()))
}

/// The clipboard as `mime` ("text" for any text), or the types it has.
fn paste(mime: Option<&str>) -> Option<Vec<u8>> {
    paste_up_to(mime, usize::MAX)
}

/// [`paste`], giving up on more than `max` bytes rather than holding them.
fn paste_up_to(mime: Option<&str>, max: usize) -> Option<Vec<u8>> {
    let mut cmd = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        let mut c = Command::new("wl-paste");
        match mime {
            Some(m) => c.args(["--no-newline", "--type", m]),
            None => c.arg("--list-types"),
        };
        c
    } else {
        let mut c = tool("xclip");
        c.args(["-o", "-selection", "clipboard", "-t", if mime == Some("text") { "UTF8_STRING" } else { mime.unwrap_or("TARGETS") }]);
        c
    };
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().map_err(|e| debug!("paste: {e}")).ok()?;
    let out = child.stdout.take()?;
    let reading = std::thread::spawn(move || {
        let mut buf = Vec::new();
        out.take((max as u64).saturating_add(1)).read_to_end(&mut buf).map(|_| buf)
    });
    // An app that never answers would hold it forever
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return reading.join().ok()?.ok().filter(|b| b.len() <= max),
            Ok(None) if Instant::now() < until => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// "Copied from X", or, when no clipboard tool worked, a Copy button to try again.
#[cfg(unix)]
fn announce(from: &str, text: &str, copied: bool) {
    let mut preview: String = text.chars().take(120).collect();
    if preview.len() < text.len() {
        preview = format!("{}…", preview.trim_end());
    }
    let summary = if copied { t!("Copied from {device}", device = from) } else { t!("Clipboard from {device}", device = from) };
    let mut n = crate::notify::base(&summary, &preview);
    if copied {
        let _ = n.show();
        return;
    }
    n.action("default", t!("Copy")).action("copy", t!("Copy"));
    if let Ok(handle) = n.show() {
        crate::notify::wait_for_action(handle, |action| {
            if matches!(action, "default" | "copy") {
                let _ = copy_text(text);
            }
        });
    }
}

pub(crate) fn copy_text(text: &str) -> std::io::Result<()> {
    wrote(text);
    #[cfg(target_os = "macos")]
    return crate::macos::pasteboard::copy_text(text);
    let tools = copiers(&[("wl-copy", &[])], &[("xclip", &["-selection", "clipboard"]), ("xsel", &["--clipboard", "--input"])]);
    let mut last = std::io::Error::new(std::io::ErrorKind::NotFound, "no clipboard tool (wl-copy, xclip or xsel)");
    for (cmd, args) in tools {
        let child = copier(cmd).args(*args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
        match child {
            Ok(mut child) => {
                child.stdin.take().expect("piped stdin").write_all(text.as_bytes())?;
                return match child.wait()? {
                    s if s.success() => Ok(()),
                    s => Err(std::io::Error::other(format!("{cmd} exited with {s}"))),
                };
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// An image goes on the clipboard as one, so it pastes into a chat or editor; anything else
/// as a file, so it pastes into the file manager.
fn copy_file(path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    return crate::macos::pasteboard::copy_file(path, image_type(path).is_some());
    match image_type(path) {
        Some(mime) => copy_as(mime, &std::fs::read(path)?),
        None => copy_as("text/uri-list", format!("{}\r\n", file_uri(path)).as_bytes()),
    }
}

fn copy_as(mime: &str, data: &[u8]) -> std::io::Result<()> {
    let (wl, xc) = (["--type", mime], ["-selection", "clipboard", "-t", mime]);
    let (wayland, x11) = ([("wl-copy", &wl[..])], [("xclip", &xc[..])]);
    let tools = copiers(&wayland, &x11);
    let mut last = std::io::Error::new(std::io::ErrorKind::NotFound, "no clipboard tool (wl-copy or xclip)");
    for (cmd, args) in tools {
        let child = copier(cmd).args(*args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
        match child {
            Ok(mut child) => {
                child.stdin.take().expect("piped stdin").write_all(data)?;
                return match child.wait()? {
                    s if s.success() => Ok(()),
                    s => Err(std::io::Error::other(format!("{cmd} exited with {s}"))),
                };
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn image_type(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        _ => return None,
    })
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// `file://` URI with everything but unreserved characters and `/` percent-encoded.
fn file_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut uri = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            uri.push(b as char);
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    uri
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_uris_are_encoded() {
        assert_eq!(file_uri(Path::new("/home/a/My File#1.pdf")), "file:///home/a/My%20File%231.pdf");
        assert_eq!(image_type(Path::new("x.PNG")), Some("image/png"));
        assert_eq!(image_type(Path::new("x.pdf")), None);
    }

    fn device(n: u8) -> Fingerprint {
        Fingerprint([n; 32])
    }

    #[test]
    fn secrets_and_files_never_go_by_themselves() {
        assert!(may_sync(&["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "STRING", "TEXT"]));
        assert!(may_sync(&["text/html", "text/plain"]));
        // KeePassXC, Bitwarden, Klipper's own convention
        assert!(!may_sync(&["text/plain", "UTF8_STRING", "x-kde-passwordManagerHint"]));
        assert!(!may_sync(&["text/plain;charset=utf-8", "X-KDE-PasswordManagerHint"]));
        // A file copied in a file manager offers its path as text too
        assert!(!may_sync(&["text/uri-list", "text/plain", "x-special/gnome-copied-files"]));
        // An image, or nothing at all
        assert!(!may_sync(&["image/png", "text/html"]));
        assert!(!may_sync(&[]));
    }

    #[test]
    fn only_text_of_a_size_that_fits() {
        assert!(!fits(""));
        assert!(fits("a"));
        assert!(fits(&"x".repeat(MAX_CLIPBOARD)));
        assert!(!fits(&"x".repeat(MAX_CLIPBOARD + 1)));
    }

    #[test]
    fn from_away_only_with_everything_allowed() {
        // goes(connected, nearby, away, away_all)
        assert!(goes(true, true, false, false));
        assert!(goes(true, false, false, false), "over the cable");
        assert!(!goes(true, false, true, false));
        assert!(goes(true, false, true, true));
        // Not connected: sending connects, to a device seen on this network only
        assert!(goes(false, true, false, false));
        assert!(!goes(false, false, false, false));
        assert!(!goes(false, false, false, true), "never dialed through the relay for a copy");

        assert!(over(Some(Link::Lan), false));
        assert!(over(Some(Link::Usb), false));
        assert!(!over(Some(Link::Away), false));
        assert!(over(Some(Link::Away), true));
        assert!(!over(None, true));
    }

    #[test]
    fn nothing_goes_twice_or_back() {
        let (phone, laptop) = (device(1), device(2));
        let mut seen = Seen::default();
        let (a, b) = (hash("first"), hash("second"));
        assert!(seen.news(phone, a));
        // The same text again (a clipboard manager taking it over): not sent again
        assert!(!seen.news(phone, a));
        assert!(seen.news(laptop, a), "each device is told apart");
        assert!(seen.news(phone, b));
        assert!(seen.news(phone, a), "copied again after something else: news");
        // What the phone sent is what it has: hearing it land here doesn't send it back
        seen.news(phone, hash("from the phone"));
        assert!(!seen.news(phone, hash("from the phone")));
        // A send that failed is tried again the next time
        assert!(seen.news(laptop, b));
        seen.unsent(laptop, b);
        assert!(seen.news(laptop, b));
        seen.unsent(laptop, a);
        assert!(!seen.news(laptop, b), "an older failure doesn't undo a newer send");
    }

    #[test]
    fn what_linksy_put_there_is_not_a_copy() {
        let code = hash("482913 from a text message");
        assert!(!own(code));
        wrote("482913 from a text message");
        assert!(own(code));
        // Something else heard right after doesn't make it news: the two may arrive in any order
        assert!(!own(hash("copied by the person meanwhile")));
        assert!(own(code));
    }

    #[test]
    fn each_desktop_watches_its_own_way() {
        // choose(wayland, data_control, desktop, x_server)
        assert_eq!(choose(true, true, "KDE", true), Some(How::DataControl));
        assert_eq!(choose(true, true, "Hyprland", false), Some(How::DataControl));
        assert_eq!(choose(true, true, "sway", true), Some(How::DataControl));
        // GNOME has no data-control: through XWayland, when there is one
        assert_eq!(choose(true, false, "GNOME", true), Some(How::X11));
        assert_eq!(choose(true, false, "ubuntu:GNOME", true), Some(How::X11));
        assert_eq!(choose(true, false, "GNOME", false), None);
        // Another compositor without data-control isn't known to show X programs its clipboard
        assert_eq!(choose(true, false, "COSMIC", true), None);
        assert_eq!(choose(false, false, "XFCE", true), Some(How::X11));
        assert_eq!(choose(false, false, "", false), None);

        assert!(!x_server(None));
        assert!(!x_server(Some("")));
        assert!(!x_server(Some(":4999.0")), "no such socket");
        assert!(x_server(Some("somewhere:10.0")), "not a local socket: only trying tells");
    }

    #[test]
    fn the_switch_is_off_until_turned_on_and_kept_per_device() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clipboard.json");
        let (phone, laptop) = (device(1), device(2));
        let sync = SyncPrefs::load(path.clone());
        assert!(!sync.on(&phone) && !sync.on(&laptop));
        sync.set(phone, true).unwrap();
        assert!(sync.on(&phone) && !sync.on(&laptop));
        let mut heard = sync.heard.lock().unwrap().take().unwrap();
        assert!(matches!(heard.try_recv(), Ok(Note::Switched(id, true)) if id == phone));
        // Setting it to what it is tells nobody
        sync.set(phone, true).unwrap();
        assert!(heard.try_recv().is_err());

        let again = SyncPrefs::load(path.clone());
        assert!(again.on(&phone) && !again.on(&laptop), "kept across restarts");
        // Turned off while the phone is away: it's told when it next connects, once
        again.set(phone, false).unwrap();
        assert!(!again.on(&phone) && again.untold(&phone));
        assert!(SyncPrefs::load(path.clone()).untold(&phone));
        again.told(&phone);
        assert!(!again.untold(&phone));

        // A device that asks while its switch is off is said once, ever
        assert!(again.first_ask(&laptop));
        assert!(!again.first_ask(&laptop));
        assert!(!SyncPrefs::load(path.clone()).first_ask(&laptop));
        again.set(phone, true).unwrap();
        assert!(!again.first_ask(&phone), "nothing to offer: it's on");

        // Forgotten or paired anew: it starts off again
        again.forget(&phone);
        again.forget(&laptop);
        let fresh = SyncPrefs::load(path);
        assert!(!fresh.on(&phone));
        assert!(fresh.first_ask(&laptop));
    }

    #[cfg(unix)]
    #[test]
    fn the_switches_are_saved_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clipboard.json");
        SyncPrefs::load(path.clone()).set(device(1), true).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    /// Each copy on this session for ten seconds, by size only:
    /// `cargo test -p linksyd -- --ignored --nocapture hears_copies`
    #[test]
    #[ignore = "needs a desktop session"]
    fn hears_copies() {
        println!("this desktop: {:?}", how());
        let (notes, mut heard) = mpsc::unbounded_channel();
        let Some(_watch) = Watch::start(&notes) else { return println!("the clipboard can't be watched here") };
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until {
            match heard.try_recv() {
                Ok(Note::Copied(Some(text))) => println!("copied: text, {} bytes", text.len()),
                Ok(Note::Copied(None)) => println!("copied: nothing that may go"),
                Ok(Note::WatchEnded) => return println!("the watch ended"),
                _ => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    }

    /// What's on this session's clipboard, by kind and size only:
    /// `cargo test -p linksyd -- --ignored --nocapture reads_the_clipboard`
    #[test]
    #[ignore = "needs a desktop session"]
    fn reads_the_clipboard() {
        match read_local() {
            Some(Copied::Text(t)) => println!("clipboard: text, {} bytes", t.len()),
            Some(Copied::Files(f)) => println!("clipboard: {} files, first named {:?}", f.len(), f[0].file_name()),
            Some(Copied::Png(p)) => println!("clipboard: png, {} bytes, signature ok: {}", p.len(), p.starts_with(b"\x89PNG")),
            None => println!("clipboard: nothing"),
        }
    }
}
