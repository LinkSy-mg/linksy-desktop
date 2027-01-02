//! A running Linksy device: listens for peers, knows which paired devices are nearby, and
//! reports everything that happens as [`Event`]s.
//!
//! Connections are made on demand: sending something dials the device, and a connection
//! with nothing going on closes after [`Config::idle_after`], so idle devices exchange no
//! traffic at all. Presence comes from discovery alone. [`Config::stay_connected`] keeps
//! links up instead, for devices on mains power that want the lowest latency.
//!
//! Anything that needs the user's consent (pairing, incoming files) is surfaced as a
//! request event with an id, and waits until [`Node::respond`] is called or it times out.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::{AbortHandle, JoinSet};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::apps::{AppInfo, AppProbe, AppSend, DirectReady, MAX_APKS, MAX_PROBES, PreflightMsg, PreflightReply, ReceivedApp, is_apk, received_apps, valid_apps};
use crate::deck_layout::DeckLayouts;
use crate::deck_theme::DeckThemeDef;
use crate::discovery::{Announce, Discovery, DiscoveryEvent, DiscoveryKey};
use crate::error::{Error, Result, invalid, protocol};
use crate::identity::{DeviceInfo, DeviceKind, Fingerprint, Identity};
use crate::fs::FsCall;
use crate::gallery::GalleryCall;
use crate::invite::{self, Invite};
use crate::preflight::PreflightCall;
use crate::settings::Settings;
use crate::protocol::{Battery, CallState, ControlsChange, ControlsState, ConversationMessage, DeckAction, DeckRefusal, DeckState, DirectGroup, DirectStep, PluggedPhone, FsRequest, GalleryRequest, SmsMessage, SmsThread, MediaCommand, MediaState, RemoteNotification, VolumeState,
    FileEntry, Handshake, Intent, Message, PAIRING_VERSION, PROTOCOL_VERSION, RejectReason, SessionKind, SessionMsg, TransferMsg, read_msg,
    read_value, write_msg,
};
use crate::route::{DirectPlan, Rates, Route, SendPlan, Skip};
use crate::transfer::{self, Progress};
use crate::trust::{TrustStore, TrustedDevice};
use crate::tls;

const PAIR_TIMEOUT: Duration = Duration::from_secs(60);
const OFFER_TIMEOUT: Duration = Duration::from_secs(120);
/// Offers from one device within this of the first are asked about together.
const GATHER: Duration = Duration::from_secs(1);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Clipboard text limit; well under the protocol frame cap even after JSON escaping.
pub const MAX_CLIPBOARD: usize = 256 * 1024;
/// Most conversations or messages in one texting answer.
const MAX_SMS: u32 = 100;
/// Who one text may go to, and how long it may be, however a device asks.
const MAX_SMS_RECIPIENTS: usize = 10;
const MAX_SMS_NUMBER: usize = 64;
const MAX_SMS_TEXT: usize = 1600;
/// Largest file one device may put on another's clipboard.
const MAX_CLIPBOARD_FILE: u64 = 10 << 20;
/// How long a picture asked for with `request_snap` is taken without asking, and its largest size.
const SNAP_WAIT: Duration = Duration::from_secs(120);
const MAX_SNAP: u64 = 40 << 20;
/// Longest link accepted for "Open on PC".
const MAX_URL: usize = 8 * 1024;
/// Mirrored notifications: longest key, and largest icon (base64 of a 64 KiB PNG).
const MAX_KEY: usize = 1024;
const MAX_ICON: usize = 64 * 1024 * 4 / 3 + 4;
/// A device picture: 128 KiB, in base64.
const MAX_PICTURE: usize = 128 * 1024 * 4 / 3 + 4;
/// Most messages in a page of a conversation's history, and actions on a deck.
const MAX_PAGE: u32 = 200;
const MAX_DECK: usize = 500;
const MAX_TEXT: usize = 8192;
/// Most earlier messages a notification brings, the newest kept.
const MAX_HISTORY: usize = 50;
const EXPECTED_FOR: Duration = Duration::from_secs(600);
// Fifteen seconds. Fourteen felt rushed.
const RECONNECT_EVERY: Duration = Duration::from_secs(15);
/// Per-address dial budget. LAN handshakes take milliseconds; a dead address never answers.
const DIAL_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a pairing QR code stays valid.
const INVITE_TTL: Duration = Duration::from_secs(300);
/// The most files one offer may list: more than any real folder, fewer than a frame can hold.
const MAX_OFFER_FILES: usize = 20_000;

/// What an offer's files add up to; none when the sizes overflow (they were made to: the
/// sum would wrap to a small number that shows in the question and passes the room check).
fn total_size(files: &[FileEntry]) -> Option<u64> {
    files.iter().try_fold(0u64, |sum, f| sum.checked_add(f.size))
}

/// Pairings that may wait for the user's answer at the same time.
const PAIRINGS_AT_ONCE: usize = 2;

/// One of the few places for a pairing waiting on the user; given back when dropped.
struct PairingSlot<'a>(&'a std::sync::atomic::AtomicUsize);

impl<'a> PairingSlot<'a> {
    fn take(counter: &'a std::sync::atomic::AtomicUsize) -> Option<Self> {
        use std::sync::atomic::Ordering::SeqCst;
        if counter.fetch_add(1, SeqCst) >= PAIRINGS_AT_ONCE {
            counter.fetch_sub(1, SeqCst);
            return None;
        }
        Some(Self(counter))
    }
}

impl Drop for PairingSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}
/// A direct link (docs/protocol.md §4.17) that isn't up this long after it was asked for
/// has failed, and what waited for it goes the usual way. The first one between a realme
/// 15 Pro and a ThinkPad took 25 s: 16 to find each other, 9 to connect.
const DIRECT_SETUP: Duration = Duration::from_secs(45);
/// After a direct link with a device failed, transfers don't wait for another this long.
const DIRECT_RETRY: Duration = Duration::from_secs(600);
/// How long a direct link prepared for a send stays up unused, and the most a device may
/// ask the other to keep one for (`keep`, docs/protocol.md §4.22).
const WARM_KEEP: u32 = 90;
const MAX_KEEP: u32 = 180;
/// How long a device's app has to add to a preflight answer.
const PREFLIGHT_WAIT: Duration = Duration::from_millis(2500);
/// How often the away endpoint is checked against who could use it, and how long it stays
/// up once no one could.
const AWAY_CHECK: Duration = Duration::from_secs(60);
const AWAY_REST: Duration = Duration::from_secs(120);
/// A link that doesn't acknowledge a message this long after a network change is gone.
/// Phones in Wi-Fi power saving answer in well under a second.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long what must arrive waits for the other device to have it, on the network.
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(2);
/// A device whose link is kept and that doesn't answer is dialed less and less often, up to
/// this far apart, and this many times in all (about eighteen minutes).
const REDIAL_MAX: Duration = Duration::from_secs(300);
const REDIAL_TRIES: u32 = 8;
/// A kept link that ended is dialed again this soon: time for the other side to be done
/// closing it.
const REDIAL_SOON: Duration = Duration::from_millis(500);
/// The feature of a phone that mirrors its notifications (docs/protocol.md §4.5).
const MIRRORS: &str = "notifications";
/// Dialing a device seen on the network, away from home starts only this long after the
/// network did, which answers in milliseconds when it's there.
const AWAY_HEAD_START: Duration = Duration::from_secs(1);

#[derive(Clone, Debug)]
pub struct Config {
    /// Holds the device identity and the list of paired devices.
    pub data_dir: PathBuf,
    /// Where received files are saved.
    pub download_dir: PathBuf,
    /// The user chose `data_dir` (`--data-dir`): don't change the mode of one that exists.
    pub keep_data_dir_mode: bool,
    pub name: String,
    pub kind: DeviceKind,
    /// UDP port; 0 picks a free one.
    pub port: u16,
    pub bind: IpAddr,
    /// Advertise and browse with mDNS. Off in tests.
    pub discovery: bool,
    /// Keep paired devices connected all the time instead of connecting on demand.
    pub stay_connected: bool,
    /// Close a connection after this long with nothing going on (unless `stay_connected`).
    pub idle_after: Duration,
    /// The system other devices see ("linux", "android"…); the one built for by default.
    pub os: String,
    /// What this device can do for others, told in the handshake (see [`DeviceInfo::features`]).
    pub features: Vec<String>,
    /// Reach paired devices away from home (docs/protocol.md §4.13), through `relay` when the
    /// networks don't allow a direct path. Off in tests and by default; the setting
    /// `away` can still turn it off for the user.
    pub away: bool,
    pub relay: Option<String>,
    /// Transfers at least this big set up a direct link first when both devices can
    /// (docs/protocol.md §4.17); from away, an eighth of it.
    pub direct_min: u64,
    /// A direct link with nothing going on this long closes, so the phone stops hosting it.
    pub direct_idle: Duration,
    /// Room to leave free where files are received: an offer that would use more is
    /// declined at once, not started (§4.22).
    pub keep_free: u64,
}

impl Config {
    pub fn new(data_dir: PathBuf, download_dir: PathBuf, name: impl Into<String>) -> Self {
        Self {
            data_dir,
            download_dir,
            keep_data_dir_mode: false,
            name: name.into(),
            kind: DeviceKind::Desktop,
            port: 0,
            bind: IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            discovery: true,
            stay_connected: false,
            idle_after: Duration::from_secs(60),
            os: std::env::consts::OS.to_string(),
            features: Vec::new(),
            away: false,
            relay: None,
            direct_min: 256 << 20,
            direct_idle: Duration::from_secs(20),
            keep_free: 16 << 20,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Incoming,
    Outgoing,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    DeviceFound { device: DeviceInfo, addrs: Vec<SocketAddr> },
    DeviceLost { id: Fingerprint },
    Connected { device: DeviceInfo },
    Disconnected { id: Fingerprint },
    /// Show `code` and ask the user to confirm it matches the other screen. `older`: suggest
    /// updating the other device.
    PairingRequest {
        request: Uuid,
        device: DeviceInfo,
        code: String,
        incoming: bool,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        older: bool,
    },
    Paired { device: DeviceInfo },
    PairingFailed { device: DeviceInfo, reason: String },
    /// Ask the user whether to accept these files.
    TransferRequest {
        transfer: Uuid,
        from: DeviceInfo,
        files: Vec<FileEntry>,
        total: u64,
        /// The apps among the files, when they say what they are (§4.22).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        apps: Vec<AppInfo>,
    },
    /// `import`: photos a phone imports into this computer's pictures (no prompt).
    TransferStarted {
        transfer: Uuid,
        peer: DeviceInfo,
        direction: Direction,
        files: Vec<FileEntry>,
        total: u64,
        import: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        apps: Vec<AppInfo>,
    },
    TransferProgress { transfer: Uuid, bytes: u64, total: u64 },
    /// The route a transfer goes over (docs/protocol.md §4.22), on both ends. Sent once when
    /// the transfer starts; the sender sends one before that while it sets up a direct link
    /// (`setting_up_direct`: the transfer waits, up to 45 s), then the settled one, with
    /// `why_not_direct` when a link was tried and failed ("Wi-Fi is off") and it goes the
    /// usual way.
    TransferRoute {
        transfer: Uuid,
        route: Route,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        setting_up_direct: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        why_not_direct: Option<String>,
    },
    TransferComplete { transfer: Uuid, saved: Vec<PathBuf> },
    /// Apps arrived (after the `TransferComplete` of their transfer): each with the APKs it
    /// came in, to install together. Android still asks the user (§4.22).
    AppsReceived { transfer: Uuid, from: DeviceInfo, apps: Vec<ReceivedApp> },
    TransferFailed { transfer: Uuid, reason: String },
    SettingsChanged { settings: Settings },
    /// Ask the user whether `from` may start a media session (see their screen…).
    SessionRequest {
        request: Uuid,
        from: DeviceInfo,
        kind: SessionKind,
        #[serde(default)]
        from_away: bool,
    },
    /// `sharing`: this device is the one sharing (its screen, camera…).
    SessionStarted { session: Uuid, peer: DeviceInfo, kind: SessionKind, sharing: bool },
    SessionEnded { session: Uuid },
    Notification { from: DeviceInfo, title: String, body: String },
    /// A paired device changed its name.
    DeviceUpdated { device: DeviceInfo },
    /// A paired device shared its clipboard; front ends decide where it goes.
    Clipboard { from: DeviceInfo, text: String },
    /// A paired device asked to open a web link here (always `http` or `https`).
    OpenUrl { from: DeviceInfo, url: String },
    /// A paired device reported its battery (also in [`DeviceView::battery`]).
    Battery { from: DeviceInfo, battery: Battery },
    /// A paired device asks this one to ring so it can be found (`on`), or to stop.
    Ring { from: DeviceInfo, on: bool },
    /// A computer says which phones are plugged into it by USB (§4.11).
    UsbPlugged { from: DeviceInfo, phones: Vec<PluggedPhone> },
    /// A phone asks to use the cable (its `key` from [`Node::usb_plugged`]).
    UsbConnect { from: DeviceInfo, key: String },
    /// A paired device (a phone) shows a notification, new or changed (same `key`).
    NotificationPosted { from: DeviceInfo, notification: Box<RemoteNotification> },
    /// …and it's gone there; with `reply_kept`, its conversation can still be answered.
    NotificationRemoved { from: DeviceInfo, key: String, reply_kept: bool },
    /// Requests about this device's own notifications, from the device mirroring them.
    NotificationReply { from: DeviceInfo, key: String, text: String },
    NotificationAction { from: DeviceInfo, key: String, action: String },
    NotificationDismissed { from: DeviceInfo, key: String },
    /// A device's media players, newest snapshot (older ones are dropped here).
    MediaState { from: DeviceInfo, state: MediaState },
    /// A device asks to control one of this device's players.
    MediaCommand { from: DeviceInfo, player: String, command: MediaCommand },
    /// A device wants this one's `media_state` while connected (`on`), or no longer.
    MediaWatch { from: DeviceInfo, on: bool },
    /// A device's volume, newest (older ones are dropped here).
    VolumeState { from: DeviceInfo, state: VolumeState },
    /// A device asks to change this one's volume: `level` (0 to 1), `muted`, or both.
    VolumeSet { from: DeviceInfo, level: Option<f64>, muted: Option<bool> },
    /// A device wants this one's `volume_state` while connected (`on`), or no longer.
    VolumeWatch { from: DeviceInfo, on: bool },
    /// A phone's controls, newest (older ones are dropped here).
    ControlsState { from: DeviceInfo, state: ControlsState },
    /// A device asks to change some of this phone's controls (answer with `refuse_controls` for
    /// one that can't be).
    ControlsSet { from: DeviceInfo, change: ControlsChange },
    /// A device wants this one's `controls_state` while connected (`on`), or no longer.
    ControlsWatch { from: DeviceInfo, on: bool },
    /// A phone didn't change one of its controls, and says why.
    ControlsRefused { from: DeviceInfo, what: String, reason: String },
    /// A phone's call: ringing, answered, or over.
    CallState { from: DeviceInfo, state: CallState, contact: Option<String> },
    /// A device checked in ("still here").
    Heartbeat { from: DeviceInfo },
    /// A device wants this one to check in every `every_s` seconds (`on`), or no longer.
    HeartbeatWatch { from: DeviceInfo, on: bool, every_s: u32 },
    /// A camera this device uses (session `session`) says what it can do and how it's set.
    CameraState { from: DeviceInfo, session: Uuid, state: serde_json::Value },
    /// A device sent its picture (base64 JPEG or PNG) to show for it.
    Picture { from: DeviceInfo, image: String },
    /// A device asks where this one is (answer with `send_location` or `refuse_location`).
    LocateRequest { from: DeviceInfo },
    /// Where a device said it is.
    Location { from: DeviceInfo, lat: f64, lon: f64, accuracy_m: Option<f64>, at_ms: u64 },
    /// A device wouldn't or couldn't say where it is.
    LocationRefused { from: DeviceInfo, reason: String },
    /// A computer asks this phone to open its camera and send what it takes (answer with
    /// `refuse_snap` if it can't; else the picture goes out as an ordinary transfer).
    SnapRequest { from: DeviceInfo },
    /// A phone couldn't open its camera for a snap.
    SnapRefused { from: DeviceInfo, reason: String },
    /// A phone's display is turned this many degrees from its natural orientation (0, 90, 180
    /// or 270), while a computer controls its screen.
    ScreenRotation { from: DeviceInfo, degrees: u16 },
    /// A notification that came up on a computer, to show here too (docs/protocol.md §4.25).
    ComputerNotification { from: DeviceInfo, key: String, app: String, title: String, body: String, at_ms: u64 },
    /// A device asks which terminals run here for it (answer with `send_terminals`).
    TerminalListRequest { from: DeviceInfo },
    /// The terminals running on a device for this one.
    Terminals { from: DeviceInfo, list: Vec<crate::protocol::TerminalInfo> },
    /// A device wants this one's clipboard as it changes (`on`), or no longer.
    ClipboardWatch { from: DeviceInfo, on: bool },
    /// A paired device put a file on this one's clipboard (an image…): it's at `path`.
    ClipboardFile { from: DeviceInfo, path: PathBuf },
    /// Texting: what a computer asks of this phone…
    SmsListThreads { from: DeviceInfo, limit: u32 },
    SmsListMessages { from: DeviceInfo, thread: String, before_ms: Option<u64>, limit: u32 },
    SmsSend { from: DeviceInfo, client_id: String, to: Vec<String>, text: String },
    /// …and what a phone tells this computer.
    SmsThreads { from: DeviceInfo, threads: Vec<SmsThread> },
    SmsMessages { from: DeviceInfo, thread: String, messages: Vec<SmsMessage>, more: bool },
    SmsMessage { from: DeviceInfo, thread: String, message: SmsMessage },
    SmsSent { from: DeviceInfo, client_id: String, ok: bool, error: Option<String> },
    /// Direct links (docs/protocol.md §4.17). This device hosts one: set it up with this
    /// device (answer with [`Node::direct_send`], `invite` first). With `group` (both have
    /// `direct_group`), make a group with these credentials and send them in the `invite`.
    DirectWanted { id: Fingerprint, group: Option<DirectGroup> },
    /// A step from the other device, for what this device's app does next.
    Direct { from: DeviceInfo, step: DirectStep },
    /// The link is up: big transfers go over it.
    DirectLinked { id: Fingerprint },
    /// The link is gone, or never came: drop what this device set up for it.
    DirectEnded { id: Fingerprint, reason: Option<String> },
    /// A computer asks this phone for a conversation's older messages (§4.5)…
    InboxHistory { from: DeviceInfo, app: String, conversation: String, before_ms: u64, limit: u32 },
    /// …and the phone's answer.
    InboxHistoryPage { from: DeviceInfo, app: String, conversation: String, messages: Vec<ConversationMessage>, more: bool },
    /// A phone's photos changed (§4.18).
    GalleryChanged { from: DeviceInfo },
    /// A computer asks this phone to turn on `feature` (§4.21).
    TurnOnRequest { from: DeviceInfo, feature: String },
    /// A phone's deck (§4.19): it shows or stopped, an action to run; and what a computer
    /// offers it, with their state.
    DeckOpen { from: DeviceInfo },
    DeckClose { from: DeviceInfo },
    DeckRun { from: DeviceInfo, action: String, value: Option<f64> },
    DeckActions { from: DeviceInfo, actions: Vec<DeckAction> },
    DeckState { from: DeviceInfo, states: Vec<DeckState> },
    /// What a computer's gauges say (§4.28).
    DeckStats { from: DeviceInfo, stats: Vec<DeckState> },
    /// The layouts a computer keeps for this phone's deck (§4.20).
    DeckLayout { from: DeviceInfo, layouts: DeckLayouts },
    /// A phone saves the layouts it edited, made on `base_version` (§4.26).
    DeckLayoutSave { from: DeviceInfo, base_version: u64, layouts: DeckLayouts },
    /// A computer didn't save them (§4.26).
    DeckLayoutRefused { from: DeviceInfo, code: DeckRefusal, reason: String, version: u64 },
    /// A computer shows a theme on the open deck, or stops (§4.26).
    DeckThemeDraft { from: DeviceInfo, theme: Option<DeckThemeDef> },
}

/// A running media session: the stream pair, kept open (and the connection with it) until
/// dropped. Reports `SessionEnded` when dropped.
pub struct Session {
    pub id: Uuid,
    pub peer: DeviceInfo,
    pub kind: SessionKind,
    /// This device shares; the peer watches.
    pub sharing: bool,
    /// The size the other side's screen has, when it said (a second display's shape).
    pub size: Option<(u32, u32)>,
    /// The other side asked to pick the screen again (`choose`), not the one picked last time.
    pub choose: bool,
    pub send: quinn::SendStream,
    pub recv: quinn::RecvStream,
    _busy: Option<Busy>,
    events: broadcast::Sender<Event>,
}

/// A device wants a terminal here (docs/protocol.md §4.15). Whoever runs terminals (the daemon)
/// checks the code and its own rules and gives a [`Verdict`]; nothing is asked of the
/// user before that, so a wrong code never bothers them.
pub struct TerminalCall {
    pub request: Uuid,
    pub from: DeviceInfo,
    pub open: crate::protocol::TerminalOpen,
    verdict: tokio::sync::oneshot::Sender<Verdict>,
}

impl TerminalCall {
    pub fn answer(self, verdict: Verdict) {
        let _ = self.verdict.send(verdict);
    }
}

impl std::fmt::Debug for TerminalCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the code.
        f.debug_struct("TerminalCall").field("request", &self.request).field("from", &self.from.name).finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Open it now, as terminal `terminal` (new, or the one to reattach).
    Accept { terminal: String },
    /// Right code, but the user says yes first (`Event::SessionRequest`, kind `terminal`).
    Confirm { terminal: String },
    /// `off`, `code` (with the tries left), `locked`, `unsupported`.
    Decline { reason: String, tries_left: Option<u32> },
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.events.send(Event::SessionEnded { session: self.id });
    }
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session").field("id", &self.id).field("peer", &self.peer.name).field("kind", &self.kind).field("sharing", &self.sharing).finish()
    }
}

/// A device as the UI sees it: paired, nearby, or both.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeviceView {
    pub device: DeviceInfo,
    pub trusted: bool,
    pub connected: bool,
    pub nearby: bool,
    /// Last battery level the device reported since this one started, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub battery: Option<Battery>,
    /// Connected through a USB cable (docs/protocol.md §4.11) rather than the network.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub usb: bool,
    /// Connected over Bluetooth (docs/protocol.md §4.30).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub bluetooth: bool,
    /// Connected away from home, over the internet (docs/protocol.md §4.13).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub away: bool,
    /// Away from home: whether its packets go through the relay (slower) or straight
    /// between the two. None while that isn't known, and when it isn't away.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub away_relay: Option<bool>,
    /// A direct link (Wi-Fi Direct, §4.17) to it is up: big transfers go over it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub direct: bool,
    /// Everything is allowed from away for it (screens, files, camera…), not only the
    /// small things.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub away_all: bool,
    /// Until when it may connect from away (seconds since the epoch): a week after it was
    /// last on the same network or cable. None for devices not paired, while away from
    /// home is off, or before the two have met on the same network.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub away_until: Option<u64>,
    /// Files from it are accepted without asking.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub auto_accept: bool,
    /// It sees the screen without asking, except from away.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_screen: bool,
    /// It controls this computer (pointer, keyboard) without asking, except from away.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_control: bool,
    /// Round trip to it while connected, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u32>,
}

