//! LAN discovery and wake-up of PS4/PS5 consoles.
//!
//! A client broadcasts a small HTTP-like `SRCH * HTTP/1.1` datagram to UDP
//! port 987 (PS4) or 9302 (PS5). Consoles answer with `HTTP/1.1 200 OK`
//! (ready) or `HTTP/1.1 620 ...` (standby) plus identity headers. Wake-up
//! packets (`WAKEUP * HTTP/1.1`) carry the 64-bit user credential derived
//! from the registration key.
//!
//! Ported from chiaki-ng's `lib/src/discovery.c`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

use kairo_core::{Error, Result, Target};

use crate::http;

pub const DISCOVERY_PORT_PS4: u16 = 987;
pub const DISCOVERY_PROTOCOL_VERSION_PS4: &str = "00020020";
pub const DISCOVERY_PORT_PS5: u16 = 9302;
pub const DISCOVERY_PROTOCOL_VERSION_PS5: &str = "00030010";
/// Local ports tried when binding the discovery socket (falls back to an
/// ephemeral port after this range).
pub const DISCOVERY_PORT_LOCAL_MIN: u16 = 9303;
pub const DISCOVERY_PORT_LOCAL_MAX: u16 = 9319;

/// Discovery command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryCmd {
    Srch,
    Wakeup,
}

/// A discovery request datagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryPacket {
    pub cmd: DiscoveryCmd,
    pub protocol_version: String,
    /// For wake-up: the regist key interpreted as a 64-bit big-endian value.
    pub user_credential: u64,
}

impl DiscoveryPacket {
    pub fn search(ps5: bool) -> Self {
        Self {
            cmd: DiscoveryCmd::Srch,
            protocol_version: if ps5 {
                DISCOVERY_PROTOCOL_VERSION_PS5.to_string()
            } else {
                DISCOVERY_PROTOCOL_VERSION_PS4.to_string()
            },
            user_credential: 0,
        }
    }

    pub fn wakeup(ps5: bool, user_credential: u64) -> Self {
        Self {
            cmd: DiscoveryCmd::Wakeup,
            protocol_version: if ps5 {
                DISCOVERY_PROTOCOL_VERSION_PS5.to_string()
            } else {
                DISCOVERY_PROTOCOL_VERSION_PS4.to_string()
            },
            user_credential,
        }
    }

    /// Serialize including the trailing NUL byte, as the console expects.
    pub fn serialize(&self) -> Vec<u8> {
        let mut s = match self.cmd {
            DiscoveryCmd::Srch => format!(
                "SRCH * HTTP/1.1\ndevice-discovery-protocol-version:{}\n",
                self.protocol_version
            ),
            DiscoveryCmd::Wakeup => format!(
                "WAKEUP * HTTP/1.1\nclient-type:vr\nauth-type:R\nmodel:w\napp-type:r\nuser-credential:{}\ndevice-discovery-protocol-version:{}\n",
                self.user_credential, self.protocol_version
            ),
        };
        s.push('\0');
        s.into_bytes()
    }
}

/// State reported by a console in its discovery response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostState {
    Unknown,
    /// Console is on and reachable (HTTP 200).
    Ready,
    /// Console is in rest mode and can be woken up (HTTP 620).
    Standby,
}

/// Information a console announces in response to `SRCH`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscoveryHost {
    pub addr: Option<SocketAddr>,
    pub state: Option<HostState>,
    pub system_version: Option<String>,
    pub device_discovery_protocol_version: Option<String>,
    pub host_request_port: u16,
    pub host_name: Option<String>,
    pub host_type: Option<String>,
    pub host_id: Option<String>,
    pub running_app_titleid: Option<String>,
    pub running_app_name: Option<String>,
}

impl DiscoveryHost {
    /// PS5 consoles announce protocol version `00030010`.
    pub fn is_ps5(&self) -> bool {
        self.device_discovery_protocol_version.as_deref() == Some(DISCOVERY_PROTOCOL_VERSION_PS5)
    }

    /// Best-effort target derived from the discovered system version.
    pub fn target(&self) -> Target {
        Target::from_system_version(self.system_version.as_deref().unwrap_or(""), self.is_ps5())
    }

