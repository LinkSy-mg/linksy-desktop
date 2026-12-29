//! Linksy over Bluetooth (docs/protocol.md §4.30): a serial-port service registered with
//! BlueZ, which the phone app connects to. What crosses it is the cable's framing and this
//! node's own QUIC packets, so pairing and encryption are the ones every link has.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::fd::OwnedFd;

use futures_util::StreamExt;
use linksy_core::Node;
use linksy_core::cable::{BLUETOOTH_IP, BLUETOOTH_PING_EVERY, BLUETOOTH_SILENT_FOR};
use tokio::net::{UdpSocket, UnixStream, unix::OwnedWriteHalf};
use tokio::task::AbortHandle;
use tracing::{debug, info, warn};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

use crate::usb::{CableOut, Pace, carry};

/// Linksy's service, which the phone looks up on a computer it is bonded with.
pub const SERVICE: &str = "6c696e6b-7379-4d47-9a10-426c75650001";
/// The RFCOMM channel it listens on: BlueZ picks none for a service of one's own.
const CHANNEL: u16 = 22;
const PATH: &str = "/mg/diary/linksy/bluetooth";

impl CableOut for OwnedWriteHalf {
    /// A stream socket has no packets to end.
    fn end(&mut self) {}
}

/// Drops the connection that came through a bridge as soon as the bridge stops, however it
/// stops, instead of leaving it to time out.
struct Carrying {
    node: Node,
    local: SocketAddr,
}

impl Drop for Carrying {
    fn drop(&mut self) {
        self.node.drop_link(self.local);
    }
}

/// Carry one Bluetooth connection until either side lets go.
pub(crate) async fn bridge(socket: OwnedFd, node: Node) -> std::io::Result<()> {
    // Any stream socket reads and writes the same way, whatever its family
    let socket = std::os::unix::net::UnixStream::from(socket);
    socket.set_nonblocking(true)?;
    let (rx, tx) = UnixStream::from_std(socket)?.into_split();
    let port = node.local_addr().map(|a| a.port()).unwrap_or(0);
    let udp = UdpSocket::bind((BLUETOOTH_IP, 0)).await?;
    udp.connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await?;
    let _carrying = Carrying { local: udp.local_addr()?, node };
    let pace = Pace { ping_every: BLUETOOTH_PING_EVERY, silent_for: BLUETOOTH_SILENT_FOR };
    carry("Bluetooth link", pace, &Default::default(), rx, tx, &udp).await;
    Ok(())
}

struct Profile {
    node: Node,
    /// The bridge of each device connected, by its BlueZ path: one each.
    bridges: HashMap<String, AbortHandle>,
}

impl Profile {
    fn close(&mut self, device: &str) {
        if let Some(bridge) = self.bridges.remove(device) {
            bridge.abort();
        }
    }
}

#[zbus::interface(name = "org.bluez.Profile1")]
impl Profile {
    /// A phone connected; BlueZ hands over its socket.
    fn new_connection(&mut self, device: ObjectPath<'_>, socket: zbus::zvariant::OwnedFd, _properties: HashMap<String, OwnedValue>) {
        info!("Linksy over Bluetooth: {device}");
        // It came back before its old socket was seen to end
        self.close(device.as_str());
        self.bridges.retain(|_, b| !b.is_finished());
        let node = self.node.clone();
        let task = tokio::spawn(async move {
            if let Err(e) = bridge(OwnedFd::from(socket), node).await {
                warn!("Bluetooth link: {e}");
            }
        });
        self.bridges.insert(device.to_string(), task.abort_handle());
    }

    fn request_disconnection(&mut self, device: ObjectPath<'_>) {
        info!("Bluetooth: {device} disconnected");
        self.close(device.as_str());
    }

    fn release(&mut self) {
        debug!("BlueZ let the Bluetooth service go");
        for (_, bridge) in self.bridges.drain() {
            bridge.abort();
        }
    }
}