/// How a connection reaches the other device, by the address it comes from: bridges
/// (docs/protocol.md §4.11, §4.13) deliver their packets from this computer itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Link {
    /// Bluetooth (docs/protocol.md §4.30): slow, so anything else replaces it.
    Bluetooth,
    /// Over the internet (an away bridge on 127.0.0.2): the last resort.
    Away,
    /// The same network.
    Lan,
    /// A USB cable (a bridge on another loopback address): the best.
    Usb,
}

/// Sessions that carry video or sound: more than Bluetooth can.
fn too_much_for_bluetooth(kind: SessionKind) -> bool {
    matches!(kind, SessionKind::Screen | SessionKind::Control | SessionKind::Display | SessionKind::Camera | SessionKind::Microphone)
}

/// Whether a text's recipients and body are within what one text may carry.
fn sms_fits(to: &[String], text: &str) -> bool {
    to.len() <= MAX_SMS_RECIPIENTS && to.iter().all(|n| !n.trim().is_empty() && n.chars().count() <= MAX_SMS_NUMBER) && text.chars().count() <= MAX_SMS_TEXT
}

// TODO: change this function name. link_of is doing its best.
pub fn link_of(addr: SocketAddr) -> Link {
    match addr.ip().to_canonical() {
        std::net::IpAddr::V4(ip) if ip == crate::away::AWAY_IP => Link::Away,
        #[cfg(target_os = "macos")]
        std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST) => Link::Away,
        std::net::IpAddr::V4(ip) if ip == crate::cable::BLUETOOTH_IP => Link::Bluetooth,
        ip if ip.is_loopback() => Link::Usb,
        _ => Link::Lan,
    }
}

/// Whether `me` and `peer` keep a link on `link` open with nothing going on: a phone that
/// mirrors its notifications and the computer they show on, so one shows the moment it is
/// posted instead of after a dial, and the devices in `kept`.
fn keeps_link(me: &DeviceInfo, peer: &DeviceInfo, link: Link, kept: &HashSet<Fingerprint>) -> bool {
    let computer = |d: &DeviceInfo| matches!(d.kind, DeviceKind::Desktop | DeviceKind::Laptop);
    let mirrors = |d: &DeviceInfo| d.features.iter().any(|f| f == MIRRORS);
    link != Link::Away && ((mirrors(peer) && computer(me)) || (mirrors(me) && computer(peer)) || kept.contains(&peer.id))
}

/// A connection that arrives through a USB bridge (docs/protocol.md §4.11).
pub fn over_usb(addr: SocketAddr) -> bool {
    link_of(addr) == Link::Usb
}

struct Peer {
    conn: quinn::Connection,
    device: DeviceInfo,
    /// Who opened this connection; used to break ties when both sides dial at once.
    dialer: Fingerprint,
    activity: Arc<Activity>,
    /// The other side keeps links open; don't close this one for being idle.
    peer_stays: bool,
}

/// A direct link being set up (docs/protocol.md §4.17): which attempt, and where its
/// outcome (up or not) goes.
struct Attempt {
    n: usize,
    outcome: watch::Sender<Option<bool>>,
    since: Instant,
}

/// A direct link's connection to a device (docs/protocol.md §4.17), beside the usual one.
struct Lane {
    conn: quinn::Connection,
    activity: Arc<Activity>,
}

/// What a connection is doing, so idle ones can be closed.
struct Activity {
    /// Transfers and prompts in progress.
    busy: AtomicUsize,
    last: Mutex<Instant>,
}

impl Activity {
    fn new() -> Arc<Self> {
        Arc::new(Self { busy: AtomicUsize::new(0), last: Mutex::new(Instant::now()) })
    }

    fn touch(&self) {
        *self.last.lock().unwrap() = Instant::now();
    }

    fn idle_for(&self) -> Option<Duration> {
        (self.busy.load(Ordering::SeqCst) == 0).then(|| self.last.lock().unwrap().elapsed())
    }

    fn hold(self: &Arc<Self>) -> Busy {
        self.busy.fetch_add(1, Ordering::SeqCst);
        Busy(self.clone())
    }
}

/// Keeps a connection open while alive.
struct Busy(Arc<Activity>);

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.touch();
        self.0.busy.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Offers from one device waiting to be shown as one prompt: their files so far, and
/// where the answer goes for the ones that joined the first.
struct Gathering {
    files: Vec<FileEntry>,
    apps: Vec<AppInfo>,
    answer: watch::Sender<Option<bool>>,
}

/// What a send is made of: paths as they are, files under names of the sender's choosing,
/// and the apps among them.
#[derive(Default)]
struct Items {
    paths: Vec<PathBuf>,
    named: Vec<(PathBuf, String)>,
    apps: Vec<AppInfo>,
}

impl Items {
    fn paths(paths: Vec<PathBuf>) -> Self {
        Self { paths, ..Self::default() }
    }
}

/// An APK's name in the offer: its own, with anything odd made safe, and different from
/// the others of its app (`names`).
fn apk_name(path: &std::path::Path, names: &mut std::collections::HashSet<String>) -> Option<String> {
    let raw = path.file_name()?.to_str()?;
    let clean: String = raw.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+') { c } else { '_' }).collect();
    if !is_apk(&clean) {
        return None;
    }
    let stem = &clean[..clean.len() - 4];
    let mut name = clean.clone();
    let mut n = 1;
    while !names.insert(name.clone()) {
        n += 1;
        name = format!("{stem}_{n}.apk");
    }
    Some(name)
}

struct Inner {
    id: Fingerprint,
    info: Mutex<DeviceInfo>,
    config: Config,
    settings: Mutex<Settings>,
    endpoint: quinn::Endpoint,
    trust: Mutex<TrustStore>,
    peers: Mutex<HashMap<Fingerprint, Peer>>,
    nearby: Mutex<HashMap<Fingerprint, (DeviceInfo, Vec<SocketAddr>)>>,
    pending: Mutex<HashMap<Uuid, oneshot::Sender<bool>>>,
    transfers: Mutex<HashMap<Uuid, AbortHandle>>,
    events: broadcast::Sender<Event>,
    discovery: Mutex<Option<Discovery>>,
    /// What this device's private discovery tags are made from (docs/protocol.md §4.16).
    discovery_key: Mutex<DiscoveryKey>,
    /// One dial at a time per device, so concurrent sends share a connection.
    dialing: Mutex<HashMap<Fingerprint, Arc<tokio::sync::Mutex<()>>>>,
    /// Devices whose link the app wants kept open ([`Node::keep_link`]).
    kept: Mutex<HashSet<Fingerprint>>,
    /// Dials of a kept link that failed in a row, and when the next one is due (none: not
    /// until something changes).
    redial: Mutex<HashMap<Fingerprint, (u32, Option<Instant>)>>,
    /// Offers being gathered into one prompt, per device.
    gathering: Mutex<HashMap<Fingerprint, Gathering>>,
    /// Accepted incoming sessions, for whoever runs the media side (the daemon).
    sessions: Mutex<Option<mpsc::UnboundedReceiver<Session>>>,
    sessions_tx: mpsc::UnboundedSender<Session>,
    /// File requests from other devices, for whoever serves this device's files (phones).
    fs: Mutex<Option<mpsc::UnboundedReceiver<FsCall>>>,
    fs_tx: mpsc::UnboundedSender<FsCall>,
    /// Gallery requests, for whoever serves this device's photos (phones).
    gallery: Mutex<Option<mpsc::UnboundedReceiver<GalleryCall>>>,
    gallery_tx: mpsc::UnboundedSender<GalleryCall>,
    /// Preflights from other devices, for the app to add what only it knows (§4.22).
    preflight: Mutex<Option<mpsc::UnboundedReceiver<PreflightCall>>>,
    preflight_tx: mpsc::UnboundedSender<PreflightCall>,
    /// Transfers this device asked for (photos from a gallery), taken without asking into
    /// their folder: by id, from whom, where, and since when.
    expected: Mutex<HashMap<Uuid, (Fingerprint, PathBuf, Instant)>>,
    /// Phones asked for a snap, and until when their picture is taken without asking.
    snap_wait: Mutex<HashMap<Fingerprint, Instant>>,
    /// Terminal requests, for whoever runs terminals (the daemon on a computer).
    terminals: Mutex<Option<mpsc::UnboundedReceiver<TerminalCall>>>,
    terminals_tx: mpsc::UnboundedSender<TerminalCall>,
    /// Session requests answered "this device can't do that", not "no".
    unsupported: Mutex<std::collections::HashSet<Uuid>>,
    /// Screen sizes to give with an accept (a second display shown here).
    session_sizes: Mutex<HashMap<Uuid, (u32, u32)>>,
    /// The token of the pairing QR code on screen, and when it expires.
    invite: Mutex<Option<(String, Instant)>>,
    /// Until when a phone on the cable may pair (the user asked for the cable).
    cable_pairing: Mutex<Option<Instant>>,
    /// Pairings waiting for the user's yes or no: only a couple at a time.
    pairing_pending: std::sync::atomic::AtomicUsize,
    /// Where imported photos go (a folder per device inside it); `None` refuses imports.
    import_dir: Mutex<Option<PathBuf>>,
    /// Each paired device's last reported battery.
    batteries: Mutex<HashMap<Fingerprint, Battery>>,
    /// The newest media snapshot `seq` seen from each device.
    media_seq: Mutex<HashMap<Fingerprint, u64>>,
    /// The same for volume.
    volume_seq: Mutex<HashMap<Fingerprint, u64>>,
    /// The same for a phone's controls.
    controls_seq: Mutex<HashMap<Fingerprint, u64>>,
    /// The channel (MHz) of this computer's Wi-Fi, told to a host asked for a direct link.
    wifi_frequency: Mutex<Option<u32>>,
    /// Away from home, when on (docs/protocol.md §4.13).
    away: Mutex<Option<Arc<crate::away::Away>>>,
    /// Direct links up, for big transfers (docs/protocol.md §4.17).
    lanes: Mutex<HashMap<Fingerprint, Lane>>,
    /// Direct links being set up.
    direct: Mutex<HashMap<Fingerprint, Attempt>>,
    direct_attempts: AtomicUsize,
    /// When a direct link with a device last failed, and why.
    direct_failed: Mutex<HashMap<Fingerprint, (Instant, String)>>,
    /// How fast each route to a device has been, and how long direct links took (§4.22).
    rates: Mutex<HashMap<Fingerprint, Rates>>,
}

#[derive(Clone)]
pub struct Node {
    inner: Arc<Inner>,
}

impl Node {
    pub async fn start(config: Config) -> Result<Self> {
        crate::identity::create_private_dir(&config.data_dir, config.keep_data_dir_mode)?;
        let identity = Identity::load_or_create(&config.data_dir)?;
        let trust = TrustStore::load(config.data_dir.join("trusted.json"))?;
        let settings = Settings::load(&config.data_dir.join("settings.json"), &config)?;
        let discovery_key = crate::discovery::load_or_create_key(&config.data_dir)?;
        let info = DeviceInfo {
            id: identity.fingerprint,
            name: settings.name.clone(),
            kind: config.kind,
            os: config.os.clone(),
            features: config.features.clone(),
            away: None,
        };

        let endpoint = bind_endpoint(&identity, SocketAddr::new(config.bind, config.port))?;
        let (events, _) = broadcast::channel(1024);
        let (sessions_tx, sessions) = mpsc::unbounded_channel();
        let (fs_tx, fs) = mpsc::unbounded_channel();
        let (gallery_tx, gallery) = mpsc::unbounded_channel();
        let (preflight_tx, preflight) = mpsc::unbounded_channel();
        let (terminals_tx, terminals) = mpsc::unbounded_channel();
        let node = Self {
            inner: Arc::new(Inner {
                id: info.id,
                info: Mutex::new(info),
                config,
                settings: Mutex::new(settings),
                endpoint,
                trust: Mutex::new(trust),
                peers: Mutex::new(HashMap::new()),
                nearby: Mutex::new(HashMap::new()),
                pending: Mutex::new(HashMap::new()),
                transfers: Mutex::new(HashMap::new()),
                events,
                discovery: Mutex::new(None),
                discovery_key: Mutex::new(discovery_key),
                cable_pairing: Mutex::new(None),
                pairing_pending: std::sync::atomic::AtomicUsize::new(0),
                dialing: Mutex::new(HashMap::new()),
                kept: Mutex::default(),
                redial: Mutex::default(),
                gathering: Mutex::default(),
                invite: Mutex::new(None),
                import_dir: Mutex::default(),
                batteries: Mutex::default(),
                media_seq: Mutex::default(),
                volume_seq: Mutex::default(),
                controls_seq: Mutex::default(),
                wifi_frequency: Mutex::default(),
                sessions: Mutex::new(Some(sessions)),
                sessions_tx,
                fs: Mutex::new(Some(fs)),
                fs_tx,
                gallery: Mutex::new(Some(gallery)),
                gallery_tx,
                preflight: Mutex::new(Some(preflight)),
                preflight_tx,
                expected: Mutex::default(),
                snap_wait: Mutex::default(),
                terminals: Mutex::new(Some(terminals)),
                terminals_tx,
                unsupported: Mutex::new(Default::default()),
                session_sizes: Mutex::default(),
                away: Mutex::new(None),
                lanes: Mutex::default(),
                direct: Mutex::default(),
                direct_attempts: AtomicUsize::new(0),
                direct_failed: Mutex::default(),
                rates: Mutex::default(),
            }),
        };

        tokio::spawn(node.clone().accept_loop());
        if node.inner.config.discovery {
            let (tx, rx) = mpsc::unbounded_channel();
            let d = Discovery::start(node.announce(), node.local_addr()?.port(), tx)?;
            *node.inner.discovery.lock().unwrap() = Some(d);
            tokio::spawn(node.clone().discovery_loop(rx));
        }
        tokio::spawn(node.clone().reconnect_loop());
        tokio::spawn(node.clone().idle_loop());
        if node.inner.config.away {
            if node.away_needed() {
                node.start_away().await;
            } else {
                node.rest_away();
            }
            tokio::spawn(node.clone().away_loop());
        }
        info!(id = %node.inner.id.short(), addr = %node.local_addr()?, "linksy node started");
        Ok(node)
    }

    pub fn info(&self) -> DeviceInfo {
        self.inner.info.lock().unwrap().clone()
    }

    pub fn settings(&self) -> Settings {
        self.inner.settings.lock().unwrap().clone()
    }

    /// Apply and save new settings. A new name is announced to the network right away.
    pub async fn update_settings(&self, new: Settings) -> Result<Settings> {
        let new = tokio::task::spawn_blocking(move || new.validated()).await.map_err(|e| protocol(e.to_string()))??;
        let old = self.settings();
        if new == old {
            return Ok(new);
        }
        new.save(&self.inner.config.data_dir.join("settings.json"), &self.inner.config)?;
        *self.inner.settings.lock().unwrap() = new.clone();
        if new.name != old.name {
            let info = {
                let mut info = self.inner.info.lock().unwrap();
                info.name = new.name.clone();
                info.clone()
            };
            self.rediscover();
            self.tell_connected(Message::Renamed { name: info.name });
        }
        if new.stay_connected && !old.stay_connected {
            self.reconnect_all();
        }
        self.emit(Event::SettingsChanged { settings: new.clone() });
        Ok(new)
    }

    /// Change what this device announces it can do (§4.10), such as `notifications` when the
    /// user turns them on. Connected devices hear it right away.
    pub async fn set_features(&self, features: Vec<String>) {
        {
            let mut info = self.inner.info.lock().unwrap();
            if info.features == features {
                return;
            }
            info.features = features.clone();
        }
        self.tell_connected(Message::Features { features });
    }

