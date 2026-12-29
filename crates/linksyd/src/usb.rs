//! Phones over a USB cable (docs/protocol.md §4.11): lower latency than Wi-Fi for the webcam and
//! the microphone, and it works with no network at all.
//!
//! No developer options on the phone: this computer switches a plugged-in phone into
//! Android Open Accessory mode, which gives a plain two-way byte pipe to the Linksy app.
//! Linksy's own QUIC packets ride that pipe, framed, so everything works as on Wi-Fi,
//! encrypted end to end by the same pinned keys. On this side the bridge is a local UDP
//! socket: packets from the phone reach this node from 127.0.0.1, which is how the node
//! knows the connection is the cable (and prefers it to Wi-Fi).
//!
//! Switching a phone drops its file-transfer (MTP) mode until it's unplugged, and most of
//! the time a phone is plugged in only to charge: so plugging one in does nothing by itself
//! (desktop 0.8.7). The cable is used when someone asks (`connect`: the apps' Connect by
//! USB Cable, which also works before the phone is paired), or on its own for the phones
//! set to "use the cable automatically" (`set_auto`, kept in `usb-auto.json`, off by
//! default). The app shows the phones plugged in and how far each got (`status`).

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures_util::StreamExt;
use linksy_core::cable::{self, Frame};
use linksy_core::{Event, Node, PluggedPhone};
use linksy_ipc::{UsbPhone, UsbState, UsbStatus};
use nusb::hotplug::HotplugEvent;
use nusb::transfer::{Bulk, ControlIn, ControlOut, ControlType, In, Out, Recipient};
use nusb::{DeviceId, DeviceInfo};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

/// Google's ids for a device in accessory mode (with or without ADB and audio).
const AOA_VENDOR: u16 = 0x18d1;
const AOA_PRODUCTS: std::ops::RangeInclusive<u16> = 0x2d00..=0x2d05;
/// What the phone app's accessory filter matches, and the version of the framing
/// (`linksy_core::cable`).
const ACCESSORY: [&str; 4] = ["Linksy", "Linksy", "Linksy over USB", cable::ACCESSORY_VERSION];
const URI: &str = "https://linksy.diary.mg";
/// Phone makers whose phones may show no MTP or ADB interface (charging-only mode): Google,
/// Samsung, Xiaomi, OnePlus, Motorola, LG, Huawei, Sony, OPPO/realme, vivo, HTC, ZTE, Lenovo,
/// ASUS, Meizu, HMD/Nokia, Honor, Sharp, Kyocera, TCL/Alcatel, Fairphone, and two more.
const PHONE_VENDORS: &[u16] = &[
    0x18d1, 0x04e8, 0x2717, 0x2a70, 0x22b8, 0x1004, 0x12d1, 0x0fce, 0x22d9, 0x2d95, 0x0bb4, 0x19d2, 0x17ef, 0x0b05, 0x2a45, 0x2e04, 0x339b, 0x04dd, 0x0482, 0x1bbb, 0x2ae5, 0x2b4c, 0x1ebf,
];
/// Largest packet the bridge carries: QUIC's are far smaller.
const MAX_PACKET: usize = 65_535;
const TIMEOUT: Duration = Duration::from_secs(1);
/// Android gives a switched phone 10 s to come back as an accessory, and some wait for the
/// first unlock: one that came back as it was gets asked again, this many times.
const SWITCH_TRIES: u8 = 3;

pub static USB: OnceLock<Usb> = OnceLock::new();

#[derive(Clone)]
pub struct Usb {
    node: Node,
    choices: Arc<Mutex<Choices>>,
    /// What's plugged in now that looks like a phone, and how far it got.
    plugged: Arc<Mutex<HashMap<DeviceId, (DeviceInfo, UsbPhone)>>>,
    /// Phones' names by key, to name one back in accessory mode (it shows Google's ids).
    names: Arc<Mutex<HashMap<String, String>>>,
    /// Phones whose app never answered over the cable (Android gives up on the accessory
    /// after a few seconds): not switched again by themselves, which would loop.
    unanswered: Arc<Mutex<std::collections::HashSet<String>>>,
    watching: Arc<std::sync::atomic::AtomicBool>,
    /// What connected phones were last told is plugged in (`usb_plugged`, §4.11).
    told: Arc<Mutex<Vec<PluggedPhone>>>,
    /// Phones' accessory protocol versions by key: 2 and up take virtual input.
    versions: Arc<Mutex<HashMap<String, u16>>>,
    /// Each cable bridge's local port → its phone's key: the phone's connection comes from
    /// there.
    cables: Arc<Mutex<HashMap<u16, String>>>,
    /// The bridge of each phone in accessory mode, stopped when it's unplugged.
    links: Arc<Mutex<HashMap<DeviceId, tokio::task::AbortHandle>>>,
}

struct Choices {
    path: PathBuf,
    /// USB serial (or vendor:product) → switch it as soon as it's plugged in.
    phones: HashMap<String, bool>,
}

impl Choices {
    fn load(path: PathBuf) -> Self {
        let phones = std::fs::read(&path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        Choices { path, phones }
    }

    fn set(&mut self, key: String, yes: bool) {
        self.phones.insert(key, yes);
        if let Err(e) = serde_json::to_vec_pretty(&self.phones).map_err(std::io::Error::other).and_then(|b| linksy_core::identity::write_private(&self.path, &b)) {
            warn!("could not save {}: {e}", self.path.display());
        }
    }
}

impl Usb {
    /// `LINKSY_USB=always` switches every phone (tests).
    pub fn new(node: Node, data_dir: PathBuf) -> Self {
        Usb {
            node,
            // Before 0.8.7, usb.json kept the answers to the plug-in question; "use the cable
            // automatically" starts off for every phone
            choices: Arc::new(Mutex::new(Choices::load(data_dir.join("usb-auto.json")))),
            plugged: Arc::default(),
            names: Arc::default(),
            unanswered: Arc::default(),
            watching: Arc::default(),
            told: Arc::default(),
            versions: Arc::default(),
            cables: Arc::default(),
            links: Arc::default(),
        }
    }