async fn register(bus: &zbus::Connection) -> zbus::Result<()> {
    let options: HashMap<&str, Value<'_>> = HashMap::from([
        ("Name", Value::from("Linksy")),
        ("Role", Value::from("server")),
        ("Channel", Value::from(CHANNEL)),
        // Only devices bonded with this computer reach it
        ("RequireAuthentication", Value::from(true)),
        ("RequireAuthorization", Value::from(false)),
    ]);
    let path = OwnedObjectPath::try_from(PATH)?;
    bus.call_method(Some("org.bluez"), "/org/bluez", Some("org.bluez.ProfileManager1"), "RegisterProfile", &(path, SERVICE, options)).await?;
    Ok(())
}

async fn serve(builder: zbus::connection::Builder<'_>, node: Node) -> zbus::Result<()> {
    let bus = builder.serve_at(PATH, Profile { node, bridges: HashMap::new() })?.build().await?;
    // BlueZ forgets the service when it restarts: register again each time it comes
    let dbus = zbus::fdo::DBusProxy::new(&bus).await?;
    let mut owners = dbus.receive_name_owner_changed_with_args(&[(0, "org.bluez")]).await?;
    match register(&bus).await {
        Ok(()) => info!("Bluetooth: phones can connect"),
        // No Bluetooth on this computer, or its service is off
        Err(e) => debug!("Bluetooth not available: {e}"),
    }
    while let Some(change) = owners.next().await {
        if change.args()?.new_owner().is_some()
            && let Err(e) = register(&bus).await
        {
            warn!("Bluetooth: {e}");
        }
    }
    Ok(())
}