    /// Connected devices hear `msg` now; others get the news at their next handshake.
    fn tell_connected(&self, msg: Message) {
        let live: Vec<quinn::Connection> = self.inner.peers.lock().unwrap().values().map(|p| p.conn.clone()).collect();
        for conn in live {
            let msg = msg.clone();
            tokio::spawn(async move {
                if let Ok(mut s) = conn.open_uni().await {
                    let _ = write_msg(&mut s, &msg).await;
                    let _ = s.finish();
                }
            });
        }
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.inner.endpoint.local_addr()?)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.inner.events.subscribe()
    }

    pub fn trusted(&self) -> Vec<TrustedDevice> {
        self.inner.trust.lock().unwrap().list()
    }

    /// Paired and nearby devices, merged.
    pub fn devices(&self) -> Vec<DeviceView> {
        let away_on = self.inner.config.away && self.settings().away;
        let trust = self.inner.trust.lock().unwrap();
        let peers = self.inner.peers.lock().unwrap();
        let nearby = self.inner.nearby.lock().unwrap();
        let batteries = self.inner.batteries.lock().unwrap();
        let bridges = self.inner.away.lock().unwrap().clone();
        let lanes: std::collections::HashSet<Fingerprint> = self.inner.lanes.lock().unwrap().iter().filter(|(_, l)| l.conn.close_reason().is_none()).map(|(id, _)| *id).collect();
        let mut out: Vec<DeviceView> = trust
            .list()
            .into_iter()
            .map(|t| DeviceView {
                battery: batteries.get(&t.device.id).copied(),
                connected: peers.contains_key(&t.device.id),
                usb: peers.get(&t.device.id).is_some_and(|p| link_of(p.conn.remote_address()) == Link::Usb),
                bluetooth: peers.get(&t.device.id).is_some_and(|p| link_of(p.conn.remote_address()) == Link::Bluetooth),
                away: peers.get(&t.device.id).is_some_and(|p| link_of(p.conn.remote_address()) == Link::Away),
                away_relay: peers.get(&t.device.id).map(|p| p.conn.remote_address()).filter(|a| link_of(*a) == Link::Away).and_then(|a| bridges.as_ref().and_then(|b| b.relayed(a))),
                direct: lanes.contains(&t.device.id),
                away_all: t.away_all,
                auto_accept: t.auto_accept,
                allow_screen: t.allow_screen,
                allow_control: t.allow_control,
                latency_ms: peers.get(&t.device.id).map(|p| p.conn.rtt().as_millis().min(u32::MAX as u128) as u32),
                // Only once each knows how to reach the other away.
                away_until: (away_on && t.device.away.is_some()).then(|| t.lease_until()),
                nearby: nearby.contains_key(&t.device.id),
                // Newest name we know: the live connection, then the network announcement
                // (which doesn't carry features: those come from the last handshake).
                device: {
                    let mut d = peers
                        .get(&t.device.id)
                        .map(|p| p.device.clone())
                        .or_else(|| nearby.get(&t.device.id).map(|(d, _)| d.clone()))
                        .unwrap_or_else(|| t.device.clone());
                    if d.features.is_empty() {
                        d.features = t.device.features;
                    }
                    d
                },
                trusted: true,
            })
            .collect();
        for (id, (device, _)) in nearby.iter() {
            if !trust.contains(id) {
                out.push(DeviceView { device: device.clone(), trusted: false, connected: false, nearby: true, battery: None, usb: false, bluetooth: false, away: false, away_relay: None, direct: false, away_all: false, away_until: None, auto_accept: false, allow_screen: false, allow_control: false, latency_ms: None });
            }
        }
        // Paired and reachable first, then devices to pair, then paired ones that are away.
        let rank = |d: &DeviceView| match (d.trusted, d.connected || d.nearby) {
            (true, true) => 0,
            (false, _) => 1,
            (true, false) => 2,
        };
        out.sort_by(|a, b| (rank(a), &a.device.name).cmp(&(rank(b), &b.device.name)));
        out
    }

    /// Turn down a session request because this device can't do that kind of session (a
    /// phone asked to be controlled, say). The requester learns it's unsupported rather
    /// than declined. Returns false if the request already expired.
    pub fn decline_unsupported(&self, request: Uuid) -> bool {
        self.inner.unsupported.lock().unwrap().insert(request);
        self.respond(request, false)
    }

    /// Answer a pairing or transfer request. Returns false if it already expired.
    /// Accept a `display` session giving this device's screen size (landscape), so the
    /// second display comes in its shape. Otherwise like [`Node::respond`].
    pub fn respond_session(&self, request: Uuid, accept: bool, size: Option<(u32, u32)>) -> bool {
        if let (true, Some(size)) = (accept, size) {
            self.inner.session_sizes.lock().unwrap().insert(request, size);
        }
        self.respond(request, accept)
    }

    pub fn respond(&self, request: Uuid, accept: bool) -> bool {
        match self.inner.pending.lock().unwrap().remove(&request) {
            Some(tx) => tx.send(accept).is_ok(),
            None => false,
        }
    }

    /// Whether a pairing, transfer or session request still waits for an answer.
    pub fn is_pending(&self, request: Uuid) -> bool {
        self.inner.pending.lock().unwrap().contains_key(&request)
    }

    /// The address a paired device was last reached at, if it ever was.
    pub fn last_address(&self, id: &Fingerprint) -> Option<SocketAddr> {
        self.inner.trust.lock().unwrap().get(id).and_then(|t| t.last_addr)
    }

    /// Reconnect to an already paired device at a known address.
    pub async fn connect(&self, addr: SocketAddr) -> Result<DeviceInfo> {
        self.dial(addr, Intent::Connect).await
    }

    /// Pair with the device at `addr`. Resolves once both users confirmed the code.
    pub async fn pair(&self, addr: SocketAddr) -> Result<DeviceInfo> {
        self.dial(addr, Intent::Pair).await
    }

    /// Reach the device at an address someone typed in: reconnect when it is already paired
    /// (a phone on another subnet of the same home, which discovery never crosses), else pair.
    pub async fn connect_or_pair(&self, addr: SocketAddr) -> Result<DeviceInfo> {
        match self.connect(addr).await {
            Err(Error::NotPaired) => self.pair(addr).await,
            other => other,
        }
    }

    /// Pair with a device found by discovery.
    pub async fn pair_device(&self, id: Fingerprint) -> Result<DeviceInfo> {
        let addrs = self.nearby_addrs(&id);
        let mut last = Error::Unreachable;
        for addr in addrs {
            match self.pair(addr).await {
                Ok(d) => return Ok(d),
                Err(e @ Error::Declined) => return Err(e),
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    /// A pairing invite for a QR code: whoever scans it and connects within five minutes
    /// pairs without comparing codes. One at a time; a new one replaces the old.
    pub fn create_invite(&self) -> Result<Invite> {
        let port = self.local_addr()?.port();
        // Container and VM bridges only reach this machine; they'd just bloat the QR code.
        const VIRTUAL: [&str; 10] = ["docker", "br-", "veth", "virbr", "lxc", "lxd", "podman", "cni", "vmnet", "vboxnet"];
        let mut addrs: Vec<(u8, SocketAddr)> = if_addrs::get_if_addrs()?
            .into_iter()
            .filter(|i| !i.is_loopback() && !VIRTUAL.iter().any(|v| i.name.starts_with(v)))
            .map(|i| i.ip())
            // Link-local IPv6 needs an interface scope the other device can't know.
            .filter(|ip| !matches!(ip, IpAddr::V6(v6) if v6.segments()[0] & 0xffc0 == 0xfe80))
            .map(|ip| {
                // Home and office LANs first, then other IPv4 (VPNs), then IPv6.
                let rank = match ip {
                    IpAddr::V4(v4) if v4.is_private() => 0,
                    IpAddr::V4(_) => 1,
                    IpAddr::V6(_) => 2,
                };
                (rank, SocketAddr::new(ip, port))
            })
            .collect();
        addrs.sort();
        addrs.dedup();
        let addrs: Vec<SocketAddr> = addrs.into_iter().map(|(_, a)| a).take(4).collect();
        if addrs.is_empty() {
            return Err(invalid("this device isn't connected to a network"));
        }
        let token = self.open_pairing();
        Ok(Invite { id: self.inner.id, name: self.info().name, addrs, token })
    }

    /// Open pairing for five minutes: this device is findable by strangers, and only now does
    /// it answer a stranger who wants to pair (with the code, or the token this returns).
    /// Otherwise any device on the network could put a "Pair with…?" prompt in front of the
    /// user at any time. Closed again by [`Node::cancel_invite`], or when a QR code is scanned.
    pub fn open_pairing(&self) -> String {
        let token = Uuid::new_v4().simple().to_string();
        *self.inner.invite.lock().unwrap() = Some((token.clone(), Instant::now() + INVITE_TTL));
        // Findable by strangers while the code is on screen (pairing mode)
        self.rediscover();
        token
    }

    /// A phone may pair over the cable for the next two minutes: the user asked for the cable.
    /// Nothing else changes: the computer is no more findable than before.
    pub fn allow_cable_pairing(&self) {
        *self.inner.cable_pairing.lock().unwrap() = Some(Instant::now() + Duration::from_secs(120));
    }

    /// Whether pairing is open (see [`Node::open_pairing`]) to a device that arrives over `link`.
    fn pairing_open(&self, link: Link) -> bool {
        let now = Instant::now();
        self.inner.invite.lock().unwrap().as_ref().is_some_and(|(_, until)| now < *until)
            || (link == Link::Usb && self.inner.cable_pairing.lock().unwrap().is_some_and(|until| now < until))
    }

    /// Stop accepting the current invite (the QR code was closed).
    pub fn cancel_invite(&self) {
        self.inner.invite.lock().unwrap().take();
        self.rediscover();
    }

    /// Pair with the device whose invite (QR code) was scanned.
    pub async fn pair_with_invite(&self, uri: &str) -> Result<DeviceInfo> {
        let invite = Invite::parse(uri)?;
        if invite.id == self.inner.id {
            return Err(invalid("that's this device's own code"));
        }
        let conn = self.race_connect(&invite.addrs, &invite.id).await?;
        tokio::time::timeout(PAIR_TIMEOUT, self.handshake(conn, Intent::Pair, Some(invite.token))).await.map_err(|_| Error::Timeout)?
    }

    /// Use up the current invite if `token` is its token.
    fn redeem_invite(&self, token: &str) -> bool {
        let mut slot = self.inner.invite.lock().unwrap();
        match slot.as_ref() {
            Some((t, expires)) if Instant::now() < *expires && invite::same_token(t, token) => {
                slot.take();
                true
            }
            _ => false,
        }
    }

    pub fn forget(&self, id: &Fingerprint) -> Result<bool> {
        if let Some(p) = self.inner.peers.lock().unwrap().remove(id) {
            p.conn.close(0u32.into(), b"forgotten");
        }
        let removed = self.inner.trust.lock().unwrap().remove(id)?;
        if removed {
            // A new discovery key, so the forgotten device can't keep recognising this one.
            // Connected devices get it now, the others at their next connection.
            *self.inner.discovery_key.lock().unwrap() = crate::discovery::new_key(&self.inner.config.data_dir)?;
            self.rediscover();
            let live: Vec<quinn::Connection> = self.inner.peers.lock().unwrap().values().map(|p| p.conn.clone()).collect();
            for conn in live {
                self.send_discovery_key(conn);
            }
        }
        Ok(removed)
    }

    pub async fn notify(&self, to: &Fingerprint, title: &str, body: &str) -> Result<()> {
        self.send_message(to, &Message::Notify { title: title.into(), body: body.into() }).await
    }

    /// Tell a computer how far this phone's display is turned from its natural orientation, so
    /// it puts taps where they belong. Only 0, 90, 180 and 270.
    pub async fn send_screen_rotation(&self, to: &Fingerprint, degrees: u16) -> Result<()> {
        if degrees >= 360 || !degrees.is_multiple_of(90) {
            return Err(Error::Protocol("a rotation is 0, 90, 180 or 270 degrees".into()));
        }
        self.send_message(to, &Message::ScreenRotation { degrees }).await
    }

    /// Show a notification of this computer on a phone (`computer_notifications`, §4.25). The
    /// texts are cut to what a notification holds.
    pub async fn send_computer_notification(&self, to: &Fingerprint, key: &str, app: &str, title: &str, body: &str, at_ms: u64) -> Result<()> {
        let cut = |s: &str, n: usize| s.chars().take(n).collect::<String>();
        self.deliver(to, &Message::ComputerNotification { key: cut(key, 80), app: cut(app, 80), title: cut(title, 200), body: cut(body, 1000), at_ms }, true).await
    }

    /// Share clipboard text with a connected device.
    pub async fn send_clipboard(&self, to: &Fingerprint, text: &str) -> Result<()> {
        if text.is_empty() {
            return Err(invalid("the clipboard is empty"));
        }
        if text.len() > MAX_CLIPBOARD {
            return Err(invalid("clipboard text is too large, send it as a file instead"));
        }
        self.deliver(to, &Message::Clipboard { text: text.into() }, true).await
    }

    /// Ask a connected device to open a web link in its browser.
    pub async fn open_url(&self, to: &Fingerprint, url: &str) -> Result<()> {
        let url = url.trim();
        if !is_web_link(url) {
            return Err(invalid("only http:// and https:// links can be opened"));
        }
        self.send_message(to, &Message::OpenUrl { url: url.into() }).await
    }

    /// Tell a connected device this one's battery level (phones: on connecting, and when it
    /// changes by a few percent or starts or stops charging).
    pub async fn send_battery(&self, to: &Fingerprint, battery: Battery) -> Result<()> {
        if battery.level > 100 {
            return Err(invalid("battery level is a percentage"));
        }
        self.send_message(to, &Message::Battery(battery)).await
    }

    /// Computers: tell a phone which phones are plugged in by USB (§4.11).
    pub async fn usb_plugged(&self, to: &Fingerprint, phones: Vec<PluggedPhone>) -> Result<()> {
        self.send_message(to, &Message::UsbPlugged { phones }).await
    }

    /// Phones: ask the computer to use the cable for the plugged-in phone `key`.
    pub async fn usb_connect(&self, to: &Fingerprint, key: &str) -> Result<()> {
        self.send_message(to, &Message::UsbConnect { key: key.into() }).await
    }

    /// Make a device ring so it can be found, or stop it ringing.
    pub async fn ring(&self, to: &Fingerprint, on: bool) -> Result<()> {
        self.send_message(to, if on { &Message::Ring } else { &Message::RingStop }).await
    }

    /// Mirror one of this device's notifications to a connected device (phones).
    pub async fn post_notification(&self, to: &Fingerprint, mut notification: RemoteNotification) -> Result<()> {
        if notification.key.is_empty() || notification.key.len() > MAX_KEY {
            return Err(invalid("notification key must be 1 to 1024 bytes"));
        }
        if notification.icon.as_ref().is_some_and(|i| i.len() > MAX_ICON) {
            return Err(invalid("notification icon is too large"));
        }
        if notification.picture.as_ref().is_some_and(|p| p.len() > MAX_ICON) {
            notification.picture = None;
        }
        self.deliver(to, &Message::NotificationPosted(Box::new(notification)), true).await
    }

    /// The mirrored notification `key` is gone here, but its conversation can still be
    /// answered through `notification_reply`.
    pub async fn remove_notification_reply_kept(&self, to: &Fingerprint, key: &str) -> Result<()> {
        self.deliver(to, &Message::NotificationRemoved { key: key.into(), reply_kept: true }, true).await
    }

    /// Ask a phone for a conversation's messages older than `before_ms` (§4.5).
    pub async fn inbox_history(&self, to: &Fingerprint, app: &str, conversation: &str, before_ms: u64, limit: u32) -> Result<()> {
        let msg = Message::InboxHistory { app: app.into(), conversation: conversation.into(), before_ms, limit: limit.min(MAX_PAGE) };
        self.send_message(to, &msg).await
    }

    /// Answer [`Event::InboxHistory`] with what this phone kept, oldest first.
    pub async fn inbox_history_page(&self, to: &Fingerprint, app: &str, conversation: &str, messages: Vec<ConversationMessage>, more: bool) -> Result<()> {
        self.send_message(to, &Message::InboxHistoryPage { app: app.into(), conversation: conversation.into(), messages, more }).await
    }

    /// This phone's photos changed (§4.18).
    pub async fn gallery_changed(&self, to: &Fingerprint) -> Result<()> {
        self.send_message(to, &Message::GalleryChanged).await
    }

    /// Ask a phone to turn on `feature` (§4.21); it shows when the phone announces it.
    pub async fn ask_turn_on(&self, to: &Fingerprint, feature: &str) -> Result<()> {
        self.send_message(to, &Message::TurnOn { feature: feature.into() }).await
    }

    /// This phone's deck shows (`open`) or stopped (§4.19).
    pub async fn deck_open(&self, to: &Fingerprint, open: bool) -> Result<()> {
        self.send_message(to, if open { &Message::DeckOpen } else { &Message::DeckClose }).await
    }

    pub async fn deck_run(&self, to: &Fingerprint, action: &str, value: Option<f64>) -> Result<()> {
        self.send_message(to, &Message::DeckRun { action: action.into(), value }).await
    }

    /// What this computer lets the phone's deck do.
    pub async fn deck_actions(&self, to: &Fingerprint, actions: Vec<DeckAction>) -> Result<()> {
        self.send_message(to, &Message::DeckActions { actions }).await
    }

    pub async fn deck_state(&self, to: &Fingerprint, states: Vec<DeckState>) -> Result<()> {
        self.send_message(to, &Message::DeckState { states }).await
    }

    /// This computer's gauges (§4.28), to a connected phone that announces `deck_stats`
    /// ([`Error::Unsupported`] otherwise: an older phone never gets them).
    pub async fn deck_stats(&self, to: &Fingerprint, stats: Vec<DeckState>) -> Result<()> {
        if !self.peer_has(to, "deck_stats") {
            return Err(Error::Unsupported);
        }
        self.send_message(to, &Message::DeckStats { stats }).await
    }

    /// The phone's deck layouts (§4.20), to a connected phone that announces `deck_layout`
    /// ([`Error::Unsupported`] otherwise: an older phone never gets them).
    pub async fn deck_layout(&self, to: &Fingerprint, layouts: &DeckLayouts) -> Result<()> {
        if !self.peer_info(to).is_some_and(|p| p.features.iter().any(|f| f == "deck_layout")) {
            return Err(Error::Unsupported);
        }
        self.send_message(to, &Message::DeckLayout { layouts: layouts.clone() }).await
    }

    /// The layouts a phone edited (§4.26), to a connected computer that announces
    /// `deck_layout_save` ([`Error::Unsupported`] otherwise: the phone keeps them).
    pub async fn deck_layout_save(&self, to: &Fingerprint, base_version: u64, layouts: &DeckLayouts) -> Result<()> {
        if !self.peer_info(to).is_some_and(|p| p.features.iter().any(|f| f == "deck_layout_save")) {
            return Err(Error::Unsupported);
        }
        self.send_message(to, &Message::DeckLayoutSave { base_version, layouts: layouts.clone() }).await
    }

    /// Nothing was saved (§4.26): why, and the version this computer has.
    pub async fn deck_layout_refused(&self, to: &Fingerprint, code: DeckRefusal, reason: &str, version: u64) -> Result<()> {
        self.send_message(to, &Message::DeckLayoutRefused { code, reason: reason.into(), version }).await
    }

    /// A theme for the phone's open deck to show without keeping it, or `None` to stop
    /// (§4.26), to a connected phone that announces `deck_themes`.
    pub async fn deck_theme_draft(&self, to: &Fingerprint, theme: Option<&DeckThemeDef>) -> Result<()> {
        if !self.peer_info(to).is_some_and(|p| p.features.iter().any(|f| f == "deck_themes")) {
            return Err(Error::Unsupported);
        }
        self.send_message(to, &Message::DeckThemeDraft { theme: theme.cloned() }).await
    }

    /// The mirrored notification `key` is gone here.
    pub async fn remove_notification(&self, to: &Fingerprint, key: &str) -> Result<()> {
        self.deliver(to, &Message::NotificationRemoved { key: key.into(), reply_kept: false }, true).await
    }

    /// Reply to a notification `from` mirrored here.
    pub async fn reply_notification(&self, from: &Fingerprint, key: &str, text: &str) -> Result<()> {
        if text.trim().is_empty() {
            return Err(invalid("the reply is empty"));
        }
        if text.len() > MAX_CLIPBOARD {
            return Err(invalid("the reply is too long"));
        }
        self.deliver(from, &Message::NotificationReply { key: key.into(), text: text.into() }, false).await
    }

    /// Press a button of a notification `from` mirrored here.
    pub async fn notification_action(&self, from: &Fingerprint, key: &str, action: &str) -> Result<()> {
        self.deliver(from, &Message::NotificationAction { key: key.into(), action: action.into() }, false).await
    }

    /// Dismiss, at the source, a notification `from` mirrored here.
    pub async fn dismiss_notification(&self, from: &Fingerprint, key: &str) -> Result<()> {
        self.deliver(from, &Message::NotificationDismiss { key: key.into() }, true).await
    }

    /// Send this device's media players (the whole set; bump `seq` each time).
    pub async fn send_media_state(&self, to: &Fingerprint, state: &MediaState) -> Result<()> {
        if state.players.iter().any(|p| p.art.as_ref().is_some_and(|a| a.len() > MAX_ICON)) {
            return Err(invalid("cover art is too large"));
        }
        self.send_message(to, &Message::MediaState(state.clone())).await
    }

    /// Control a player on another device.
    pub async fn media_command(&self, to: &Fingerprint, player: &str, command: MediaCommand) -> Result<()> {
        self.send_message(to, &Message::MediaCommand { player: player.into(), command }).await
    }

    /// Ask a device for its media players while connected (`on`), or stop.
    pub async fn watch_media(&self, to: &Fingerprint, on: bool) -> Result<()> {
        self.send_message(to, &Message::MediaWatch { on }).await
    }

    /// Send this device's volume (bump `seq` each time).
    pub async fn send_volume_state(&self, to: &Fingerprint, state: &VolumeState) -> Result<()> {
        if !state.level.is_finite() {
            return Err(invalid("the volume isn't a number"));
        }
        self.send_message(to, &Message::VolumeState(*state)).await
    }

    /// Change another device's volume: `level` from 0 to 1, `muted`, or both.
    pub async fn set_volume(&self, to: &Fingerprint, level: Option<f64>, muted: Option<bool>) -> Result<()> {
        if level.is_some_and(|l| !l.is_finite()) {
            return Err(invalid("the volume isn't a number"));
        }
        let level = level.map(|l| l.clamp(0.0, 1.0));
        self.send_message(to, &Message::VolumeSet { level, muted }).await
    }

    /// Ask a device for its volume while connected (`on`), or stop.
    pub async fn watch_volume(&self, to: &Fingerprint, on: bool) -> Result<()> {
        self.send_message(to, &Message::VolumeWatch { on }).await
    }

    /// Send this phone's controls (bump `seq` each time).
    pub async fn send_controls_state(&self, to: &Fingerprint, state: &ControlsState) -> Result<()> {
        if ![state.media, state.ringtone, state.alarm].iter().all(|l| l.is_finite()) {
            return Err(invalid("a volume isn't a number"));
        }
        self.send_message(to, &Message::ControlsState(*state)).await
    }

    /// Change some of a phone's controls: only the ones given (levels kept within 0 to 1).
    pub async fn set_controls(&self, to: &Fingerprint, change: ControlsChange) -> Result<()> {
        let change = change.tidy();
        if change.is_empty() {
            return Err(invalid("nothing to change"));
        }
        self.send_message(to, &Message::ControlsSet(change)).await
    }

    /// Ask a phone for its controls while connected (`on`), or stop.
    pub async fn watch_controls(&self, to: &Fingerprint, on: bool) -> Result<()> {
        self.send_message(to, &Message::ControlsWatch { on }).await
    }

    /// Answer `Event::ControlsSet` for one control that wasn't changed (`media`, `ringtone`,
    /// `alarm`, `ringer`, `dnd`, `flashlight`), with why.
    pub async fn refuse_controls(&self, to: &Fingerprint, what: &str, reason: &str) -> Result<()> {
        self.send_message(to, &Message::ControlsRefused { what: what.into(), reason: reason.into() }).await
    }

    /// Tell a device about a call on this one (phones), so it can pause its media.
    pub async fn send_call_state(&self, to: &Fingerprint, state: CallState, contact: Option<&str>) -> Result<()> {
        self.send_message(to, &Message::CallState { state, contact: contact.map(Into::into) }).await
    }

    /// Ask a phone where it is; the answer comes as `Event::Location` (or
    /// `Event::LocationRefused`).
    pub async fn locate(&self, to: &Fingerprint) -> Result<()> {
        self.send_message(to, &Message::Locate).await
    }

    /// Answer `Event::LocateRequest`: where this device is now.
    pub async fn send_location(&self, to: &Fingerprint, lat: f64, lon: f64, accuracy_m: Option<f64>, at_ms: u64) -> Result<()> {
        self.send_message(to, &Message::Location { lat, lon, accuracy_m, at_ms }).await
    }

    /// Answer `Event::LocateRequest` with no: turned off, no permission, no fix.
    pub async fn refuse_location(&self, to: &Fingerprint, reason: &str) -> Result<()> {
        self.send_message(to, &Message::LocationRefused { reason: reason.into() }).await
    }

    /// Ask a phone to open its camera and send what it takes (docs/protocol.md §4.23). Only
    /// for a phone that announces `snap` ([`Error::Unsupported`] otherwise). For the next two
    /// minutes one picture or page from it is taken without asking; the phone says
    /// `Event::SnapRefused` when it can't.
    pub async fn request_snap(&self, to: &Fingerprint) -> Result<()> {
        if !self.peer_info(to).is_some_and(|p| p.features.iter().any(|f| f == "snap")) {
            return Err(Error::Unsupported);
        }
        self.send_message(to, &Message::SnapRequest).await?;
        self.inner.snap_wait.lock().unwrap().insert(*to, Instant::now());
        Ok(())
    }

    /// Answer `Event::SnapRequest` with no: turned off, no camera permission, camera in use.
    pub async fn refuse_snap(&self, to: &Fingerprint, reason: &str) -> Result<()> {
        self.send_message(to, &Message::SnapRefused { reason: reason.into() }).await
    }

    /// Whether this offer is the picture a phone was asked for (`request_snap`): one image or
    /// PDF of a sensible size, within two minutes of the request. Uses the request up.
    fn is_asked_snap(&self, from: &Fingerprint, files: &[FileEntry]) -> bool {
        let [file] = files else { return false };
        let name = file.path.to_ascii_lowercase();
        let kind = ["jpg", "jpeg", "png", "webp", "heic", "heif", "pdf"].iter().any(|e| name.ends_with(&format!(".{e}")));
        if !kind || file.size > MAX_SNAP {
            return false;
        }
        let mut wait = self.inner.snap_wait.lock().unwrap();
        wait.retain(|_, at| at.elapsed() < SNAP_WAIT);
        wait.remove(from).is_some()
    }

    /// Ask a computer which terminals run there for this device (`Event::Terminals`).
    pub async fn list_terminals(&self, to: &Fingerprint) -> Result<()> {
        self.send_message(to, &Message::TerminalList).await
    }

    /// Answer `Event::TerminalListRequest`.
    pub async fn send_terminals(&self, to: &Fingerprint, list: Vec<crate::protocol::TerminalInfo>) -> Result<()> {
        self.send_message(to, &Message::Terminals { list }).await
    }

    /// Terminal requests from other devices, for the code that runs terminals. Until
    /// something takes it, this device answers that it can't.
    pub fn incoming_terminals(&self) -> Option<mpsc::UnboundedReceiver<TerminalCall>> {
        self.inner.terminals.lock().unwrap().take()
    }

    /// Open (or with `open.resume`, reattach) a terminal on `to`. Resolves with the
    /// session (its output on `recv`; `ControlMsg::Term*` frames on `send`) and the
    /// terminal's id.
    pub async fn request_terminal(&self, to: &Fingerprint, open: crate::protocol::TerminalOpen) -> Result<(Session, String)> {
        let (session, terminal) = self.open_session(to, SessionKind::Terminal, Some(open), false).await?;
        Ok((session, terminal.unwrap_or_default()))
    }

    /// Tell the device using this one's camera (session `session`) what it can do and how
    /// it's set (a phone, after every change).
    pub async fn send_camera_state(&self, to: &Fingerprint, session: Uuid, state: serde_json::Value) -> Result<()> {
        self.send_message(to, &Message::CameraState { session, state }).await
    }

    /// Send this device's picture (a JPEG or PNG, base64, ≤ 128 KiB) for the other to show.
    pub async fn send_picture(&self, to: &Fingerprint, image: &str) -> Result<()> {
        if image.len() > MAX_PICTURE {
            return Err(invalid("the picture is too big (128 KB at most)"));
        }
        self.send_message(to, &Message::Picture { image: image.into() }).await
    }

    /// Ask a device for its clipboard whenever it changes (`on`), or stop.
    pub async fn watch_clipboard(&self, to: &Fingerprint, on: bool) -> Result<()> {
        self.send_message(to, &Message::ClipboardWatch { on }).await
    }

    /// Put one file (≤ 10 MiB: an image, say) on another device's clipboard.
    pub async fn send_clipboard_file(&self, to: &Fingerprint, path: PathBuf) -> Result<Uuid> {
        let meta = std::fs::metadata(&path)?;
        if !meta.is_file() {
            return Err(invalid("only a single file can go on the clipboard"));
        }
        if meta.len() > MAX_CLIPBOARD_FILE {
            return Err(invalid("too big for the clipboard (10 MB at most); send it as a file instead"));
        }
        self.offer_with(to, Items::paths(vec![path]), false, true, Uuid::new_v4()).await
    }

    /// Check in with a device that asked for heartbeats.
    pub async fn heartbeat(&self, to: &Fingerprint) -> Result<()> {
        self.send_message(to, &Message::Heartbeat).await
    }

    /// Ask a device to check in every `every_s` seconds (`on`), or to stop.
    pub async fn watch_heartbeat(&self, to: &Fingerprint, on: bool, every_s: u32) -> Result<()> {
        self.send_message(to, &Message::HeartbeatWatch { on, every_s: every_s.max(5) }).await
    }

    /// Texting from a computer: ask a phone for its conversations (answer: `SmsThreads`).
    pub async fn sms_list_threads(&self, phone: &Fingerprint, limit: u32) -> Result<()> {
        self.send_message(phone, &Message::SmsListThreads { limit: limit.clamp(1, MAX_SMS) }).await
    }

    /// Ask for a conversation's messages, newest first, older than `before_ms` if given
    /// (answer: `SmsMessages`).
    pub async fn sms_list_messages(&self, phone: &Fingerprint, thread: &str, before_ms: Option<u64>, limit: u32) -> Result<()> {
        self.send_message(phone, &Message::SmsListMessages { thread: thread.into(), before_ms, limit: limit.clamp(1, MAX_SMS) }).await
    }

    /// Have a phone send a text; its outcome comes back as `SmsSent` with `client_id`.
    pub async fn sms_send(&self, phone: &Fingerprint, client_id: &str, to: &[String], text: &str) -> Result<()> {
        if to.is_empty() || text.trim().is_empty() {
            return Err(invalid("a text needs someone to send it to and something to say"));
        }
        if !sms_fits(to, text) {
            return Err(invalid("too many people or too long for one text"));
        }
        self.send_message(phone, &Message::SmsSend { client_id: client_id.into(), to: to.to_vec(), text: text.into() }).await
    }

    /// Phones: answer `SmsListThreads` (at most 100 threads).
    pub async fn sms_threads(&self, to: &Fingerprint, threads: Vec<SmsThread>) -> Result<()> {
        self.send_message(to, &Message::SmsThreads { threads: threads.into_iter().take(MAX_SMS as usize).collect() }).await
    }

    /// Phones: answer `SmsListMessages` (at most 100 messages; `more` if older exist).
    pub async fn sms_messages(&self, to: &Fingerprint, thread: &str, messages: Vec<SmsMessage>, more: bool) -> Result<()> {
        let messages = messages.into_iter().take(MAX_SMS as usize).collect();
        self.send_message(to, &Message::SmsMessages { thread: thread.into(), messages, more }).await
    }

    /// Phones: a message came in or went out.
    pub async fn sms_message(&self, to: &Fingerprint, thread: &str, message: SmsMessage) -> Result<()> {
        // A text that came in is private: from away it goes only where everything is allowed.
        if self.link(to) == Some(Link::Away) && !self.allowed_from_here(to) {
            return Ok(());
        }
        self.send_message(to, &Message::SmsMessage { thread: thread.into(), message }).await
    }

    /// Phones: how sending `client_id` went.
    pub async fn sms_sent(&self, to: &Fingerprint, client_id: &str, ok: bool, error: Option<&str>) -> Result<()> {
        self.send_message(to, &Message::SmsSent { client_id: client_id.into(), ok, error: error.map(Into::into) }).await
    }

    /// Report a device found by other means than the built-in mDNS (Android's NsdManager,
    /// Bluetooth, a QR code…). Same effect as discovery finding it.
    pub fn device_found(&self, device: DeviceInfo, addrs: Vec<SocketAddr>) {
        if device.id == self.inner.id || addrs.is_empty() {
            return;
        }
        let known = self.inner.nearby.lock().unwrap().insert(device.id, (device.clone(), addrs.clone()));
        if known.as_ref().map(|(d, a)| (d, a)) != Some((&device, &addrs)) {
            self.emit(Event::DeviceFound { device: device.clone(), addrs });
        }
        // Back on the same network: replace an away or Bluetooth connection with a direct one.
        if matches!(self.link(&device.id), Some(Link::Away | Link::Bluetooth)) {
            let (node, addrs, id) = (self.clone(), self.nearby_addrs(&device.id), device.id);
            tokio::spawn(async move {
                if let Ok(conn) = node.race_connect(&addrs, &id).await {
                    let _ = tokio::time::timeout(HANDSHAKE_TIMEOUT, node.handshake(conn, Intent::Connect, None)).await;
                }
            });
            return;
        }
        // Seen again: a link that is kept comes back now, not at the next round of dials.
        let Some(known) = self.known(&device.id).filter(|_| !self.is_connected(&device.id)) else { return };
        if self.keeps(&known, Link::Lan) {
            self.inner.redial.lock().unwrap().remove(&device.id);
            let (node, away) = (self.clone(), self.stays());
            tokio::spawn(async move {
                if let Err(e) = node.connect_to(&device.id, away).await {
                    debug!("connect to {} failed: {e}", device.name);
                }
            });
        }
    }

    /// The counterpart of [`Node::device_found`]: the device is no longer around.
    pub fn device_lost(&self, id: &Fingerprint) {
        if self.inner.nearby.lock().unwrap().remove(id).is_some() {
            self.emit(Event::DeviceLost { id: *id });
        }
    }

    /// Ask `to` to start a media session: for [`SessionKind::Screen`], to share its screen
    /// with us; for [`SessionKind::Display`], to show ours as its second display. Resolves
    /// once its user allowed it (or fails if they declined).
    pub async fn request_session(&self, to: &Fingerprint, kind: SessionKind) -> Result<Session> {
        Ok(self.open_session(to, kind, None, false).await?.0)
    }

    /// [`Node::request_session`] for a `screen` or `control` whose user picks the screen
    /// again (another monitor) in their desktop's dialog, not the one picked last time.
    pub async fn request_session_choosing(&self, to: &Fingerprint, kind: SessionKind) -> Result<Session> {
        Ok(self.open_session(to, kind, None, true).await?.0)
    }

    async fn open_session(&self, to: &Fingerprint, kind: SessionKind, terminal: Option<crate::protocol::TerminalOpen>, choose: bool) -> Result<(Session, Option<String>)> {
        let (conn, activity) = self.ensure_connection(to).await?;
        if link_of(conn.remote_address()) == Link::Bluetooth && too_much_for_bluetooth(kind) {
            return Err(Error::NeedsWifi);
        }
        let busy = activity.hold();
        let peer = self.peer_info(to).ok_or(Error::Unreachable)?;
        let id = Uuid::new_v4();
        let (mut send, mut recv) = conn.open_bi().await?;
        write_msg(&mut send, &SessionMsg::SessionRequest { id, kind, terminal, choose }).await?;
        let (size, terminal) = match tokio::time::timeout(OFFER_TIMEOUT, read_msg(&mut recv)).await.map_err(|_| Error::Timeout)?? {
            SessionMsg::SessionAccept { width: Some(w), height: Some(h), terminal } if w > 0 && h > 0 => (Some((w, h)), terminal),
            SessionMsg::SessionAccept { terminal, .. } => (None, terminal),
            SessionMsg::SessionDecline { reason: Some(r), .. } if r == "unsupported" => return Err(Error::Unsupported),
            SessionMsg::SessionDecline { reason: Some(r), .. } if r == "away" => return Err(Error::NotFromAway),
            SessionMsg::SessionDecline { reason: Some(r), .. } if r == "bluetooth" => return Err(Error::NeedsWifi),
            SessionMsg::SessionDecline { reason: Some(reason), tries_left } => return Err(Error::Refused { reason, tries_left }),
            SessionMsg::SessionDecline { .. } => return Err(Error::Declined),
            other => return Err(protocol(format!("unexpected {other:?}"))),
        };
        let sharing = kind.requester_shares();
        self.emit(Event::SessionStarted { session: id, peer: peer.clone(), kind, sharing });
        Ok((Session { id, peer, kind, sharing, size, choose: false, send, recv, _busy: Some(busy), events: self.inner.events.clone() }, terminal))
    }

    /// Sessions this device accepted. Can be taken once; the taker runs the media (capture
    /// and encoding when `sharing`, showing it otherwise) and drops each when done.
    /// File requests from other devices, for the code that serves this device's files.
    /// Until something takes it, this device answers that it doesn't share files.
    pub fn incoming_fs(&self) -> Option<mpsc::UnboundedReceiver<FsCall>> {
        self.inner.fs.lock().unwrap().take()
    }

    /// Gallery requests from other devices, for the app that serves this device's photos.
    /// Taken once; unserved, devices are told this one has none.
    pub fn incoming_gallery(&self) -> Option<mpsc::UnboundedReceiver<GalleryCall>> {
        self.inner.gallery.lock().unwrap().take()
    }

    /// A transfer this device will take without asking, into `into`, when `from` offers it
    /// with this id within ten minutes.
    pub(crate) fn expect_transfer(&self, id: Uuid, from: Fingerprint, into: PathBuf) {
        let mut expected = self.inner.expected.lock().unwrap();
        expected.retain(|_, (_, _, at)| at.elapsed() < EXPECTED_FOR);
        expected.insert(id, (from, into, Instant::now()));
    }

    pub(crate) fn unexpect_transfer(&self, id: &Uuid) {
        self.inner.expected.lock().unwrap().remove(id);
    }

    /// A new bidirectional stream to a paired device, connecting if needed.
    pub(crate) async fn open_stream(&self, to: &Fingerprint) -> Result<(quinn::SendStream, quinn::RecvStream)> {
        let (conn, activity) = self.ensure_connection(to).await?;
        activity.touch();
        Ok(conn.open_bi().await?)
    }

    /// Preflights from other devices (§4.22), for the app to add what only it knows: whether
    /// it can install apps, which of the apps asked about it has, whether a direct link would
    /// work now. Taken once; until then the core answers on its own.
    pub fn incoming_preflight(&self) -> Option<mpsc::UnboundedReceiver<PreflightCall>> {
        self.inner.preflight.lock().unwrap().take()
    }

    async fn handle_preflight(self, from: DeviceInfo, mut send: quinn::SendStream, bytes: u64, files: u32, apps: Vec<AppProbe>) {
        let apps: Vec<AppProbe> = apps.into_iter().filter(AppProbe::is_valid).take(MAX_PROBES).collect();
        let (auto, dir) = {
            let settings = self.inner.settings.lock().unwrap();
            (settings.auto_accept || self.inner.trust.lock().unwrap().get(&from.id).is_some_and(|t| t.auto_accept), settings.download_dir.clone())
        };
        let can_link = self.info().features.iter().any(|f| f == "direct_host" || f == "direct_join");
        let mut reply = PreflightReply {
            free: crate::space::free(&dir).map(|f| f.saturating_sub(self.inner.config.keep_free)),
            auto,
            direct: if can_link { DirectReady::Ready } else { DirectReady::Unsupported },
            can_install: None,
            apps: Vec::new(),
        };
        let served = self.inner.preflight.lock().unwrap().is_none();
        if served {
            let (call, answer) = PreflightCall::new(from.clone(), bytes, files, apps.clone());
            if self.inner.preflight_tx.send(call).is_ok()
                && let Ok(Ok(a)) = tokio::time::timeout(PREFLIGHT_WAIT, answer).await
            {
                reply.free = a.free.or(reply.free);
                reply.direct = a.direct.unwrap_or(reply.direct);
                reply.can_install = a.can_install;
                // Only what was asked about, once each
                let asked: std::collections::HashSet<&str> = apps.iter().map(|p| p.package.as_str()).collect();
                let mut seen = std::collections::HashSet::new();
                reply.apps = a.apps.into_iter().filter(|s| asked.contains(s.package.as_str()) && seen.insert(s.package.clone())).collect();
            }
        }
        let _ = write_msg(&mut send, &PreflightMsg::PreflightReply(reply)).await;
        let _ = send.finish();
    }

    pub fn incoming_sessions(&self) -> Option<mpsc::UnboundedReceiver<Session>> {
        self.inner.sessions.lock().unwrap().take()
    }

    /// Make sure a paired device is reachable, connecting if needed.
    pub async fn reach(&self, to: &Fingerprint) -> Result<DeviceInfo> {
        self.ensure_connection(to).await?;
        self.peer_info(to).ok_or(Error::Unreachable)
    }

    /// Offer files and folders to a paired device, connecting if needed. Progress and the
    /// outcome arrive as events carrying the returned transfer id.
    pub async fn send_files(&self, to: &Fingerprint, paths: Vec<PathBuf>) -> Result<Uuid> {
        self.offer(to, paths, false).await
    }

    /// Send photos and videos into another device's picture library (phones: photo
    /// auto-import). Saved without asking where the receiver takes imports, else declined.
    pub async fn import_files(&self, to: &Fingerprint, paths: Vec<PathBuf>) -> Result<Uuid> {
        self.offer(to, paths, true).await
    }

    /// Take photo imports into `dir` (a folder per device inside it), or refuse them (`None`).
    pub fn set_import_dir(&self, dir: Option<PathBuf>) {
        *self.inner.import_dir.lock().unwrap() = dir;
    }

    async fn offer(&self, to: &Fingerprint, paths: Vec<PathBuf>, import: bool) -> Result<Uuid> {
        self.offer_with(to, Items::paths(paths), import, false, Uuid::new_v4()).await
    }

    /// Send photos a computer asked for from this phone's gallery, as the transfer `id` it
    /// chose ([`GalleryRequest::Send`]).
    pub async fn send_gallery(&self, to: &Fingerprint, paths: Vec<PathBuf>, id: Uuid) -> Result<Uuid> {
        self.offer_with(to, Items::paths(paths), true, false, id).await
    }

    /// Offer files, folders and apps in one go: `paths` as in [`Node::send_files`], and each
    /// of `apps` as the folder of its APKs, which the other device is told about (§4.22).
    /// The other device must announce `apps`; an app's folder is named `<package>-<version
    /// code>`. Pass the whole selection in one call: one offer is one prompt, and the size
    /// of all of it decides whether a direct link is set up.
    pub async fn send_bundle(&self, to: &Fingerprint, paths: Vec<PathBuf>, apps: Vec<AppSend>) -> Result<Uuid> {
        if !apps.is_empty() && !self.reach(to).await?.features.iter().any(|f| f == "apps") {
            return Err(Error::Unsupported);
        }
        let mut items = Items::paths(paths);
        let mut dirs = std::collections::HashSet::new();
        for app in apps {
            let mut info = app.info;
            info.dir = format!("{}-{}", info.package, info.version_code);
            if !info.is_valid() {
                return Err(invalid(format!("{} isn't a valid app description", info.package)));
            }
            if !dirs.insert(info.dir.clone()) {
                return Err(invalid(format!("{} twice in one send", info.package)));
            }
            if app.apks.is_empty() || app.apks.len() > MAX_APKS {
                return Err(invalid(format!("{} has no APKs, or too many", info.package)));
            }
            let mut names = std::collections::HashSet::new();
            for apk in app.apks {
                let name = apk_name(&apk, &mut names).ok_or_else(|| invalid(format!("{} isn't an APK file", apk.display())))?;
                items.named.push((apk, format!("{}/{name}", info.dir)));
            }
            items.apps.push(info);
        }
        self.offer_with(to, items, false, false, Uuid::new_v4()).await
    }

    async fn offer_with(&self, to: &Fingerprint, items: Items, import: bool, clipboard: bool, id: Uuid) -> Result<Uuid> {
        let (conn, activity) = self.ensure_connection(to).await?;
        let busy = activity.hold();
        let peer = self.peer_info(to).ok_or(Error::Unreachable)?;
        let Items { paths, named, apps } = items;
        let files = tokio::task::spawn_blocking(move || -> std::io::Result<Vec<transfer::OutgoingFile>> {
            let mut files = transfer::collect(&paths)?;
            files.extend(transfer::collect_as(&named)?);
            Ok(files)
        })
        .await
        .map_err(|e| protocol(e.to_string()))??;
        if files.is_empty() {
            return Err(invalid("nothing to send"));
        }
        let node = self.clone();
        let to = *to;
        let task = tokio::spawn(async move {
            let entries: Vec<FileEntry> = files.iter().map(|f| f.entry.clone()).collect();
            let entries_len = entries.len() as u32;
            let total = entries.iter().fold(0u64, |sum, f| sum.saturating_add(f.size));
            let result = async {
                node.emit(Event::TransferStarted { transfer: id, peer, direction: Direction::Outgoing, files: entries.clone(), total, import, apps: apps.clone() });
                // Big ones over a direct link, when the devices can set one up
                let (lane, why_not_direct) = node.direct_for(&to, total, Some(id)).await;
                let _lane_busy = lane.as_ref().map(|(_, a)| a.hold());
                let opened = match lane {
                    Some((lane, _)) => lane.open_bi().await.ok(),
                    None => None,
                };
                let (route, (mut send, mut recv)) = match opened {
                    Some(streams) => (Route::Direct, streams),
                    None => (node.link(&to).map_or(Route::Lan, Route::from), conn.open_bi().await?),
                };
                node.emit(Event::TransferRoute { transfer: id, route, setting_up_direct: false, why_not_direct });
                write_msg(&mut send, &TransferMsg::Offer { id, files: entries, import, clipboard, apps }).await?;
                let offsets = match read_msg(&mut recv).await? {
                    TransferMsg::Accept { offsets } => offsets,
                    TransferMsg::Decline => return Err(node.why_declined(&to, total, entries_len).await),
                    other => return Err(protocol(format!("unexpected {other:?}"))),
                };
                let events = node.inner.events.clone();
                let mut report = move |bytes| {
                    let _ = events.send(Event::TransferProgress { transfer: id, bytes, total });
                };
                let start: u64 = offsets.iter().sum();
                let mut progress = Progress::new(start, &mut report);
                let began = Instant::now();
                let sent = transfer::send_files(&mut send, &mut recv, &files, &offsets, &mut progress).await;
                if sent.is_ok() {
                    node.learn_rate(&to, route, total.saturating_sub(start), began.elapsed());
                }
                sent
            }
            .await;
            node.inner.transfers.lock().unwrap().remove(&id);
            drop(busy);
            node.emit(match result {
                Ok(()) => Event::TransferComplete { transfer: id, saved: Vec::new() },
                Err(e) => Event::TransferFailed { transfer: id, reason: e.to_string() },
            });
        });
        self.inner.transfers.lock().unwrap().insert(id, task.abort_handle());
        Ok(id)
    }

    /// Stop a transfer in either direction. The other side sees it fail.
    pub fn cancel(&self, transfer: Uuid) -> bool {
        self.respond(transfer, false);
        match self.inner.transfers.lock().unwrap().remove(&transfer) {
            Some(task) => {
                task.abort();
                self.emit(Event::TransferFailed { transfer, reason: "cancelled".into() });
                true
            }
            None => false,
        }
    }

    pub async fn shutdown(&self) {
        if let Some(d) = self.inner.discovery.lock().unwrap().take() {
            d.stop();
        }
        self.inner.endpoint.close(0u32.into(), b"bye");
        // Let peers hear the goodbye, but never hang on one that doesn't answer.
        let _ = tokio::time::timeout(Duration::from_secs(2), self.inner.endpoint.wait_idle()).await;
        self.stop_away().await;
    }

    // ---- internals ---- (here be dragons, the friendly kind)

    fn emit(&self, e: Event) {
        let _ = self.inner.events.send(e);
    }

    async fn send_message(&self, to: &Fingerprint, msg: &Message) -> Result<()> {
        let (conn, activity) = self.ensure_connection(to).await?;
        let mut s = conn.open_uni().await?;
        write_msg(&mut s, msg).await?;
        s.finish()?;
        activity.touch();
        Ok(())
    }

    /// [`Node::send_message`] for what must not get lost: done only once the other device
    /// has the message. A link can be gone with neither side knowing (a phone or a laptop
    /// back from sleep, whose clock stood still meanwhile), and what is written to it goes
    /// nowhere. Such a link is closed and the device dialed again. `again`: the message is
    /// then sent once more; without it the link is checked first and the message goes out
    /// once at most, for what must not arrive twice (a reply to a person).
    async fn deliver(&self, to: &Fingerprint, msg: &Message, again: bool) -> Result<()> {
        let mut tries = if again { 2 } else { 1 };
        loop {
            let (mut conn, mut activity) = self.ensure_connection(to).await?;
            let away = link_of(conn.remote_address()) == Link::Away;
            if !again && !away && !alive(&conn).await {
                debug!("link to {} is gone; dialing again", to.short());
                conn.close(0u32.into(), b"gone");
                (conn, activity) = self.ensure_connection(to).await?;
            }
            let heard = conn.stats().udp_rx.datagrams;
            let sent = async {
                let mut s = conn.open_uni().await?;
                write_msg(&mut s, msg).await?;
                s.finish()?;
                s.stopped().await.map_err(|_| Error::Unreachable)?;
                Ok::<_, Error>(())
            };
            tokio::pin!(sent);
            // Through the relay an answer can take seconds, and that link is iroh's to mend.
            let wait = if away { DELIVERY_TIMEOUT * 5 } else { DELIVERY_TIMEOUT };
            let mut outcome = tokio::time::timeout(wait, &mut sent).await;
            // It answers, only late (a transfer fills the link): the link is left alone.
            if outcome.is_err() && conn.stats().udp_rx.datagrams != heard {
                outcome = tokio::time::timeout(wait * 4, &mut sent).await;
                if outcome.is_err() {
                    return Err(Error::Timeout);
                }
            }
            let failed = match outcome {
                Ok(Ok(())) => {
                    activity.touch();
                    return Ok(());
                }
                Ok(Err(e)) => e,
                Err(_) => Error::Timeout,
            };
            tries -= 1;
            if tries == 0 || away {
                return Err(failed);
            }
            debug!("link to {} doesn't answer ({failed}); dialing again", to.short());
            conn.close(0u32.into(), b"gone");
        }
    }

    fn live(&self, id: &Fingerprint) -> Option<(quinn::Connection, Arc<Activity>)> {
        let peers = self.inner.peers.lock().unwrap();
        let p = peers.get(id).filter(|p| p.conn.close_reason().is_none())?;
        Some((p.conn.clone(), p.activity.clone()))
    }

    /// The connection to a paired device, dialing it at every address we know (in
    /// parallel) when there is none.
    async fn ensure_connection(&self, id: &Fingerprint) -> Result<(quinn::Connection, Arc<Activity>)> {
        self.connect_to(id, true).await
    }

    /// [`Node::ensure_connection`], which also tries away from home, or (`away` off) on the
    /// network only.
    async fn connect_to(&self, id: &Fingerprint, away: bool) -> Result<(quinn::Connection, Arc<Activity>)> {
        let last_addr = self.inner.trust.lock().unwrap().get(id).ok_or(Error::NotPaired)?.last_addr;
        if let Some(live) = self.live(id) {
            return Ok(live);
        }
        let gate = self.inner.dialing.lock().unwrap().entry(*id).or_default().clone();
        let _gate = gate.lock().await;
        if let Some(live) = self.live(id) {
            return Ok(live);
        }
        let nearby = self.inner.nearby.lock().unwrap().contains_key(id);
        let mut addrs = self.nearby_addrs(id);
        addrs.extend(last_addr.filter(|a| !addrs.contains(a) && link_of(*a) != Link::Away));
        // The network and away from home race. Away waits a moment for a device seen here,
        // and not at all for one that isn't: its last address may be on a network it left.
        let through_away = async {
            if !away {
                return Err(Error::Unreachable);
            }
            if nearby {
                tokio::time::sleep(AWAY_HEAD_START).await;
            }
            self.away_connection(id).await
        };
        let conn = first_ok(self.race_connect(&addrs, id), through_away).await?;
        tokio::time::timeout(HANDSHAKE_TIMEOUT, self.handshake(conn, Intent::Connect, None)).await.map_err(|_| Error::Timeout)??;
        self.live(id).ok_or(Error::Unreachable)
    }

    /// Open a QUIC connection to `id` at whichever address answers first. Only the QUIC
    /// handshakes race: running ours on several connections at once would register
    /// duplicates that close each other.
    async fn race_connect(&self, addrs: &[SocketAddr], id: &Fingerprint) -> Result<quinn::Connection> {
        let mut dials = JoinSet::new();
        for &addr in addrs {
            let endpoint = self.inner.endpoint.clone();
            dials.spawn(async move {
                let connecting = endpoint.connect(addr, "linksy")?;
                tokio::time::timeout(DIAL_TIMEOUT, connecting).await.map_err(|_| Error::Timeout)?.map_err(Error::from)
            });
        }
        let mut winner = None;
        while let Some(r) = dials.join_next().await {
            match r {
                Ok(Ok(conn)) => match tls::peer_fingerprint(&conn) {
                    Ok(fp) if fp == *id => {
                        winner = Some(conn);
                        break;
                    }
                    _ => conn.close(0u32.into(), b"wrong device"),
                },
                Ok(Err(e)) => debug!("dial failed: {e}"),
                Err(_) => {}
            }
        }
        // Dropping the set aborts slower attempts; any that already connected close.
        drop(dials);
        winner.ok_or(Error::Unreachable)
    }

    fn peer_info(&self, id: &Fingerprint) -> Option<DeviceInfo> {
        self.inner.peers.lock().unwrap().get(id).map(|p| p.device.clone())
    }

    /// Whether a connected device announced `feature`.
    pub fn peer_has(&self, id: &Fingerprint, feature: &str) -> bool {
        self.peer_info(id).is_some_and(|p| p.features.iter().any(|f| f == feature))
    }

    /// Where a connected device's connection comes from now (over the USB cable, the
    /// bridge's local port).
    pub fn peer_address(&self, id: &Fingerprint) -> Option<SocketAddr> {
        self.inner.peers.lock().unwrap().get(id).map(|p| p.conn.remote_address())
    }

    /// Close the connection coming from `addr` (a cable that was pulled out) now, rather
    /// than when it times out, so the device can come back another way. Whether one did.
    pub fn drop_link(&self, addr: SocketAddr) -> bool {
        let peers = self.inner.peers.lock().unwrap();
        let same = |a: SocketAddr| a.port() == addr.port() && a.ip().to_canonical() == addr.ip().to_canonical();
        let mut dropped = false;
        for p in peers.values().filter(|p| same(p.conn.remote_address())) {
            p.conn.close(0u32.into(), b"link gone");
            dropped = true;
        }
        dropped
    }

    fn nearby_addrs(&self, id: &Fingerprint) -> Vec<SocketAddr> {
        self.inner.nearby.lock().unwrap().get(id).map(|(_, a)| a.clone()).unwrap_or_default()
    }

    fn is_connected(&self, id: &Fingerprint) -> bool {
        self.inner.peers.lock().unwrap().get(id).is_some_and(|p| p.conn.close_reason().is_none())
    }

    /// Register a consent question. Must happen before the request event is emitted, so
    /// an immediate answer is never lost.
    fn expect_answer(&self, request: Uuid) -> oneshot::Receiver<bool> {
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().unwrap().insert(request, tx);
        rx
    }

    async fn await_answer(&self, request: Uuid, rx: oneshot::Receiver<bool>, timeout: Duration) -> bool {
        let answer = matches!(tokio::time::timeout(timeout, rx).await, Ok(Ok(true)));
        self.inner.pending.lock().unwrap().remove(&request);
        answer
    }

    /// Ask about an offer. Offers from the same device arriving within [`GATHER`] of the
    /// first join its prompt: one question, one answer for all of them.
    async fn ask_offer(&self, from: &DeviceInfo, id: Uuid, files: &[FileEntry], apps: &[AppInfo]) -> bool {
        let joined = {
            let mut gathering = self.inner.gathering.lock().unwrap();
            match gathering.get_mut(&from.id) {
                Some(g) => {
                    g.files.extend_from_slice(files);
                    g.apps.extend_from_slice(apps);
                    Some(g.answer.subscribe())
                }
                None => {
                    gathering.insert(from.id, Gathering { files: files.to_vec(), apps: apps.to_vec(), answer: watch::channel(None).0 });
                    None
                }
            }
        };
        if let Some(mut rx) = joined {
            // The first offer's answer; no if it never comes
            let answer = tokio::time::timeout(GATHER + OFFER_TIMEOUT, rx.wait_for(Option::is_some)).await;
            return matches!(answer.as_ref().map(|r| r.as_ref().map(|v| **v)), Ok(Ok(Some(true))));
        }
        tokio::time::sleep(GATHER).await;
        let Some(g) = self.inner.gathering.lock().unwrap().remove(&from.id) else { return false };
        let total = g.files.iter().fold(0u64, |sum, f| sum.saturating_add(f.size));
        let answer = self.expect_answer(id);
        self.emit(Event::TransferRequest { transfer: id, from: from.clone(), files: g.files, total, apps: g.apps });
        let accepted = self.await_answer(id, answer, OFFER_TIMEOUT).await;
        let _ = g.answer.send(Some(accepted));
        accepted
    }

    async fn accept_loop(self) {
        while let Some(incoming) = self.inner.endpoint.accept().await {
            let node = self.clone();
            tokio::spawn(async move {
                if let Err(e) = node.handle_incoming(incoming).await {
                    debug!("incoming connection ended: {e}");
                }
            });
        }
    }

    async fn handle_incoming(&self, incoming: quinn::Incoming) -> Result<()> {
        let conn = incoming.await?;
        let fp = tls::peer_fingerprint(&conn)?;
        let (mut send, mut recv) = tokio::time::timeout(HANDSHAKE_TIMEOUT, conn.accept_bi()).await.map_err(|_| Error::Timeout)??;
        let (device, intent, peer_stays, invite, pairing) = match tokio::time::timeout(HANDSHAKE_TIMEOUT, read_msg(&mut recv)).await.map_err(|_| Error::Timeout)?? {
            Handshake::Hello { version, device, intent, stay_connected, invite, pairing } => {
                if version != PROTOCOL_VERSION {
                    write_msg(&mut send, &Handshake::Reject { reason: RejectReason::IncompatibleVersion }).await?;
                    send.finish()?;
                    return Err(protocol(format!("peer speaks protocol v{version}")));
                }
                (crate::settings::tidy_peer(device), intent, stay_connected, invite, pairing)
            }
            other => return Err(protocol(format!("expected hello, got {other:?}"))),
        };
        if device.id != fp {
            conn.close(1u32.into(), b"identity mismatch");
            return Err(protocol("device id does not match its certificate"));
        }
        let trusted = self.inner.trust.lock().unwrap().contains(&fp);
        match intent {
            Intent::Connect if trusted => {
                self.clear_stale(&fp, &conn).await;
                write_msg(&mut send, &self.welcome_to(&device, link_of(conn.remote_address()))).await?;
                self.register(conn, device, fp, peer_stays);
            }
            Intent::Direct if trusted => {
                write_msg(&mut send, &self.welcome()).await?;
                self.add_lane(conn, device);
            }
            Intent::Connect | Intent::Direct => {
                write_msg(&mut send, &Handshake::Reject { reason: RejectReason::NotPaired }).await?;
                send.finish()?;
                // Let the reject arrive before the connection goes away.
                let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
            }
            Intent::Pair if !self.pairing_open(link_of(conn.remote_address())) => {
                // Not asked for: the user didn't open "Add a device" here.
                write_msg(&mut send, &Handshake::Reject { reason: RejectReason::NotPaired }).await?;
                send.finish()?;
                let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
            }
            Intent::Pair if pairing < PAIRING_VERSION => {
                // The old code has no commitments: a device between the two could pick the
                // same code on both sides. Both must update.
                write_msg(&mut send, &Handshake::Reject { reason: RejectReason::IncompatibleVersion }).await?;
                send.finish()?;
                let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
            }
            Intent::Pair => {
                // At most a couple of questions to the user at once
                let _waiting = match PairingSlot::take(&self.inner.pairing_pending) {
                    Some(slot) => slot,
                    None => {
                        write_msg(&mut send, &Handshake::Reject { reason: RejectReason::Busy }).await?;
                        send.finish()?;
                        let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
                        return Ok(());
                    }
                };
                // Scanned our QR code: the scanner checked our certificate, the token proves
                // it's them. Unknown or stale tokens fall back to comparing codes.
                let preapproved = invite.as_deref().is_some_and(|t| self.redeem_invite(t));
                write_msg(&mut send, &self.welcome()).await?;
                self.run_pairing(&conn, &mut send, &mut recv, &device, true, preapproved, true).await?;
                self.register(conn, device, fp, peer_stays);
            }
        }
        Ok(())
    }

    async fn dial(&self, addr: SocketAddr, intent: Intent) -> Result<DeviceInfo> {
        let conn = self.inner.endpoint.connect(addr, "linksy")?.await?;
        self.handshake(conn, intent, None).await
    }

    /// Our side of the handshake on a connection we opened.
    async fn handshake(&self, conn: quinn::Connection, intent: Intent, invite: Option<String>) -> Result<DeviceInfo> {
        let fp = tls::peer_fingerprint(&conn)?;
        if fp == self.inner.id {
            conn.close(0u32.into(), b"self");
            return Err(invalid("that address is this device"));
        }
        if intent != Intent::Pair && !self.inner.trust.lock().unwrap().contains(&fp) {
            conn.close(0u32.into(), b"not paired");
            return Err(Error::NotPaired);
        }
        let (mut send, mut recv) = conn.open_bi().await?;
        let scanned = invite.is_some();
        // What it last said about itself decides: its own answer comes after this.
        let stay_connected = self.known(&fp).map_or_else(|| self.stays(), |d| self.keeps(&d, link_of(conn.remote_address())));
        let hello = Handshake::Hello { version: PROTOCOL_VERSION, device: self.info(), intent, stay_connected, invite, pairing: PAIRING_VERSION };
        write_msg(&mut send, &hello).await?;
        let (device, peer_stays, pairing) = match tokio::time::timeout(HANDSHAKE_TIMEOUT, read_msg(&mut recv)).await.map_err(|_| Error::Timeout)?? {
            Handshake::Welcome { device, stay_connected, pairing } if device.id == fp => (crate::settings::tidy_peer(device), stay_connected, pairing),
            Handshake::Welcome { .. } => return Err(protocol("device id does not match its certificate")),
            Handshake::Reject { reason: RejectReason::NotPaired } => return Err(Error::NotPaired),
            Handshake::Reject { reason } => return Err(protocol(format!("rejected: {reason:?}"))),
            other => return Err(protocol(format!("unexpected {other:?}"))),
        };
        if intent == Intent::Pair {
            if pairing < PAIRING_VERSION {
                conn.close(0u32.into(), b"update to pair");
                return Err(Error::Protocol("that device's Linksy is too old to pair safely; update it".into()));
            }
            self.run_pairing(&conn, &mut send, &mut recv, &device, false, scanned, true).await?;
        }
        let _ = send.finish();
        if intent == Intent::Direct {
            self.add_lane(conn, device.clone());
        } else {
            self.clear_stale(&fp, &conn).await;
            self.register(conn, device.clone(), self.inner.id, peer_stays);
        }
        Ok(device)
    }

    /// Both sides show the same code and each user confirms; pairing succeeds only if
    /// both accept. A decline on either side ends it on both. `preapproved` (QR invite)
    /// skips the question on this side.
    #[allow(clippy::too_many_arguments)]
    async fn run_pairing(
        &self,
        conn: &quinn::Connection,
        send: &mut quinn::SendStream,
        recv: &mut quinn::RecvStream,
        device: &DeviceInfo,
        incoming: bool,
        preapproved: bool,
        nonces: bool,
    ) -> Result<()> {
        let nonces = if nonces { Some(exchange_nonces(send, recv, incoming).await?) } else { None };
        if preapproved {
            write_msg(send, &Handshake::PairDecision { accept: true }).await?;
            let remote = match tokio::time::timeout(PAIR_TIMEOUT, read_msg(recv)).await.map_err(|_| Error::Timeout)?? {
                Handshake::PairDecision { accept } => accept,
                other => return Err(protocol(format!("unexpected {other:?}"))),
            };
            return self.finish_pairing(conn, send, device, true, remote).await;
        }
        let code = tls::pairing_code(conn, nonces)?;
        let request = Uuid::new_v4();
        let answer = self.expect_answer(request);
        self.emit(Event::PairingRequest { request, device: device.clone(), code, incoming, older: nonces.is_none() });

        let read_remote = async {
            match read_msg(recv).await? {
                Handshake::PairDecision { accept } => Ok(accept),
                other => Err(protocol(format!("unexpected {other:?}"))),
            }
        };
        tokio::pin!(read_remote);
        let local_answer = self.await_answer(request, answer, PAIR_TIMEOUT);
        tokio::pin!(local_answer);
        // Watch for the other side's decision while waiting for ours, so a decline over
        // there closes the prompt here right away.
        let mut remote: Option<bool> = None;
        let local = tokio::select! {
            local = &mut local_answer => local,
            r = &mut read_remote => match r {
                Ok(true) => {
                    remote = Some(true);
                    local_answer.await
                }
                Ok(false) => {
                    remote = Some(false);
                    self.inner.pending.lock().unwrap().remove(&request);
                    false
                }
                Err(e) => {
                    self.inner.pending.lock().unwrap().remove(&request);
                    return Err(e);
                }
            },
        };
        write_msg(send, &Handshake::PairDecision { accept: local }).await?;
        let remote = match remote {
            Some(r) => r,
            None if !local => false,
            None => tokio::time::timeout(PAIR_TIMEOUT, read_remote).await.map_err(|_| Error::Timeout)??,
        };

        self.finish_pairing(conn, send, device, local, remote).await
    }

    async fn finish_pairing(
        &self,
        conn: &quinn::Connection,
        send: &mut quinn::SendStream,
        device: &DeviceInfo,
        local: bool,
        remote: bool,
    ) -> Result<()> {
        if local && remote {
            self.inner.trust.lock().unwrap().add(device.clone(), Some(conn.remote_address()))?;
            self.rediscover();
            self.emit(Event::Paired { device: device.clone() });
            Ok(())
        } else {
            let reason = if !local { "declined on this device" } else { "declined on the other device" };
            self.emit(Event::PairingFailed { device: device.clone(), reason: reason.into() });
            // Give the decision time to reach the peer before the connection drops.
            let _ = send.finish();
            let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
            Err(Error::Declined)
        }
    }

    fn welcome(&self) -> Handshake {
        Handshake::Welcome { device: self.info(), stay_connected: self.stays(), pairing: PAIRING_VERSION }
    }

    fn welcome_to(&self, device: &DeviceInfo, link: Link) -> Handshake {
        Handshake::Welcome { device: self.info(), stay_connected: self.keeps(device, link), pairing: PAIRING_VERSION }
    }

    fn stays(&self) -> bool {
        self.inner.settings.lock().unwrap().stay_connected
    }

    /// Whether the link with `peer` stays open with nothing going on, when it is on `link`:
    /// always with Stay Connected, and otherwise, on the network or the cable, between a
    /// phone that mirrors its notifications and a computer, and with a device the app keeps
    /// ([`Node::keep_link`]). Never from away, where an idle link costs mobile data.
    fn keeps(&self, peer: &DeviceInfo, link: Link) -> bool {
        self.stays() || keeps_link(&self.info(), peer, link, &self.inner.kept.lock().unwrap())
    }

    /// What is known of a paired device that isn't connected: what it last said itself.
    fn known(&self, id: &Fingerprint) -> Option<DeviceInfo> {
        self.inner.trust.lock().unwrap().get(id).map(|t| t.device.clone())
    }

    /// Keep the link with `id` open on the network, or stop keeping it: for what has to
    /// arrive the moment it happens, as this computer's notifications on a phone. Not saved.
    pub fn keep_link(&self, id: &Fingerprint, on: bool) {
        let added = {
            let mut kept = self.inner.kept.lock().unwrap();
            if on {
                kept.insert(*id)
            } else {
                kept.remove(id);
                false
            }
        };
        if added {
            self.inner.redial.lock().unwrap().remove(id);
            self.reconnect_kept();
        }
    }

    /// A new connection that isn't on a better link than the registered one (away while
    /// the network one is up) can be refused as a duplicate, unless the old one is gone: a
    /// device that changed networks can't say goodbye on the one it left, so it's checked.
    async fn clear_stale(&self, id: &Fingerprint, new: &quinn::Connection) {
        let old = self.inner.peers.lock().unwrap().get(id).map(|p| p.conn.clone());
        let Some(old) = old.filter(|o| o.stable_id() != new.stable_id() && o.close_reason().is_none() && link_of(o.remote_address()) >= link_of(new.remote_address())) else { return };
        if !alive(&old).await {
            debug!("{}'s old link is gone", id.short());
            old.close(0u32.into(), b"gone");
        }
    }

    /// The networks this device is on changed (the service or the app saw it). Links that
    /// no longer answer close at once rather than after their 30 s timeout (away ones are
    /// iroh's to move), devices that stay connected are dialed again (away from home when
    /// the network can't reach them), and iroh looks for its paths again.
    pub fn network_changed(&self) {
        let node = self.clone();
        tokio::spawn(async move {
            let away = node.inner.away.lock().unwrap().clone();
            if let Some(away) = away {
                away.network_change().await;
            }
            let links: Vec<(Fingerprint, quinn::Connection, bool)> = node
                .inner
                .peers
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, p)| link_of(p.conn.remote_address()) != Link::Away)
                .map(|(id, p)| (*id, p.conn.clone(), p.peer_stays))
                .collect();
            for (id, conn, peer_stays) in links {
                let node = node.clone();
                tokio::spawn(async move {
                    if alive(&conn).await {
                        return;
                    }
                    debug!("link to {} is gone with the network", id.short());
                    conn.close(0u32.into(), b"gone");
                    if node.stays() || peer_stays {
                        let _ = node.ensure_connection(&id).await;
                    }
                });
            }
            if node.stays() {
                node.reconnect_all();
            } else {
                node.inner.redial.lock().unwrap().clear();
                node.reconnect_kept();
            }
        });
    }

    fn register(&self, conn: quinn::Connection, device: DeviceInfo, dialer: Fingerprint, peer_stays: bool) {
        let id = device.id;
        {
            let mut peers = self.inner.peers.lock().unwrap();
            if let Some(existing) = peers.get(&id).filter(|p| p.conn.stable_id() != conn.stable_id()) {
                // A cable beats the network, which beats away from home; both sides see which
                // link each connection is. Otherwise both sides dialed at once: keep the
                // connection opened by the smaller id, which both sides agree on.
                let (new_link, old_link) = (link_of(conn.remote_address()), link_of(existing.conn.remote_address()));
                let keep_old = if new_link != old_link { old_link > new_link } else { existing.dialer < dialer };
                if existing.conn.close_reason().is_none() && keep_old {
                    conn.close(0u32.into(), b"duplicate");
                    return;
                }
                existing.conn.close(0u32.into(), b"duplicate");
            }
            peers.insert(id, Peer { conn: conn.clone(), device: device.clone(), dialer, activity: Activity::new(), peer_stays });
        }
        self.inner.redial.lock().unwrap().remove(&id);
        if let Err(e) = self.inner.trust.lock().unwrap().touch(&device, conn.remote_address()) {
            warn!("could not save device address: {e}");
        }
        if self.inner.trust.lock().unwrap().contains(&id) {
            self.send_discovery_key(conn.clone());
        }
        self.emit(Event::Connected { device: device.clone() });
        tokio::spawn(self.clone().serve_peer(conn, device));
    }

    async fn serve_peer(self, conn: quinn::Connection, device: DeviceInfo) {
        loop {
            tokio::select! {
                bi = conn.accept_bi() => match bi {
                    Ok((send, recv)) => { tokio::spawn(self.clone().handle_stream(device.clone(), send, recv, None)); }
                    Err(_) => break,
                },
                uni = conn.accept_uni() => match uni {
                    Ok(mut recv) => {
                        if let Some((_, a)) = self.live(&device.id) {
                            a.touch();
                        }
                        let node = self.clone();
                        // Use the connection carrying this message even if the peer reconnects.
                        let link = link_of(conn.remote_address());
                        let from = device.clone();
                        tokio::spawn(async move {
                            match read_msg::<Message>(&mut recv).await {
                                Ok(Message::Notify { title, body }) => node.emit(Event::Notification { from, title, body }),
                                // What acts on this computer without asking needs everything
                                // allowed from away, like the deck
                                Ok(Message::Clipboard { .. } | Message::OpenUrl { .. }) if !node.deck_allowed(link, &from.id) => debug!("{} may not use the clipboard or links from away", from.name),
                                Ok(Message::Clipboard { text }) if text.len() <= MAX_CLIPBOARD => {
                                    node.emit(Event::Clipboard { from, text })
                                }
                                Ok(Message::Clipboard { .. }) => debug!("oversized clipboard from {}", from.name),
                                Ok(Message::Renamed { name }) => node.peer_renamed(from.id, name),
                                Ok(Message::Features { features }) => match crate::settings::accept_features(features) {
                                    Some(features) => node.peer_changed(from.id, |d| d.features = features),
                                    None => debug!("bad features from {}", from.name),
                                },
                                Ok(Message::DiscoveryKey { key }) => node.peer_discovery_key(&from, &key),
                                Ok(Message::Ping) => {}
                                Ok(Message::OpenUrl { url }) if is_web_link(&url) => node.emit(Event::OpenUrl { from, url }),
                                Ok(Message::OpenUrl { .. }) => debug!("refused a link from {} that isn't http(s)", from.name),
                                Ok(Message::Battery(battery)) if battery.level <= 100 => {
                                    let changed = node.inner.batteries.lock().unwrap().insert(from.id, battery) != Some(battery);
                                    if changed {
                                        node.emit(Event::Battery { from, battery });
                                    }
                                }
                                Ok(Message::Battery(_)) => debug!("bad battery level from {}", from.name),
                                Ok(Message::NotificationPosted(mut n))
                                    if !n.key.is_empty() && n.key.len() <= MAX_KEY && n.icon.as_ref().is_none_or(|i| i.len() <= MAX_ICON) =>
                                {
                                    if n.picture.as_ref().is_some_and(|p| p.len() > MAX_ICON) {
                                        n.picture = None;
                                    }
                                    let skip = n.messages.len().saturating_sub(MAX_HISTORY);
                                    n.messages.drain(..skip);
                                    for m in &mut n.messages {
                                        truncate(&mut m.text, MAX_TEXT);
                                    }
                                    if let Some(subject) = &mut n.subject {
                                        truncate(subject, 1000);
                                    }
                                    node.emit(Event::NotificationPosted { from, notification: n })
                                }
                                Ok(Message::NotificationPosted(_)) => debug!("bad notification from {}", from.name),
                                Ok(Message::NotificationRemoved { key, reply_kept }) => node.emit(Event::NotificationRemoved { from, key, reply_kept }),
                                Ok(Message::NotificationReply { key, text }) => node.emit(Event::NotificationReply { from, key, text }),
                                Ok(Message::NotificationAction { key, action }) => node.emit(Event::NotificationAction { from, key, action }),
                                Ok(Message::NotificationDismiss { key }) => node.emit(Event::NotificationDismissed { from, key }),
                                Ok(Message::MediaState(state)) => {
                                    let newer = {
                                        let mut seqs = node.inner.media_seq.lock().unwrap();
                                        let last = seqs.entry(from.id).or_insert(0);
                                        let newer = state.seq > *last;
                                        if newer {
                                            *last = state.seq;
                                        }
                                        newer
                                    };
                                    if newer {
                                        node.emit(Event::MediaState { from, state });
                                    }
                                }
                                Ok(Message::MediaCommand { player, command }) => node.emit(Event::MediaCommand { from, player, command }),
                                Ok(Message::MediaWatch { on }) => node.emit(Event::MediaWatch { from, on }),
                                Ok(Message::VolumeState(state)) if state.level.is_finite() => {
                                    let newer = {
                                        let mut seqs = node.inner.volume_seq.lock().unwrap();
                                        let last = seqs.entry(from.id).or_insert(0);
                                        let newer = state.seq > *last;
                                        if newer {
                                            *last = state.seq;
                                        }
                                        newer
                                    };
                                    if newer {
                                        node.emit(Event::VolumeState { from, state });
                                    }
                                }
                                Ok(Message::VolumeState(_)) => debug!("bad volume from {}", from.name),
                                // Not a number, or out of range: nothing, or within 0 to 1
                                Ok(Message::VolumeSet { level, muted }) => {
                                    let level = level.filter(|l| l.is_finite()).map(|l| l.clamp(0.0, 1.0));
                                    if level.is_some() || muted.is_some() {
                                        node.emit(Event::VolumeSet { from, level, muted });
                                    }
                                }
                                Ok(Message::VolumeWatch { on }) => node.emit(Event::VolumeWatch { from, on }),
                                Ok(Message::ControlsState(state)) if [state.media, state.ringtone, state.alarm].iter().all(|l| l.is_finite()) => {
                                    let newer = {
                                        let mut seqs = node.inner.controls_seq.lock().unwrap();
                                        let last = seqs.entry(from.id).or_insert(0);
                                        let newer = state.seq > *last;
                                        if newer {
                                            *last = state.seq;
                                        }
                                        newer
                                    };
                                    if newer {
                                        node.emit(Event::ControlsState { from, state });
                                    }
                                }
                                Ok(Message::ControlsState(_)) => debug!("bad controls from {}", from.name),
                                Ok(Message::ControlsSet(change)) => {
                                    let change = change.tidy();
                                    if !change.is_empty() {
                                        node.emit(Event::ControlsSet { from, change });
                                    }
                                }
                                Ok(Message::ControlsWatch { on }) => node.emit(Event::ControlsWatch { from, on }),
                                Ok(Message::ControlsRefused { what, reason }) => {
                                    node.emit(Event::ControlsRefused { from, what: what.chars().take(40).collect(), reason: reason.chars().take(200).collect() })
                                }
                                Ok(Message::CallState { state, contact }) => node.emit(Event::CallState { from, state, contact }),
                                Ok(Message::Heartbeat) => node.emit(Event::Heartbeat { from }),
                                Ok(Message::ClipboardWatch { on }) => node.emit(Event::ClipboardWatch { from, on }),
                                Ok(Message::CameraState { session, state }) => node.emit(Event::CameraState { from, session, state }),
                                Ok(Message::Locate) => node.emit(Event::LocateRequest { from }),
                                Ok(Message::TerminalList) => node.emit(Event::TerminalListRequest { from }),
                                Ok(Message::Terminals { list }) => node.emit(Event::Terminals { from, list }),
                                Ok(Message::Location { lat, lon, accuracy_m, at_ms }) => {
                                    if lat.is_finite() && lon.is_finite() && lat.abs() <= 90.0 && lon.abs() <= 180.0 {
                                        node.emit(Event::Location { from, lat, lon, accuracy_m: accuracy_m.filter(|a| a.is_finite() && *a >= 0.0), at_ms });
                                    }
                                }
                                Ok(Message::LocationRefused { reason }) => {
                                    node.emit(Event::LocationRefused { from, reason: reason.chars().take(200).collect() })
                                }
                                Ok(Message::ScreenRotation { degrees }) if degrees < 360 && degrees.is_multiple_of(90) => node.emit(Event::ScreenRotation { from, degrees }),
                                Ok(Message::ScreenRotation { .. }) => debug!("bad rotation from {}", from.name),
                                Ok(Message::ComputerNotification { key, app, title, body, at_ms }) => {
                                    let cut = |s: String, n: usize| s.chars().take(n).collect::<String>();
                                    node.emit(Event::ComputerNotification { from, key: cut(key, 80), app: cut(app, 80), title: cut(title, 200), body: cut(body, 1000), at_ms })
                                }
                                Ok(Message::SnapRequest) => node.emit(Event::SnapRequest { from }),
                                Ok(Message::SnapRefused { reason }) => {
                                    node.inner.snap_wait.lock().unwrap().remove(&from.id);
                                    node.emit(Event::SnapRefused { from, reason: reason.chars().take(200).collect() })
                                }
                                Ok(Message::Picture { image }) => {
                                    if image.len() <= MAX_PICTURE {
                                        node.emit(Event::Picture { from, image });
                                    }
                                }
                                Ok(
                                    Message::SmsListThreads { .. }
                                    | Message::SmsListMessages { .. }
                                    | Message::SmsSend { .. }
                                    | Message::SmsThreads { .. }
                                    | Message::SmsMessages { .. }
                                    | Message::SmsMessage { .. }
                                    | Message::SmsSent { .. },
                                ) if !node.deck_allowed(link, &from.id) => debug!("{} may not use texts from away", from.name),
                                Ok(Message::SmsListThreads { limit }) => node.emit(Event::SmsListThreads { from, limit: limit.clamp(1, MAX_SMS) }),
                                Ok(Message::SmsListMessages { thread, before_ms, limit }) => {
                                    node.emit(Event::SmsListMessages { from, thread, before_ms, limit: limit.clamp(1, MAX_SMS) })
                                }
                                Ok(Message::SmsSend { to, text, .. }) if to.is_empty() || !sms_fits(&to, &text) => debug!("{} asked for a text that is empty or too big", from.name),
                                Ok(Message::SmsSend { client_id, to, text }) => node.emit(Event::SmsSend { from, client_id, to, text }),
                                Ok(Message::SmsThreads { threads }) => node.emit(Event::SmsThreads { from, threads }),
                                Ok(Message::SmsMessages { thread, messages, more }) => node.emit(Event::SmsMessages { from, thread, messages, more }),
                                Ok(Message::SmsMessage { thread, message }) => node.emit(Event::SmsMessage { from, thread, message }),
                                Ok(Message::SmsSent { client_id, ok, error }) => node.emit(Event::SmsSent { from, client_id, ok, error }),
                                Ok(Message::HeartbeatWatch { on, every_s }) => node.emit(Event::HeartbeatWatch { from, on, every_s: every_s.max(5) }),
                                Ok(Message::Ring) => node.emit(Event::Ring { from, on: true }),
                                Ok(Message::RingStop) => node.emit(Event::Ring { from, on: false }),
                                Ok(Message::UsbPlugged { phones }) => node.emit(Event::UsbPlugged { from, phones }),
                                Ok(Message::UsbConnect { key }) => node.emit(Event::UsbConnect { from, key }),
                                Ok(Message::Direct { step }) if step.is_valid() => node.direct_step(from, step),
                                Ok(Message::Direct { .. }) => debug!("bad direct link step from {}", from.name),
                                Ok(Message::InboxHistory { app, conversation, before_ms, limit }) if app.len() <= MAX_KEY && conversation.len() <= MAX_KEY => {
                                    node.emit(Event::InboxHistory { from, app, conversation, before_ms, limit: limit.min(MAX_PAGE) })
                                }
                                Ok(Message::InboxHistoryPage { app, conversation, mut messages, more })
                                    if app.len() <= MAX_KEY && conversation.len() <= MAX_KEY && messages.len() <= MAX_PAGE as usize =>
                                {
                                    for m in &mut messages {
                                        truncate(&mut m.text, MAX_TEXT);
                                    }
                                    node.emit(Event::InboxHistoryPage { from, app, conversation, messages, more })
                                }
                                Ok(Message::InboxHistory { .. } | Message::InboxHistoryPage { .. }) => debug!("bad conversation history from {}", from.name),
                                Ok(Message::GalleryChanged) => node.emit(Event::GalleryChanged { from }),
                                Ok(Message::TurnOn { feature }) if feature.len() <= 64 => node.emit(Event::TurnOnRequest { from, feature }),
                                Ok(Message::TurnOn { .. }) => debug!("bad turn_on from {}", from.name),
                                Ok(Message::DeckOpen | Message::DeckRun { .. }) if !node.deck_allowed(link, &from.id) => debug!("{} may not use the deck from away", from.name),
                                Ok(Message::DeckOpen) => node.emit(Event::DeckOpen { from }),
                                Ok(Message::DeckClose) => node.emit(Event::DeckClose { from }),
                                Ok(Message::DeckRun { action, value }) if action.len() <= MAX_KEY && value.is_none_or(f64::is_finite) => {
                                    node.emit(Event::DeckRun { from, action, value: value.map(|v| v.clamp(0.0, 1.0)) })
                                }
                                Ok(Message::DeckActions { actions }) if actions.len() <= MAX_DECK => node.emit(Event::DeckActions { from, actions }),
                                Ok(Message::DeckState { states }) if states.len() <= MAX_DECK => node.emit(Event::DeckState { from, states }),
                                Ok(Message::DeckStats { stats }) if stats.len() <= MAX_DECK => node.emit(Event::DeckStats { from, stats }),
                                Ok(Message::DeckRun { .. } | Message::DeckActions { .. } | Message::DeckState { .. } | Message::DeckStats { .. }) => debug!("bad deck message from {}", from.name),
                                Ok(Message::DeckLayout { layouts }) => node.emit(Event::DeckLayout { from, layouts }),
                                Ok(Message::DeckLayoutSave { base_version, layouts }) => node.emit(Event::DeckLayoutSave { from, base_version, layouts }),
                                Ok(Message::DeckLayoutRefused { code, reason, version }) if reason.len() <= MAX_KEY => node.emit(Event::DeckLayoutRefused { from, code, reason, version }),
                                Ok(Message::DeckLayoutRefused { .. }) => debug!("bad deck_layout_refused from {}", from.name),
                                Ok(Message::DeckThemeDraft { theme }) if theme.as_ref().is_none_or(|t| t.check().is_ok()) => node.emit(Event::DeckThemeDraft { from, theme }),
                                Ok(Message::DeckThemeDraft { .. }) => debug!("bad deck_theme_draft from {}", from.name),
                                Err(e) => debug!("bad message from {}: {e}", from.name),
                            }
                        });
                    }
                    Err(_) => break,
                },
            }
        }
        let mut peers = self.inner.peers.lock().unwrap();
        if peers.get(&device.id).is_some_and(|p| p.conn.stable_id() == conn.stable_id()) {
            peers.remove(&device.id);
            drop(peers);
            self.emit(Event::Disconnected { id: device.id });
            // A link that is kept comes back by itself when the device is still there.
            if !self.stays() {
                let node = self.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(REDIAL_SOON).await;
                    node.reconnect_kept();
                });
            }
        }
    }

    /// What discovery announces and looks for now.
    fn announce(&self) -> Announce {
        let trust = self.inner.trust.lock().unwrap().list();
        let peers = trust
            .iter()
            .filter_map(|t| {
                let key = hex::decode(t.discovery_key.as_deref()?).ok()?.try_into().ok()?;
                Some((t.device.clone(), key))
            })
            .collect();
        Announce {
            me: self.info(),
            key: *self.inner.discovery_key.lock().unwrap(),
            legacy: trust.iter().any(|t| t.discovery_key.is_none()),
            pairing_until: self.inner.invite.lock().unwrap().as_ref().map(|(_, until)| *until),
            peers,
        }
    }

    /// Tell discovery what changed (name, key, paired devices, pairing mode).
    fn rediscover(&self) {
        if let Some(d) = self.inner.discovery.lock().unwrap().as_ref() {
            d.update(self.announce());
        }
    }

    fn send_discovery_key(&self, conn: quinn::Connection) {
        let msg = Message::DiscoveryKey { key: hex::encode(*self.inner.discovery_key.lock().unwrap()) };
        tokio::spawn(async move {
            if let Ok(mut s) = conn.open_uni().await {
                let _ = write_msg(&mut s, &msg).await;
                let _ = s.finish();
            }
        });
    }

    fn peer_discovery_key(&self, from: &DeviceInfo, key: &str) {
        if key.len() != 64 || hex::decode(key).is_err() {
            return debug!("bad discovery key from {}", from.name);
        }
        match self.inner.trust.lock().unwrap().set_discovery_key(&from.id, &key.to_lowercase()) {
            Ok(false) => return,
            Ok(true) => {}
            Err(e) => return warn!("could not save a discovery key: {e}"),
        }
        self.rediscover();
    }

    fn peer_renamed(&self, id: Fingerprint, name: String) {
        let name = crate::settings::clean_name(&name);
        if !name.is_empty() {
            self.peer_changed(id, |d| d.name = name);
        }
    }

    fn peer_changed(&self, id: Fingerprint, change: impl FnOnce(&mut DeviceInfo)) {
        let device = {
            let mut peers = self.inner.peers.lock().unwrap();
            let Some(p) = peers.get_mut(&id) else { return };
            change(&mut p.device);
            (p.device.clone(), p.conn.remote_address())
        };
        if let Err(e) = self.inner.trust.lock().unwrap().touch(&device.0, device.1) {
            warn!("could not save device details: {e}");
        }
        self.emit(Event::DeviceUpdated { device: device.0 });
    }

    /// A new bidirectional stream: a file offer or a media session request. `lane`: it came
    /// over a direct link, kept up while what it carries goes on.
    async fn handle_stream(self, from: DeviceInfo, send: quinn::SendStream, mut recv: quinn::RecvStream, lane: Option<Busy>) {
        let first = match read_value(&mut recv).await {
            Ok(v) => v,
            Err(e) => return debug!("bad stream from {}: {e}", from.name),
        };
        match first.get("type").and_then(|t| t.as_str()) {
            Some("offer") => match serde_json::from_value(first) {
                Ok(TransferMsg::Offer { id, files, import, clipboard, apps }) => self.handle_offer(from, send, recv, id, files, import, clipboard, apps, lane).await,
                _ => debug!("bad offer from {}", from.name),
            },
            Some("preflight") => match serde_json::from_value(first) {
                Ok(PreflightMsg::Preflight { bytes, files, apps }) => self.handle_preflight(from, send, bytes, files, apps).await,
                _ => debug!("bad preflight from {}", from.name),
            },
            Some("session_request") => match serde_json::from_value(first) {
                Ok(SessionMsg::SessionRequest { id, kind, terminal, choose }) => self.handle_session(from, send, recv, id, kind, terminal, choose).await,
                _ => debug!("bad session request from {}", from.name),
            },
            Some("fs") => {
                let mut first = first;
                if let Some(o) = first.as_object_mut() {
                    o.remove("type");
                }
                let Ok(request) = serde_json::from_value::<FsRequest>(first) else {
                    return debug!("bad file request from {}", from.name);
                };
                let away_refused = !self.allowed_from_here(&from.id);
                let call = FsCall::new(from, request, send, recv);
                if away_refused {
                    let _ = call.error("this device shares its files only on the same network", false).await;
                    return;
                }
                let served = self.inner.fs.lock().unwrap().is_none();
                let unserved = if served { self.inner.fs_tx.send(call).err().map(|e| e.0) } else { Some(call) };
                if let Some(call) = unserved {
                    let _ = call.error("this device doesn't share its files", false).await;
                }
            }
            Some("gallery") => {
                let mut first = first;
                if let Some(o) = first.as_object_mut() {
                    o.remove("type");
                }
                let Ok(request) = serde_json::from_value::<GalleryRequest>(first) else {
                    return debug!("bad gallery request from {}", from.name);
                };
                let away_refused = !self.allowed_from_here(&from.id);
                let call = GalleryCall::new(from, request, send);
                if away_refused {
                    let _ = call.error("this device shows its photos only on the same network").await;
                    return;
                }
                let served = self.inner.gallery.lock().unwrap().is_none();
                let unserved = if served { self.inner.gallery_tx.send(call).err().map(|e| e.0) } else { Some(call) };
                if let Some(call) = unserved {
                    let _ = call.error("this device doesn't share its photos").await;
                }
            }
            other => debug!("unknown stream {other:?} from {}", from.name),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_session(self, from: DeviceInfo, mut send: quinn::SendStream, recv: quinn::RecvStream, id: Uuid, kind: SessionKind, terminal: Option<crate::protocol::TerminalOpen>, choose: bool) {
        let decline = |reason: &str, tries_left: Option<u32>| SessionMsg::SessionDecline { reason: Some(reason.into()), tries_left };
        // From away, screens, control, camera, microphone and terminals need the user's yes
        // for this device beforehand; it isn't even asked otherwise.
        if !self.allowed_from_here(&from.id) {
            let _ = write_msg(&mut send, &decline("away", None)).await;
            let _ = send.finish();
            return;
        }
        // The sound a device plays is shared only by one that says it can (feature `sound`)
        if kind == SessionKind::Sound && !self.info().features.iter().any(|f| f == "sound") {
            let _ = write_msg(&mut send, &decline("unsupported", None)).await;
            let _ = send.finish();
            return;
        }
        // A keyboard and mouse are handed over only to a computer that says it can take them
        if kind == SessionKind::Handover && !self.info().features.iter().any(|f| f == "handover") {
            let _ = write_msg(&mut send, &decline("unsupported", None)).await;
            let _ = send.finish();
            return;
        }
        // Refused before anyone is asked: there is nothing Bluetooth could show.
        if self.link(&from.id) == Some(Link::Bluetooth) && too_much_for_bluetooth(kind) {
            let _ = write_msg(&mut send, &decline("bluetooth", None)).await;
            let _ = send.finish();
            return;
        }
        let busy = self.live(&from.id).map(|(_, a)| a.hold());
        // A terminal: whoever runs them judges the code first.
        let mut terminal_id = None;
        let mut ask = true;
        if kind == SessionKind::Terminal {
            let verdict = match terminal {
                Some(open) => {
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let call = TerminalCall { request: id, from: from.clone(), open, verdict: tx };
                    match self.inner.terminals_tx.send(call) {
                        Ok(()) => tokio::time::timeout(Duration::from_secs(20), rx).await.ok().and_then(|v| v.ok()),
                        Err(_) => None,
                    }
                }
                None => None,
            };
            match verdict.unwrap_or(Verdict::Decline { reason: "unsupported".into(), tries_left: None }) {
                Verdict::Accept { terminal } => {
                    terminal_id = Some(terminal);
                    ask = false;
                }
                Verdict::Confirm { terminal } => terminal_id = Some(terminal),
                Verdict::Decline { reason, tries_left } => {
                    let _ = write_msg(&mut send, &decline(&reason, tries_left)).await;
                    let _ = send.finish();
                    return;
                }
            }
        }
        // Otherwise asks, unless the user allowed this device the screen for good; from away
        // it always asks.
        let from_away = self.link(&from.id) == Some(Link::Away);
        if kind.may_always_allow()
            && !from_away
            && self.inner.trust.lock().unwrap().get(&from.id).is_some_and(|t| if kind.controls() { t.allow_control } else { t.allow_screen })
        {
            ask = false;
        }
        let accepted = !ask || {
            let answer = self.expect_answer(id);
            self.emit(Event::SessionRequest { request: id, from: from.clone(), kind, from_away });
            self.await_answer(id, answer, OFFER_TIMEOUT).await
        };
        let unsupported = self.inner.unsupported.lock().unwrap().remove(&id);
        let reply = match (accepted, unsupported) {
            (true, _) => {
                let size = self.inner.session_sizes.lock().unwrap().remove(&id);
                SessionMsg::SessionAccept { width: size.map(|s| s.0), height: size.map(|s| s.1), terminal: terminal_id }
            }
            (false, true) => decline("unsupported", None),
            (false, false) => SessionMsg::SessionDecline { reason: None, tries_left: None },
        };
        if write_msg(&mut send, &reply).await.is_err() || !accepted {
            let _ = send.finish();
            return;
        }
        let sharing = !kind.requester_shares();
        self.emit(Event::SessionStarted { session: id, peer: from.clone(), kind, sharing });
        let choose = choose && matches!(kind, SessionKind::Screen | SessionKind::Control);
        let session = Session { id, peer: from, kind, sharing, size: None, choose, send, recv, _busy: busy, events: self.inner.events.clone() };
        // Nobody to run it (no daemon took the receiver): dropping ends it.
        let _ = self.inner.sessions_tx.send(session);
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_offer(
        self,
        from: DeviceInfo,
        mut send: quinn::SendStream,
        mut recv: quinn::RecvStream,
        id: Uuid,
        files: Vec<FileEntry>,
        import: bool,
        clipboard: bool,
        apps: Vec<AppInfo>,
        lane: Option<Busy>,
    ) {
        let apps = valid_apps(apps, &files);
        // What it says it sends has to add up; and from away, files that nobody asked for
        // (imports, the clipboard) need everything allowed from away, like the rest of what acts here
        let total = total_size(&files).filter(|_| files.len() <= MAX_OFFER_FILES);
        let unasked_from_away = (import || clipboard) && !self.allowed_from_here(&from.id);
        let Some(total) = total.filter(|_| !unasked_from_away) else {
            debug!("declined an offer from {}: {}", from.name, if unasked_from_away { "away" } else { "its sizes don't add up" });
            let _ = write_msg(&mut send, &TransferMsg::Decline).await;
            let _ = send.finish();
            return;
        };
        let busy = self.live(&from.id).map(|(_, a)| a.hold());
        // Clipboard files: one small file, into a folder of their own, kept until the next.
        let clipboard_to = if clipboard {
            if files.len() != 1 || total > MAX_CLIPBOARD_FILE {
                let _ = write_msg(&mut send, &TransferMsg::Decline).await;
                let _ = send.finish();
                return;
            }
            let dir = self.inner.config.data_dir.join("clipboard");
            let _ = std::fs::remove_dir_all(&dir);
            Some(dir)
        } else {
            None
        };
        // What this device asked for goes where it said, without asking.
        let asked = {
            let mut expected = self.inner.expected.lock().unwrap();
            match expected.remove(&id) {
                Some((peer, into, at)) if peer == from.id && at.elapsed() < EXPECTED_FOR => Some(into),
                Some(other) if other.0 != from.id => {
                    expected.insert(id, other);
                    None
                }
                _ => None,
            }
        };
        // Imports go to their own folder, never ask, and are refused where not taken.
        let import_to = if clipboard_to.is_some() {
            clipboard_to.clone()
        } else if asked.is_some() {
            asked
        } else if import {
            let base = self.inner.import_dir.lock().unwrap().clone();
            match base {
                Some(base) => Some(base.join(folder_name(&from.name))),
                None => {
                    let _ = write_msg(&mut send, &TransferMsg::Decline).await;
                    let _ = send.finish();
                    return;
                }
            }
        } else {
            None
        };
        // The picture of a snap this computer asked for is taken at once; anything else asks
        let snapped = import_to.is_none() && !import && self.is_asked_snap(&from.id, &files);
        let auto = import_to.is_some()
            || snapped
            || self.inner.settings.lock().unwrap().auto_accept
            || self.inner.trust.lock().unwrap().get(&from.id).is_some_and(|t| t.auto_accept);
        let accepted = auto || self.ask_offer(&from, id, &files, &apps).await;
        if !accepted {
            let _ = write_msg(&mut send, &TransferMsg::Decline).await;
            let _ = send.finish();
            self.emit(Event::TransferFailed { transfer: id, reason: "declined".into() });
            return;
        }

        let node = self.clone();
        let from_clip = from.clone();
        let from_apps = from.clone();
        let to_clipboard = clipboard_to.is_some();
        let over_lane = lane.is_some();
        let (apps_started, apps_done, files_done) = (apps.clone(), apps, files.clone());
        let task = tokio::spawn(async move {
            // The direct link it comes over stays up until it's done
            let _lane = lane;
            let result = async {
                let dir = match import_to {
                    Some(dir) => dir,
                    None => node.inner.settings.lock().unwrap().download_dir.clone(),
                };
                let plan = transfer::plan(&dir, &files).await?;
                let offsets: Vec<u64> = plan.iter().map(|f| f.offset).collect();
                let start = offsets.iter().sum();
                // Better to say no now than to fill the disk and fail at the end
                let need: u64 = total.saturating_sub(start);
                if let Some(free) = crate::space::free(&dir)
                    && need.saturating_add(node.inner.config.keep_free) > free
                {
                    let _ = write_msg(&mut send, &TransferMsg::Decline).await;
                    let _ = send.finish();
                    return Err(invalid(format!("not enough room: {need} bytes to receive, {free} free")));
                }
                write_msg(&mut send, &TransferMsg::Accept { offsets }).await?;
                // A clipboard file isn't a download: it shows up as `ClipboardFile` only.
                if !to_clipboard {
                    let route = if over_lane { Route::Direct } else { node.link(&from.id).map_or(Route::Lan, Route::from) };
                    node.emit(Event::TransferStarted { transfer: id, peer: from, direction: Direction::Incoming, files, total, import, apps: apps_started });
                    node.emit(Event::TransferRoute { transfer: id, route, setting_up_direct: false, why_not_direct: None });
                }
                let events = node.inner.events.clone();
                let mut report = move |bytes| {
                    let _ = events.send(Event::TransferProgress { transfer: id, bytes, total });
                };
                let mut progress = Progress::new(start, &mut report);
                transfer::receive_files(&mut send, &mut recv, &plan, &mut progress).await
            }
            .await;
            node.inner.transfers.lock().unwrap().remove(&id);
            drop(busy);
            if let (true, Ok(saved)) = (to_clipboard, &result)
                && let Some(path) = saved.first()
            {
                node.emit(Event::ClipboardFile { from: from_clip, path: path.clone() });
            }
            let arrived = match &result {
                Ok(saved) if !apps_done.is_empty() => Some(received_apps(&apps_done, &files_done, saved)),
                _ => None,
            };
            node.emit(match result {
                Ok(saved) => Event::TransferComplete { transfer: id, saved },
                Err(e) => Event::TransferFailed { transfer: id, reason: e.to_string() },
            });
            if let Some(apps) = arrived {
                node.emit(Event::AppsReceived { transfer: id, from: from_apps, apps });
            }
        });
        self.inner.transfers.lock().unwrap().insert(id, task.abort_handle());
    }

    async fn discovery_loop(self, mut rx: mpsc::UnboundedReceiver<DiscoveryEvent>) {
        while let Some(ev) = rx.recv().await {
            match ev {
                DiscoveryEvent::Found { device, addrs } => self.device_found(device, addrs),
                DiscoveryEvent::Lost { id } => self.device_lost(&id),
            }
        }
    }

    /// Dial paired devices that are not connected, at their last known address and any
    /// address discovery found. Runs right away at startup, then periodically.
    async fn reconnect_loop(self) {
        let mut tick = tokio::time::interval(RECONNECT_EVERY);
        loop {
            tick.tick().await;
            if self.stays() {
                self.reconnect_all();
            } else {
                self.reconnect_kept();
            }
        }
    }

    /// Dial the paired devices whose link is kept ([`Node::keeps`]) and that are not
    /// connected, on the network only. One that doesn't answer is tried less and less
    /// often and then no more, until it is seen on the network again, the network changes
    /// or it connects by itself: a phone that left home is not dialed all day.
    fn reconnect_kept(&self) {
        let (me, kept) = (self.info(), self.inner.kept.lock().unwrap().clone());
        let targets: Vec<Fingerprint> =
            self.inner.trust.lock().unwrap().list().into_iter().filter(|t| keeps_link(&me, &t.device, Link::Lan, &kept)).map(|t| t.device.id).collect();
        let now = Instant::now();
        for id in targets {
            let resting = self.inner.redial.lock().unwrap().get(&id).is_some_and(|(_, due)| due.is_none_or(|due| now < due));
            if resting || self.is_connected(&id) {
                continue;
            }
            let node = self.clone();
            tokio::spawn(async move {
                if let Err(e) = node.connect_to(&id, false).await {
                    debug!("reconnect to {} failed: {e}", id.short());
                    let mut redial = node.inner.redial.lock().unwrap();
                    let fails = redial.get(&id).map_or(0, |(n, _)| *n) + 1;
                    let wait = RECONNECT_EVERY.saturating_mul(1 << (fails - 1).min(5)).min(REDIAL_MAX);
                    redial.insert(id, (fails, (fails < REDIAL_TRIES).then(|| Instant::now() + wait)));
                }
            });
        }
    }

    fn reconnect_all(&self) {
        let targets: Vec<Fingerprint> =
            self.inner.trust.lock().unwrap().list().into_iter().map(|t| t.device.id).filter(|id| !self.is_connected(id)).collect();
        for id in targets {
            let node = self.clone();
            tokio::spawn(async move {
                if let Err(e) = node.ensure_connection(&id).await {
                    debug!("reconnect to {} failed: {e}", id.short());
                }
            });
        }
    }

    /// Close connections that have had nothing going on for `idle_after`. Both sides run
    /// this; whichever notices first closes, and the next send dials again.
    async fn idle_loop(self) {
        let idle = self.inner.config.idle_after;
        let period = (idle / 4).clamp(Duration::from_millis(100), Duration::from_secs(15));
        loop {
            tokio::time::sleep(period).await;
            if self.stays() {
                continue;
            }
            let (me, kept) = (self.info(), self.inner.kept.lock().unwrap().clone());
            for p in self.inner.peers.lock().unwrap().values() {
                let keeps = p.peer_stays || keeps_link(&me, &p.device, link_of(p.conn.remote_address()), &kept);
                if !keeps && p.activity.idle_for().is_some_and(|d| d >= idle) {
                    debug!("closing idle connection to {}", p.device.name);
                    p.conn.close(0u32.into(), b"idle");
                }
            }
        }
    }
}

/// Direct links (docs/protocol.md §4.17): a Wi-Fi link of their own between two nearby
/// devices, set up for big transfers, which then go over a second connection on it. The
/// host (a phone) makes the link, the joiner (a computer) joins it; their apps do that
/// part, the core relays the steps, waits, and carries the transfers.
impl Node {
    /// Set up a direct link with a device now, and wait until it's up; big transfers do it
    /// by themselves.
    pub async fn direct_link(&self, to: &Fingerprint) -> Result<()> {
        self.ensure_connection(to).await?;
        let host = self.direct_role(to).ok_or(Error::Unsupported)?;
        self.inner.direct_failed.lock().unwrap().remove(to);
        if self.direct_wait(to, host).await.is_some() {
            return Ok(());
        }
        let reason = self.inner.direct_failed.lock().unwrap().get(to).map(|(_, r)| r.clone());
        Err(invalid(format!("no direct link: {}", reason.as_deref().unwrap_or("it didn't come up"))))
    }

    /// Tell the other device what this one's app did for a direct link (`end` ends it, as
    /// [`Node::direct_end`]).
    pub async fn direct_send(&self, to: &Fingerprint, step: DirectStep) -> Result<()> {
        if !step.is_valid() {
            return Err(invalid("that direct link step isn't valid"));
        }
        if let DirectStep::End { reason } = step {
            self.direct_end(to, reason).await;
            return Ok(());
        }
        let joins_groups = self.peer_info(to).is_some_and(|p| p.features.iter().any(|f| f == "direct_group"));
        if matches!(step, DirectStep::Invite { group: Some(_), .. }) && !joins_groups {
            return Err(invalid("that device doesn't join direct link groups"));
        }
        self.send_message(to, &Message::Direct { step }).await
    }

    /// The joiner's last step: the link is up and the host said where it is (`up`), so
    /// open the connection for transfers over it.
    pub async fn direct_dial(&self, to: &Fingerprint, addr: SocketAddr) -> Result<()> {
        let connecting = self.inner.endpoint.connect(addr, "linksy")?;
        let conn = tokio::time::timeout(HANDSHAKE_TIMEOUT, connecting).await.map_err(|_| Error::Timeout)??;
        if tls::peer_fingerprint(&conn)? != *to {
            conn.close(0u32.into(), b"wrong device");
            return Err(protocol("another device answered on the direct link"));
        }
        tokio::time::timeout(HANDSHAKE_TIMEOUT, self.handshake(conn, Intent::Direct, None)).await.map_err(|_| Error::Timeout)??;
        Ok(())
    }

    /// End the direct link with a device, up or being set up: the other device hears it,
    /// and both get `DirectEnded`.
    pub async fn direct_end(&self, to: &Fingerprint, reason: Option<String>) {
        if self.direct_drop(to, reason.clone()) {
            let _ = self.send_message(to, &Message::Direct { step: DirectStep::End { reason } }).await;
        }
    }

    /// Whether this device hosts (`true`) or joins (`false`) a direct link with `to`, from
    /// what both can do. When both could do either (two phones), the one with the smaller
    /// id hosts, which both work out the same.
    fn direct_role(&self, to: &Fingerprint) -> Option<bool> {
        match (self.can_direct(to, true), self.can_direct(to, false)) {
            (true, true) => Some(self.inner.id < *to),
            (host, join) => (host || join).then_some(host),
        }
    }

    /// Credentials for a group the host makes, when both devices do groups (`direct_group`).
    /// Tell the channel this computer's Wi-Fi is on (MHz), or that it isn't on one.
    pub fn set_wifi_frequency(&self, frequency: Option<u32>) {
        *self.inner.wifi_frequency.lock().unwrap() = frequency.filter(|f| (2400..=7125).contains(f));
    }

    fn wifi_frequency(&self) -> Option<u32> {
        *self.inner.wifi_frequency.lock().unwrap()
    }

    fn direct_group(&self, to: &Fingerprint) -> Option<DirectGroup> {
        let has = |features: &[String]| features.iter().any(|f| f == "direct_group");
        if has(&self.info().features) && self.peer_info(to).is_some_and(|p| has(&p.features)) {
            DirectGroup::random().ok()
        } else {
            None
        }
    }

    /// Whether this device can host (or join) a direct link that `to` joins (or hosts).
    fn can_direct(&self, to: &Fingerprint, host: bool) -> bool {
        let (mine, theirs) = if host { ("direct_host", "direct_join") } else { ("direct_join", "direct_host") };
        self.info().features.iter().any(|f| f == mine) && self.peer_info(to).is_some_and(|p| p.features.iter().any(|f| f == theirs))
    }

    /// What a direct link would do for a send of `total` bytes to `to` now, over `link`.
    /// `head_start`: seconds of the setup that cost nothing (the user is still choosing).
    fn direct_outlook(&self, to: &Fingerprint, link: Link, total: u64, head_start: f64) -> DirectPlan {
        if self.lane(to).is_some() {
            return DirectPlan::Up;
        }
        if link == Link::Usb {
            return DirectPlan::Not { why: Skip::Cable };
        }
        if self.direct_role(to).is_none() {
            return DirectPlan::Not { why: Skip::Unsupported };
        }
        if let Some((_, reason)) = self.inner.direct_failed.lock().unwrap().get(to).filter(|(at, _)| at.elapsed() < DIRECT_RETRY) {
            return DirectPlan::Not { why: Skip::Failed { reason: reason.clone() } };
        }
        let rates = self.inner.rates.lock().unwrap().get(to).cloned().unwrap_or_default();
        if rates.direct_pays(link, total, self.inner.config.direct_min, head_start) {
            DirectPlan::Will
        } else {
            DirectPlan::Not { why: Skip::Small }
        }
    }

    /// The direct link a transfer of `total` bytes to `to` goes over: the one up, or a new
    /// one when it's worth the wait; and why there isn't one when it was tried and failed.
    /// With a `transfer`, the wait is announced ([`Event::TransferRoute`]).
    async fn direct_for(&self, to: &Fingerprint, total: u64, transfer: Option<Uuid>) -> (Option<(quinn::Connection, Arc<Activity>)>, Option<String>) {
        let Some(link) = self.link(to) else { return (None, None) };
        match self.direct_outlook(to, link, total, 0.0) {
            DirectPlan::Up => (self.lane(to), None),
            DirectPlan::Not { why: Skip::Failed { reason } } => (None, Some(reason)),
            DirectPlan::Not { .. } => (None, None),
            DirectPlan::Will => {
                let Some(host) = self.direct_role(to) else { return (None, None) };
                if let Some(transfer) = transfer {
                    self.emit(Event::TransferRoute { transfer, route: link.into(), setting_up_direct: true, why_not_direct: None });
                }
                match self.direct_wait(to, host).await {
                    Some(lane) => (Some(lane), None),
                    None => (None, self.inner.direct_failed.lock().unwrap().get(to).map(|(_, why)| why.clone())),
                }
            }
        }
    }

    /// Start a direct link with `to`, or join the attempt under way, and wait for it; the
    /// one up when there is one.
    async fn direct_wait(&self, to: &Fingerprint, host: bool) -> Option<(quinn::Connection, Arc<Activity>)> {
        if let Some(lane) = self.lane(to) {
            return Some(lane);
        }
        let (mut outcome, started) = self.direct_begin(to);
        if started {
            info!("setting up a direct link");
            if host {
                self.emit(Event::DirectWanted { id: *to, group: self.direct_group(to) });
            } else if let Err(e) = self.send_message(to, &Message::Direct { step: DirectStep::Ask { frequency: self.wifi_frequency() } }).await {
                self.direct_drop(to, Some(e.to_string()));
            }
        }
        // Its own timer ends the attempt when it doesn't come up
        let _ = outcome.wait_for(Option::is_some).await;
        self.lane(to)
    }

    /// The attempt at a direct link with `to` under way, or a new one (`true`), which
    /// fails if it isn't up in time.
    fn direct_begin(&self, to: &Fingerprint) -> (watch::Receiver<Option<bool>>, bool) {
        let mut direct = self.inner.direct.lock().unwrap();
        if let Some(a) = direct.get(to) {
            return (a.outcome.subscribe(), false);
        }
        let attempt = self.inner.direct_attempts.fetch_add(1, Ordering::SeqCst);
        let (outcome, rx) = watch::channel(None);
        direct.insert(*to, Attempt { n: attempt, outcome, since: Instant::now() });
        let (node, id) = (self.clone(), *to);
        tokio::spawn(async move {
            tokio::time::sleep(DIRECT_SETUP).await;
            let pending = node.inner.direct.lock().unwrap().get(&id).is_some_and(|a| a.n == attempt);
            if pending {
                node.direct_end(&id, Some("it took too long".into())).await;
            }
        });
        (rx, true)
    }

    /// Drop the direct link with `to`, or the attempt at one (remembered as failed); false
    /// when there was neither.
    fn direct_drop(&self, to: &Fingerprint, reason: Option<String>) -> bool {
        let lane = self.inner.lanes.lock().unwrap().remove(to);
        let attempt = self.inner.direct.lock().unwrap().remove(to);
        if let Some(a) = &attempt {
            let why = reason.clone().unwrap_or_else(|| "the other device ended it".into());
            info!("no direct link: {why}");
            self.inner.direct_failed.lock().unwrap().insert(*to, (Instant::now(), why));
            a.outcome.send_replace(Some(false));
        }
        if let Some(lane) = &lane {
            lane.conn.close(0u32.into(), b"direct link ended");
        }
        let any = lane.is_some() || attempt.is_some();
        if any {
            self.emit(Event::DirectEnded { id: *to, reason });
        }
        any
    }

    /// A step of a direct link from `from`: the core's part, then the app's.
    fn direct_step(&self, from: DeviceInfo, step: DirectStep) {
        let id = from.id;
        let refuse = |why: &str| {
            let (node, step) = (self.clone(), DirectStep::End { reason: Some(why.into()) });
            tokio::spawn(async move {
                let _ = node.send_message(&id, &Message::Direct { step }).await;
            });
        };
        match step {
            // Up already: nothing to set up
            DirectStep::Ask { .. } if self.lane(&id).is_some() => {}
            DirectStep::Ask { frequency } if self.direct_role(&id) == Some(true) => {
                if self.direct_begin(&id).1 {
                    // The group on the joiner's channel, when it said which
                    let group = self.direct_group(&id).map(|g| DirectGroup { frequency, ..g });
                    self.emit(Event::DirectWanted { id, group });
                }
            }
            DirectStep::Ask { .. } => refuse("this device can't host a direct link"),
            DirectStep::Invite { .. } if self.direct_role(&id) != Some(false) => refuse("this device can't join a direct link"),
            DirectStep::End { reason } => {
                self.direct_drop(&id, reason);
            }
            DirectStep::Keep { seconds } => self.hold_lane(&id, seconds),
            step => {
                if matches!(step, DirectStep::Invite { .. }) {
                    self.direct_begin(&id);
                }
                self.emit(Event::Direct { from, step });
            }
        }
    }

    fn lane(&self, id: &Fingerprint) -> Option<(quinn::Connection, Arc<Activity>)> {
        let lanes = self.inner.lanes.lock().unwrap();
        let lane = lanes.get(id).filter(|l| l.conn.close_reason().is_none())?;
        Some((lane.conn.clone(), lane.activity.clone()))
    }

    /// A direct link's connection is up, either side.
    fn add_lane(&self, conn: quinn::Connection, device: DeviceInfo) {
        let activity = Activity::new();
        let old = self.inner.lanes.lock().unwrap().insert(device.id, Lane { conn: conn.clone(), activity: activity.clone() });
        if let Some(old) = old {
            old.conn.close(0u32.into(), b"replaced");
        }
        if let Some(a) = self.inner.direct.lock().unwrap().remove(&device.id) {
            self.inner.rates.lock().unwrap().entry(device.id).or_default().learn_setup(a.since.elapsed().as_secs_f64());
            a.outcome.send_replace(Some(true));
        }
        self.inner.direct_failed.lock().unwrap().remove(&device.id);
        info!(addr = %conn.remote_address(), "direct link to {} up", device.name);
        self.emit(Event::DirectLinked { id: device.id });
        tokio::spawn(self.clone().serve_lane(conn, device, activity));
    }

    /// Transfers arriving over a direct link; it closes once nothing has gone on for a while.
    async fn serve_lane(self, conn: quinn::Connection, device: DeviceInfo, activity: Arc<Activity>) {
        let idle = self.inner.config.direct_idle;
        let mut check = tokio::time::interval((idle / 4).clamp(Duration::from_millis(100), Duration::from_secs(5)));
        let why = loop {
            tokio::select! {
                bi = conn.accept_bi() => match bi {
                    Ok((send, recv)) => {
                        tokio::spawn(self.clone().handle_stream(device.clone(), send, recv, Some(activity.hold())));
                    }
                    Err(e) => break e.to_string(),
                },
                _ = check.tick() => if activity.idle_for().is_some_and(|d| d >= idle) {
                    conn.close(0u32.into(), b"idle");
                    break "idle here".into();
                },
            }
        };
        let mine = {
            let mut lanes = self.inner.lanes.lock().unwrap();
            let mine = lanes.get(&device.id).is_some_and(|l| l.conn.stable_id() == conn.stable_id());
            if mine {
                lanes.remove(&device.id);
            }
            mine
        };
        if mine {
            info!("direct link to {} down: {why}", device.name);
            self.emit(Event::DirectEnded { id: device.id, reason: None });
        }
    }
}

/// Routes: which way bytes go, and getting a faster one ready (docs/protocol.md §4.22).
impl Node {
    /// How a connected device is reached now: a direct link when one is up, else the
    /// connection's own route.
    pub fn route(&self, id: &Fingerprint) -> Option<Route> {
        let link = self.link(id)?;
        Some(if self.lane(id).is_some() { Route::Direct } else { link.into() })
    }

    /// What sending `bytes` to `to` would do now, without doing it: the route, whether a
    /// direct link is up or would be set up first, and a rough time. `None` when it isn't
    /// connected (sending connects it, and the route is known then).
    pub fn plan_send(&self, to: &Fingerprint, bytes: u64) -> Option<SendPlan> {
        self.plan(to, bytes, 0.0, self.link(to)?)
    }

    /// [`Node::plan_send`] as if the connection went over `link`; for tests, which run on
    /// loopback, where every link is a cable.
    #[doc(hidden)]
    pub fn plan_send_over(&self, to: &Fingerprint, bytes: u64, link: Link) -> SendPlan {
        self.plan(to, bytes, 0.0, link).expect("a plan")
    }

    fn plan(&self, to: &Fingerprint, bytes: u64, head_start: f64, link: Link) -> Option<SendPlan> {
        let direct = self.direct_outlook(to, link, bytes, head_start);
        let rates = self.inner.rates.lock().unwrap().get(to).cloned().unwrap_or_default();
        let seconds = match &direct {
            DirectPlan::Up => rates.estimate(Route::Direct, bytes, false),
            DirectPlan::Will => rates.estimate(Route::Direct, bytes, true),
            DirectPlan::Not { .. } => rates.estimate(link.into(), bytes, false),
        };
        let route = if self.lane(to).is_some() { Route::Direct } else { link.into() };
        Some(SendPlan { route, direct, seconds: Some(seconds) })
    }

    /// The user is choosing what to send, `bytes` of it so far: have the best route ready
    /// by the time they tap Send. A direct link that will pay for itself starts to come up
    /// now (half its setup counts as free, since choosing takes time), and one that's up
    /// stays up for 90 s more; both devices keep it. Call again as the selection grows;
    /// it does nothing twice. Returns the plan; `DirectLinked` / `DirectEnded` say how it
    /// went. Nothing is sent.
    pub async fn prepare_send(&self, to: &Fingerprint, bytes: u64) -> Option<SendPlan> {
        Some(self.prepare(to, bytes, self.link(to)?))
    }

    /// [`Node::prepare_send`] as if the connection went over `link`; for tests.
    #[doc(hidden)]
    pub async fn prepare_send_over(&self, to: &Fingerprint, bytes: u64, link: Link) -> SendPlan {
        self.prepare(to, bytes, link)
    }

    fn prepare(&self, to: &Fingerprint, bytes: u64, link: Link) -> SendPlan {
        let head = self.inner.rates.lock().unwrap().get(to).cloned().unwrap_or_default().setup_secs() / 2.0;
        let plan = self.plan(to, bytes, head, link).expect("a plan");
        match plan.direct {
            DirectPlan::Up => self.keep_direct(to, WARM_KEEP),
            DirectPlan::Will => {
                if let Some(host) = self.direct_role(to) {
                    let (node, to) = (self.clone(), *to);
                    tokio::spawn(async move {
                        if node.direct_wait(&to, host).await.is_some() {
                            node.keep_direct(&to, WARM_KEEP);
                        }
                    });
                }
            }
            DirectPlan::Not { .. } => {}
        }
        plan
    }

    /// Hold the direct link with `to` open for `secs` more, here and there.
    fn keep_direct(&self, to: &Fingerprint, secs: u32) {
        self.hold_lane(to, secs);
        let (node, to) = (self.clone(), *to);
        tokio::spawn(async move {
            let _ = node.send_message(&to, &Message::Direct { step: DirectStep::Keep { seconds: secs } }).await;
        });
    }

    /// Don't close the direct link with `to` for idleness for `secs`.
    fn hold_lane(&self, to: &Fingerprint, secs: u32) {
        if let Some((_, activity)) = self.lane(to) {
            let busy = activity.hold();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(secs.min(MAX_KEEP) as u64)).await;
                drop(busy);
            });
        }
    }

    /// What to tell the user when `to` declined `bytes` in `files` files: no room, if it
    /// says so, else just that it was declined.
    async fn why_declined(&self, to: &Fingerprint, bytes: u64, files: u32) -> Error {
        match tokio::time::timeout(Duration::from_secs(3), self.preflight(to, bytes, files, Vec::new())).await {
            Ok(Ok(reply)) if !reply.has_room_for(bytes) => {
                let name = self.peer_info(to).map_or_else(|| "the other device".into(), |p| p.name);
                invalid(format!("{name} doesn't have room for this: it needs {} and has {} free", crate::space::show(bytes), crate::space::show(reply.free.unwrap_or(0))))
            }
            _ => Error::Declined,
        }
    }

    /// A transfer of `bytes` over `route` took `took`: what that route can do.
    fn learn_rate(&self, to: &Fingerprint, route: Route, bytes: u64, took: Duration) {
        self.inner.rates.lock().unwrap().entry(*to).or_default().learn(route, bytes, took.as_secs_f64());
    }
}