    /// The plugged-in phone that is `phone` and takes virtual input (accessory protocol 2).
    /// Its key and USB device.
    fn input_phone(&self, phone: &linksy_core::Fingerprint, name: &str) -> Option<(String, DeviceInfo)> {
        let others = self.node.devices().iter().any(|d| d.device.id != *phone && d.device.os == "android");
        let plugged = self.plugged.lock().unwrap();
        let versions = self.versions.lock().unwrap();
        let able: Vec<(&UsbPhone, &DeviceInfo)> = plugged.values().filter(|(_, p)| versions.get(&p.key).is_some_and(|v| *v >= 2)).map(|(d, p)| (p, d)).collect();
        let on_cable = self.node.peer_address(phone).and_then(cable_port).and_then(|p| self.cables.lock().unwrap().get(&p).cloned());
        let keys: Vec<(&str, &str)> = able.iter().map(|(p, _)| (p.key.as_str(), p.name.as_str())).collect();
        pick(&keys, on_cable.as_deref(), name, others).map(|i| (able[i].0.key.clone(), able[i].1.clone()))
    }

    /// Whether `phone` (named `name`) can be driven from here over the cable.
    pub fn can_drive(&self, phone: &linksy_core::Fingerprint, name: &str) -> bool {
        self.input_phone(phone, name).is_some()
    }

    /// The USB device to drive `phone` through, opened.
    pub async fn drive(&self, phone: &linksy_core::Fingerprint, name: &str) -> Option<nusb::Device> {
        let (_, d) = self.input_phone(phone, name)?;
        d.open().await.ok()
    }

    /// Ask a phone which accessory protocol it speaks, once it's plugged in.
    fn probe(&self, key: String, d: DeviceInfo) {
        let versions = self.versions.clone();
        tokio::spawn(async move {
            let Ok(dev) = d.open().await else { return };
            let asked = dev.control_in(ControlIn { control_type: ControlType::Vendor, recipient: Recipient::Device, request: 51, value: 0, index: 0, length: 2 }, TIMEOUT).await;
            if let Ok(v) = asked
                && v.len() == 2
            {
                versions.lock().unwrap().insert(key, u16::from_le_bytes([v[0], v[1]]));
            }
        });
    }

    pub async fn run(self) {
        let mut watch = match nusb::watch_devices() {
            Ok(w) => w,
            Err(e) => return debug!("no USB hotplug: {e}"),
        };
        self.watching.store(true, std::sync::atomic::Ordering::Relaxed);
        tokio::spawn(self.clone().answer_phones());
        if let Ok(list) = nusb::list_devices().await {
            for d in list {
                self.clone().plugged(d);
            }
        }
        while let Some(event) = watch.next().await {
            match event {
                HotplugEvent::Connected(d) => self.clone().plugged(d),
                HotplugEvent::Disconnected(id) => {
                    self.plugged.lock().unwrap().remove(&id);
                    if let Some(link) = self.links.lock().unwrap().remove(&id) {
                        link.abort();
                    }
                    self.tell_phones();
                }
            }
        }
    }

    pub fn status(&self) -> UsbStatus {
        let mut phones: Vec<UsbPhone> = self.plugged.lock().unwrap().values().map(|(_, p)| p.clone()).collect();
        phones.sort_by(|a, b| a.name.cmp(&b.name));
        UsbStatus { watching: self.watching.load(std::sync::atomic::Ordering::Relaxed), phones }
    }

    /// Use a plugged-in phone with Linksy now (the apps' Connect by USB Cable).
    pub async fn connect(&self, key: &str) -> Result<(), String> {
        let found = self.plugged.lock().unwrap().iter().find(|(_, (_, p))| p.key == key).map(|(id, (d, _))| (*id, d.clone()));
        let (id, d) = found.ok_or("that phone isn't plugged in anymore")?;
        self.unanswered.lock().unwrap().remove(key);
        // The phone that is switched pairs over the cable if it isn't paired yet
        self.node.allow_cable_pairing();
        self.switch(id, &d).await
    }

    /// Switch this phone on its own whenever it's plugged in, or stop.
    pub fn set_auto(&self, key: &str, on: bool) {
        self.choices.lock().unwrap().set(key.to_string(), on);
        for (_, p) in self.plugged.lock().unwrap().values_mut() {
            if p.key == key {
                p.auto = on;
            }
        }
    }

    fn set_state(&self, id: DeviceId, state: UsbState, error: Option<String>) {
        if let Some((_, p)) = self.plugged.lock().unwrap().get_mut(&id) {
            p.state = state;
            p.error = error;
        }
        self.tell_phones();
    }

    /// The phones plugged in, as `usb_plugged` gives them.
    fn plugged_phones(&self) -> Vec<PluggedPhone> {
        let mut phones: Vec<PluggedPhone> = self
            .plugged
            .lock()
            .unwrap()
            .values()
            .filter(|(_, p)| p.state != UsbState::Declined)
            .map(|(d, p)| PluggedPhone {
                key: p.key.clone(),
                manufacturer: d.manufacturer_string().unwrap_or_default().to_string(),
                product: p.name.clone(),
                state: serde_json::to_value(p.state).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default(),
            })
            .collect();
        phones.sort_by(|a, b| a.key.cmp(&b.key));
        phones
    }

    /// Paired Android phones connected now.
    fn connected_phones(&self) -> Vec<linksy_core::Fingerprint> {
        self.node.devices().into_iter().filter(|d| d.trusted && d.connected && d.device.os == "android").map(|d| d.device.id).collect()
    }

    /// Tell connected phones what's plugged in, when that changed.
    fn tell_phones(&self) {
        let phones = self.plugged_phones();
        {
            let mut told = self.told.lock().unwrap();
            if *told == phones {
                return;
            }
            *told = phones.clone();
        }
        for id in self.connected_phones() {
            let (node, phones) = (self.node.clone(), phones.clone());
            tokio::spawn(async move {
                let _ = node.usb_plugged(&id, phones).await;
            });
        }
    }