    pub fn state_str(&self) -> &'static str {
        match self.state {
            Some(HostState::Ready) => "ready",
            Some(HostState::Standby) => "standby",
            _ => "unknown",
        }
    }

    /// Address to connect to (uses the discovery source address, falling
    /// back to `host_request_port` when present).
    pub fn socket_addr(&self) -> Option<SocketAddr> {
        let mut addr = self.addr?;
        if self.host_request_port != 0 && addr.port() == 0 {
            addr.set_port(self.host_request_port);
        }
        Some(addr)
    }
}

/// Parse a `SRCH` response from a console.
pub fn parse_response(addr: Option<SocketAddr>, buf: &[u8]) -> Result<DiscoveryHost> {
    let (resp, _) = http::parse_response(buf)?;
    let mut host = DiscoveryHost {
        addr,
        ..Default::default()
    };
    host.state = Some(match resp.code {
        200 => HostState::Ready,
        620 => HostState::Standby,
        _ => HostState::Unknown,
    });
    for (key, value) in &resp.headers {
        match key.as_str() {
            "system-version" => host.system_version = Some(value.clone()),
            "device-discovery-protocol-version" => {
                host.device_discovery_protocol_version = Some(value.clone())
            }
            "host-request-port" => {
                host.host_request_port = value.trim().parse().unwrap_or(0);
            }
            "host-name" => host.host_name = Some(value.clone()),
            "host-type" => host.host_type = Some(value.clone()),
            "host-id" => host.host_id = Some(value.clone()),
            "running-app-titleid" => host.running_app_titleid = Some(value.clone()),
            "running-app-name" => host.running_app_name = Some(value.clone()),
            _ => {}
        }
    }
    Ok(host)
}

/// Broadcast destinations used for discovery.
///
/// The limited broadcast address covers ordinary home LANs; the loopback
/// address lets a locally running mock console be discovered in tests and
/// during development.
pub fn broadcast_targets(ps5: bool) -> Vec<SocketAddr> {
    let port = if ps5 {
        DISCOVERY_PORT_PS5
    } else {
        DISCOVERY_PORT_PS4
    };
    vec![
        SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), port),
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
    ]
}

/// Bind a UDP socket suitable for discovery.
pub fn bind_discovery_socket() -> Result<UdpSocket> {
    let mut last_err = None;
    for port in DISCOVERY_PORT_LOCAL_MIN..=DISCOVERY_PORT_LOCAL_MAX {
        match UdpSocket::bind(("0.0.0.0", port)) {
            Ok(sock) => {
                sock.set_broadcast(true)?;
                return Ok(sock);
            }
            Err(e) => last_err = Some(e),
        }
    }
    let sock = UdpSocket::bind(("0.0.0.0", 0)).map_err(|e| last_err.unwrap_or(e))?;
    sock.set_broadcast(true)?;
    Ok(sock)
}

/// Send a discovery request to a specific address.
pub fn send_to(sock: &UdpSocket, packet: &DiscoveryPacket, addr: SocketAddr) -> Result<()> {
    sock.send_to(&packet.serialize(), addr)?;
    Ok(())
}

/// Broadcast a `SRCH` for the given console generation.
pub fn send_search(sock: &UdpSocket, ps5: bool) -> Result<()> {
    let packet = DiscoveryPacket::search(ps5);
    let mut sent = false;
    let mut last_err = None;
    for addr in broadcast_targets(ps5) {
        match send_to(sock, &packet, addr) {
            Ok(()) => sent = true,
            Err(e) => last_err = Some(e),
        }
    }
    if sent {
        Ok(())
    } else {
        Err(last_err.unwrap_or(Error::Network))
    }
}

/// Send a `WAKEUP` packet to `addr` (port is forced to the discovery port for
/// the selected console generation if `addr` has no meaningful port).
pub fn send_wakeup(
    sock: &UdpSocket,
    addr: SocketAddr,
    ps5: bool,
    user_credential: u64,
) -> Result<()> {
    let mut addr = addr;
    if addr.port() == 0 || addr.port() == crate::session::SESSION_PORT {
        addr.set_port(if ps5 {
            DISCOVERY_PORT_PS5
        } else {
            DISCOVERY_PORT_PS4
        });
    }
    send_to(sock, &DiscoveryPacket::wakeup(ps5, user_credential), addr)
}