/// Away from home (docs/protocol.md §4.13).
impl Node {
    /// The user's own relay (settings) wins over the one the service lists (config).
    fn away_relay(&self) -> Option<String> {
        self.settings().relay.or_else(|| self.inner.config.relay.clone())
    }

    /// Whether the away endpoint has anyone to serve: a paired device that knows how to
    /// reach this one away and still may (their week isn't over). Without a relay, devices
    /// learn its addresses only while it runs, so it always does.
    fn away_needed(&self) -> bool {
        if !self.settings().away {
            return false;
        }
        self.away_relay().is_none() || self.inner.trust.lock().unwrap().list().iter().any(|t| t.device.away.is_some() && t.lease_ok())
    }

    /// Run the away endpoint only while it's needed, on the relay in use (desktop#26: it
    /// holds about 10 MB and is never idle).
    async fn away_loop(self) {
        let mut events = self.subscribe();
        let mut unneeded: Option<Instant> = None;
        loop {
            let needed = self.away_needed();
            let away = self.inner.away.lock().unwrap().clone();
            match away {
                // Another relay: start again on it (its away connections drop; devices learn
                // the new relay at their next handshake)
                Some(a) if needed && !a.uses(self.away_relay().as_deref()) => {
                    self.stop_away().await;
                    self.start_away().await;
                }
                Some(_) if needed => unneeded = None,
                // Turned off: no contact with the relay from now on
                Some(_) if !self.settings().away => {
                    self.stop_away().await;
                    unneeded = None;
                }
                Some(_) => {
                    if unneeded.get_or_insert_with(Instant::now).elapsed() >= AWAY_REST {
                        self.stop_away().await;
                        unneeded = None;
                    }
                }
                None if needed => self.start_away().await,
                None => self.rest_away(),
            }
            let tick = tokio::time::sleep(AWAY_CHECK);
            tokio::pin!(tick);
            loop {
                tokio::select! {
                    _ = &mut tick => break,
                    event = events.recv() => match event {
                        // Pairing, a handshake (an away address, the week renewed), settings
                        Ok(Event::Paired { .. } | Event::Connected { .. } | Event::SettingsChanged { .. }) | Err(broadcast::error::RecvError::Lagged(_)) => break,
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Closed) => return,
                    },
                }
            }
        }
    }

    /// While the endpoint rests, the handshake still says how to reach it through the relay
    /// (and nothing while away from home is off).
    fn rest_away(&self) {
        let resting = self.away_relay().filter(|_| self.settings().away).and_then(|relay| crate::away::Away::resting_addr(&self.inner.config.data_dir, &relay).ok());
        self.inner.info.lock().unwrap().away = resting;
    }

    async fn start_away(&self) {
        let relay = self.away_relay();
        let away = match crate::away::Away::start(&self.inner.config.data_dir, relay.as_deref()).await {
            Ok(a) => a,
            Err(e) => return warn!("away from home is off: {e}"),
        };
        self.inner.info.lock().unwrap().away = Some(away.addr());
        *self.inner.away.lock().unwrap() = Some(away.clone());
        let port = match self.local_addr() {
            Ok(a) => a.port(),
            Err(_) => return,
        };
        // Only paired devices met on the same network or cable within the week.
        let node = self.clone();
        tokio::spawn(away.clone().accept_loop(port, move |iroh_id| node.away_allowed(iroh_id)));
        // Its addresses change (networks, the relay's answer): what the next handshake says.
        let node = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                // Replaced (another relay) or stopped: this one has nothing to say.
                if !node.inner.away.lock().unwrap().as_ref().is_some_and(|a| Arc::ptr_eq(a, &away)) {
                    break;
                }
                let now = away.addr();
                node.inner.info.lock().unwrap().away = Some(now);
            }
        });
    }

    /// Close the away endpoint, if it runs.
    async fn stop_away(&self) {
        let away = self.inner.away.lock().unwrap().take();
        if let Some(away) = away {
            self.rest_away();
            let _ = tokio::time::timeout(Duration::from_secs(2), away.close()).await;
        }
    }

    fn away_allowed(&self, iroh_id: &str) -> bool {
        if !self.settings().away {
            return false;
        }
        let trust = self.inner.trust.lock().unwrap();
        trust.list().iter().any(|t| t.device.away.as_ref().is_some_and(|a| a.id == iroh_id) && t.lease_ok())
    }

    /// Whether the away endpoint runs now: it rests while no device could use it.
    pub fn away_running(&self) -> bool {
        self.inner.away.lock().unwrap().is_some()
    }

    /// How a connected device is reached now.
    pub fn link(&self, id: &Fingerprint) -> Option<Link> {
        self.inner.peers.lock().unwrap().get(id).map(|p| link_of(p.conn.remote_address()))
    }

    /// Allow everything from away for a paired device (screens, files, camera…), or only
    /// the small things.
    pub fn set_away_all(&self, id: &Fingerprint, on: bool) -> Result<()> {
        if !self.inner.trust.lock().unwrap().set_away_all(id, on)? {
            return Err(Error::NotPaired);
        }
        self.emit(Event::DeviceUpdated { device: self.peer_info(id).or_else(|| self.inner.trust.lock().unwrap().get(id).map(|t| t.device.clone())).ok_or(Error::NotPaired)? });
        Ok(())
    }

    /// Accept files from a paired device without asking, or ask again.
    pub fn set_auto_accept(&self, id: &Fingerprint, on: bool) -> Result<()> {
        if !self.inner.trust.lock().unwrap().set_auto_accept(id, on)? {
            return Err(Error::NotPaired);
        }
        self.emit(Event::DeviceUpdated { device: self.peer_info(id).or_else(|| self.inner.trust.lock().unwrap().get(id).map(|t| t.device.clone())).ok_or(Error::NotPaired)? });
        Ok(())
    }

    /// Let a paired device control this computer (pointer, keyboard) without asking, or ask again.
    pub fn set_allow_control(&self, id: &Fingerprint, on: bool) -> Result<()> {
        if !self.inner.trust.lock().unwrap().set_allow_control(id, on)? {
            return Err(Error::NotPaired);
        }
        self.emit(Event::DeviceUpdated { device: self.peer_info(id).or_else(|| self.inner.trust.lock().unwrap().get(id).map(|t| t.device.clone())).ok_or(Error::NotPaired)? });
        Ok(())
    }

    /// Let a paired device see the screen without asking, or ask again.
    pub fn set_allow_screen(&self, id: &Fingerprint, on: bool) -> Result<()> {
        if !self.inner.trust.lock().unwrap().set_allow_screen(id, on)? {
            return Err(Error::NotPaired);
        }
        self.emit(Event::DeviceUpdated { device: self.peer_info(id).or_else(|| self.inner.trust.lock().unwrap().get(id).map(|t| t.device.clone())).ok_or(Error::NotPaired)? });
        Ok(())
    }

    /// Whether `from` may have `what` now: on the same network or cable always; away only
    /// if its user allowed everything from away for it.
    fn allowed_from_here(&self, from: &Fingerprint) -> bool {
        self.link(from) != Some(Link::Away) || self.inner.trust.lock().unwrap().get(from).is_some_and(|t| t.away_all)
    }

    /// Check the link that carried the deck message, even if that connection has closed.
    fn deck_allowed(&self, link: Link, from: &Fingerprint) -> bool {
        link != Link::Away || self.inner.trust.lock().unwrap().get(from).is_some_and(|t| t.away_all)
    }

    /// Connect to a paired device away from home: through iroh, then Linksy's own
    /// handshake with the pinned key. [`Node::ensure_connection`] races it with the
    /// network; public for tests.
    pub async fn connect_away(&self, id: &Fingerprint) -> Result<DeviceInfo> {
        let conn = self.away_connection(id).await?;
        tokio::time::timeout(HANDSHAKE_TIMEOUT, self.handshake(conn, Intent::Connect, None)).await.map_err(|_| Error::Timeout)??;
        self.peer_info(id).ok_or(Error::Unreachable)
    }

    /// A connection to a paired device through iroh, ready for the handshake.
    async fn away_connection(&self, id: &Fingerprint) -> Result<quinn::Connection> {
        let away = self.inner.away.lock().unwrap().clone().ok_or(Error::Unreachable)?;
        if !self.settings().away {
            return Err(Error::Unreachable);
        }
        let to = {
            let trust = self.inner.trust.lock().unwrap();
            let t = trust.get(id).ok_or(Error::NotPaired)?;
            if !t.lease_ok() {
                return Err(Error::Unreachable);
            }
            t.device.away.clone().ok_or(Error::Unreachable)?
        };
        let local = away.dial(&to).await?;
        self.race_connect(&[local], id).await
    }
}