/// Offer Linksy over Bluetooth for as long as the service runs.
pub async fn run(node: Node) {
    let served = match zbus::connection::Builder::system() {
        Ok(system) => serve(system, node).await,
        Err(e) => Err(e),
    };
    if let Err(e) = served {
        debug!("Bluetooth not available: {e}");
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::{Child, Command, Stdio};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
    use std::time::Duration;

    use linksy_core::{Config, Event};
    use tokio::sync::mpsc;

    use super::*;

    /// A bus of this test's own, standing in for the system bus.
    struct Bus(Child, String);

    impl Bus {
        fn start() -> Option<Self> {
            let mut daemon = Command::new("dbus-daemon").args(["--session", "--nofork", "--print-address"]).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
            let mut address = String::new();
            BufReader::new(daemon.stdout.take()?).read_line(&mut address).ok()?;
            Some(Bus(daemon, address.trim().to_string()))
        }

        fn builder(&self) -> zbus::connection::Builder<'_> {
            zbus::connection::Builder::address(self.1.as_str()).unwrap()
        }
    }

    impl Drop for Bus {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    type Registered = (String, String, String, HashMap<String, OwnedValue>);

    /// What Linksy asks of BlueZ, and nothing more.
    struct Bluez(mpsc::UnboundedSender<Registered>);

    #[zbus::interface(name = "org.bluez.ProfileManager1")]
    impl Bluez {
        fn register_profile(&self, #[zbus(header)] header: zbus::message::Header<'_>, path: OwnedObjectPath, uuid: String, options: HashMap<String, OwnedValue>) {
            let sender = header.sender().unwrap().to_string();
            let _ = self.0.send((sender, path.to_string(), uuid, options));
        }
    }

    async fn bluez(bus: &Bus, tx: mpsc::UnboundedSender<Registered>) -> zbus::Connection {
        bus.builder().serve_at("/org/bluez", Bluez(tx)).unwrap().name("org.bluez").unwrap().build().await.unwrap()
    }

    async fn node(dir: &std::path::Path, name: &str) -> Node {
        let mut c = Config::new(dir.join(name), dir.join(format!("{name}-dl")), name);
        c.discovery = false;
        Node::start(c).await.unwrap()
    }

    async fn soon<T>(what: &str, f: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), f).await.expect(what)
    }

    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        soon(what, async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
    }

    /// Hand the service a connection as BlueZ does, and give the phone's end of it to the
    /// phone's bridge: the port its node dials.
    async fn connect(bluez: &zbus::Connection, linksy: &str) -> u16 {
        let (ours, phones) = std::os::unix::net::UnixStream::pair().unwrap();
        let device = ObjectPath::try_from("/org/bluez/hci0/dev_00_11_22_33_44_55").unwrap();
        let socket = zbus::zvariant::Fd::from(OwnedFd::from(ours));
        let properties: HashMap<&str, Value<'_>> = HashMap::new();
        bluez.call_method(Some(linksy), PATH, Some("org.bluez.Profile1"), "NewConnection", &(device, socket, properties)).await.unwrap();
        linksy_core::cable::phone_bridge_bluetooth(std::fs::File::from(OwnedFd::from(phones))).unwrap()
    }

    /// The whole of the computer's side, over a real D-Bus: registering, taking the socket
    /// BlueZ hands over, a phone pairing through it, being let go, coming back, and BlueZ
    /// restarting. Only the radio is missing.
    #[tokio::test]
    async fn a_phone_reaches_the_service_through_bluez() {
        let Some(bus) = Bus::start() else { return eprintln!("no dbus-daemon: skipped") };
        reaches(&bus, bus.1.clone()).await;
    }

    /// The same as a Flatpak sees the system bus: through the proxy that lets it talk to
    /// org.bluez and nothing else (the manifest's `--system-talk-name`).
    #[tokio::test]
    async fn a_phone_reaches_the_flatpak_through_bluez() {
        let Some(bus) = Bus::start() else { return eprintln!("no dbus-daemon: skipped") };
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("proxy");
        let Ok(proxy) = Command::new("xdg-dbus-proxy").args([&bus.1, socket.to_str().unwrap(), "--filter", "--talk=org.bluez"]).spawn() else {
            return eprintln!("no xdg-dbus-proxy: skipped");
        };
        let _proxy = Bus(proxy, String::new());
        until("no proxy", || socket.exists()).await;
        reaches(&bus, format!("unix:path={}", socket.display())).await;
    }

    async fn reaches(bus: &Bus, address: String) {
        let (tx, mut registered) = mpsc::unbounded_channel();
        let first = bluez(bus, tx.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let (pc, phone) = (node(dir.path(), "pc").await, node(dir.path(), "phone").await);
        for n in [&pc, &phone] {
            let (node, mut events) = (n.clone(), n.subscribe());
            tokio::spawn(async move {
                while let Ok(ev) = events.recv().await {
                    if let Event::PairingRequest { request, .. } = ev {
                        node.respond(request, true);
                    }
                }
            });
        }
        let served = pc.clone();
        tokio::spawn(async move { serve(zbus::connection::Builder::address(address.as_str()).unwrap(), served).await.unwrap() });

        let (linksy, path, uuid, options) = soon("never registered", registered.recv()).await.unwrap();
        assert_eq!((path.as_str(), uuid.as_str()), (PATH, SERVICE));
        assert_eq!(*options["RequireAuthentication"], Value::from(true));
        assert_eq!(*options["Role"], Value::from("server"));

        let id = phone.info().id;
        let linked = |pc: &Node| pc.devices().iter().any(|d| d.device.id == id && d.connected && d.bluetooth);
        let port = connect(&first, &linksy).await;
        pc.open_pairing();
        soon("pairing", phone.pair(SocketAddr::from((BLUETOOTH_IP, port)))).await.unwrap();
        until("no Bluetooth link", || linked(&pc)).await;

        // BlueZ says the device is gone: the link goes at once
        let device = ObjectPath::try_from("/org/bluez/hci0/dev_00_11_22_33_44_55").unwrap();
        first.call_method(Some(linksy.as_str()), PATH, Some("org.bluez.Profile1"), "RequestDisconnection", &(device,)).await.unwrap();
        until("still linked", || !linked(&pc)).await;

        // And back again, twice over: the second takes the first one's place
        let _stale = connect(&first, &linksy).await;
        let port = connect(&first, &linksy).await;
        soon("reconnect", phone.connect(SocketAddr::from((BLUETOOTH_IP, port)))).await.unwrap();
        until("no link after reconnecting", || linked(&pc)).await;

        // bluetoothd restarts
        first.release_name("org.bluez").await.unwrap();
        let _second = bluez(bus, tx).await;
        soon("not registered again", registered.recv()).await.unwrap();
    }

    /// Copy one direction at a radio's pace, standing still while `stalled`.
    fn radio(mut from: std::os::unix::net::UnixStream, mut to: std::os::unix::net::UnixStream, stalled: Arc<AtomicBool>, carried: Arc<AtomicUsize>) {
        std::thread::spawn(move || {
            let mut buf = [0u8; 1024];
            while let Ok(n @ 1..) = from.read(&mut buf) {
                while stalled.load(Relaxed) {
                    std::thread::sleep(Duration::from_millis(50));
                }
                std::thread::sleep(Duration::from_secs_f64(n as f64 / 200_000.0));
                carried.fetch_add(n, Relaxed);
                if to.write_all(&buf[..n]).is_err() {
                    break;
                }
            }
            let _ = to.shutdown(std::net::Shutdown::Both);
        });
    }

    /// A file each way over a link as slow as Bluetooth, which stands still for 8 s in the
    /// middle of each (longer than a cable is waited for). Data queues behind the pings,
    /// and the link has to come through: same connection, files whole.
    #[tokio::test]
    async fn files_cross_a_slow_radio_that_stalls() {
        let dir = tempfile::tempdir().unwrap();
        let (pc, phone) = (node(dir.path(), "pc").await, node(dir.path(), "phone").await);
        let dropped = Arc::new(AtomicUsize::new(0));
        let (done, mut arrived) = mpsc::unbounded_channel();
        for n in [&pc, &phone] {
            let (node, mut events, dropped, done) = (n.clone(), n.subscribe(), dropped.clone(), done.clone());
            tokio::spawn(async move {
                loop {
                    match events.recv().await {
                        Ok(Event::PairingRequest { request, .. }) => _ = node.respond(request, true),
                        Ok(Event::TransferRequest { transfer, .. }) => _ = node.respond(transfer, true),
                        Ok(Event::TransferComplete { saved, .. }) if !saved.is_empty() => _ = done.send(saved),
                        Ok(Event::TransferFailed { reason, .. }) => panic!("transfer failed: {reason}"),
                        Ok(Event::Disconnected { .. }) => _ = dropped.fetch_add(1, Relaxed),
                        Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(_) => break,
                    }
                }
            });
        }
        let stalled = Arc::new(AtomicBool::new(false));
        let carried = Arc::new(AtomicUsize::new(0));
        let (pc_end, pc_radio) = std::os::unix::net::UnixStream::pair().unwrap();
        let (phone_end, phone_radio) = std::os::unix::net::UnixStream::pair().unwrap();
        radio(pc_radio.try_clone().unwrap(), phone_radio.try_clone().unwrap(), stalled.clone(), carried.clone());
        radio(phone_radio, pc_radio, stalled.clone(), carried.clone());
        tokio::spawn(bridge(pc_end.into(), pc.clone()));
        let port = linksy_core::cable::phone_bridge_bluetooth(std::fs::File::from(OwnedFd::from(phone_end))).unwrap();
        pc.open_pairing();
        soon("pairing", phone.pair(SocketAddr::from((BLUETOOTH_IP, port)))).await.unwrap();

        let content: Vec<u8> = (0..700_000u32).map(|i| (i % 251) as u8).collect();
        for (from, to) in [(&phone, &pc), (&pc, &phone)] {
            let file = dir.path().join(format!("from-{}.bin", from.info().name));
            std::fs::write(&file, &content).unwrap();
            let start = carried.load(Relaxed);
            from.send_files(&to.info().id, vec![file]).await.unwrap();
            until("the file never started", || carried.load(Relaxed) > start + 200_000).await;
            stalled.store(true, Relaxed);
            tokio::time::sleep(Duration::from_secs(8)).await;
            stalled.store(false, Relaxed);
            let saved = tokio::time::timeout(Duration::from_secs(40), arrived.recv()).await.expect("the file never arrived").unwrap();
            assert!(std::fs::read(&saved[0]).unwrap() == content, "the file arrived changed");
        }
        assert_eq!(dropped.load(Relaxed), 0, "the link was dropped on the way");
    }
}