    /// A phone that connects hears what's plugged in; a phone's own Connect by USB Cable
    /// switches it, as the computer's button does.
    async fn answer_phones(self) {
        let mut events = self.node.subscribe();
        loop {
            match events.recv().await {
                Ok(Event::Connected { device }) if device.os == "android" => {
                    let phones = self.plugged_phones();
                    let _ = self.node.usb_plugged(&device.id, phones).await;
                }
                Ok(Event::UsbConnect { from, key }) => {
                    info!("{} asked to use the cable", from.name);
                    let usb = self.clone();
                    tokio::spawn(async move {
                        if let Err(e) = usb.connect(&key).await {
                            warn!("cable for {}: {e}", from.name);
                        }
                    });
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => break,
            }
        }
    }

    async fn switch(&self, id: DeviceId, d: &DeviceInfo) -> Result<(), String> {
        self.set_state(id, UsbState::Switching, None);
        let result = switch(d).await;
        match &result {
            Ok(()) => self.check_switched(key_of(d), 1),
            Err(e) => {
                warn!("could not switch {} to Linksy over USB: {e}", d.product_string().unwrap_or("the phone"));
                self.set_state(id, UsbState::Failed, Some(e.clone()));
            }
        }
        result
    }

    /// A few seconds after a switch: the phone should be an accessory by now. One that came
    /// back as it was (Android's window passed, or it waited for an unlock) is asked again.
    fn check_switched(&self, key: String, tries: u8) {
        let usb = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(8)).await;
            let back = usb.plugged.lock().unwrap().iter().find(|(_, (_, p))| p.key == key).map(|(id, (d, p))| (*id, d.clone(), p.state));
            let Some((id, d, state)) = back else { return };
            // An accessory came: whatever happened next isn't Android's window
            if state == UsbState::Accessory || usb.unanswered.lock().unwrap().contains(&key) {
                return;
            }
            // It came back sharing its connection: the person chose that on the phone
            if tethering(&kinds(&d)) {
                return;
            }
            if tries >= SWITCH_TRIES {
                warn!("{} never came back as an accessory", d.product_string().unwrap_or("the phone"));
                usb.set_state(id, UsbState::Failed, Some("The phone didn't switch to Linksy. Unlock it, then try again".into()));
                return;
            }
            info!("switching {} again (try {})", d.product_string().unwrap_or("the phone"), tries + 1);
            match switch(&d).await {
                Ok(()) => usb.check_switched(key, tries + 1),
                Err(e) => usb.set_state(id, UsbState::Failed, Some(e)),
            }
        });
    }

    /// Carry an accessory for as long as it stays plugged in (unplugging ends this task).
    /// The bridge stops when the phone's app lets go or goes quiet, and the app opens the
    /// cable again on its own: without a new bridge only replugging brought it back.
    async fn link(self, id: DeviceId, d: DeviceInfo, key: String) {
        let mut failures = 0;
        let v2 = Default::default();
        loop {
            let started = std::time::Instant::now();
            let opened = || self.set_state(id, UsbState::Accessory, None);
            let ended = bridge(&d, &self.node, &self.cables, &self.unanswered, &key, &v2, opened).await;
            let ran = started.elapsed();
            let heard = matches!(ended, Ok(n) if n > 0);
            match ended {
                Ok(0) => {
                    info!("USB link ended: the phone app never answered");
                    // Not when it only just began: that is a cable being pulled
                    if ran >= Duration::from_secs(3) {
                        self.unanswered.lock().unwrap().insert(key.clone());
                    }
                }
                Ok(_) => info!("USB link ended"),
                Err(e) => {
                    if failures == 0 {
                        warn!("USB link: {e}");
                    } else {
                        debug!("USB link: {e}");
                    }
                    self.set_state(id, UsbState::Failed, Some(e));
                }
            }
            failures = if heard && ran >= Duration::from_secs(10) { 0 } else { failures + 1 };
            tokio::time::sleep(reopen_after(failures)).await;
        }
    }

    fn plugged(self, d: DeviceInfo) {
        let key = key_of(&d);
        if d.vendor_id() == AOA_VENDOR && AOA_PRODUCTS.contains(&d.product_id()) {
            // Audio only (2d02, 2d03): there is no accessory interface to carry anything
            if matches!(d.product_id(), 0x2d02 | 0x2d03) {
                return;
            }
            let id = d.id();
            // Reported twice (at startup, by the listing and by hotplug): one link
            if self.links.lock().unwrap().contains_key(&id) {
                return;
            }
            // Most phones keep their serial in accessory mode: name it as before.
            let name = self.names.lock().unwrap().get(&key).cloned().unwrap_or_else(|| "Your phone".into());
            self.plugged.lock().unwrap().insert(id, (d.clone(), UsbPhone { key: key.clone(), name, state: UsbState::Accessory, error: None, auto: false }));
            self.tell_phones();
            self.probe(key.clone(), d.clone());
            let links = self.links.clone();
            let link = tokio::spawn(self.clone().link(id, d, key));
            links.lock().unwrap().insert(id, link.abort_handle());
            return;
        }
        if !looks_like_phone(&d) {
            return;
        }
        let name = d.product_string().unwrap_or("A phone").to_string();
        self.names.lock().unwrap().insert(key.clone(), name.clone());
        let auto = self.choices.lock().unwrap().phones.get(&key).copied().unwrap_or(false);
        let unanswered = self.unanswered.lock().unwrap().contains(&key);
        let (state, error) = if unanswered {
            (UsbState::Failed, Some("Linksy on the phone didn't take the cable. Open Linksy on the phone first".to_string()))
        } else {
            (UsbState::Plugged, None)
        };
        let id = d.id();
        self.plugged.lock().unwrap().insert(id, (d.clone(), UsbPhone { key: key.clone(), name, state, error, auto }));
        self.tell_phones();
        self.probe(key.clone(), d.clone());
        let always = std::env::var("LINKSY_USB").is_ok_and(|v| v == "always");
        if !switches_itself(auto || always, self.has_phone(), unanswered, &kinds(&d)) {
            return;
        }
        tokio::spawn(async move {
            let _ = self.switch(id, &d).await;
        });
    }

    /// Only bother when an Android phone is paired.
    fn has_phone(&self) -> bool {
        self.node.devices().iter().any(|d| d.trusted && d.device.os == "android")
    }
}

/// How long to wait before opening an accessory again, after `failures` links in a row
/// that came to nothing.
fn reopen_after(failures: u32) -> Duration {
    Duration::from_secs(1 << failures.min(5)).min(Duration::from_secs(30))
}

/// A phone's key: its USB serial, which most phones keep in accessory mode.
fn key_of(d: &DeviceInfo) -> String {
    d.serial_number().map(str::to_string).unwrap_or_else(|| format!("{:04x}:{:04x}", d.vendor_id(), d.product_id()))
}

/// The class, subclass and protocol of each interface a device shows now.
fn kinds(d: &DeviceInfo) -> Vec<(u8, u8, u8)> {
    d.interfaces().map(|i| (i.class(), i.subclass(), i.protocol())).collect()
}