/// Whether a connection still reaches the other side: it acknowledges a message that does
/// nothing within [`PROBE_TIMEOUT`], or at least something came from it meanwhile (a link
/// that a transfer fills answers late).
async fn alive(conn: &quinn::Connection) -> bool {
    let heard = conn.stats().udp_rx.datagrams;
    let probe = async {
        let mut send = conn.open_uni().await.ok()?;
        write_msg(&mut send, &Message::Ping).await.ok()?;
        send.finish().ok()?;
        send.stopped().await.ok()
    };
    match tokio::time::timeout(PROBE_TIMEOUT, probe).await {
        Ok(answer) => answer.is_some(),
        Err(_) => conn.close_reason().is_none() && conn.stats().udp_rx.datagrams != heard,
    }
}

/// The first of two attempts to succeed, else the first one's error.
async fn first_ok<T>(a: impl Future<Output = Result<T>>, b: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::pin!(a, b);
    let (mut a_done, mut b_done, mut error) = (false, false, None);
    while !(a_done && b_done) {
        tokio::select! {
            r = &mut a, if !a_done => match r {
                Ok(v) => return Ok(v),
                Err(e) => (a_done, error) = (true, Some(e)),
            },
            r = &mut b, if !b_done => match r {
                Ok(v) => return Ok(v),
                Err(_) => b_done = true,
            },
        }
    }
    Err(error.unwrap_or(Error::Unreachable))
}

