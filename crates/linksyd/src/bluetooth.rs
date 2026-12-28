//! Linksy over Bluetooth (docs/protocol.md §4.30): a serial-port service registered with
//! BlueZ, which the phone app connects to. What crosses it is the cable's framing and this
//! node's own QUIC packets, so pairing and encryption are the ones every link has.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::fd::OwnedFd;

use futures_util::StreamExt;
use linksy_core::Node;
use linksy_core::cable::BLUETOOTH_IP;
use tokio::net::{UdpSocket, UnixStream, unix::OwnedWriteHalf};
use tracing::{debug, info, warn};
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

use crate::usb::{CableOut, carry};

/// Linksy's service, which the phone looks up on a computer it is bonded with.
pub const SERVICE: &str = "6c696e6b-7379-4d47-9a10-426c75650001";
/// The RFCOMM channel it listens on: BlueZ picks none for a service of one's own.
const CHANNEL: u16 = 22;
const PATH: &str = "/mg/diary/linksy/bluetooth";

impl CableOut for OwnedWriteHalf {
    /// A stream socket has no packets to end.
    fn end(&mut self) {}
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
    let local = udp.local_addr()?;
    carry("Bluetooth link", rx, tx, &udp).await;
    // The connection that came through goes at once instead of timing out
    node.drop_link(local);
    Ok(())
}

struct Profile {
    node: Node,
}

#[zbus::interface(name = "org.bluez.Profile1")]
impl Profile {
    /// A phone connected; BlueZ hands over its socket.
    async fn new_connection(&self, device: ObjectPath<'_>, socket: zbus::zvariant::OwnedFd, _properties: HashMap<String, OwnedValue>) {
        info!("Linksy over Bluetooth: {device}");
        let node = self.node.clone();
        tokio::spawn(async move {
            if let Err(e) = bridge(OwnedFd::from(socket), node).await {
                warn!("Bluetooth link: {e}");
            }
        });
    }

    fn request_disconnection(&self, device: ObjectPath<'_>) {
        debug!("Bluetooth asks to let {device} go");
    }

    fn release(&self) {
        debug!("BlueZ let the Bluetooth service go");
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

async fn serve(node: Node) -> zbus::Result<()> {
    let bus = zbus::connection::Builder::system()?.serve_at(PATH, Profile { node })?.build().await?;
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
    if let Err(e) = serve(node).await {
        debug!("Bluetooth not available: {e}");
    }
}
