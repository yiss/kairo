//! PSN remote play: push-notification WebSocket, PSN session REST calls,
//! candidate exchange and UDP hole punching.
//!
//! This is a Rust port of chiaki-ng's `lib/src/remote/holepunch.c` and
//! `stun.h`. The flow matches chiaki-ng's documented PSN remote connection:
//!
//! 1. `PsnClient` authenticates with a PSN OAuth token obtained from the
//!    browser redirect flow (see [`crate::psn::login_with_redirect`]).
//! 2. [`HolepunchSession::create`] opens the push-notification WebSocket and
//!    creates a remote play session on PSN, waiting for the session and client
//!    member notifications.
//! 3. [`HolepunchSession::create_offer`] binds a UDP socket, discovers its
//!    public address with STUN and builds a connection offer.
//! 4. [`HolepunchSession::start`] starts the session on the console (PS5
//!    session command or PS4 wake-up) and waits for the console to join and
//!    publish its `customData1`.
//! 5. [`HolepunchSession::punch_hole`] exchanges OFFER/ACCEPT/RESULT session
//!    messages, probes every console candidate with the 88-byte pairing
//!    packets and returns the connected UDP socket (control port, then data
//!    port).

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use base64::Engine;
use crossbeam_channel::{Sender, bounded};
use kairo_core::{Error, Result};
use serde_json::{Value, json};

use crate::psn::{
    self, PsnClient, PsnConsoleType, SESSION_COMMAND_URL, STUN_SERVERS, USER_PROFILE_URL,
};
use crate::upnp::{self, UpnpGateway};

const SESSION_CREATION_TIMEOUT: Duration = Duration::from_secs(30);
const SESSION_START_TIMEOUT: Duration = Duration::from_secs(30);
const WS_PING_INTERVAL: Duration = Duration::from_secs(5);
const WAIT_RESPONSE_TIMEOUT: Duration = Duration::from_secs(1);
const EXTRA_CANDIDATE_ADDRESSES: usize = 3;

const MSG_TYPE_REQ: u32 = 0x0600_0000;
const MSG_TYPE_RESP: u32 = 0x0700_0000;

// Session state bits (same names as chiaki's SessionState).
mod st {
    pub const WS_OPEN: u32 = 1 << 1;
    pub const CREATED: u32 = 1 << 2;
    pub const CLIENT_JOINED: u32 = 1 << 4;
    pub const DATA_SENT: u32 = 1 << 5;
    pub const CONSOLE_JOINED: u32 = 1 << 6;
    pub const CUSTOM_DATA1_RECEIVED: u32 = 1 << 7;
    pub const CTRL_OFFER_RECEIVED: u32 = 1 << 8;
    pub const CTRL_ESTABLISHED: u32 = 1 << 12;
    pub const DATA_OFFER_RECEIVED: u32 = 1 << 13;
    pub const DATA_ESTABLISHED: u32 = 1 << 17;
}

/// Console-side port to punch: control (RUDP) or data (Takion stream).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HolepunchPortType {
    Ctrl,
    Data,
}

/// Candidate address type used in PSN connection requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateType {
    Static,
    Local,
    Stun,
    Derived,
}

impl CandidateType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Static => "STATIC",
            Self::Local => "LOCAL",
            Self::Stun => "STUN",
            Self::Derived => "DERIVED",
        }
    }

    fn from_str(s: &str) -> Self {
        match s {
            "LOCAL" => Self::Local,
            "STUN" => Self::Stun,
            "DERIVED" => Self::Derived,
            _ => Self::Static,
        }
    }
}

/// A hole-punch candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HolepunchCandidate {
    pub kind: CandidateType,
    pub addr: String,
    pub mapped_addr: String,
    pub port: u16,
    pub mapped_port: u16,
}

/// `connRequest` payload exchanged in OFFER/ACCEPT session messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionRequest {
    pub sid: u32,
    pub peer_sid: u32,
    pub skey: [u8; 16],
    pub nat_type: u8,
    pub candidates: Vec<HolepunchCandidate>,
    pub default_route_mac: [u8; 6],
    pub local_hashed_id: [u8; 20],
}

/// Hole-punch session message action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionMessageAction {
    Offer,
    Accept,
    Terminate,
    Result,
    Unknown,
}

impl SessionMessageAction {
    fn bit(self) -> u32 {
        match self {
            Self::Offer => 1,
            Self::Result => 1 << 2,
            Self::Accept => 1 << 3,
            Self::Terminate => 1 << 4,
            Self::Unknown => 0,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Offer => "OFFER",
            Self::Accept => "ACCEPT",
            Self::Terminate => "TERMINATE",
            Self::Result => "RESULT",
            Self::Unknown => "UNKNOWN",
        }
    }
}

/// Parsed session message (OFFER/ACCEPT/RESULT).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMessage {
    pub action: SessionMessageAction,
    pub req_id: u16,
    pub error: u16,
    pub conn_request: Option<ConnectionRequest>,
}

impl SessionMessage {
    fn short_result(req_id: u16) -> Self {
        Self {
            action: SessionMessageAction::Result,
            req_id,
            error: 0,
            conn_request: None,
        }
    }
}

/// Registration data handed to the PSN registration exchange.
#[derive(Debug, Clone)]
pub struct HolepunchRegistInfo {
    pub data1: [u8; 16],
    pub data2: [u8; 16],
    pub custom_data1: [u8; 16],
    pub regist_local_ip: String,
}

/// Push notification kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationType {
    SessionCreated,
    MemberCreated,
    MemberDeleted,
    CustomData1Updated,
    SessionMessageCreated,
    SessionDeleted,
    Unknown,
}

impl NotificationType {
    fn bit(self) -> u32 {
        match self {
            Self::SessionCreated => 1 << 0,
            Self::MemberCreated => 1 << 1,
            Self::MemberDeleted => 1 << 2,
            Self::CustomData1Updated => 1 << 3,
            Self::SessionMessageCreated => 1 << 4,
            Self::SessionDeleted => 1 << 5,
            Self::Unknown => 0,
        }
    }
}

#[derive(Debug, Clone)]
struct Notification {
    kind: NotificationType,
    json: Value,
}

struct NotificationQueue {
    items: Mutex<VecDeque<Notification>>,
    cv: Condvar,
}

impl NotificationQueue {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            items: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
        })
    }

    fn push(&self, n: Notification) {
        if let Ok(mut q) = self.items.lock() {
            q.push_back(n);
            self.cv.notify_all();
        }
    }

    /// Wait for a notification whose type is in `mask`, removing it from the
    /// queue. Other notifications stay queued for later waits.
    fn wait_for(&self, mask: u32, timeout: Duration) -> Result<Notification> {
        let deadline = Instant::now() + timeout;
        let mut q = self.items.lock().map_err(|_| Error::Unknown)?;
        loop {
            if let Some(pos) = q.iter().position(|n| n.kind.bit() & mask != 0) {
                return Ok(q.remove(pos).unwrap());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(Error::Timeout);
            }
            let (guard, _) = self
                .cv
                .wait_timeout(q, deadline - now)
                .map_err(|_| Error::Unknown)?;
            q = guard;
        }
    }
}

fn parse_notification_type(v: &Value) -> NotificationType {
    match v.get("dataType").and_then(Value::as_str).unwrap_or("") {
        "psn:sessionManager:sys:remotePlaySession:created" => NotificationType::SessionCreated,
        "psn:sessionManager:sys:rps:members:created" => NotificationType::MemberCreated,
        "psn:sessionManager:sys:rps:members:deleted" => NotificationType::MemberDeleted,
        "psn:sessionManager:sys:rps:customData1:updated" => NotificationType::CustomData1Updated,
        "psn:sessionManager:sys:rps:sessionMessage:created" => {
            NotificationType::SessionMessageCreated
        }
        "psn:sessionManager:sys:remotePlaySession:deleted" => NotificationType::SessionDeleted,
        _ => NotificationType::Unknown,
    }
}

fn handle_ws_text(text: &str, queue: &NotificationQueue) {
    match serde_json::from_str::<Value>(text) {
        Ok(json) => {
            let kind = parse_notification_type(&json);
            log::debug!(target: "kairo::psn", "push notification: {kind:?} {text}");
            queue.push(Notification { kind, json });
        }
        Err(e) => log::debug!(target: "kairo::psn", "push notification JSON parse failed: {e}"),
    }
}