/// Commit and reveal (docs/protocol.md §4.4). Returns (dialer's nonce, listener's).
async fn exchange_nonces(send: &mut quinn::SendStream, recv: &mut quinn::RecvStream, incoming: bool) -> Result<([u8; 32], [u8; 32])> {
    let mut mine = [0u8; 32];
    getrandom::fill(&mut mine).map_err(std::io::Error::other)?;
    if incoming {
        write_msg(send, &Handshake::PairCommit { commit: hex::encode(Sha256::digest(mine)) }).await?;
        let theirs = read_nonce(recv).await?;
        write_msg(send, &Handshake::PairNonce { nonce: hex::encode(mine) }).await?;
        return Ok((theirs, mine));
    }
    let mut commit = [0u8; 32];
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, read_msg(recv)).await.map_err(|_| Error::Timeout)?? {
        Handshake::PairCommit { commit: c } => hex::decode_to_slice(c, &mut commit).map_err(|_| protocol("bad pairing commitment"))?,
        other => return Err(protocol(format!("unexpected {other:?}"))),
    }
    write_msg(send, &Handshake::PairNonce { nonce: hex::encode(mine) }).await?;
    let theirs = read_nonce(recv).await?;
    if <[u8; 32]>::from(Sha256::digest(theirs)) != commit {
        return Err(protocol("pairing nonce doesn't match its commitment"));
    }
    Ok((mine, theirs))
}