/// A phone sharing its connection over the cable (USB tethering): it shows a network card,
/// as RNDIS (Android's, Microsoft's or the old CDC one), CDC ECM or CDC NCM.
fn tethering(kinds: &[(u8, u8, u8)]) -> bool {
    kinds.iter().any(|k| matches!(k, (0xe0, 0x01, 0x03) | (0xef, 0x04, 0x01) | (0x02, 0x02, 0xff) | (0x02, 0x06 | 0x0d, _)))
}

/// Whether a phone that was just plugged in is switched with nobody asking: one set to use
/// the cable automatically, once an Android phone is paired, and not again after its app
/// didn't answer. Never one that is tethering: the person chose that on the phone, and the
/// switch would end it (linksy-mobile#40).
fn switches_itself(auto: bool, paired: bool, unanswered: bool, kinds: &[(u8, u8, u8)]) -> bool {
    auto && paired && !unanswered && !tethering(kinds)
}

/// An Android phone: it shows a file-transfer (MTP/PTP) or ADB interface, or it's from a
/// phone maker and isn't a disk, keyboard, camera or sound card.
fn looks_like_phone(d: &DeviceInfo) -> bool {
    let kinds = kinds(d);
    if kinds.iter().any(|k| matches!(k, (0x06, 0x01, 0x01) | (0xff, 0x42, 0x01))) || d.interfaces().any(|i| i.interface_string() == Some("MTP")) {
        return true;
    }
    PHONE_VENDORS.contains(&d.vendor_id()) && !kinds.iter().any(|(class, ..)| matches!(class, 0x01 | 0x03 | 0x08 | 0x0e))
}

/// Ask the phone to restart as a Linksy accessory (Android Open Accessory 1.0): it
/// disconnects and comes back with Google's accessory ids, and the phone offers to open
/// Linksy (or its website, when the app isn't installed).
async fn switch(d: &DeviceInfo) -> Result<(), String> {
    let dev = d.open().await.map_err(denied)?;
    let version = dev
        .control_in(ControlIn { control_type: ControlType::Vendor, recipient: Recipient::Device, request: 51, value: 0, index: 0, length: 2 }, TIMEOUT)
        .await
        .map_err(|e| format!("not an Android phone ({e})"))?;
    if version.len() < 2 || u16::from_le_bytes([version[0], version[1]]) == 0 {
        return Err("doesn't support accessories".into());
    }
    let strings = ACCESSORY.into_iter().chain([URI]);
    for (index, s) in strings.enumerate() {
        let mut data = s.as_bytes().to_vec();
        data.push(0);
        dev.control_out(ControlOut { control_type: ControlType::Vendor, recipient: Recipient::Device, request: 52, value: 0, index: index as u16, data: &data }, TIMEOUT)
            .await
            .map_err(|e| e.to_string())?;
    }
    dev.control_out(ControlOut { control_type: ControlType::Vendor, recipient: Recipient::Device, request: 53, value: 0, index: 0, data: &[] }, TIMEOUT)
        .await
        .map_err(|e| e.to_string())?;
    info!("switched {} to Linksy over USB", d.product_string().unwrap_or("a phone"));
    Ok(())
}

fn denied(e: nusb::Error) -> String {
    if e.kind() == nusb::ErrorKind::PermissionDenied {
        "no permission to use USB phones: Finish Setup in Linksy adds it".into()
    } else {
        e.to_string()
    }
}

/// Carry the phone's packets to this node and back until the cable is pulled, framed as
/// `linksy_core::cable` says. Ends with how many packets came from the phone (none: its app
/// never opened the cable).
async fn bridge(d: &DeviceInfo, node: &Node, cables: &Mutex<HashMap<u16, String>>, unanswered: &Mutex<std::collections::HashSet<String>>, key: &str, v2: &std::sync::atomic::AtomicBool, opened: impl FnOnce()) -> Result<u64, String> {
    use std::sync::atomic::Ordering::Relaxed;
    let port = node.local_addr().map(|a| a.port()).unwrap_or(0);
    let dev = d.open().await.map_err(denied)?;
    let intf = dev.detach_and_claim_interface(0).await.map_err(|e| e.to_string())?;
    let desc = intf.descriptor().ok_or("no accessory interface")?;
    let bulk = |dir_in: bool| desc.endpoints().find(|e| e.transfer_type() == nusb::descriptors::TransferType::Bulk && (e.address() & 0x80 != 0) == dir_in).map(|e| e.address());
    let (ep_in, ep_out) = (bulk(true).ok_or("no bulk IN endpoint")?, bulk(false).ok_or("no bulk OUT endpoint")?);
    // Endpoints as they are: clearing a halt here breaks bulk transfers on some Samsungs
    let usb_rx = intf.endpoint::<Bulk, In>(ep_in).map_err(|e| e.to_string())?.reader(cable::READ).with_num_transfers(4);
    let usb_tx = intf.endpoint::<Bulk, Out>(ep_out).map_err(|e| e.to_string())?.writer(cable::READ).with_num_transfers(4);

    let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.map_err(|e| e.to_string())?;
    udp.connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await.map_err(|e| e.to_string())?;
    info!("Linksy over USB: {}", d.product_string().unwrap_or("a phone"));
    let local = udp.local_addr().map_err(|e| e.to_string())?.port();
    cables.lock().unwrap().insert(local, key.to_string());
    let _carrying = Carrying { cables, node, port: local };
    opened();
    let answered = Answered { heard: Heard { v2: v2.load(Relaxed).into(), ..Default::default() }, v2, unanswered, key };
    Ok(carry("USB link", CABLE_PACE, &answered.heard, usb_rx, usb_tx, &udp).await)
}

/// A phone that says something does take the cable, however its link ends later (an
/// unplug aborts it, so this is done on drop).
struct Answered<'a> {
    heard: Heard,
    /// Kept for the next bridge to this phone.
    v2: &'a std::sync::atomic::AtomicBool,
    unanswered: &'a Mutex<std::collections::HashSet<String>>,
    key: &'a str,
}

impl Drop for Answered<'_> {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering::Relaxed;
        self.v2.store(*self.heard.v2.get_mut(), Relaxed);
        if *self.heard.any.get_mut() {
            self.unanswered.lock().unwrap().remove(self.key);
        }
    }
}

/// A cable's bridge while it carries. However it stops (pulled out, or the phone let go),
/// the connection that came through it is dropped at once instead of timing out.
struct Carrying<'a> {
    cables: &'a Mutex<HashMap<u16, String>>,
    node: &'a Node,
    port: u16,
}