#[allow(deprecated)]
fn websocket_thread(
    fqdn: String,
    token: String,
    queue: Arc<NotificationQueue>,
    stop: Arc<AtomicBool>,
    status_tx: Sender<bool>,
) {
    psn::ensure_tls();
    let url = format!("wss://{fqdn}/np/pushNotification");
    // Start from tungstenite's own client request so Host, Connection, Upgrade,
    // Sec-WebSocket-Version and Sec-WebSocket-Key are generated correctly.
    use tungstenite::client::IntoClientRequest;
    let request = match url.as_str().into_client_request() {
        Ok(mut r) => {
            let headers = r.headers_mut();
            let auth = match tungstenite::http::HeaderValue::from_str(&format!("Bearer {token}")) {
                Ok(v) => v,
                Err(e) => {
                    log::warn!(target: "kairo::psn", "invalid WebSocket Authorization header: {e}");
                    let _ = status_tx.send(false);
                    return;
                }
            };
            headers.insert("Authorization", auth);
            headers.insert(
                "Sec-WebSocket-Protocol",
                tungstenite::http::HeaderValue::from_static("np-pushpacket"),
            );
            headers.insert(
                "User-Agent",
                tungstenite::http::HeaderValue::from_static("WebSocket++/0.8.2"),
            );
            headers.insert(
                "X-PSN-APP-TYPE",
                tungstenite::http::HeaderValue::from_static("REMOTE_PLAY"),
            );
            headers.insert(
                "X-PSN-APP-VER",
                tungstenite::http::HeaderValue::from_static("RemotePlay/1.0"),
            );
            headers.insert(
                "X-PSN-KEEP-ALIVE-STATUS-TYPE",
                tungstenite::http::HeaderValue::from_static("3"),
            );
            headers.insert(
                "X-PSN-OS-VER",
                tungstenite::http::HeaderValue::from_static("Windows/10.0"),
            );
            headers.insert(
                "X-PSN-PROTOCOL-VERSION",
                tungstenite::http::HeaderValue::from_static("2.1"),
            );
            headers.insert(
                "X-PSN-RECONNECTION",
                tungstenite::http::HeaderValue::from_static("false"),
            );
            Ok::<_, ()>(r)
        }
        Err(e) => {
            log::warn!(target: "kairo::psn", "invalid WebSocket request: {e}");
            let _ = status_tx.send(false);
            return;
        }
    };
    let request = match request {
        Ok(r) => r,
        Err(()) => return,
    };
    let mut ws = match tungstenite::client::connect_with_config(request, None, 3) {
        Ok((ws, _resp)) => ws,
        Err(e) => {
            log::warn!(target: "kairo::psn", "push notification WebSocket connect failed: {e}");
            let _ = status_tx.send(false);
            return;
        }
    };
    match ws.get_mut() {
        tungstenite::stream::MaybeTlsStream::Plain(s) => {
            let _ = s.set_read_timeout(Some(Duration::from_millis(250)));
        }
        tungstenite::stream::MaybeTlsStream::NativeTls(s) => {
            let _ = s
                .get_ref()
                .set_read_timeout(Some(Duration::from_millis(250)));
        }
        _ => {}
    }
    log::info!(target: "kairo::psn", "push notification WebSocket connected: {fqdn}");
    let _ = status_tx.send(true);

    let mut last_ping = Instant::now();
    while !stop.load(Ordering::SeqCst) {
        match ws.read() {
            Ok(tungstenite::Message::Text(t)) => handle_ws_text(t.as_str(), &queue),
            Ok(tungstenite::Message::Binary(b)) => {
                if let Ok(s) = std::str::from_utf8(&b) {
                    handle_ws_text(s, &queue);
                }
            }
            Ok(tungstenite::Message::Ping(p)) => {
                let _ = ws.send(tungstenite::Message::Pong(p));
                let _ = ws.flush();
            }
            Ok(tungstenite::Message::Pong(_)) => {}
            Ok(tungstenite::Message::Close(_)) => break,
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(e) => {
                log::warn!(target: "kairo::psn", "push notification WebSocket ended: {e}");
                break;
            }
        }
        if last_ping.elapsed() >= WS_PING_INTERVAL {
            let _ = ws.send(tungstenite::Message::Ping(Default::default()));
            let _ = ws.flush();
            last_ping = Instant::now();
        }
    }
    let _ = ws.close(None);
}