async fn read_nonce(recv: &mut quinn::RecvStream) -> Result<[u8; 32]> {
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, read_msg(recv)).await.map_err(|_| Error::Timeout)?? {
        Handshake::PairNonce { nonce } => {
            let mut out = [0u8; 32];
            hex::decode_to_slice(nonce, &mut out).map_err(|_| protocol("bad pairing nonce"))?;
            Ok(out)
        }
        other => Err(protocol(format!("unexpected {other:?}"))),
    }
}

/// An `http(s)` link with something after the scheme, no longer than [`MAX_URL`]: the only
/// kind a device may ask another to open.
fn is_web_link(url: &str) -> bool {
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    let rest = if lower.starts_with("https://") {
        &url[8..]
    } else if lower.starts_with("http://") {
        &url[7..]
    } else {
        return false;
    };
    !rest.is_empty() && url.len() <= MAX_URL && !url.chars().any(char::is_control)
}

/// Cut `text` to at most `max` bytes, on a character boundary.
fn truncate(text: &mut String, max: usize) {
    if text.len() > max {
        let end = (0..=max).rev().find(|&i| text.is_char_boundary(i)).unwrap_or(0);
        text.truncate(end);
    }
}

/// A device name as a folder name: no separators, nothing hidden or empty.
pub fn folder_name(name: &str) -> String {
    let clean: String = name.chars().map(|c| if c == '/' || c == '\\' || c.is_control() { '_' } else { c }).collect();
    let clean = clean.trim().trim_start_matches('.').to_string();
    if clean.is_empty() { "Phone".into() } else { clean }
}