/// Discover consoles for `timeout`, invoking `cb` for every valid response.
///
/// Sends up to three `SRCH` bursts (PS4 and PS5) and listens for responses.
/// Returns once the timeout expires.
pub fn discover_with<F: FnMut(DiscoveryHost)>(
    timeout: std::time::Duration,
    ps5: bool,
    mut cb: F,
) -> Result<()> {
    let sock = bind_discovery_socket()?;
    sock.set_read_timeout(Some(std::time::Duration::from_millis(100)))?;
    send_search(&sock, ps5)?;
    let start = std::time::Instant::now();
    let mut last_send = start;
    let mut buf = [0u8; 1024];
    while start.elapsed() < timeout {
        if last_send.elapsed() >= std::time::Duration::from_millis(500) {
            let _ = send_search(&sock, ps5);
            last_send = std::time::Instant::now();
        }
        match sock.recv_from(&mut buf) {
            Ok((n, addr)) => {
                if let Ok(host) = parse_response(Some(addr), &buf[..n]) {
                    cb(host);
                }
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Wake up a console at `host` (IP or hostname).
pub fn wakeup(host: &str, ps5: bool, user_credential: u64) -> Result<()> {
    let port = if ps5 {
        DISCOVERY_PORT_PS5
    } else {
        DISCOVERY_PORT_PS4
    };
    let sock = UdpSocket::bind(("0.0.0.0", 0))?;
    sock.set_broadcast(true)?;
    let addr = std::net::ToSocketAddrs::to_socket_addrs(&(host, port))?
        .next()
        .ok_or(Error::InvalidData)?;
    send_wakeup(&sock, addr, ps5, user_credential)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srch_packet_format() {
        let p = DiscoveryPacket::search(false);
        let raw = p.serialize();
        assert_eq!(
            raw,
            b"SRCH * HTTP/1.1\ndevice-discovery-protocol-version:00020020\n\0"
        );
        let p = DiscoveryPacket::search(true);
        assert!(
            p.serialize()
                .starts_with(b"SRCH * HTTP/1.1\ndevice-discovery-protocol-version:00030010\n")
        );
    }

    #[test]
    fn wakeup_packet_format() {
        let p = DiscoveryPacket::wakeup(false, 0x1122334455667788);
        let raw = String::from_utf8(p.serialize()[..p.serialize().len() - 1].to_vec()).unwrap();
        assert_eq!(
            raw,
            "WAKEUP * HTTP/1.1\nclient-type:vr\nauth-type:R\nmodel:w\napp-type:r\nuser-credential:1234605616436508552\ndevice-discovery-protocol-version:00020020\n"
        );
    }

    #[test]
    fn parse_ps4_response() {
        let raw = b"HTTP/1.1 200 Ok\nhost-id: 0011223344556677\nhost-type: PS4\nhost-name: PS4-123\nhost-request-port: 9295\nsystem-version: 08000001\ndevice-discovery-protocol-version: 00020020\nrunning-app-titleid: CUSA00000\nrunning-app-name: Test Game\n\0";
        let host = parse_response(None, raw).unwrap();
        assert_eq!(host.state, Some(HostState::Ready));
        assert!(!host.is_ps5());
        assert_eq!(host.host_name.as_deref(), Some("PS4-123"));
        assert_eq!(host.host_request_port, 9295);
        assert_eq!(host.target(), Target::Ps4_10);
        assert_eq!(host.running_app_name.as_deref(), Some("Test Game"));
    }

    #[test]
    fn parse_ps5_standby_response() {
        let raw = b"HTTP/1.1 620 Server Standby\nhost-id: AABBCCDDEEFF0011\nhost-type: PS5\nhost-name: PS5-456\nhost-request-port: 9295\nsystem-version: 08050001\ndevice-discovery-protocol-version: 00030010\n\0";
        let host = parse_response(None, raw).unwrap();
        assert_eq!(host.state, Some(HostState::Standby));
        assert!(host.is_ps5());
        assert_eq!(host.target(), Target::Ps5_1);
        assert_eq!(host.state_str(), "standby");
    }
}
