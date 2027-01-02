//! Away from home (docs/protocol.md §4.13): paired devices reach each other over the internet.
//!
//! iroh finds the path (straight between the two devices when the networks allow it,
//! else through a relay) and carries Linksy's own QUIC packets, unchanged and still
//! encrypted end to end with the keys pinned at pairing, exactly like the USB bridge: each
//! packet as a 2-byte big-endian length and the packet, on one iroh stream. On each side
//! the packets reach the node from `127.0.0.2`, which is how both know the connection is
//! away (and prefer the cable or the network to it).
//!
//! Each device learns the other's iroh address over a connection it already trusts (the
//! handshake, on the same network), and only takes away connections from paired devices
//! it met on the same network or cable in the last [`LEASE`].

#[cfg(feature = "away")]
use std::net::{IpAddr, Ipv6Addr};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
#[cfg(feature = "away")]
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

#[cfg(feature = "away")]
use iroh::endpoint::{RecvStream, SendStream, presets};
#[cfg(feature = "away")]
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMap, RelayMode, RelayUrl, SecretKey, TransportAddr};
use serde::{Deserialize, Serialize};
#[cfg(feature = "away")]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(feature = "away")]
use tokio::net::UdpSocket;
#[cfg(feature = "away")]
use tracing::{debug, info};

use crate::error::{Error, Result};

/// The protocol name on iroh connections.
pub const ALPN: &[u8] = b"linksy/away/1";
/// How long after two devices last met on the same network or cable they may still reach
/// each other from away.
pub const LEASE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// The address away bridges use, so the node tells them from the cable (127.0.0.1).
pub const AWAY_IP: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
/// Where the bridges listen, and where the node is for them. macOS has no 127.0.0.2, only
/// 127.0.0.1: there both are on IPv6's loopback, which nothing else here uses.
#[cfg(feature = "away")]
const BRIDGE_AND_NODE: (IpAddr, IpAddr) = if cfg!(target_os = "macos") {
    (IpAddr::V6(Ipv6Addr::LOCALHOST), IpAddr::V6(Ipv6Addr::LOCALHOST))
} else {
    (IpAddr::V4(AWAY_IP), IpAddr::V4(Ipv4Addr::LOCALHOST))
};
/// Largest packet the bridge carries: QUIC's are far smaller.
#[cfg(feature = "away")]
const MAX_PACKET: usize = 65_535;
#[cfg(feature = "away")]
const DIAL_TIMEOUT: Duration = Duration::from_secs(15);
/// A bridge the node sent nothing through this long is over: Linksy's connections send a
/// keepalive every 10 s, and one that lost a race to the network never got going.
#[cfg(feature = "away")]
const BRIDGE_IDLE: Duration = Duration::from_secs(60);

/// How to reach a device away from home: its iroh id, its relay and the addresses it has
/// (sent in the handshake, so only to devices it's connected to).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AwayAddr {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub addrs: Vec<SocketAddr>,
}

#[cfg(feature = "away")]
pub(crate) struct Away {
    endpoint: Endpoint,
    relay: Option<RelayUrl>,
    /// Each bridge's local address, and whether its packets go through the relay now.
    relayed: Paths,
}

#[cfg(feature = "away")]
type Paths = Arc<std::sync::Mutex<std::collections::HashMap<SocketAddr, bool>>>;

/// Whether a connection goes through the relay, from its paths as (in use, a relay path):
/// the one in use says. None while no path is in use yet.
#[cfg(any(feature = "away", test))]
fn through_relay(paths: impl IntoIterator<Item = (bool, bool)>) -> Option<bool> {
    paths.into_iter().find(|(in_use, _)| *in_use).map(|(_, relay)| relay)
}