/// Kernel buffers asked for the QUIC socket. Linux gives a UDP socket about 200 KB, which a
/// burst at Wi-Fi speed fills: the kernel drops what doesn't fit and QUIC slows down as if
/// the network were congested. The system caps what it gives (`net.core.rmem_max`).
const SOCKET_BUFFER: usize = 8 << 20;

fn bind_endpoint(identity: &Identity, addr: SocketAddr) -> Result<quinn::Endpoint> {
    let server = |addr: SocketAddr| -> Result<quinn::Endpoint> {
        let socket = std::net::UdpSocket::bind(addr)?;
        let s = socket2::SockRef::from(&socket);
        if let Err(e) = s.set_recv_buffer_size(SOCKET_BUFFER).and_then(|()| s.set_send_buffer_size(SOCKET_BUFFER)) {
            debug!("socket buffers: {e}");
        }
        let runtime = quinn::default_runtime().ok_or_else(|| protocol("no async runtime"))?;
        Ok(quinn::Endpoint::new(quinn::EndpointConfig::default(), Some(tls::server_config(identity)?), socket, runtime)?)
    };
    // Prefer a dual-stack socket; fall back to IPv4 where IPv6 is unavailable.
    let mut endpoint = match server(addr) {
        Ok(e) => e,
        Err(e) if addr.ip() == IpAddr::V6(Ipv6Addr::UNSPECIFIED) => {
            warn!("IPv6 bind failed ({e}), using IPv4");
            server(SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), addr.port()))?
        }
        Err(e) => return Err(e),
    };
    endpoint.set_default_client_config(tls::client_config(identity)?);
    Ok(endpoint)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn first_to_succeed_wins_without_waiting_for_the_other() {
        let slow = async {
            tokio::time::sleep(Duration::from_secs(60)).await;
            Ok(1)
        };
        let fails = async { Err::<i32, _>(Error::Timeout) };
        let quick = async { Ok(2) };
        assert_eq!(tokio::time::timeout(Duration::from_secs(1), first_ok(fails, quick)).await.unwrap().unwrap(), 2);
        let fails = async { Err::<i32, _>(Error::Timeout) };
        assert!(tokio::time::timeout(Duration::from_secs(1), first_ok(slow, fails)).await.is_err());
        let both = first_ok(async { Err::<i32, _>(Error::Timeout) }, async { Err(Error::NotPaired) }).await;
        assert!(matches!(both, Err(Error::Timeout)));
    }

    async fn test_node(dir: &std::path::Path) -> Node {
        let mut c = Config::new(dir.join("data"), dir.join("downloads"), "New");
        c.bind = "127.0.0.1".parse().unwrap();
        c.discovery = false;
        Node::start(c).await.unwrap()
    }

    /// A stranger's hello for `intent`, the answer it gets, over a fresh connection.
    async fn stranger_says(node: &Node, pairing: Option<u32>) -> Handshake {
        let stranger = Identity::generate().unwrap();
        let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
        endpoint.set_default_client_config(tls::client_config(&stranger).unwrap());
        let conn = endpoint.connect(node.local_addr().unwrap(), "linksy").unwrap().await.unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        let device = serde_json::json!({"id": Fingerprint::of(&stranger.cert), "name": "Stranger", "kind": "phone", "os": "android"});
        let mut hello = serde_json::json!({"type": "hello", "version": 1, "device": device, "intent": "pair"});
        if let Some(p) = pairing {
            hello["pairing"] = p.into();
        }
        write_msg(&mut send, &hello).await.unwrap();
        read_msg(&mut recv).await.unwrap()
    }

    #[test]
    fn sizes_that_overflow_are_not_a_small_total() {
        let file = |size| FileEntry { path: "f".into(), size };
        assert_eq!(total_size(&[file(1), file(2)]), Some(3));
        assert_eq!(total_size(&[file(1 << 63), file(1 << 63)]), None, "wrapped to 0 B before");
        assert_eq!(total_size(&[file(u64::MAX), file(1)]), None);
        assert_eq!(total_size(&[]), Some(0));
    }

    #[tokio::test]
    async fn nobody_is_asked_to_pair_unless_pairing_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let node = test_node(dir.path()).await;
        let mut events = node.subscribe();
        let answer = stranger_says(&node, Some(PAIRING_VERSION)).await;
        assert!(matches!(answer, Handshake::Reject { reason: RejectReason::NotPaired }), "{answer:?}");
        assert!(events.try_recv().is_err(), "no prompt for a pairing nobody opened");
        // Once the user opens it, the same hello is answered
        node.open_pairing();
        assert!(matches!(stranger_says(&node, Some(PAIRING_VERSION)).await, Handshake::Welcome { .. }));
    }

    #[tokio::test]
    async fn the_old_pairing_code_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let node = test_node(dir.path()).await;
        node.open_pairing();
        // 0.9.13 says no `pairing` at all; others say 0 or 1: all compare a code that two
        // TLS sessions could be ground into agreeing on
        for old in [None, Some(0), Some(PAIRING_VERSION - 1)] {
            let answer = stranger_says(&node, old).await;
            assert!(matches!(answer, Handshake::Reject { reason: RejectReason::IncompatibleVersion }), "{old:?}: {answer:?}");
        }
    }

    #[tokio::test]
    async fn only_a_couple_of_pairings_wait_for_an_answer_at_once() {
        let counter = std::sync::atomic::AtomicUsize::new(0);
        let (a, b) = (PairingSlot::take(&counter), PairingSlot::take(&counter));
        assert!(a.is_some() && b.is_some());
        assert!(PairingSlot::take(&counter).is_none());
        drop(a);
        assert!(PairingSlot::take(&counter).is_some(), "a finished one gives its place back");
    }

    #[tokio::test]
    async fn a_reveal_that_misses_its_commitment_ends_pairing() {
        let dir = tempfile::tempdir().unwrap();
        let node = test_node(dir.path()).await;
        let liar = Identity::generate().unwrap();
        let endpoint = quinn::Endpoint::server(tls::server_config(&liar).unwrap(), "127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = endpoint.local_addr().unwrap();
        let device = DeviceInfo { id: Fingerprint::of(&liar.cert), name: "Liar".into(), kind: DeviceKind::Phone, os: "android".into(), features: vec![], away: None };
        tokio::spawn(async move {
            let conn = endpoint.accept().await.unwrap().await.unwrap();
            let (mut send, mut recv) = conn.accept_bi().await.unwrap();
            let _: Handshake = read_msg(&mut recv).await.unwrap();
            write_msg(&mut send, &Handshake::Welcome { device, stay_connected: false, pairing: PAIRING_VERSION }).await.unwrap();
            write_msg(&mut send, &Handshake::PairCommit { commit: hex::encode(Sha256::digest([1u8; 32])) }).await.unwrap();
            let _: Handshake = read_msg(&mut recv).await.unwrap();
            write_msg(&mut send, &Handshake::PairNonce { nonce: hex::encode([2u8; 32]) }).await.unwrap();
            conn.closed().await;
        });
        let err = node.pair(addr).await.unwrap_err();
        assert!(err.to_string().contains("commitment"), "{err}");
        assert!(node.trusted().is_empty());
    }
}