fn uuid_v4() -> String {
    let mut b = [0u8; 16];
    let _ = kairo_crypto::random_bytes(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn decode_duid(duid: &str) -> Result<[u8; 32]> {
    hex_decode_padded::<32>(duid.trim())
}

fn hex_decode_padded<const N: usize>(hex: &str) -> Result<[u8; N]> {
    let mut out = [0u8; N];
    let raw = hex.as_bytes();
    if raw.len() % 2 != 0 {
        return Err(Error::InvalidData);
    }
    for (i, pair) in raw.chunks_exact(2).enumerate() {
        if i >= N {
            break;
        }
        let hi = (pair[0] as char).to_digit(16).ok_or(Error::InvalidData)?;
        let lo = (pair[1] as char).to_digit(16).ok_or(Error::InvalidData)?;
        out[i] = (hi * 16 + lo) as u8;
    }
    Ok(out)
}

fn decode_custom_data1(s: &str) -> Result<[u8; 16]> {
    let b64 = base64::engine::general_purpose::STANDARD;
    let round1 = b64.decode(s).map_err(|_| Error::InvalidData)?;
    let round2 = b64.decode(&round1).map_err(|_| Error::InvalidData)?;
    if round2.len() < 16 || round2.len() > 20 {
        return Err(Error::InvalidData);
    }
    let mut out = [0u8; 16];
    out.copy_from_slice(&round2[..16]);
    Ok(out)
}

fn session_message_payload(notification: &Value) -> Result<Value> {
    let payload = notification
        .pointer("/body/data/sessionMessage/payload")
        .and_then(Value::as_str)
        .ok_or(Error::InvalidData)?;
    let body = payload
        .split_once("body=")
        .map(|(_, b)| b)
        .ok_or(Error::InvalidData)?;
    // Repair the malformed `"localPeerAddr":,` the official client sends when
    // it has no local peer address.
    let mut fixed = body.to_string();
    if let Some(pos) = fixed.find("\"localPeerAddr\":") {
        let after = pos + "\"localPeerAddr\":".len();
        if fixed.as_bytes().get(after) != Some(&b'{') {
            fixed.insert_str(after, "{}");
        }
    }
    serde_json::from_str(&fixed).map_err(|_| Error::InvalidData)
}

fn parse_candidate(v: &Value) -> Result<HolepunchCandidate> {
    Ok(HolepunchCandidate {
        kind: CandidateType::from_str(
            v.get("type")
                .and_then(Value::as_str)
                .ok_or(Error::InvalidData)?,
        ),
        addr: v
            .get("addr")
            .and_then(Value::as_str)
            .ok_or(Error::InvalidData)?
            .to_string(),
        mapped_addr: v
            .get("mappedAddr")
            .and_then(Value::as_str)
            .ok_or(Error::InvalidData)?
            .to_string(),
        port: v
            .get("port")
            .and_then(Value::as_u64)
            .ok_or(Error::InvalidData)? as u16,
        mapped_port: v
            .get("mappedPort")
            .and_then(Value::as_u64)
            .ok_or(Error::InvalidData)? as u16,
    })
}

fn parse_connection_request(v: &Value) -> Result<ConnectionRequest> {
    let b64 = base64::engine::general_purpose::STANDARD;
    let mut skey = [0u8; 16];
    if let Some(s) = v.get("skey").and_then(Value::as_str) {
        if let Ok(raw) = b64.decode(s) {
            let n = raw.len().min(16);
            skey[..n].copy_from_slice(&raw[..n]);
        }
    }
    let mut local_hashed_id = [0u8; 20];
    if let Some(s) = v.get("localHashedId").and_then(Value::as_str) {
        if !s.is_empty() {
            if let Ok(raw) = b64.decode(s) {
                let n = raw.len().min(20);
                local_hashed_id[..n].copy_from_slice(&raw[..n]);
            }
        }
    }
    let mut default_route_mac = [0u8; 6];
    if let Some(mac) = v.get("defaultRouteMacAddr").and_then(Value::as_str) {
        if mac.len() == 17 {
            for (i, part) in mac.split(':').enumerate().take(6) {
                default_route_mac[i] =
                    u8::from_str_radix(part, 16).map_err(|_| Error::InvalidData)?;
            }
        }
    }
    let candidates = v
        .get("candidate")
        .and_then(Value::as_array)
        .ok_or(Error::InvalidData)?
        .iter()
        .map(parse_candidate)
        .collect::<Result<Vec<_>>>()?;
    Ok(ConnectionRequest {
        sid: v
            .get("sid")
            .and_then(Value::as_u64)
            .ok_or(Error::InvalidData)? as u32,
        peer_sid: v
            .get("peerSid")
            .and_then(Value::as_u64)
            .ok_or(Error::InvalidData)? as u32,
        skey,
        nat_type: v.get("natType").and_then(Value::as_u64).unwrap_or(0) as u8,
        candidates,
        default_route_mac,
        local_hashed_id,
    })
}

fn parse_session_message(notification: &Value) -> Result<SessionMessage> {
    let json = session_message_payload(notification)?;
    let action = match json.get("action").and_then(Value::as_str) {
        Some("OFFER") => SessionMessageAction::Offer,
        Some("ACCEPT") => SessionMessageAction::Accept,
        Some("TERMINATE") => SessionMessageAction::Terminate,
        Some("RESULT") => SessionMessageAction::Result,
        _ => SessionMessageAction::Unknown,
    };
    let req_id = json
        .get("reqId")
        .and_then(Value::as_i64)
        .ok_or(Error::InvalidData)? as u16;
    let error = json.get("error").and_then(Value::as_i64).unwrap_or(0) as u16;
    let conn_request = match json.get("connRequest").and_then(Value::as_object) {
        Some(obj) if !obj.is_empty() => Some(parse_connection_request(&json["connRequest"])?),
        _ => None,
    };
    Ok(SessionMessage {
        action,
        req_id,
        error,
        conn_request,
    })
}

fn connection_request_to_json(req: &ConnectionRequest, account_id: i64) -> String {
    let b64 = base64::engine::general_purpose::STANDARD;
    let skey = b64.encode(req.skey);
    let local_hashed = if req.local_hashed_id.iter().all(|&b| b == 0) {
        String::new()
    } else {
        b64.encode(req.local_hashed_id)
    };
    let candidates: Vec<String> = req
        .candidates
        .iter()
        .map(|c| {
            format!(
                "{{\"type\":\"{}\",\"addr\":\"{}\",\"mappedAddr\":\"{}\",\"port\":{},\"mappedPort\":{}}}",
                c.kind.as_str(),
                c.addr,
                c.mapped_addr,
                c.port,
                c.mapped_port
            )
        })
        .collect();
    let local_peer = format!("{{\"accountId\":\"{account_id}\",\"platform\":\"REMOTE_PLAY\"}}");
    format!(
        "{{\"sid\":{},\"peerSid\":{},\"skey\":\"{}\",\"natType\":{},\"candidate\":[{}],\"defaultRouteMacAddr\":\"\",\"localPeerAddr\":{},\"localHashedId\":\"{}\"}}",
        req.sid,
        req.peer_sid,
        skey,
        req.nat_type,
        candidates.join(","),
        local_peer,
        local_hashed
    )
}

/// One PSN remote play hole-punching session.
pub struct HolepunchSession {
    client: PsnClient,
    pub console_type: PsnConsoleType,
    pub session_id: String,
    pushctx_id: String,
    account_id: i64,
    online_id: Option<String>,
    console_uid: [u8; 32],
    state: u32,
    sid_local: u16,
    sid_console: u16,
    hashed_id_local: [u8; 20],
    hashed_id_console: [u8; 20],
    local_req_id: u32,
    data1: [u8; 16],
    data2: [u8; 16],
    custom_data1: [u8; 16],
    client_local_ip: String,
    ps_ip: String,
    ctrl_port: u16,
    ctrl_sock: Option<UdpSocket>,
    data_sock: Option<UdpSocket>,
    ipv4_sock: Option<UdpSocket>,
    local_candidates: Option<[HolepunchCandidate; 2]>,
    our_offer: Option<SessionMessage>,
    gateway: Option<UpnpGateway>,
    gateway_checked: bool,
    local_port_ctrl: u16,
    local_port_data: u16,
    stun_allocation_increment: i32,
    stun_random_allocation: bool,
    force_port_guessing: bool,
    port_guessing_count: usize,
    port_guessing_socks: usize,
    notifications: Arc<NotificationQueue>,
    ws_stop: Arc<AtomicBool>,
    ws_thread: Option<JoinHandle<()>>,
}

impl HolepunchSession {
    /// Create a session handle (no network activity yet).
    pub fn new(client: PsnClient, console_type: PsnConsoleType) -> Self {
        let mut data1 = [0u8; 16];
        let mut data2 = [0u8; 16];
        let mut hashed_id_local = [0u8; 20];
        let _ = kairo_crypto::random_bytes(&mut data1);
        let _ = kairo_crypto::random_bytes(&mut data2);
        let _ = kairo_crypto::random_bytes(&mut hashed_id_local);
        let mut sid = [0u8; 2];
        let _ = kairo_crypto::random_bytes(&mut sid);
        Self {
            client,
            console_type,
            session_id: String::new(),
            pushctx_id: uuid_v4(),
            account_id: 0,
            online_id: None,
            console_uid: [0u8; 32],
            state: 0,
            sid_local: u16::from_ne_bytes(sid),
            sid_console: 0,
            hashed_id_local,
            hashed_id_console: [0u8; 20],
            local_req_id: 1,
            data1,
            data2,
            custom_data1: [0u8; 16],
            client_local_ip: String::new(),
            ps_ip: String::new(),
            ctrl_port: 0,
            ctrl_sock: None,
            data_sock: None,
            ipv4_sock: None,
            local_candidates: None,
            our_offer: None,
            gateway: None,
            gateway_checked: false,
            local_port_ctrl: 0,
            local_port_data: 0,
            stun_allocation_increment: 0,
            stun_random_allocation: false,
            force_port_guessing: std::env::var("KAIRO_PSN_FORCE_PORT_GUESSING")
                .map(|v| v == "1")
                .unwrap_or(false),
            port_guessing_count: 75,
            port_guessing_socks: 250,
            notifications: NotificationQueue::new(),
            ws_stop: Arc::new(AtomicBool::new(false)),
            ws_thread: None,
        }
    }

    pub fn account_id(&self) -> i64 {
        self.account_id
    }

    pub fn console_uid_hex(&self) -> String {
        hex_encode(&self.console_uid)
    }

    pub fn platform(&self) -> &'static str {
        self.console_type.platform()
    }

    pub fn selected_ip(&self) -> &str {
        &self.ps_ip
    }

    pub fn ctrl_port(&self) -> u16 {
        self.ctrl_port
    }

    /// Registration data for the RUDP registration exchange.
    pub fn regist_info(&self) -> HolepunchRegistInfo {
        HolepunchRegistInfo {
            data1: self.data1,
            data2: self.data2,
            custom_data1: self.custom_data1,
            regist_local_ip: self.client_local_ip.clone(),
        }
    }

    /// Take the punched control socket.
    pub fn take_ctrl_socket(&mut self) -> Option<UdpSocket> {
        self.ctrl_sock.take()
    }

    /// Take the punched data socket.
    pub fn take_data_socket(&mut self) -> Option<UdpSocket> {
        self.data_sock.take()
    }

    fn send_session_message(&self, msg: &SessionMessage, short: bool) -> Result<()> {
        let conn_json = match (&msg.conn_request, short) {
            (Some(req), false) => connection_request_to_json(req, self.account_id),
            _ => "{}".to_string(),
        };
        let body = psn::session_message_body(
            self.account_id,
            &self.console_uid_hex(),
            self.platform(),
            msg.action.as_str(),
            msg.req_id as i32,
            msg.error as i32,
            &conn_json,
        );
        log::debug!(target: "kairo::psn", "POST session message body: {body}");
        self.client
            .post_json(&psn::session_message_url(&self.session_id), &body, None)?;
        Ok(())
    }

    fn wait_for_session_message(
        &self,
        action_mask: u32,
        timeout: Duration,
    ) -> Result<SessionMessage> {
        let deadline = Instant::now() + timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(Error::Timeout);
            }
            let notif = self.notifications.wait_for(
                NotificationType::SessionMessageCreated.bit(),
                deadline - now,
            )?;
            let msg = parse_session_message(&notif.json)?;
            if msg.action == SessionMessageAction::Terminate {
                return Err(Error::Canceled);
            }
            if msg.action.bit() & action_mask != 0 {
                return Ok(msg);
            }
            if msg.action == SessionMessageAction::Offer {
                // ACK retransmitted console OFFERs like chiaki does.
                let _ = self.send_session_message(&SessionMessage::short_result(msg.req_id), true);
            }
            log::debug!(target: "kairo::psn", "ignoring session message action {:?}", msg.action);
        }
    }

    /// Connect the push notification WebSocket and create a PSN remote play
    /// session, waiting for the session + client member notifications.
    pub fn create(&mut self) -> Result<()> {
        let mut client = self.client.clone();
        client.refresh_if_needed();
        self.client = client;
        let fqdn = self.client.get_websocket_fqdn()?;
        let (tx, rx) = bounded::<bool>(1);
        let queue = self.notifications.clone();
        let stop = self.ws_stop.clone();
        let token = self.client.creds.access_token.clone();
        self.ws_thread = Some(
            std::thread::Builder::new()
                .name("kairo-psn-ws".into())
                .spawn(move || websocket_thread(fqdn, token, queue, stop, tx))
                .map_err(|_| Error::Unknown)?,
        );
        match rx.recv_timeout(SESSION_CREATION_TIMEOUT) {
            Ok(true) => {
                self.state |= st::WS_OPEN;
            }
            Ok(false) => return Err(Error::Network),
            Err(_) => return Err(Error::Timeout),
        }

        let create_body = psn::session_create_body(&self.pushctx_id);
        let resp = self
            .client
            .post_json(psn::SESSION_CREATE_URL, &create_body, None)?;
        let v: Value = serde_json::from_str(&resp).map_err(|_| Error::InvalidResponse)?;
        let session_id = v
            .pointer("/remotePlaySessions/0/sessionId")
            .and_then(Value::as_str)
            .ok_or(Error::InvalidResponse)?;
        if session_id.len() != 36 {
            return Err(Error::InvalidResponse);
        }
        self.session_id = session_id.to_string();
        let acct = v
            .pointer("/remotePlaySessions/0/members/0/accountId")
            .ok_or(Error::InvalidResponse)?;
        self.account_id = acct
            .as_i64()
            .or_else(|| acct.as_str().and_then(|s| s.parse::<i64>().ok()))
            .ok_or(Error::InvalidResponse)?;
        log::info!(target: "kairo::psn", "holepunch session created: {} (account {})", self.session_id, self.account_id);

        let deadline = Instant::now() + SESSION_CREATION_TIMEOUT;
        while (self.state & (st::CREATED | st::CLIENT_JOINED)) != (st::CREATED | st::CLIENT_JOINED)
        {
            let now = Instant::now();
            if now >= deadline {
                return Err(Error::Timeout);
            }
            let mask =
                NotificationType::SessionCreated.bit() | NotificationType::MemberCreated.bit();
            let notif = self.notifications.wait_for(mask, deadline - now)?;
            match notif.kind {
                NotificationType::SessionCreated => {
                    self.state |= st::CREATED;
                    self.online_id = notif
                        .json
                        .pointer("/to/onlineId")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
                NotificationType::MemberCreated => self.state |= st::CLIENT_JOINED,
                _ => {}
            }
        }
        Ok(())
    }

    fn http_ps4_wakeup(&self) -> Result<()> {
        let profile = self.client.get_text(USER_PROFILE_URL)?;
        let v: Value = serde_json::from_str(&profile).map_err(|_| Error::InvalidResponse)?;
        let profile_url = v
            .get("url")
            .and_then(Value::as_str)
            .ok_or(Error::InvalidResponse)?;
        let online_id = self.online_id.as_deref().ok_or(Error::InvalidResponse)?;
        let url = format!(
            "{}/v1/users/{}/remoteConsole/wakeUp?platform=PS4",
            profile_url.trim_end_matches('/'),
            online_id
        );
        let body = psn::session_wakeup_body(&self.data1, &self.data2, &self.session_id);
        self.client
            .post_json(&url, &body, Some("RpNetHttpUtilImpl"))?;
        Ok(())
    }

    /// Start the session on the console and wait until it joins the session
    /// and publishes `customData1`.
    pub fn start(&mut self, device_uid: &[u8], console_type: PsnConsoleType) -> Result<()> {
        if self.state & st::CREATED == 0 {
            return Err(Error::InvalidData);
        }
        self.console_type = console_type;
        self.console_uid = [0u8; 32];
        let n = device_uid.len().min(32);
        self.console_uid[..n].copy_from_slice(&device_uid[..n]);

        if console_type == PsnConsoleType::Ps4 {
            self.http_ps4_wakeup()?;
        } else {
            let initial = psn::session_start_initial_params(
                self.account_id,
                &self.session_id,
                &self.data1,
                &self.data2,
            );
            let body =
                psn::session_start_body(&self.console_uid_hex(), &initial, console_type.platform());
            self.client
                .post_json(SESSION_COMMAND_URL, &body, Some("RpNetHttpUtilImpl"))?;
        }
        self.state |= st::DATA_SENT;

        let deadline = Instant::now() + SESSION_START_TIMEOUT;
        while (self.state & (st::CONSOLE_JOINED | st::CUSTOM_DATA1_RECEIVED))
            != (st::CONSOLE_JOINED | st::CUSTOM_DATA1_RECEIVED)
        {
            let now = Instant::now();
            if now >= deadline {
                return Err(Error::Timeout);
            }
            let mask =
                NotificationType::MemberCreated.bit() | NotificationType::CustomData1Updated.bit();
            let notif = self.notifications.wait_for(mask, deadline - now)?;
            match notif.kind {
                NotificationType::MemberCreated => {
                    let duid = notif
                        .json
                        .pointer("/body/data/members/0/deviceUniqueId")
                        .and_then(Value::as_str)
                        .ok_or(Error::InvalidData)?;
                    let bytes: [u8; 32] = hex_decode_padded(duid)?;
                    if console_type == PsnConsoleType::Ps4 {
                        self.console_uid = bytes;
                    } else if bytes != self.console_uid {
                        return Err(Error::Protocol(
                            "PSN session does not contain the requested console".into(),
                        ));
                    }
                    self.state |= st::CONSOLE_JOINED;
                }
                NotificationType::CustomData1Updated => {
                    let custom = notif
                        .json
                        .pointer("/body/data/customData1")
                        .and_then(Value::as_str)
                        .ok_or(Error::InvalidData)?;
                    self.custom_data1 = decode_custom_data1(custom)?;
                    self.state |= st::CUSTOM_DATA1_RECEIVED;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Bind a UDP socket, discover its public address via UPnP or STUN, build
    /// the candidate list and store our OFFER message for the given port.
    pub fn create_offer(&mut self, port_type: HolepunchPortType) -> Result<()> {
        self.our_offer = None;
        self.local_candidates = None;
        let sock = match take_inherited_udp_socket() {
            Some(s) => s,
            None => {
                // The console's Remote Play data UDP socket can stay bound to
                // the client's previous local data port across sessions. Reuse
                // the last successful data port when possible so Kairo works
                // without needing the official client to "prime" the mapping.
                let saved = if port_type == HolepunchPortType::Data {
                    load_saved_data_port()
                } else {
                    None
                };
                match saved.and_then(|port| UdpSocket::bind(("0.0.0.0", port)).ok()) {
                    Some(s) => s,
                    None => UdpSocket::bind("0.0.0.0:0")?,
                }
            }
        };
        let local_port = sock.local_addr()?.port();
        let local_ip = local_ip_for_route().unwrap_or_else(|| "127.0.0.1".into());
        match port_type {
            HolepunchPortType::Ctrl => {
                if self.local_port_ctrl == 0 {
                    self.local_port_ctrl = local_port;
                }
            }
            HolepunchPortType::Data => {
                if self.local_port_data == 0 {
                    self.local_port_data = local_port;
                }
            }
        }
        if !self.gateway_checked {
            self.gateway_checked = true;
            self.gateway = upnp::discover(Duration::from_secs(2));
            if self.gateway.is_none() {
                log::info!(target: "kairo::psn", "no UPnP gateway found; using STUN for PSN port discovery");
            }
        }

        let local_candidate = HolepunchCandidate {
            kind: CandidateType::Local,
            addr: local_ip.clone(),
            mapped_addr: "0.0.0.0".into(),
            port: local_port,
            mapped_port: 0,
        };

        let mut candidates: Vec<HolepunchCandidate> = Vec::new();
        let mut have_addr = false;

        // 1. Prefer UPnP port mapping when a gateway is available.
        if let Some(gw) = self.gateway.clone() {
            if gw.add_udp_mapping(local_port, "RemotePlay").is_ok() {
                if let Ok(ext_ip) = gw.external_ip() {
                    log::info!(target: "kairo::psn", "UPnP mapped UDP port {local_port} -> {ext_ip}:{local_port}");
                    let static_c = HolepunchCandidate {
                        kind: CandidateType::Static,
                        addr: ext_ip.to_string(),
                        mapped_addr: "0.0.0.0".into(),
                        port: local_port,
                        mapped_port: 0,
                    };
                    candidates = vec![static_c, local_candidate.clone()];
                    have_addr = true;
                }
            }
            if !have_addr {
                log::warn!(target: "kairo::psn", "UPnP port mapping failed; falling back to STUN");
            }
        }

        // 2. Otherwise discover the public address with STUN and probe how the
        //    NAT allocates external ports (sequential vs random).
        if !have_addr {
            let Some(alloc) = stun_allocation_probe(&sock) else {
                log::warn!(target: "kairo::psn", "STUN failed; PSN hole punching needs a public address");
                return Err(Error::Network);
            };
            self.stun_allocation_increment = alloc.increment;
            self.stun_random_allocation = alloc.random;
            let ext_ip = alloc.addr.to_string();
            let stun_port = alloc.port;
            log::info!(
                target: "kairo::psn",
                "STUN mapped address {ext_ip}:{stun_port} (local port {local_port}, increment {}, random {})",
                alloc.increment,
                alloc.random
            );
            if local_port == stun_port {
                let static_c = HolepunchCandidate {
                    kind: CandidateType::Static,
                    addr: ext_ip,
                    mapped_addr: "0.0.0.0".into(),
                    port: local_port,
                    mapped_port: 0,
                };
                candidates = vec![static_c, local_candidate.clone()];
            } else if alloc.random || (self.force_port_guessing && alloc.increment == 0) {
                if self.force_port_guessing && alloc.increment == 0 {
                    self.stun_allocation_increment = 1;
                }
                self.stun_random_allocation = true;
                let guess_count = self.port_guessing_count;
                let base_port = stun_port as i32;
                for i in 0..guess_count {
                    let delta = if i == 0 {
                        0
                    } else if i % 2 == 1 {
                        i.div_ceil(2) as i32
                    } else {
                        -((i / 2) as i32)
                    };
                    let mut port = base_port + delta;
                    if port > u16::MAX as i32 {
                        port = 49152 + (port - u16::MAX as i32 - 1);
                    } else if port < 1024 {
                        port = u16::MAX as i32 - (1024 - port);
                    }
                    candidates.push(HolepunchCandidate {
                        kind: CandidateType::Stun,
                        addr: ext_ip.clone(),
                        mapped_addr: "0.0.0.0".into(),
                        port: port as u16,
                        mapped_port: 0,
                    });
                }
                candidates.push(HolepunchCandidate {
                    kind: CandidateType::Static,
                    addr: ext_ip.clone(),
                    mapped_addr: "0.0.0.0".into(),
                    port: local_port,
                    mapped_port: 0,
                });
                candidates.push(local_candidate.clone());
                log::info!(target: "kairo::psn", "NAT uses random port allocation; advertising {guess_count} guessed ports");
            } else if alloc.increment != 0 {
                let mut port_check = stun_port as i32;
                for _ in 0..8 {
                    let tmp = port_check;
                    candidates.push(HolepunchCandidate {
                        kind: CandidateType::Stun,
                        addr: ext_ip.clone(),
                        mapped_addr: "0.0.0.0".into(),
                        port: port_check as u16,
                        mapped_port: 0,
                    });
                    port_check += alloc.increment;
                    if port_check < 1024 && tmp > 1024 {
                        port_check = u16::MAX as i32 - (1024 - port_check);
                    } else if port_check < 1 {
                        port_check += u16::MAX as i32;
                    } else if port_check > u16::MAX as i32 {
                        port_check = port_check - u16::MAX as i32 + 1024;
                    }
                }
                candidates.push(HolepunchCandidate {
                    kind: CandidateType::Static,
                    addr: ext_ip.clone(),
                    mapped_addr: "0.0.0.0".into(),
                    port: local_port,
                    mapped_port: 0,
                });
                candidates.push(local_candidate.clone());
                log::info!(target: "kairo::psn", "NAT allocates ports sequentially (+{}); advertising 8 predicted ports", alloc.increment);
            } else {
                let stun_c = HolepunchCandidate {
                    kind: CandidateType::Stun,
                    addr: ext_ip.clone(),
                    mapped_addr: "0.0.0.0".into(),
                    port: stun_port,
                    mapped_port: 0,
                };
                let static_c = HolepunchCandidate {
                    kind: CandidateType::Static,
                    addr: ext_ip,
                    mapped_addr: "0.0.0.0".into(),
                    port: local_port,
                    mapped_port: 0,
                };
                candidates = vec![stun_c, static_c, local_candidate.clone()];
            }
        }

        let local_candidates = [local_candidate, candidates[0].clone()];
        self.client_local_ip = local_ip;
        self.ipv4_sock = Some(sock);
        let req_id = self.local_req_id as u16;
        self.local_req_id += 1;
        self.our_offer = Some(SessionMessage {
            action: SessionMessageAction::Offer,
            req_id,
            error: 0,
            conn_request: Some(ConnectionRequest {
                sid: self.sid_local as u32,
                peer_sid: self.sid_console as u32,
                skey: [0u8; 16],
                nat_type: 2,
                candidates,
                default_route_mac: [0u8; 6],
                local_hashed_id: self.hashed_id_local,
            }),
        });
        self.local_candidates = Some(local_candidates);
        Ok(())
    }

    /// Exchange OFFER/ACCEPT messages and punch the UDP hole for `port_type`.
    pub fn punch_hole(&mut self, port_type: HolepunchPortType) -> Result<()> {
        match port_type {
            HolepunchPortType::Ctrl if self.state & st::CUSTOM_DATA1_RECEIVED == 0 => {
                return Err(Error::InvalidData);
            }
            HolepunchPortType::Data if self.state & st::CTRL_ESTABLISHED == 0 => {
                return Err(Error::InvalidData);
            }
            _ => {}
        }

        // 1. Console OFFER.
        let console_offer = self
            .wait_for_session_message(SessionMessageAction::Offer.bit(), SESSION_START_TIMEOUT)?;
        let console_req = console_offer
            .conn_request
            .clone()
            .ok_or(Error::InvalidData)?;
        log::debug!(
            target: "kairo::psn",
            "console OFFER reqId={} sid={} peerSid={} nat={} hashed={} candidates={:?}",
            console_offer.req_id,
            console_req.sid,
            console_req.peer_sid,
            console_req.nat_type,
            hex_encode(&console_req.local_hashed_id),
            console_req.candidates
        );
        self.hashed_id_console = console_req.local_hashed_id;
        self.sid_console = console_req.sid as u16;
        if port_type == HolepunchPortType::Ctrl {
            self.state |= st::CTRL_OFFER_RECEIVED;
        } else {
            self.state |= st::DATA_OFFER_RECEIVED;
        }
        self.send_session_message(&SessionMessage::short_result(console_offer.req_id), true)?;

        // 2. Send our OFFER and wait for its RESULT ack.
        let offer_req_id = self.local_req_id;
        self.local_req_id += 1;
        let mut offer = self.our_offer.clone().ok_or(Error::InvalidData)?;
        offer.req_id = offer_req_id as u16;
        log::debug!(target: "kairo::psn", "sending our OFFER reqId={} {:?}", offer.req_id, offer.conn_request);
        self.send_session_message(&offer, false)?;
        // Prime our NAT/firewall state towards the console candidates right away
        // so the console's incoming pairing requests are not dropped before we
        // receive the RESULT for our OFFER.
        if let Some(sock) = self.ipv4_sock.as_ref() {
            let mut rid = [0u8; 5];
            let _ = kairo_crypto::random_bytes(&mut rid);
            let req = build_pair_packet(
                MSG_TYPE_REQ,
                &self.hashed_id_local,
                &self.hashed_id_console,
                self.sid_local,
                self.sid_console,
                &rid,
            );
            for c in &console_req.candidates {
                if let Ok(addr) = resolve_ipv4(&c.addr, c.port) {
                    let r = sock.send_to(&req, addr);
                    log::debug!(target: "kairo::psn", "pre-sent pair request to {addr}: {r:?}");
                }
            }
        }
        loop {
            let msg = self.wait_for_session_message(
                SessionMessageAction::Result.bit() | SessionMessageAction::Offer.bit(),
                SESSION_START_TIMEOUT,
            )?;
            if msg.action == SessionMessageAction::Offer {
                // ACK retransmitted console OFFERs like chiaki does.
                self.send_session_message(&SessionMessage::short_result(msg.req_id), true)?;
                continue;
            }
            if msg.req_id as u32 == offer_req_id {
                break;
            }
            log::debug!(target: "kairo::psn", "RESULT for unexpected reqId {}", msg.req_id);
        }

        // 3. Probe candidates.
        let sock = self.ipv4_sock.take().ok_or(Error::InvalidData)?;
        let local_candidates = self.local_candidates.clone().ok_or(Error::InvalidData)?;
        let timeout_secs = if port_type == HolepunchPortType::Ctrl {
            std::env::var("KAIRO_PSN_PUNCH_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(15)
        } else {
            std::env::var("KAIRO_PSN_DATA_PUNCH_TIMEOUT_SECS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(60)
        };
        let (sock, selected) = check_candidates(
            sock,
            &local_candidates,
            &console_req.candidates,
            &self.hashed_id_local,
            &self.hashed_id_console,
            self.sid_local,
            self.sid_console,
            self.stun_random_allocation,
            self.port_guessing_socks,
            timeout_secs,
        )?;

        // 4. Send ACCEPT and wait for the console's ACCEPT.
        let accept_req_id = self.local_req_id;
        self.local_req_id += 1;
        let accept = SessionMessage {
            action: SessionMessageAction::Accept,
            req_id: accept_req_id as u16,
            error: 0,
            conn_request: Some(ConnectionRequest {
                sid: self.sid_local as u32,
                peer_sid: self.sid_console as u32,
                skey: [0u8; 16],
                nat_type: 0,
                candidates: vec![selected.clone()],
                default_route_mac: [0u8; 6],
                local_hashed_id: [0u8; 20],
            }),
        };
        self.send_session_message(&accept, false)?;
        let console_accept = self
            .wait_for_session_message(SessionMessageAction::Accept.bit(), SESSION_START_TIMEOUT)?;
        self.send_session_message(&SessionMessage::short_result(console_accept.req_id), true)?;

        // Extra pairing exchange after the console accepted (keeps the NAT
        // mapping alive while the console prepares its side).
        let _ = receive_request_send_response_ps(
            &sock,
            &selected,
            &self.hashed_id_local,
            &self.hashed_id_console,
            self.sid_local,
            self.sid_console,
            WAIT_RESPONSE_TIMEOUT,
        );

        self.ps_ip = selected.addr.clone();
        if port_type == HolepunchPortType::Ctrl {
            self.ctrl_port = selected.port;
            self.ctrl_sock = Some(sock);
            self.state |= st::CTRL_ESTABLISHED;
            log::info!(target: "kairo::psn", "control hole punched: {}:{}", selected.addr, selected.port);
        } else {
            self.data_sock = Some(sock);
            self.state |= st::DATA_ESTABLISHED;
            log::info!(target: "kairo::psn", "data hole punched: {}:{}", selected.addr, selected.port);
            save_data_port(self.local_port_data);
        }
        self.our_offer = None;
        self.local_candidates = None;
        Ok(())
    }

    /// Stop the WebSocket, delete the PSN session and close sockets.
    pub fn fini(&mut self) {
        if let Some(gw) = &self.gateway {
            if self.local_port_ctrl != 0 {
                let _ = gw.delete_udp_mapping(self.local_port_ctrl);
            }
            if self.local_port_data != 0 {
                let _ = gw.delete_udp_mapping(self.local_port_data);
            }
        }
        if !self.session_id.is_empty() {
            let _ = self
                .client
                .delete(&psn::delete_session_member_url(&self.session_id));
            self.session_id.clear();
        }
        self.ws_stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.ws_thread.take() {
            let _ = t.join();
        }
        self.ctrl_sock = None;
        self.data_sock = None;
        self.ipv4_sock = None;
    }
}

impl Drop for HolepunchSession {
    fn drop(&mut self) {
        self.fini();
    }
}

#[cfg(unix)]
fn take_inherited_udp_socket() -> Option<UdpSocket> {
    use std::os::fd::FromRawFd;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let list = std::env::var("KAIRO_UDP_FDS").ok()?;
    let idx = NEXT.fetch_add(1, Ordering::SeqCst);
    let fd: i32 = list.split(',').nth(idx)?.trim().parse().ok()?;
    // SAFETY: the fd is owned by this process (passed in by the launcher) and
    // represents a bound UDP socket.
    let sock = unsafe { UdpSocket::from_raw_fd(fd) };
    let _ = sock.set_nonblocking(false);
    Some(sock)
}

#[cfg(not(unix))]
fn take_inherited_udp_socket() -> Option<UdpSocket> {
    None
}

fn data_port_file() -> Option<std::path::PathBuf> {
    if let Ok(path) = std::env::var("KAIRO_DATA_PORT_FILE") {
        return Some(std::path::PathBuf::from(path));
    }
    let home = std::env::var_os("HOME")?;
    Some(std::path::PathBuf::from(home).join(".config/kairo/psn_data_port"))
}

fn load_saved_data_port() -> Option<u16> {
    let path = data_port_file()?;
    let text = std::fs::read_to_string(path).ok()?;
    let port = text.trim().parse::<u16>().ok()?;
    if port >= 1024 { Some(port) } else { None }
}

fn save_data_port(port: u16) {
    if port == 0 {
        return;
    }
    let Some(path) = data_port_file() else { return };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(path, format!("{port}\n"));
}

fn local_ip_for_route() -> Option<String> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    if ip.is_unspecified() {
        None
    } else {
        Some(ip.to_string())
    }
}

struct StunAllocation {
    addr: IpAddr,
    port: u16,
    increment: i32,
    random: bool,
}

/// Query up to four STUN servers from `sock` and infer how the NAT allocates
/// external ports (sequential increment vs random).
fn stun_allocation_probe(sock: &UdpSocket) -> Option<StunAllocation> {
    let mut results: Vec<SocketAddr> = Vec::new();
    for (host, port) in STUN_SERVERS {
        if results.len() >= 4 {
            break;
        }
        let Ok(addrs) = (*host, *port).to_socket_addrs() else {
            continue;
        };
        for server in addrs.filter(|a| a.is_ipv4()) {
            if let Ok(addr) = psn::stun_binding(sock, server, Duration::from_secs(2)) {
                results.push(addr);
                break;
            }
        }
    }
    if results.is_empty() {
        return None;
    }
    let last = *results.last().unwrap();
    let mut increment = 0i32;
    let mut random = false;
    let same: Vec<i32> = results
        .iter()
        .filter(|a| a.ip() == last.ip())
        .map(|a| a.port() as i32)
        .collect();
    if same.len() >= 2 {
        let incs: Vec<i32> = same.windows(2).map(|w| w[1] - w[0]).collect();
        let first = incs[0];
        if incs.iter().all(|&i| i == first) {
            increment = first;
        } else {
            random = true;
            increment = incs.iter().copied().find(|&i| i != 0).unwrap_or(0);
        }
    }
    Some(StunAllocation {
        addr: last.ip(),
        port: last.port(),
        increment,
        random,
    })
}

fn resolve_ipv4(addr: &str, port: u16) -> Result<SocketAddr> {
    let mut addrs = (addr, port).to_socket_addrs().map_err(|_| Error::Network)?;
    let first = addrs.next().ok_or(Error::Network)?;
    Ok(first)
}

fn build_pair_packet(
    msg_type: u32,
    hashed_local: &[u8; 20],
    hashed_console: &[u8; 20],
    sid_local: u16,
    sid_console: u16,
    request_id: &[u8],
) -> [u8; 88] {
    let mut buf = [0u8; 88];
    buf[0..4].copy_from_slice(&msg_type.to_be_bytes());
    buf[0x04..0x18].copy_from_slice(hashed_local);
    buf[0x24..0x38].copy_from_slice(hashed_console);
    buf[0x44..0x46].copy_from_slice(&sid_local.to_be_bytes());
    buf[0x46..0x48].copy_from_slice(&sid_console.to_be_bytes());
    let n = request_id.len().min(5);
    buf[0x4b..0x4b + n].copy_from_slice(&request_id[..n]);
    buf
}

fn xor_response(buf: &mut [u8; 88], addr: IpAddr, port: u16) {
    let sid_local = u16::from_be_bytes([buf[0x44], buf[0x45]]);
    let sid_console = u16::from_be_bytes([buf[0x46], buf[0x47]]);
    buf[0x50..0x52].copy_from_slice(&sid_local.to_be_bytes());
    buf[0x52..0x54].copy_from_slice(&sid_console.to_be_bytes());
    buf[0x54..0x56].copy_from_slice(&sid_local.to_be_bytes());
    let octets: [u8; 4] = match addr {
        IpAddr::V4(v4) => v4.octets(),
        IpAddr::V6(v6) => {
            let o = v6.octets();
            [o[0], o[1], o[2], o[3]]
        }
    };
    for i in 0..4 {
        buf[0x50 + i] ^= octets[i];
    }
    let port_be = port.to_be_bytes();
    buf[0x54] ^= port_be[0];
    buf[0x55] ^= port_be[1];
}

fn build_response(
    req: &[u8; 88],
    hashed_local: &[u8; 20],
    hashed_console: &[u8; 20],
    sid_local: u16,
    sid_console: u16,
    addr: IpAddr,
    port: u16,
) -> [u8; 88] {
    let mut buf = build_pair_packet(
        MSG_TYPE_RESP,
        hashed_local,
        hashed_console,
        sid_local,
        sid_console,
        &req[0x4b..0x50],
    );
    xor_response(&mut buf, addr, port);
    buf
}

fn receive_request_send_response_ps(
    sock: &UdpSocket,
    candidate: &HolepunchCandidate,
    hashed_local: &[u8; 20],
    hashed_console: &[u8; 20],
    sid_local: u16,
    sid_console: u16,
    timeout: Duration,
) -> Result<()> {
    let _ = sock.set_read_timeout(Some(timeout.max(Duration::from_millis(10))));
    let peer_addr = resolve_ipv4(&candidate.addr, candidate.port).ok();
    let mut received = false;
    loop {
        let mut buf = [0u8; 88];
        match sock.recv(&mut buf) {
            Ok(88) => {
                let msg_type = u32::from_be_bytes(buf[0..4].try_into().unwrap());
                if msg_type == MSG_TYPE_RESP {
                    continue;
                }
                if msg_type != MSG_TYPE_REQ {
                    return Err(Error::Unknown);
                }
                received = true;
                let (addr, port) = match peer_addr {
                    Some(a) => (a.ip(), a.port()),
                    None => return Err(Error::InvalidData),
                };
                let resp = build_response(
                    &buf,
                    hashed_local,
                    hashed_console,
                    sid_local,
                    sid_console,
                    addr,
                    port,
                );
                sock.send(&resp)?;
            }
            Ok(_) => return Err(Error::Network),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                return if received {
                    Ok(())
                } else {
                    Err(Error::Timeout)
                };
            }
            Err(_) => return Err(Error::Network),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn check_candidates(
    sock: UdpSocket,
    local_candidates: &[HolepunchCandidate; 2],
    console_candidates: &[HolepunchCandidate],
    hashed_local: &[u8; 20],
    hashed_console: &[u8; 20],
    sid_local: u16,
    sid_console: u16,
    random_allocation: bool,
    port_guessing_socks: usize,
    timeout_secs: u64,
) -> Result<(UdpSocket, HolepunchCandidate)> {
    if console_candidates.is_empty() {
        return Err(Error::InvalidData);
    }
    let mut request_id = [0u8; 5];
    kairo_crypto::random_bytes(&mut request_id)?;
    let req = build_pair_packet(
        MSG_TYPE_REQ,
        hashed_local,
        hashed_console,
        sid_local,
        sid_console,
        &request_id,
    );

    let mut candidates: Vec<HolepunchCandidate> = console_candidates.to_vec();
    let mut addrs: Vec<SocketAddr> = Vec::new();
    for c in &candidates {
        addrs.push(resolve_ipv4(&c.addr, c.port)?);
    }

    // Extra sockets used to punch holes with low TTL when the NAT allocates
    // external ports randomly (chiaki's random allocation / port guessing).
    let mut sockets: Vec<UdpSocket> = vec![sock];
    if random_allocation {
        for _ in 0..port_guessing_socks {
            match UdpSocket::bind("0.0.0.0:0") {
                Ok(s) => {
                    let _ = s.set_ttl(2);
                    let _ = s.set_nonblocking(true);
                    sockets.push(s);
                }
                Err(_) => break,
            }
        }
        log::info!(target: "kairo::psn", "opened {} NAT probing sockets for port guessing", sockets.len() - 1);
    }
    let _ = sockets[0].set_nonblocking(true);

    log::debug!(target: "kairo::psn", "punching socket local_addr={:?}", sockets[0].local_addr());
    log::debug!(
        target: "kairo::psn",
        "punching candidates: local={:02x?} console={:02x?} sid_local={} sid_console={} addrs={:?} req={:02x?}",
        hashed_local,
        hashed_console,
        sid_local,
        sid_console,
        addrs,
        &req[..8]
    );
    for (si, s) in sockets.iter().enumerate() {
        if si == 0 {
            for addr in &addrs {
                let r = s.send_to(&req, addr);
                log::debug!(target: "kairo::psn", "sent pair request to {addr}: {r:?}");
            }
        } else {
            for (ci, c) in candidates.iter().enumerate() {
                if matches!(c.kind, CandidateType::Stun | CandidateType::Static)
                    && let Some(addr) = addrs.get(ci)
                {
                    let _ = s.send_to(&req, addr);
                }
            }
        }
    }

    let mut responded = false;
    let mut retries = 0usize;
    let mut last_send = Instant::now();
    let started = Instant::now();
    let mut selected: Option<(usize, usize, SocketAddr)> = None;
    'outer: while selected.is_none() {
        if started.elapsed() > Duration::from_secs(timeout_secs) {
            return Err(Error::Timeout);
        }
        for (si, sock) in sockets.iter().enumerate() {
            let mut buf = [0u8; 128];
            loop {
                match sock.recv_from(&mut buf) {
                    Ok((n, from)) => {
                        log::debug!(target: "kairo::psn", "recv {n} bytes from {from} on socket {si}");
                        if n != 88 {
                            continue;
                        }
                        let msg_type = u32::from_be_bytes(buf[0..4].try_into().unwrap());
                        let idx = match addrs.iter().position(|a| *a == from) {
                            Some(i) => i,
                            None => {
                                if candidates.len()
                                    >= console_candidates.len() + EXTRA_CANDIDATE_ADDRESSES
                                {
                                    continue;
                                }
                                candidates.push(HolepunchCandidate {
                                    kind: CandidateType::Derived,
                                    addr: from.ip().to_string(),
                                    mapped_addr: "0.0.0.0".into(),
                                    port: from.port(),
                                    mapped_port: 0,
                                });
                                addrs.push(from);
                                candidates.len() - 1
                            }
                        };
                        if msg_type == MSG_TYPE_REQ {
                            responded = true;
                            let cand_ip = candidates[idx]
                                .addr
                                .parse::<IpAddr>()
                                .unwrap_or_else(|_| from.ip());
                            let cand_port = candidates[idx].port;
                            let resp = build_response(
                                &buf[..88].try_into().unwrap(),
                                hashed_local,
                                hashed_console,
                                sid_local,
                                sid_console,
                                cand_ip,
                                cand_port,
                            );
                            let _ = sock.send_to(&resp, from);
                            if candidates[idx].kind == CandidateType::Derived {
                                let _ = sock.send_to(&req, from);
                            }
                            continue;
                        }
                        if msg_type != MSG_TYPE_RESP {
                            continue;
                        }
                        if buf[0x4b..0x50] != request_id {
                            continue;
                        }
                        if si != 0 {
                            let _ = sock.set_ttl(64);
                        }
                        selected = Some((si, idx, from));
                        break 'outer;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }
        // Probe frequently so we catch the console's pairing window as soon
        // as its UDP socket is ready, and keep probing while it wakes up.
        if last_send.elapsed() >= Duration::from_millis(100) {
            retries += 1;
            log::debug!(target: "kairo::psn", "re-sending hole punch requests (try {retries})");
            for addr in &addrs {
                let _ = sockets[0].send_to(&req, addr);
            }
            last_send = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    let (si, idx, addr) = selected.unwrap();
    let selected_sock = sockets.swap_remove(si);
    let _ = selected_sock.set_nonblocking(false);
    let _ = selected_sock.set_ttl(64);
    drop(sockets);
    selected_sock.connect(addr)?;
    let mut selected_candidate = candidates[idx].clone();
    match receive_request_send_response_ps(
        &selected_sock,
        &selected_candidate,
        hashed_local,
        hashed_console,
        sid_local,
        sid_console,
        WAIT_RESPONSE_TIMEOUT,
    ) {
        Ok(()) => {}
        Err(Error::Timeout) => {
            if !responded {
                return Err(Error::Timeout);
            }
        }
        Err(e) => return Err(e),
    }
    let local = selected_candidate.kind == CandidateType::Local
        || (selected_candidate.kind == CandidateType::Derived
            && is_private_ip(&selected_candidate.addr));
    let mapped = if local {
        &local_candidates[0]
    } else {
        &local_candidates[1]
    };
    selected_candidate.mapped_addr = mapped.addr.clone();
    selected_candidate.mapped_port = mapped.port;
    Ok((selected_sock, selected_candidate))
}

fn is_private_ip(addr: &str) -> bool {
    let Ok(ip) = addr.parse::<IpAddr>() else {
        return false;
    };
    match ip {
        IpAddr::V4(v4) => v4.is_private(),
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            (first & 0xfe00) == 0xfc00
        }
    }
}

// Silence unused import warnings for helpers used by tests / future code.
#[allow(dead_code)]
fn _json_helper() -> Value {
    json!({})
}

// ---------------------------------------------------------------------------
// RUDP transport helpers for PSN registration, session-init and CTRL
// ---------------------------------------------------------------------------

use kairo_core::Target;
use kairo_protocol::http;
use kairo_protocol::regist::{self, RegisteredHost};
use kairo_protocol::rudp::{self as rudp_proto, Rudp, packet_type};
use kairo_protocol::session as session_proto;

/// Send an HTTP request over RUDP and receive the HTTP response header (plus
/// any content bytes that arrived in the same frame).
pub fn rudp_http_exchange(
    rudp: &Rudp,
    request: &[u8],
    remote_counter: u16,
) -> Result<(Vec<u8>, Vec<u8>, u16)> {
    let msg = rudp.send_recv(
        request,
        remote_counter,
        packet_type::SESSION_MESSAGE,
        packet_type::CTRL_MESSAGE,
        2,
        3,
    )?;
    log::debug!(
        target: "kairo::psn",
        "RUDP response: data_len={} remote_counter={} first={:?}",
        msg.data.len(),
        msg.remote_counter,
        String::from_utf8_lossy(&msg.data[..msg.data.len().min(400)])
    );
    if msg.data.len() < 2 {
        return Err(Error::Disconnected);
    }
    let buf = &msg.data[2..];
    let header_end = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
        .ok_or(Error::InvalidResponse)?;
    Ok((
        buf[..header_end].to_vec(),
        buf[header_end..].to_vec(),
        msg.remote_counter,
    ))
}

/// Send the ACK/FINISH pair that closes a PSN HTTP-over-RUDP exchange.
pub fn rudp_http_finish(rudp: &Rudp, remote_counter: u16) {
    match rudp.send_recv(
        &[],
        remote_counter,
        packet_type::ACK,
        packet_type::FINISH,
        0,
        3,
    ) {
        Ok(_) => {}
        Err(e) => log::warn!(target: "kairo::psn", "RUDP ACK/FINISH failed: {e}"),
    }
}

fn rudp_init_cookie(rudp: &Rudp) -> Result<u16> {
    let msg = rudp.send_recv(
        &[],
        0,
        packet_type::INIT_REQUEST,
        packet_type::INIT_RESPONSE,
        8,
        3,
    )?;
    if msg.data.len() < 8 {
        return Err(Error::InvalidResponse);
    }
    let init_response = msg.data[8..].to_vec();
    let msg = rudp.send_recv(
        &init_response,
        0,
        packet_type::COOKIE_REQUEST,
        packet_type::COOKIE_RESPONSE,
        2,
        3,
    )?;
    Ok(msg.remote_counter)
}

/// Register with the console over a PSN RUDP control socket.
pub fn psn_register(
    rudp: &Rudp,
    target: Target,
    account_id: &[u8; 8],
    info: &HolepunchRegistInfo,
) -> Result<RegisteredHost> {
    let mut ambassador = [0u8; 16];
    kairo_crypto::random_bytes(&mut ambassador)?;
    let (payload, crypt) = regist::build_psn_request_payload(
        target,
        &ambassador,
        &info.custom_data1,
        &info.data1,
        &info.data2,
        account_id,
    )?;
    let header = regist::build_request_header(target, &info.regist_local_ip, payload.len())?;

    let remote_counter = rudp_init_cookie(rudp)?;
    let mut request = header.into_bytes();
    request.extend_from_slice(&payload);
    let (header_bytes, content, remote_counter) =
        rudp_http_exchange(rudp, &request, remote_counter)?;
    rudp_http_finish(rudp, remote_counter);

    let (resp, _) = http::parse_response(&header_bytes)?;
    log::debug!(
        target: "kairo::psn",
        "PSN registration response: code={} headers={:?} content_len={}",
        resp.code,
        resp.headers,
        content.len()
    );
    if resp.code != 200 {
        if let Some(reason) = resp.header("RP-Application-Reason") {
            log::warn!(target: "kairo::psn", "console rejected PSN registration: {reason}");
        }
        return Err(Error::HttpNonOk(resp.code));
    }
    let content_len: usize = resp
        .header("Content-Length")
        .and_then(|v| v.trim().parse().ok())
        .ok_or(Error::InvalidResponse)?;
    if content_len == 0 || content_len > 64 * 1024 || content.len() < content_len {
        log::debug!(
            target: "kairo::psn",
            "PSN registration bad content length: content_len={} content.len()={}",
            content_len,
            content.len()
        );
        return Err(Error::InvalidResponse);
    }
    let mut decrypted = content[..content_len].to_vec();
    crypt.decrypt_in_place(0, &mut decrypted);
    log::debug!(
        target: "kairo::psn",
        "PSN registration decrypted headers: {:?}",
        String::from_utf8_lossy(&decrypted)
    );
    let headers = http::parse_header_block(&decrypted)?;
    let registered = regist::parse_response_headers(target, &headers)?;
    log::info!(
        target: "kairo::psn",
        "PSN registration succeeded (nickname: {:?})",
        registered.server_nickname
    );
    Ok(registered)
}

/// Perform one PSN session-init request over RUDP.
pub fn psn_session_request_once(
    rudp: &Rudp,
    target: Target,
    hostname: &str,
    port: u16,
    regist_key: &[u8],
) -> Result<session_proto::SessionResponse> {
    let request = session_proto::build_request(target, hostname, port, regist_key)?;
    let remote_counter = rudp_init_cookie(rudp)?;
    let (header_bytes, _content, remote_counter) =
        rudp_http_exchange(rudp, request.as_bytes(), remote_counter)?;
    rudp_http_finish(rudp, remote_counter);
    let (resp, _) = http::parse_response(&header_bytes)?;
    session_proto::parse_response(&resp)
}

/// Perform the RUDP handshake and HTTP CTRL handshake, returning the parsed
/// HTTP response header bytes. The caller keeps using `rudp` for CTRL frames.
pub fn rudp_ctrl_connect(rudp: &Rudp, request: &[u8]) -> Result<(Vec<u8>, Vec<u8>, u16)> {
    let remote_counter = rudp_init_cookie(rudp)?;
    let (header_bytes, content, remote_counter) =
        rudp_http_exchange(rudp, request, remote_counter)?;
    rudp.send_ack_message(remote_counter)?;
    Ok((header_bytes, content, remote_counter))
}

/// Send one CTRL message (8-byte CTRL header + encrypted payload) over RUDP.
pub fn rudp_send_ctrl(rudp: &Rudp, ctrl_message: &[u8]) -> Result<()> {
    rudp.send_ctrl_message(ctrl_message)
}

/// Extract the CTRL byte stream from an incoming RUDP message chain.
///
/// Mirrors chiaki's `ctrl_thread_func` RUDP receive path: handles ACK packets,
/// CTRL frames (subtype 0x02/0x12/0x26/0x36) and returns the CTRL message
/// bytes to append to the receive buffer. Returns `Err(Error::Disconnected)`
/// on a RUDP FINISH frame.
pub fn rudp_ctrl_extract(
    rudp: &Rudp,
    msg: &rudp_proto::RudpMessage,
    out: &mut Vec<u8>,
) -> Result<()> {
    let outer_remote_counter = msg.remote_counter;
    let mut frame = Some(msg);
    while let Some(f) = frame {
        let subtype = f.subtype;
        let data = &f.data;
        log::debug!(
            target: "kairo::psn",
            "RUDP CTRL frame subtype={subtype:#x} kind={:#06x} data_len={} remote_counter={} data={:02x?}",
            f.kind,
            data.len(),
            f.remote_counter,
            &data[..data.len().min(32)]
        );
        if data.len() < 4 && subtype != 0xC0 {
            log::warn!(target: "kairo::psn", "RUDP CTRL frame too small (subtype {subtype:#x})");
        } else {
            match subtype {
                0x12 | 0x26 | 0x36 | 0x02 => {
                    if subtype != 0x02 {
                        let ack_counter = u16::from_be_bytes([data[2], data[3]]);
                        rudp.ack_packet(ack_counter);
                    }
                    let _ = rudp.send_ack_message(outer_remote_counter);
                    let offset = match subtype {
                        0x12 => 8usize,
                        0x26 => 6usize,
                        _ => 2usize,
                    };
                    if data.len() >= offset + 8 {
                        let ctrl_payload_size = u32::from_be_bytes([
                            data[offset],
                            data[offset + 1],
                            data[offset + 2],
                            data[offset + 3],
                        ]) as usize;
                        if data.len() - offset - 8 == ctrl_payload_size {
                            out.extend_from_slice(&data[offset..]);
                        }
                    }
                }
                0x24 => {
                    let ack_counter = u16::from_be_bytes([data[2], data[3]]);
                    rudp.ack_packet(ack_counter);
                }
                0xC0 => return Err(Error::Disconnected),
                _ => {
                    let _ = rudp.send_ack_message(outer_remote_counter);
                    let offset = 4usize;
                    if data.len() >= offset + 8 {
                        let ctrl_payload_size = u32::from_be_bytes([
                            data[offset],
                            data[offset + 1],
                            data[offset + 2],
                            data[offset + 3],
                        ]) as usize;
                        if data.len() - offset - 8 == ctrl_payload_size {
                            out.extend_from_slice(&data[offset..]);
                        }
                    }
                }
            }
        }
        frame = f.sub_message.as_deref();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_offer_notification_with_malformed_local_peer_addr() {
        let inner = r#"{"action":"OFFER","reqId":7,"error":0,"connRequest":{"sid":1234,"peerSid":0,"skey":"AAAAAAAAAAAAAAAAAAAAAA==","natType":2,"candidate":[{"type":"STUN","addr":"203.0.113.5","mappedAddr":"0.0.0.0","port":40000,"mappedPort":0},{"type":"LOCAL","addr":"192.168.1.4","mappedAddr":"0.0.0.0","port":50000,"mappedPort":0}],"defaultRouteMacAddr":"","localPeerAddr":,"localHashedId":"AAAAAAAAAAAAAAAAAAAAAAAAAAA="}}"#;
        let notif = json!({
            "dataType": "psn:sessionManager:sys:rps:sessionMessage:created",
            "body": {"data": {"sessionMessage": {"payload": format!("ver=1.0, type=text, body={inner}")}}}
        });
        let msg = parse_session_message(&notif).expect("parse");
        assert_eq!(msg.action, SessionMessageAction::Offer);
        assert_eq!(msg.req_id, 7);
        let req = msg.conn_request.expect("connRequest");
        assert_eq!(req.sid, 1234);
        assert_eq!(req.candidates.len(), 2);
        assert_eq!(req.candidates[0].kind, CandidateType::Stun);
        assert_eq!(req.candidates[0].addr, "203.0.113.5");
        assert_eq!(req.candidates[1].port, 50000);
        assert_eq!(req.local_hashed_id, [0u8; 20]);
    }

    #[test]
    fn serializes_offer_message_and_parses_back() {
        let req = ConnectionRequest {
            sid: 55,
            peer_sid: 66,
            skey: [0u8; 16],
            nat_type: 2,
            candidates: vec![HolepunchCandidate {
                kind: CandidateType::Stun,
                addr: "198.51.100.10".into(),
                mapped_addr: "0.0.0.0".into(),
                port: 12345,
                mapped_port: 0,
            }],
            default_route_mac: [0u8; 6],
            local_hashed_id: [1u8; 20],
        };
        let conn = connection_request_to_json(&req, 424242);
        let body = psn::session_message_body(424242, "abcd", "PS5", "OFFER", 3, 0, &conn);
        let envelope: Value = serde_json::from_str(&body).unwrap();
        let payload = envelope["payload"].as_str().unwrap();
        let inner = payload.split_once("body=").unwrap().1;
        let parsed: Value = serde_json::from_str(inner).expect("inner JSON");
        assert_eq!(parsed["action"], "OFFER");
        assert_eq!(parsed["reqId"], 3);
        assert_eq!(parsed["connRequest"]["sid"], 55);
        assert_eq!(parsed["connRequest"]["peerSid"], 66);
        assert_eq!(parsed["connRequest"]["candidate"][0]["type"], "STUN");
        assert_eq!(
            parsed["connRequest"]["localPeerAddr"]["accountId"],
            "424242"
        );
        assert_eq!(
            parsed["connRequest"]["localPeerAddr"]["platform"],
            "REMOTE_PLAY"
        );
        // Round-trip through the notification parser.
        let notif = json!({
            "dataType": "psn:sessionManager:sys:rps:sessionMessage:created",
            "body": {"data": {"sessionMessage": {"payload": payload}}}
        });
        let msg = parse_session_message(&notif).unwrap();
        let back = msg.conn_request.unwrap();
        assert_eq!(back.sid, 55);
        assert_eq!(back.local_hashed_id, [1u8; 20]);
        assert_eq!(back.candidates[0].port, 12345);
    }

    #[test]
    fn decodes_double_base64_custom_data1() {
        let raw = [0xABu8; 16];
        let b64 = base64::engine::general_purpose::STANDARD;
        let once = b64.encode(raw);
        let twice = b64.encode(once.as_bytes());
        let decoded = decode_custom_data1(&twice).unwrap();
        assert_eq!(decoded, raw);
        assert!(decode_custom_data1("not base64!").is_err());
    }

    #[test]
    fn check_candidates_punches_and_selects_responder() {
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        let client_addr = client.local_addr().unwrap();
        let console = UdpSocket::bind("127.0.0.1:0").unwrap();
        let console_addr = console.local_addr().unwrap();
        let hashed_local = [0x11u8; 20];
        let hashed_console = [0x22u8; 20];
        let console_thread = std::thread::spawn(move || {
            console
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut buf = [0u8; 128];
            let (n, from) = console.recv_from(&mut buf).unwrap();
            assert_eq!(n, 88);
            assert_eq!(
                u32::from_be_bytes(buf[0..4].try_into().unwrap()),
                MSG_TYPE_REQ
            );
            let req: [u8; 88] = buf[..88].try_into().unwrap();
            // Respond with a matching RESP (the client checks type + request id).
            let mut resp = [0u8; 88];
            resp[0..4].copy_from_slice(&MSG_TYPE_RESP.to_be_bytes());
            resp[0x4b..0x50].copy_from_slice(&req[0x4b..0x50]);
            console.send_to(&resp, from).unwrap();
            // Follow-up REQ from the console once the client is connected.
            std::thread::sleep(Duration::from_millis(100));
            let mut follow = [0u8; 88];
            follow[0..4].copy_from_slice(&MSG_TYPE_REQ.to_be_bytes());
            follow[0x4b..0x50].copy_from_slice(&[1, 2, 3, 4, 5]);
            console.send_to(&follow, from).unwrap();
            // Expect the client's RESP.
            let (n, from2) = console.recv_from(&mut buf).unwrap();
            assert_eq!(n, 88);
            assert_eq!(
                u32::from_be_bytes(buf[0..4].try_into().unwrap()),
                MSG_TYPE_RESP
            );
            assert_eq!(from2, from);
            assert_eq!(&buf[0x4b..0x50], &[1, 2, 3, 4, 5]);
        });
        let local_candidates = [
            HolepunchCandidate {
                kind: CandidateType::Local,
                addr: "127.0.0.1".into(),
                mapped_addr: "0.0.0.0".into(),
                port: client_addr.port(),
                mapped_port: 0,
            },
            HolepunchCandidate {
                kind: CandidateType::Static,
                addr: "127.0.0.1".into(),
                mapped_addr: "0.0.0.0".into(),
                port: client_addr.port(),
                mapped_port: 0,
            },
        ];
        let console_candidates = [HolepunchCandidate {
            kind: CandidateType::Static,
            addr: "127.0.0.1".into(),
            mapped_addr: "0.0.0.0".into(),
            port: console_addr.port(),
            mapped_port: 0,
        }];
        let (sock, selected) = check_candidates(
            client,
            &local_candidates,
            &console_candidates,
            &hashed_local,
            &hashed_console,
            0x1234,
            0x5678,
            false,
            0,
            20,
        )
        .expect("candidate check");
        assert_eq!(selected.addr, "127.0.0.1");
        assert_eq!(selected.port, console_addr.port());
        assert_eq!(sock.peer_addr().unwrap(), console_addr);
        console_thread.join().unwrap();
    }

    #[test]
    fn psn_session_request_over_rudp_loopback() {
        use kairo_protocol::rudp::{Rudp, packet_type};
        let a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").unwrap();
        a.connect(b.local_addr().unwrap()).unwrap();
        b.connect(a.local_addr().unwrap()).unwrap();
        let client = Rudp::new(a).unwrap();
        let server = Rudp::new(b).unwrap();
        let server_thread = std::thread::spawn(move || {
            // RUDP INIT/COOKIE handshake, then SESSION_MESSAGE carrying an
            // HTTP request -> CTRL_MESSAGE with the HTTP response.
            let init = server.select_recv().unwrap();
            assert_eq!(init.kind, packet_type::INIT_REQUEST);
            let init_resp =
                rudp_proto::RudpMessage::new(packet_type::INIT_RESPONSE, vec![0x42; 12], None);
            server.send_raw(&init_resp.serialize()).unwrap();
            let cookie = server.select_recv().unwrap();
            assert_eq!(cookie.kind, packet_type::COOKIE_REQUEST);
            let cookie_resp = rudp_proto::RudpMessage::new(
                packet_type::COOKIE_RESPONSE,
                vec![0x01, 0x02, 0x03, 0x04],
                None,
            );
            server.send_raw(&cookie_resp.serialize()).unwrap();
            let msg = server.select_recv().unwrap();
            assert_eq!(msg.kind, packet_type::SESSION_MESSAGE);
            let sub = msg.sub_message.as_ref().expect("submessage");
            assert_eq!(sub.kind, packet_type::CTRL_MESSAGE);
            let request = String::from_utf8_lossy(&sub.data[2..]).into_owned();
            assert!(
                request.starts_with("GET /sie/ps4/rp/sess/init HTTP/1.1"),
                "request was: {request:?}"
            );
            let mut data = vec![0x12, 0x34];
            let nonce = base64::engine::general_purpose::STANDARD.encode([0x42u8; 16]);
            data.extend_from_slice(
                format!("HTTP/1.1 200 OK\r\nRP-Nonce: {nonce}\r\nContent-Length: 0\r\n\r\n")
                    .as_bytes(),
            );
            let reply = rudp_proto::RudpMessage::new(packet_type::CTRL_MESSAGE, data, None);
            server.send_raw(&reply.serialize()).unwrap();
            // ACK -> FINISH
            let ack = server.select_recv().unwrap();
            assert_eq!(ack.kind, packet_type::ACK);
            let fin = rudp_proto::RudpMessage::new(packet_type::FINISH, vec![0, 0], None);
            server.send_raw(&fin.serialize()).unwrap();
        });
        let resp =
            psn_session_request_once(&client, Target::Ps4_10, "127.0.0.1", 40000, &[0x11; 16])
                .expect("session response");
        assert!(resp.success);
        assert_eq!(resp.nonce, Some([0x42u8; 16]));
        server_thread.join().unwrap();
    }

    #[test]
    fn pair_packets_have_expected_layout() {
        let hl = [1u8; 20];
        let hc = [2u8; 20];
        let req = build_pair_packet(MSG_TYPE_REQ, &hl, &hc, 0x1234, 0x5678, &[9, 8, 7, 6, 5]);
        assert_eq!(&req[0..4], &MSG_TYPE_REQ.to_be_bytes());
        assert_eq!(&req[0x04..0x18], &hl);
        assert_eq!(&req[0x24..0x38], &hc);
        assert_eq!(&req[0x44..0x46], &0x1234u16.to_be_bytes());
        assert_eq!(&req[0x46..0x48], &0x5678u16.to_be_bytes());
        assert_eq!(&req[0x4b..0x50], &[9, 8, 7, 6, 5]);
        let resp = build_response(
            &req,
            &hl,
            &hc,
            0x1234,
            0x5678,
            "203.0.113.5".parse().unwrap(),
            40000,
        );
        assert_eq!(&resp[0..4], &MSG_TYPE_RESP.to_be_bytes());
        assert_eq!(&resp[0x4b..0x50], &[9, 8, 7, 6, 5]);
        // XOR fields must recover the sid/port when XORed with address bytes.
        let mut s = [resp[0x50], resp[0x51], resp[0x52], resp[0x53]];
        for (i, b) in [203u8, 0, 113, 5].iter().enumerate() {
            s[i] ^= b;
        }
        assert_eq!(u16::from_be_bytes([s[0], s[1]]), 0x1234);
        assert_eq!(u16::from_be_bytes([s[2], s[3]]), 0x5678);
        let mut p = [resp[0x54], resp[0x55]];
        p[0] ^= 40000u16.to_be_bytes()[0];
        p[1] ^= 40000u16.to_be_bytes()[1];
        assert_eq!(u16::from_be_bytes(p), 0x1234);
    }
}