impl Drop for Carrying<'_> {
    fn drop(&mut self) {
        self.cables.lock().unwrap().remove(&self.port);
        if self.node.drop_link(SocketAddr::from((Ipv4Addr::LOCALHOST, self.port))) {
            info!("USB link gone: its connection is closed");
        }
    }
}

/// The cable towards the phone: writes are buffered into USB transfers, and each batch ends
/// on a short or empty packet so the phone's read returns at once.
pub(crate) trait CableOut: AsyncWrite + Unpin {
    fn end(&mut self);
}

impl CableOut for nusb::io::EndpointWrite<Bulk> {
    fn end(&mut self) {
        self.submit_end();
    }
}

/// What the phone at the other end of a link has said.
#[derive(Default)]
pub(crate) struct Heard {
    /// Anything at all, on this bridge.
    any: std::sync::atomic::AtomicBool,
    /// It speaks version 2. It says so once, when its own bridge starts, which may be
    /// before this one: then this is known from the bridge before.
    v2: std::sync::atomic::AtomicBool,
}

/// How often a link is checked, and how long a quiet phone is waited for.
pub(crate) struct Pace {
    pub ping_every: Duration,
    pub silent_for: Duration,
}

const CABLE_PACE: Pace = Pace { ping_every: cable::PING_EVERY, silent_for: cable::SILENT_FOR };

/// Move packets between the cable and `udp` (connected to this node) until either side
/// stops, or a phone that speaks version 2 goes quiet.
pub(crate) async fn carry(name: &str, pace: Pace, phone: &Heard, mut usb_rx: impl AsyncRead + Unpin, mut usb_tx: impl CableOut, udp: &UdpSocket) -> u64 {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
    // How much crossed each way, for the log: a cable where nothing comes back from the
    // phone means the phone app never opened its side.
    let (from_phone, to_phone) = (AtomicU64::new(0), AtomicU64::new(0));
    // Whether a ping came back: without one, nothing sent here ever reached the app
    let answered = AtomicBool::new(false);
    let heard = Mutex::new(std::time::Instant::now());
    let (answer, mut answers) = tokio::sync::mpsc::unbounded_channel::<Frame>();
    let phone_to_node = async {
        let mut buf = vec![0u8; cable::READ];
        let mut frames = cable::Decoder::default();
        loop {
            let n = usb_rx.read(&mut buf).await?;
            if n == 0 {
                return Err(std::io::ErrorKind::UnexpectedEof.into());
            }
            *heard.lock().unwrap() = std::time::Instant::now();
            frames.push(&buf[..n]);
            while let Some(frame) = frames.next_frame() {
                phone.any.store(true, Relaxed);
                match frame {
                    Frame::Data(packet) => {
                        if from_phone.fetch_add(1, Relaxed) == 0 {
                            info!("{name}: first packet from the phone");
                        }
                        // The node may be busy; a lost packet is QUIC's to resend.
                        let _ = udp.send(&packet).await;
                    }
                    Frame::Hello { version } => {
                        info!("{name}: the phone speaks version {version}");
                        phone.v2.store(true, Relaxed);
                    }
                    Frame::Ping(t) => {
                        let _ = answer.send(Frame::Pong(t));
                    }
                    Frame::Pong(_) => answered.store(true, Relaxed),
                    Frame::Close => return Ok(()),
                    _ => {}
                }
            }
        }
    };
    let node_to_phone = async {
        let mut buf = vec![0u8; MAX_PACKET];
        let mut tick = tokio::time::interval(pace.ping_every);
        let started = std::time::Instant::now();
        loop {
            let mut bytes = Vec::with_capacity(cable::READ);
            tokio::select! {
                got = udp.recv(&mut buf) => {
                    let len = got?;
                    if to_phone.fetch_add(1, Relaxed) == 0 {
                        info!("{name}: first packet to the phone");
                    }
                    cable::encode(&Frame::Data(buf[..len].to_vec()), &mut bytes);
                    // What's already waiting goes in the same batch
                    while bytes.len() < cable::READ && let Ok(len) = udp.try_recv(&mut buf) {
                        cable::encode(&Frame::Data(buf[..len].to_vec()), &mut bytes);
                    }
                }
                Some(frame) = answers.recv() => cable::encode(&frame, &mut bytes),
                _ = tick.tick() => {
                    // Nothing is sent to an app that may not be there
                    if !(phone.v2.load(Relaxed) && phone.any.load(Relaxed)) {
                        continue;
                    }
                    if heard.lock().unwrap().elapsed() > pace.silent_for {
                        warn!("{name}: the phone went quiet");
                        return Err(std::io::ErrorKind::TimedOut.into());
                    }
                    cable::encode(&Frame::Ping(started.elapsed().as_millis() as u64), &mut bytes);
                }
            }
            // A phone that stops reading would leave this write, and the check above, waiting
            // for ever
            let Ok(written) = tokio::time::timeout(pace.silent_for, usb_tx.write_all(&bytes)).await else {
                warn!("{name}: the phone stopped reading");
                return Err(std::io::ErrorKind::TimedOut.into());
            };
            written?;
            usb_tx.end();
        }
    };
    let ended: std::io::Result<()> = tokio::select! {
        r = phone_to_node => r,
        r = node_to_phone => r,
    };
    let from_phone = from_phone.into_inner();
    info!("{name}: {from_phone} packets from the phone, {} to it", to_phone.into_inner());
    if phone.v2.load(Relaxed) && phone.any.load(Relaxed) && !answered.into_inner() {
        warn!("{name}: the phone never answered: what this computer sent did not reach it");
    }
    // Unplugged (or the app let go of the accessory) is the normal end.
    if let Err(e) = ended
        && !matches!(e.kind(), std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset)
    {
        debug!("{name}: {e}");
    }
    // Any frame counts: a hello with no packet yet is an app that opened the cable
    from_phone.max(u64::from(phone.any.load(Relaxed)))
}

/// The bridge port a connection from `addr` comes through, if it comes over a cable. The
/// node listens on [::], so loopback shows as ::ffff:127.0.0.1.
fn cable_port(addr: SocketAddr) -> Option<u16> {
    (addr.ip().to_canonical() == std::net::IpAddr::V4(Ipv4Addr::LOCALHOST)).then_some(addr.port())
}