/// Keeps `paths` saying how the bridge at `local` reaches the other device, until `conn`
/// closes: a connection starts on the relay and moves to a direct path when one works.
#[cfg(feature = "away")]
fn follow(paths: Paths, conn: iroh::endpoint::Connection, local: SocketAddr) {
    tokio::spawn(async move {
        loop {
            let now = through_relay(conn.paths().iter().map(|p| (p.is_selected(), p.is_relay())));
            if let Some(relayed) = now {
                paths.lock().unwrap().insert(local, relayed);
            }
            tokio::select! {
                _ = conn.closed() => break,
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        }
        paths.lock().unwrap().remove(&local);
    });
}

/// Built without away from home: it never starts, so nothing here is ever reached.
#[cfg(not(feature = "away"))]
pub(crate) enum Away {}

#[cfg(not(feature = "away"))]
impl Away {
    pub async fn start(_: &Path, _: Option<&str>) -> Result<Arc<Self>> {
        Err(Error::Protocol(BUILT_WITHOUT.into()))
    }
    pub fn addr(&self) -> AwayAddr {
        match *self {}
    }
    pub fn resting_addr(_: &Path, _: &str) -> Result<AwayAddr> {
        Err(Error::Protocol(BUILT_WITHOUT.into()))
    }
    pub async fn network_change(&self) {
        match *self {}
    }
    pub fn uses(&self, _: Option<&str>) -> bool {
        match *self {}
    }
    pub async fn dial(&self, _: &AwayAddr) -> Result<SocketAddr> {
        match *self {}
    }
    pub async fn accept_loop(self: Arc<Self>, _: u16, _: impl Fn(&str) -> bool + Send + Sync + 'static) {
        match *self {}
    }
    pub async fn close(&self) {
        match *self {}
    }
    pub fn relayed(&self, _: SocketAddr) -> Option<bool> {
        match *self {}
    }
}

/// Why away from home can't be turned on in a build without it.
pub const BUILT_WITHOUT: &str = "this Linksy was built without away from home";

#[cfg(feature = "away")]
impl Away {
    /// Start the iroh endpoint with this device's away key (`away.key`, made once), using
    /// `relay` (none: direct paths only).
    pub async fn start(data_dir: &Path, relay: Option<&str>) -> Result<Arc<Self>> {
        let key = load_or_create_key(&data_dir.join("away.key"))?;
        let relay = relay.map(RelayUrl::from_str).transpose().map_err(|e| Error::Protocol(format!("relay address: {e}")))?;
        let mode = match &relay {
            Some(url) => RelayMode::Custom(RelayMap::from(url.clone())),
            None => RelayMode::Disabled,
        };
        // No address lookup service: devices tell each other their addresses themselves.
        let endpoint = Endpoint::builder(presets::Minimal)
            .secret_key(key)
            .alpns(vec![ALPN.to_vec()])
            .relay_mode(mode)
            .bind()
            .await
            .map_err(|e| Error::Protocol(format!("away endpoint: {e}")))?;
        info!(id = %endpoint.id().fmt_short(), relay = ?relay.as_ref().map(|r| r.to_string()), "away from home ready");
        Ok(Arc::new(Self { endpoint, relay, relayed: Paths::default() }))
    }

    /// This device's away address, as it is now.
    pub fn addr(&self) -> AwayAddr {
        let current = self.endpoint.addr();
        AwayAddr {
            id: self.endpoint.id().to_string(),
            relay: self.relay.as_ref().map(|r| r.to_string()),
            addrs: current.ip_addrs().copied().filter(|a| !a.ip().is_loopback()).collect(),
        }
    }

    /// The away address while the endpoint isn't running: its id and relay, which is all a
    /// device needs to reach it through the relay once it runs.
    pub fn resting_addr(data_dir: &Path, relay: &str) -> Result<AwayAddr> {
        let key = load_or_create_key(&data_dir.join("away.key"))?;
        let relay = RelayUrl::from_str(relay).map_err(|e| Error::Protocol(format!("relay address: {e}")))?;
        Ok(AwayAddr { id: key.public().to_string(), relay: Some(relay.to_string()), addrs: Vec::new() })
    }

    /// The networks changed: iroh looks for its paths and its relay again (it can't see
    /// that by itself on Android).
    pub async fn network_change(&self) {
        self.endpoint.network_change().await;
    }

    /// Whether it runs on `relay`.
    pub fn uses(&self, relay: Option<&str>) -> bool {
        self.relay == relay.and_then(|r| RelayUrl::from_str(r).ok())
    }

    /// Reach `to` and bridge it: returns the local address to dial (Linksy's own QUIC
    /// handshake, with the pinned key, runs through it).
    pub async fn dial(&self, to: &AwayAddr) -> Result<SocketAddr> {
        let id = EndpointId::from_str(&to.id).map_err(|e| Error::Protocol(format!("away id: {e}")))?;
        let mut parts: Vec<TransportAddr> = to.addrs.iter().copied().map(TransportAddr::Ip).collect();
        if let Some(relay) = to.relay.as_deref().and_then(|r| RelayUrl::from_str(r).ok()) {
            parts.push(TransportAddr::Relay(relay));
        }
        let addr = EndpointAddr::from_parts(id, parts);
        let conn = tokio::time::timeout(DIAL_TIMEOUT, self.endpoint.connect(addr, ALPN))
            .await
            .map_err(|_| Error::Timeout)?
            .map_err(|e| Error::Protocol(format!("away: {e}")))?;
        let (send, recv) = conn.open_bi().await.map_err(|e| Error::Protocol(format!("away: {e}")))?;
        let udp = UdpSocket::bind((BRIDGE_AND_NODE.0, 0)).await?;
        let local = udp.local_addr()?;
        follow(self.relayed.clone(), conn.clone(), local);
        tokio::spawn(async move {
            carry(recv, send, udp, None).await;
            conn.close(0u32.into(), b"done");
        });
        Ok(local)
    }

    /// Take away connections from devices `allowed` says yes to, bridging each to the node
    /// listening on `node_port`.
    pub async fn accept_loop(self: Arc<Self>, node_port: u16, allowed: impl Fn(&str) -> bool + Send + Sync + 'static) {
        let allowed = Arc::new(allowed);
        while let Some(incoming) = self.endpoint.accept().await {
            let allowed = allowed.clone();
            let paths = self.relayed.clone();
            tokio::spawn(async move {
                let Ok(accepting) = incoming.accept() else { return };
                let Ok(conn) = accepting.await else { return };
                let who = conn.remote_id().to_string();
                if !allowed(&who) {
                    debug!("away connection from an unknown or expired device refused");
                    conn.close(1u32.into(), b"not allowed");
                    return;
                }
                let Ok((send, recv)) = conn.accept_bi().await else { return };
                let Ok(udp) = UdpSocket::bind((BRIDGE_AND_NODE.0, 0)).await else { return };
                if let Ok(local) = udp.local_addr() {
                    follow(paths, conn.clone(), local);
                }
                carry(recv, send, udp, Some(SocketAddr::from((BRIDGE_AND_NODE.1, node_port)))).await;
                conn.close(0u32.into(), b"done");
            });
        }
    }

    pub async fn close(&self) {
        self.endpoint.close().await;
    }

    /// Whether the bridge at `local` (where a connection to this node comes from) goes
    /// through the relay: Some(false) once a direct path is in use. None if not known.
    pub fn relayed(&self, local: SocketAddr) -> Option<bool> {
        self.relayed.lock().unwrap().get(&local).copied()
    }
}

#[cfg(feature = "away")]
fn load_or_create_key(path: &Path) -> Result<SecretKey> {
    if let Ok(bytes) = std::fs::read(path)
        && let Ok(raw) = <[u8; 32]>::try_from(bytes.as_slice())
    {
        return Ok(SecretKey::from_bytes(&raw));
    }
    let key = SecretKey::generate();
    crate::identity::write_private(path, &key.to_bytes())?;
    Ok(key)
}

/// Move packets between the iroh stream and `udp` until either side stops. `node`: where
/// the node listens (the accepting side); else it's learned from the node's first packet
/// (the dialing side, whose node sends first). Each direction runs whole in its own loop,
/// so a length prefix is never read halfway.
#[cfg(feature = "away")]
async fn carry(mut rx: RecvStream, mut tx: SendStream, udp: UdpSocket, node: Option<SocketAddr>) {
    let learned = std::sync::OnceLock::new();
    if let Some(n) = node {
        let _ = learned.set(n);
    }
    let up = async {
        let mut buf = vec![0u8; MAX_PACKET];
        while let Ok(Ok((len, from))) = tokio::time::timeout(BRIDGE_IDLE, udp.recv_from(&mut buf)).await {
            let _ = learned.set(from);
            if tx.write_u16(len as u16).await.is_err() || tx.write_all(&buf[..len]).await.is_err() {
                break;
            }
        }
    };
    let down = async {
        let mut packet = vec![0u8; MAX_PACKET];
        while let Ok(len) = rx.read_u16().await {
            let len = len as usize;
            if rx.read_exact(&mut packet[..len]).await.is_err() {
                break;
            }
            // The node may be busy; a lost packet is QUIC's to resend.
            if let Some(to) = learned.get() {
                let _ = udp.send_to(&packet[..len], to).await;
            }
        }
    };
    tokio::select! {
        _ = up => {}
        _ = down => {}
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use crate::identity::{DeviceInfo, DeviceKind, Fingerprint};
    use crate::node::{Link, link_of};
    use crate::trust::TrustedDevice;

    #[test]
    fn the_path_in_use_says_whether_it_is_the_relay() {
        use super::through_relay;
        // (in use, a relay path)
        assert_eq!(through_relay([(true, true)]), Some(true));
        // A direct path was found and taken; the relay one stays open beside it
        assert_eq!(through_relay([(false, true), (true, false)]), Some(false));
        assert_eq!(through_relay([(true, true), (false, false)]), Some(true));
        // Nothing in use yet: not known
        assert_eq!(through_relay([(false, true), (false, false)]), None);
        assert_eq!(through_relay([]), None);
    }

    #[cfg(all(unix, feature = "away"))]
    #[test]
    fn the_away_key_is_owner_only_from_creation() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("away.key");
        super::load_or_create_key(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn links_by_address() {
        assert_eq!(link_of("127.0.0.2:5000".parse::<SocketAddr>().unwrap()), Link::Away);
        assert_eq!(link_of("[::ffff:127.0.0.2]:5000".parse::<SocketAddr>().unwrap()), Link::Away);
        #[cfg(target_os = "macos")]
        assert_eq!(link_of("[::1]:5000".parse::<SocketAddr>().unwrap()), Link::Away);
        assert_eq!(link_of("127.0.0.1:5000".parse::<SocketAddr>().unwrap()), Link::Usb);
        assert_eq!(link_of("192.168.1.20:47200".parse::<SocketAddr>().unwrap()), Link::Lan);
        // The cable wins over the network, which wins over away.
        assert!(Link::Usb > Link::Lan && Link::Lan > Link::Away);
    }

    #[test]
    fn the_lease_lasts_a_week_from_the_last_meeting() {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let device = DeviceInfo { id: Fingerprint::of(b"x"), name: "Pixel".into(), kind: DeviceKind::Phone, os: "android".into(), features: vec![], away: None };
        let t = |met: u64| TrustedDevice { device: device.clone(), last_addr: None, paired_at: 0, last_met: Some(met), away_all: false, discovery_key: None, auto_accept: false, allow_screen: false, allow_control: false };
        assert!(t(now - 6 * 86_400).lease_ok());
        assert!(!t(now - 8 * 86_400).lease_ok());
    }
}