/// Which plugged-in phone (key, name) is the one asked for: the one its cable connection
/// comes through, else the one named like it, else the only one plugged in, but only when no
/// other Android device here could be that one. Guessing wrong would drive another phone.
fn pick(plugged: &[(&str, &str)], on_cable: Option<&str>, name: &str, others: bool) -> Option<usize> {
    if let Some(key) = on_cable {
        return plugged.iter().position(|(k, _)| *k == key);
    }
    plugged.iter().position(|(_, n)| *n == name).or((plugged.len() == 1 && !others).then_some(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use linksy_core::{Config, Event};

    #[cfg(unix)]
    #[test]
    fn the_saved_choices_are_owner_only_even_over_a_looser_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usb-auto.json");
        std::fs::write(&path, b"{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        Choices::load(path.clone()).set("serial".into(), true);
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn the_phone_to_drive_is_never_a_guess_between_phones() {
        let one = [("k1", "SAMSUNG_Android")];
        assert_eq!(pick(&one, Some("k1"), "Galaxy", true), Some(0));
        assert_eq!(pick(&one, Some("k2"), "Galaxy", false), None);
        assert_eq!(pick(&one, None, "SAMSUNG_Android", true), Some(0));
        // The only phone here: the one plugged in, whatever its cable calls it
        assert_eq!(pick(&one, None, "Galaxy", false), Some(0));
        // Another phone is paired: the one plugged in may be that one (#10)
        assert_eq!(pick(&one, None, "Pixel", true), None);
        let two = [("k1", "A"), ("k2", "B")];
        assert_eq!(pick(&two, None, "B", true), Some(1));
        assert_eq!(pick(&two, None, "C", false), None);
        assert_eq!(pick(&[], None, "A", false), None);
    }

    // Interfaces as phones show them (class, subclass, protocol), from `lsusb -v`.
    const MTP: (u8, u8, u8) = (0x06, 0x01, 0x01);
    const ADB: (u8, u8, u8) = (0xff, 0x42, 0x01);
    const CDC_DATA: (u8, u8, u8) = (0x0a, 0x00, 0x00);
    const RNDIS_ANDROID: (u8, u8, u8) = (0xe0, 0x01, 0x03);
    const RNDIS_MISC: (u8, u8, u8) = (0xef, 0x04, 0x01);
    const RNDIS_CDC: (u8, u8, u8) = (0x02, 0x02, 0xff);
    const ECM: (u8, u8, u8) = (0x02, 0x06, 0x00);
    const NCM: (u8, u8, u8) = (0x02, 0x0d, 0x00);
    /// A Samsung's modem beside its file transfer: serial, not a network card.
    const ACM_MODEM: (u8, u8, u8) = (0x02, 0x02, 0x01);

    #[test]
    fn a_tethering_phone_is_told_from_the_other_usb_modes() {
        for sharing in [
            &[RNDIS_ANDROID, CDC_DATA][..],
            &[RNDIS_ANDROID, CDC_DATA, ADB],
            &[RNDIS_MISC, CDC_DATA],
            &[RNDIS_CDC, CDC_DATA],
            &[ECM, CDC_DATA],
            &[NCM, (0x0a, 0x00, 0x01)],
            &[NCM, (0x0a, 0x00, 0x01), ADB],
        ] {
            assert!(tethering(sharing), "{sharing:x?}");
        }
        for other in [
            &[][..],
            &[MTP],
            &[MTP, ADB],
            &[MTP, ACM_MODEM, CDC_DATA],
            &[(0x06, 0x01, 0x01), ADB],
            // Charging only, MIDI, and Linksy's own accessory mode
            &[(0xff, 0xff, 0x00)],
            &[(0x01, 0x01, 0x00), (0x01, 0x03, 0x00)],
            &[(0xff, 0xff, 0x00), ADB],
        ] {
            assert!(!tethering(other), "{other:x?}");
        }
    }

    /// "Use the cable automatically" took the port back from a phone the moment its owner
    /// turned USB tethering on (linksy-mobile#40).
    #[test]
    fn a_tethering_phone_is_never_switched_unasked() {
        let (auto, paired, unanswered) = (true, true, false);
        assert!(switches_itself(auto, paired, unanswered, &[MTP]));
        assert!(switches_itself(auto, paired, unanswered, &[(0xff, 0xff, 0x00)]));
        assert!(!switches_itself(auto, paired, unanswered, &[RNDIS_ANDROID, CDC_DATA]));
        assert!(!switches_itself(auto, paired, unanswered, &[NCM, (0x0a, 0x00, 0x01), ADB]));
        // As before: only when set to, once a phone is paired, and not after its app didn't answer
        assert!(!switches_itself(false, paired, unanswered, &[MTP]));
        assert!(!switches_itself(auto, false, unanswered, &[MTP]));
        assert!(!switches_itself(auto, paired, true, &[MTP]));
    }

    #[test]
    fn a_cable_connection_is_known_however_its_address_is_written() {
        assert_eq!(cable_port("[::ffff:127.0.0.1]:50372".parse().unwrap()), Some(50372));
        assert_eq!(cable_port("127.0.0.1:50372".parse().unwrap()), Some(50372));
        assert_eq!(cable_port("127.0.0.3:7".parse().unwrap()), None, "a Bluetooth bridge");
        assert_eq!(cable_port("[::ffff:192.168.1.5]:47200".parse().unwrap()), None);
    }

    impl CableOut for tokio::io::WriteHalf<tokio::io::DuplexStream> {
        fn end(&mut self) {}
    }

    /// This computer's address on its network, if it has one (the "Wi-Fi" path).
    fn lan_ip() -> Option<std::net::IpAddr> {
        let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
        s.connect("192.0.2.1:9").ok()?;
        let ip = s.local_addr().ok()?.ip();
        (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
    }

    async fn node(dir: &std::path::Path, name: &str) -> Node {
        let mut c = Config::new(dir.join(name), dir.join(format!("{name}-dl")), name);
        c.discovery = false;
        Node::start(c).await.unwrap()
    }

    fn answer_yes(node: &Node) {
        let (node, mut rx) = (node.clone(), node.subscribe());
        tokio::spawn(async move {
            while let Ok(ev) = rx.recv().await {
                if let Event::PairingRequest { request, .. } = ev {
                    node.respond(request, true);
                }
            }
        });
    }

    /// A phone paired over the network plugs in: its QUIC runs through the framed cable,
    /// the computer marks it as USB and uses it instead of the network connection.
    #[tokio::test]
    async fn quic_rides_the_cable_and_wins_over_the_network() {
        let Some(ip) = lan_ip() else { return eprintln!("no network address: skipped") };
        let dir = tempfile::tempdir().unwrap();
        let (pc, phone) = (node(dir.path(), "pc").await, node(dir.path(), "phone").await);
        answer_yes(&pc);
        answer_yes(&phone);
        let port = pc.local_addr().unwrap().port();
        pc.open_pairing();
        phone.pair(SocketAddr::new(ip, port)).await.unwrap();
        let id = phone.info().id;
        let usb_of = |pc: &Node| pc.devices().into_iter().find(|d| d.device.id == id).map(|d| (d.connected, d.usb));
        let until = |want| {
            let pc = pc.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while usb_of(&pc) != want {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                })
                .await
                .is_ok()
            }
        };
        assert!(until(Some((true, false))).await, "pairing over the network");

        // The cable: an in-memory pipe, the computer's bridge at one end, and at the other
        // what the phone app does: a local UDP port that its node dials.
        let (pc_end, phone_end) = tokio::io::duplex(1 << 16);
        let pc_udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        pc_udp.connect((Ipv4Addr::LOCALHOST, port)).await.unwrap();
        tokio::spawn(async move {
            let (rx, tx) = tokio::io::split(pc_end);
            carry("test", CABLE_PACE, &Default::default(), rx, tx, &pc_udp).await;
        });
        let phone_udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let phone_port = phone_udp.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut rx, mut tx) = tokio::io::split(phone_end);
            let mut buf = vec![0u8; MAX_PACKET];
            // The phone node's address is learned from its first packet.
            let (len, from) = phone_udp.recv_from(&mut buf).await.unwrap();
            phone_udp.connect(from).await.unwrap();
            tx.write_u16(len as u16).await.unwrap();
            tx.write_all(&buf[..len]).await.unwrap();
            let up = async {
                let mut buf = vec![0u8; MAX_PACKET];
                while let Ok(len) = phone_udp.recv(&mut buf).await {
                    tx.write_u16(len as u16).await?;
                    tx.write_all(&buf[..len]).await?;
                }
                std::io::Result::Ok(())
            };
            let down = async {
                let mut buf = vec![0u8; MAX_PACKET];
                loop {
                    let len = rx.read_u16().await? as usize;
                    rx.read_exact(&mut buf[..len]).await?;
                    phone_udp.send(&buf[..len]).await?;
                }
                #[allow(unreachable_code)]
                std::io::Result::Ok(())
            };
            let _ = tokio::join!(up, down);
        });

        let mut events = phone.subscribe();
        phone.connect(SocketAddr::from((Ipv4Addr::LOCALHOST, phone_port))).await.unwrap();
        assert!(until(Some((true, true))).await, "the computer never saw the cable");

        // And it carries traffic.
        let pc_id = pc.info().id;
        pc.send_clipboard(&phone.info().id, "over the cable").await.unwrap();
        let got = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(Event::Clipboard { from, text }) = events.recv().await
                    && from.id == pc_id
                {
                    return text;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(got, "over the cable");
    }

    #[test]
    fn a_dropped_cable_is_opened_again_soon_then_less_often() {
        let waits: Vec<u64> = [0, 1, 2, 3, 5, 100].map(|n| reopen_after(n).as_secs()).into();
        assert_eq!(waits, [1, 2, 4, 8, 30, 30]);
    }

    /// A bridge opened again to a phone whose own bridge never closed, so no second
    /// hello: pings start as soon as it says anything, and not to a phone that says nothing.
    #[tokio::test]
    async fn a_reopened_bridge_still_pings() {
        for speaks in [false, true] {
            let (pc_end, mut phone_end) = tokio::io::duplex(1 << 12);
            let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            udp.connect(udp.local_addr().unwrap()).await.unwrap();
            let known = Heard { v2: true.into(), ..Default::default() };
            let pace = Pace { ping_every: Duration::from_millis(20), silent_for: Duration::from_secs(5) };
            let (rx, tx) = tokio::io::split(pc_end);
            let phone = async {
                if speaks {
                    let mut packet = Vec::new();
                    cable::encode(&Frame::Data(vec![1]), &mut packet);
                    phone_end.write_all(&packet).await.unwrap();
                }
                let mut buf = [0u8; 64];
                tokio::time::timeout(Duration::from_millis(300), phone_end.read(&mut buf)).await.is_ok()
            };
            tokio::select! {
                _ = carry("test", pace, &known, rx, tx, &udp) => panic!("the link ended"),
                pinged = phone => assert_eq!(pinged, speaks),
            }
        }
    }

    /// A phone that stays plugged in but stops reading: the write can't hold the link open.
    #[tokio::test]
    async fn a_phone_that_stops_reading_is_let_go() {
        let (pc_end, _phone_end) = tokio::io::duplex(64);
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let node = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        udp.connect(node.local_addr().unwrap()).await.unwrap();
        node.send_to(&[1; 1000], udp.local_addr().unwrap()).await.unwrap();
        let (rx, tx) = tokio::io::split(pc_end);
        let pace = Pace { ping_every: Duration::from_millis(50), silent_for: Duration::from_millis(300) };
        let ended = tokio::time::timeout(Duration::from_secs(5), carry("test", pace, &Default::default(), rx, tx, &udp)).await;
        assert_eq!(ended.expect("the write held the link open"), 0);
    }

    /// The phone app's Bluetooth bridge and the computer's, over a socket pair in the
    /// radio's place: pairing and traffic cross, the link is known as Bluetooth, and what
    /// is too big for it is refused.
    #[tokio::test]
    async fn pairing_and_traffic_cross_bluetooth() {
        let dir = tempfile::tempdir().unwrap();
        let (pc, phone) = (node(dir.path(), "pc").await, node(dir.path(), "phone").await);
        answer_yes(&pc);
        answer_yes(&phone);
        let (pc_end, phone_end) = std::os::unix::net::UnixStream::pair().unwrap();
        tokio::spawn(crate::bluetooth::bridge(pc_end.into(), pc.clone()));
        let port = linksy_core::cable::phone_bridge_bluetooth(std::fs::File::from(std::os::fd::OwnedFd::from(phone_end))).unwrap();

        let mut events = phone.subscribe();
        pc.open_pairing();
        phone.pair(SocketAddr::from((linksy_core::cable::BLUETOOTH_IP, port))).await.unwrap();
        let id = phone.info().id;
        tokio::time::timeout(Duration::from_secs(5), async {
            while !pc.devices().iter().any(|d| d.device.id == id && d.connected && d.bluetooth && !d.usb) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the computer never saw Bluetooth");

        let pc_id = pc.info().id;
        pc.send_clipboard(&id, "over Bluetooth").await.unwrap();
        let got = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(Event::Clipboard { from, text }) = events.recv().await
                    && from.id == pc_id
                {
                    return text;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(got, "over Bluetooth");

        for kind in [linksy_core::SessionKind::Camera, linksy_core::SessionKind::Screen] {
            assert!(matches!(pc.request_session(&id, kind).await, Err(linksy_core::Error::NeedsWifi)), "{kind:?}");
        }
    }

    /// The phone app's own bridge (`linksy_core::cable::phone_bridge`, version 2) over a real
    /// two-way pipe: the hello, keepalives and QUIC all cross, and the computer sees the cable.
    #[tokio::test]
    async fn version_two_phone_bridge() {
        let Some(ip) = lan_ip() else { return eprintln!("no network address: skipped") };
        let dir = tempfile::tempdir().unwrap();
        let (pc, phone) = (node(dir.path(), "pc").await, node(dir.path(), "phone").await);
        answer_yes(&pc);
        answer_yes(&phone);
        let port = pc.local_addr().unwrap().port();
        pc.open_pairing();
        phone.pair(SocketAddr::new(ip, port)).await.unwrap();

        let (pc_end, phone_end) = std::os::unix::net::UnixStream::pair().unwrap();
        pc_end.set_nonblocking(true).unwrap();
        let (rx, tx) = tokio::net::UnixStream::from_std(pc_end).unwrap().into_split();
        let pc_udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        pc_udp.connect((Ipv4Addr::LOCALHOST, port)).await.unwrap();
        tokio::spawn(async move { carry("test", CABLE_PACE, &Default::default(), rx, tx, &pc_udp).await });
        let accessory = std::fs::File::from(std::os::fd::OwnedFd::from(phone_end));
        let bridge_port = cable::phone_bridge(accessory, cable::ACCESSORY_VERSION).unwrap();

        let mut events = phone.subscribe();
        phone.connect(SocketAddr::from((Ipv4Addr::LOCALHOST, bridge_port))).await.unwrap();
        let id = phone.info().id;
        let on_cable = tokio::time::timeout(Duration::from_secs(5), async {
            while !pc.devices().iter().any(|d| d.device.id == id && d.connected && d.usb) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        assert!(on_cable.await.is_ok(), "the computer never saw the cable");
        // Past a few keepalives: still up, still carrying
        tokio::time::sleep(Duration::from_secs(3)).await;
        let pc_id = pc.info().id;
        pc.send_clipboard(&id, "version two").await.unwrap();
        let got = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(Event::Clipboard { from, text }) = events.recv().await
                    && from.id == pc_id
                {
                    return text;
                }
            }
        });
        assert_eq!(got.await.unwrap(), "version two");
    }

    /// Pulled out: the bridge stops, and the phone's connection through it closes at once
    /// rather than after QUIC's 30 s (linksy-mobile#20).
    #[tokio::test]
    async fn an_unplugged_phone_is_gone_at_once() {
        let Some(ip) = lan_ip() else { return eprintln!("no network address: skipped") };
        let dir = tempfile::tempdir().unwrap();
        let (pc, phone) = (node(dir.path(), "pc").await, node(dir.path(), "phone").await);
        answer_yes(&pc);
        answer_yes(&phone);
        let port = pc.local_addr().unwrap().port();
        pc.open_pairing();
        phone.pair(SocketAddr::new(ip, port)).await.unwrap();

        let (pc_end, phone_end) = std::os::unix::net::UnixStream::pair().unwrap();
        pc_end.set_nonblocking(true).unwrap();
        let (rx, tx) = tokio::net::UnixStream::from_std(pc_end).unwrap().into_split();
        let pc_udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        pc_udp.connect((Ipv4Addr::LOCALHOST, port)).await.unwrap();
        let cables: Arc<Mutex<HashMap<u16, String>>> = Arc::default();
        let (pc2, c2) = (pc.clone(), cables.clone());
        let link = tokio::spawn(async move {
            let local = pc_udp.local_addr().unwrap().port();
            c2.lock().unwrap().insert(local, "phone".into());
            let _carrying = Carrying { cables: &c2, node: &pc2, port: local };
            carry("test", CABLE_PACE, &Default::default(), rx, tx, &pc_udp).await
        });
        let accessory = std::fs::File::from(std::os::fd::OwnedFd::from(phone_end));
        let bridge_port = cable::phone_bridge(accessory, cable::ACCESSORY_VERSION).unwrap();
        phone.connect(SocketAddr::from((Ipv4Addr::LOCALHOST, bridge_port))).await.unwrap();
        let id = phone.info().id;
        let state = |pc: &Node| pc.devices().into_iter().find(|d| d.device.id == id).map(|d| (d.connected, d.usb));
        let on_cable = tokio::time::timeout(Duration::from_secs(5), async {
            while state(&pc) != Some((true, true)) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        assert!(on_cable.await.is_ok(), "the computer never saw the cable");

        link.abort();
        let gone = tokio::time::timeout(Duration::from_secs(3), async {
            while state(&pc) == Some((true, true)) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        assert!(gone.await.is_ok(), "still connected by cable 3 s after it was pulled");
        assert!(cables.lock().unwrap().is_empty());
    }

    /// A phone that said hello in version 2 and then goes silent is let go within seconds.
    #[tokio::test]
    async fn a_silent_phone_is_let_go() {
        let (pc_end, mut phone_end) = tokio::io::duplex(1 << 16);
        let pc_udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        pc_udp.connect((Ipv4Addr::LOCALHOST, 9)).await.unwrap();
        let mut hello = Vec::new();
        cable::encode(&Frame::Hello { version: cable::VERSION }, &mut hello);
        phone_end.write_all(&hello).await.unwrap();
        let (rx, tx) = tokio::io::split(pc_end);
        let started = std::time::Instant::now();
        // Read and drop the computer's pings, never answering
        tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            while phone_end.read(&mut buf).await.is_ok_and(|n| n > 0) {}
        });
        let ended = tokio::time::timeout(Duration::from_secs(10), carry("test", CABLE_PACE, &Default::default(), rx, tx, &pc_udp)).await;
        assert!(ended.is_ok(), "still waiting after 10 s");
        assert!(started.elapsed() >= cable::SILENT_FOR, "let go too early");
    }
}
