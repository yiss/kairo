//! PlayStation Network "Remote Play over Internet" helpers.
//!
//! This module contains the protocol building blocks ported from chiaki-ng's
//! `lib/src/remote/{holepunch.c,stun.h}`:
//!
//! * PSN client DUID generation (`0000000700410080` + 16 random bytes),
//! * PSN REST endpoint URLs and JSON payload builders (session create, start,
//!   wake-up, session messages, connection requests),
//! * PSN device-list response parsing,
//! * an RFC 5389 STUN binding client (MAPPED-ADDRESS / XOR-MAPPED-ADDRESS for
//!   IPv4 and IPv6) used to discover the public address/port for hole punching.
//!
//! The PSN push-notification WebSocket loop and the candidate exchange state
//! machine are not wired into the session manager yet; the reliable transport
//! those use is implemented in [`kairo_protocol::rudp`].

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Once;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use kairo_core::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Prefix of a PSN client device unique id (DUID).
pub const DUID_PREFIX: &str = "0000000700410080";
/// PSN OAuth client id/secret used by the official Remote Play client.
pub const PSN_CLIENT_ID: &str = "ba495a24-818c-472b-b12d-ff231c1b5745";
pub const PSN_CLIENT_SECRET: &str = "mvaiZkRsAsI1IBkY";
pub const PSN_REDIRECT_URI: &str = "https://remoteplay.dl.playstation.net/remoteplay/redirect";
pub const PSN_SCOPE: &str = "psn:clientapp referenceDataService:countryConfig.read pushNotification:webSocket.desktop.connect sessionManager:remotePlaySession.system.update";
pub const PSN_AUTH_URL: &str = "https://auth.api.sonyentertainmentnetwork.com/2.0/oauth/authorize";
pub const PSN_TOKEN_URL: &str = "https://auth.api.sonyentertainmentnetwork.com/2.0/oauth/token";
pub const DUID_LEN: usize = 48;

pub const STUN_HEADER_SIZE: usize = 20;
pub const STUN_MSG_TYPE_BINDING_REQUEST: u16 = 0x0001;
pub const STUN_MSG_TYPE_BINDING_RESPONSE: u16 = 0x0101;
pub const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
pub const STUN_TRANSACTION_ID_LEN: usize = 12;
pub const STUN_ATTR_MAPPED_ADDRESS: u16 = 0x0001;
pub const STUN_ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
pub const STUN_FAMILY_IPV4: u8 = 0x01;
pub const STUN_FAMILY_IPV6: u8 = 0x02;
pub const STUN_REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// Public STUN servers used by chiaki-ng (the Moonlight server first, then
/// Google's servers).
pub const STUN_SERVERS: &[(&str, u16)] = &[
    ("stun.moonlight-stream.org", 3478),
    ("stun.l.google.com", 19302),
    ("stun.l.google.com", 19305),
    ("stun1.l.google.com", 19302),
    ("stun1.l.google.com", 19305),
    ("stun2.l.google.com", 19302),
    ("stun2.l.google.com", 19305),
    ("stun3.l.google.com", 19302),
    ("stun3.l.google.com", 19305),
    ("stun4.l.google.com", 19302),
    ("stun4.l.google.com", 19305),
];

pub const DEVICE_LIST_URL_FMT: &str = "https://web.np.playstation.com/api/cloudAssistedNavigation/v2/users/me/clients?platform=%s&includeFields=device&limit=10&offset=0";
pub const WS_FQDN_API_URL: &str = "https://mobile-pushcl.np.communication.playstation.net/np/serveraddr?version=2.1&fields=keepAliveStatus&keepAliveStatusType=3";
pub const SESSION_CREATE_URL: &str =
    "https://web.np.playstation.com/api/sessionManager/v1/remotePlaySessions";
pub const SESSION_VIEW_URL: &str =
    "https://web.np.playstation.com/api/sessionManager/v1/remotePlaySessions?view=v1.0";
pub const USER_PROFILE_URL: &str =
    "https://asm.np.community.playstation.net/asm/v1/apps/me/baseUrls/userProfile";
pub const SESSION_COMMAND_URL: &str =
    "https://web.np.playstation.com/api/cloudAssistedNavigation/v2/users/me/commands";

/// Console generation for PSN remote play.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PsnConsoleType {
    Ps4,
    Ps5,
}

impl PsnConsoleType {
    /// Platform string used in PSN REST requests (`PS4` / `PS5`).
    pub fn platform(self) -> &'static str {
        match self {
            Self::Ps4 => "PS4",
            Self::Ps5 => "PS5",
        }
    }

    /// Platform string used inside connection requests (`ORBIS` / `PROSPERO`).
    pub fn local_platform(self) -> &'static str {
        match self {
            Self::Ps4 => "ORBIS",
            Self::Ps5 => "PROSPERO",
        }
    }
}

/// A console returned by the PSN device list endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PsnDevice {
    pub console_type: PsnConsoleType,
    pub name: String,
    pub duid: String,
    pub device_uid: Vec<u8>,
    pub remote_play_enabled: bool,
}

/// Generate a PSN client DUID: the fixed 8-byte prefix followed by 16 random
/// bytes as lowercase hex (48 characters total).
pub fn generate_client_duid() -> Result<String> {
    let mut random = [0u8; 16];
    kairo_crypto::random_bytes(&mut random)?;
    let mut out = String::with_capacity(DUID_LEN);
    out.push_str(DUID_PREFIX);
    for b in random {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

pub fn device_list_url(console_type: PsnConsoleType) -> String {
    DEVICE_LIST_URL_FMT_PLACEHOLDER.replace("%s", console_type.platform())
}

// `str::replace` needs a &str pattern; keep the template as a normal string.
const DEVICE_LIST_URL_FMT_PLACEHOLDER: &str = DEVICE_LIST_URL_FMT;

pub fn wakeup_url(base_url: &str, account_id: i64) -> String {
    format!("{base_url}/v1/users/{account_id}/remoteConsole/wakeUp?platform=PS4")
}

pub fn session_message_url(session_id: &str) -> String {
    format!(
        "https://web.np.playstation.com/api/sessionManager/v1/remotePlaySessions/{session_id}/sessionMessage"
    )
}

pub fn delete_session_member_url(session_id: &str) -> String {
    format!(
        "https://web.np.playstation.com/api/sessionManager/v1/remotePlaySessions/{session_id}/members/me"
    )
}

fn hex_decode(s: &str) -> Result<Vec<u8>> {
    if s.len() % 2 != 0 {
        return Err(Error::InvalidData);
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for pair in s.as_bytes().chunks_exact(2) {
        let hi = (pair[0] as char).to_digit(16).ok_or(Error::InvalidData)?;
        let lo = (pair[1] as char).to_digit(16).ok_or(Error::InvalidData)?;
        out.push((hi * 16 + lo) as u8);
    }
    Ok(out)
}

/// Parse the JSON returned by the PSN `clients?platform=PS5` endpoint.
pub fn parse_device_list(body: &str, console_type: PsnConsoleType) -> Result<Vec<PsnDevice>> {
    let root: Value = serde_json::from_str(body).map_err(|_| Error::InvalidData)?;
    let clients = root
        .get("clients")
        .and_then(Value::as_array)
        .ok_or(Error::InvalidData)?;
    let mut devices = Vec::with_capacity(clients.len());
    for client in clients {
        let duid = client
            .get("duid")
            .and_then(Value::as_str)
            .ok_or(Error::InvalidData)?;
        let device = client
            .get("device")
            .and_then(Value::as_object)
            .ok_or(Error::InvalidData)?;
        let name = device
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let remote_play_enabled = device
            .get("enabledFeatures")
            .and_then(Value::as_array)
            .map(|features| features.iter().any(|f| f.as_str() == Some("remotePlay")))
            .unwrap_or(false);
        let device_uid = hex_decode(duid)?;
        devices.push(PsnDevice {
            console_type,
            name,
            duid: duid.to_ascii_lowercase(),
            device_uid,
            remote_play_enabled,
        });
    }
    Ok(devices)
}

/// Body for `POST /sessionManager/v1/remotePlaySessions`.
pub fn session_create_body(push_context_id: &str) -> String {
    json!({
        "remotePlaySessions": [{
            "members": [{
                "accountId": "me",
                "deviceUniqueId": "me",
                "platform": "me",
                "pushContexts": [{ "pushContextId": push_context_id }]
            }]
        }]
    })
    .to_string()
}

/// The inner `initialParams` JSON for starting a remote play session.
pub fn session_start_initial_params(
    account_id: i64,
    session_id: &str,
    data1: &[u8],
    data2: &[u8],
) -> String {
    let b64 = base64::engine::general_purpose::STANDARD;
    json!({
        "accountId": account_id,
        "roomId": 0,
        "sessionId": session_id,
        "clientType": "Windows",
        "data1": b64.encode(data1),
        "data2": b64.encode(data2),
    })
    .to_string()
}

/// Envelope for the `cloudAssistedNavigation/.../commands` session-start call.
pub fn session_start_body(duid: &str, initial_params: &str, platform: &str) -> String {
    json!({
        "commandDetail": {
            "commandType": "remotePlay",
            "duid": duid,
            "messageDestination": "SQS",
            "parameters": { "initialParams": initial_params },
            "platform": platform
        }
    })
    .to_string()
}

/// Envelope for waking a PS4 through the PSN wake-up endpoint.
pub fn session_wakeup_body(data1: &[u8], data2: &[u8], session_id: &str) -> String {
    let b64 = base64::engine::general_purpose::STANDARD;
    json!({
        "data": {
            "clientType": "Windows",
            "data1": b64.encode(data1),
            "data2": b64.encode(data2),
            "roomId": 0,
            "protocolVer": "10.0",
            "sessionId": session_id
        },
        "dataTypeSuffix": "remotePlay"
    })
    .to_string()
}

/// One hole-punch candidate in a connection request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub kind: String,
    pub addr: String,
    pub mapped_addr: String,
    pub port: u16,
    pub mapped_port: u16,
}

impl Candidate {
    pub fn to_json(&self) -> Value {
        json!({
            "type": self.kind,
            "addr": self.addr,
            "mappedAddr": self.mapped_addr,
            "port": self.port,
            "mappedPort": self.mapped_port,
        })
    }
}

/// `connRequest` payload for OFFER/ACCEPT session messages.
#[allow(clippy::too_many_arguments)]
pub fn connection_request_json(
    sid: u32,
    peer_sid: u32,
    skey: &[u8; 16],
    nat_type: i32,
    candidates: &[Candidate],
    default_route_mac: &str,
    local_peer_account_id: Option<i64>,
    local_platform: &str,
    local_hashed_id: &[u8; 16],
) -> String {
    let b64 = base64::engine::general_purpose::STANDARD;
    let local_peer_addr = match local_peer_account_id {
        Some(account_id) => {
            json!({ "accountId": account_id.to_string(), "platform": local_platform }).to_string()
        }
        // chiaki sends an empty string when no local peer address is submitted.
        None => String::new(),
    };
    let conn = format!(
        "{{\"sid\":{sid},\"peerSid\":{peer_sid},\"skey\":\"{}\",\"natType\":{nat_type},\"candidate\":{},\"defaultRouteMacAddr\":\"{}\",\"localPeerAddr\":{},\"localHashedId\":\"{}\"}}",
        b64.encode(skey),
        serde_json::to_string(
            &candidates
                .iter()
                .map(Candidate::to_json)
                .collect::<Vec<_>>()
        )
        .unwrap_or_else(|_| "[]".into()),
        default_route_mac,
        local_peer_addr,
        b64.encode(local_hashed_id),
    );
    conn
}

/// Session message (`OFFER` / `ACCEPT` / `RESULT`) sent via the PSN session
/// message endpoint.
#[allow(clippy::too_many_arguments)]
pub fn session_message_body(
    account_id: i64,
    console_duid: &str,
    platform: &str,
    action: &str,
    req_id: i32,
    error: i32,
    conn_request: &str,
) -> String {
    let body = format!(
        "{{\"action\":\"{action}\",\"reqId\":{req_id},\"error\":{error},\"connRequest\":{conn_request}}}"
    );
    json!({
        "channel": "remote_play:1",
        "payload": format!("ver=1.0, type=text, body={body}"),
        "to": [{
            "accountId": account_id.to_string(),
            "deviceUniqueId": console_duid,
            "platform": platform
        }]
    })
    .to_string()
}

// ---------------------------------------------------------------------------
// PSN OAuth login, account id and REST client
// ---------------------------------------------------------------------------

/// Install the rustls `ring` crypto provider once for `ureq`/`tungstenite`.
#[allow(deprecated)]
pub fn ensure_tls() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Tokens + account identity persisted in `psn.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PsnCredentials {
    pub duid: String,
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    /// Unix timestamp (seconds) when the access token expires.
    #[serde(default)]
    pub expires_at: u64,
    /// Base64 of the 8-byte little-endian PSN user id.
    pub account_id: String,
    #[serde(default)]
    pub user_id: u64,
    #[serde(default)]
    pub online_id: Option<String>,
}

impl PsnCredentials {
    pub fn account_id_bytes(&self) -> Result<[u8; 8]> {
        let raw = base64::engine::general_purpose::STANDARD
            .decode(self.account_id.trim())
            .map_err(|_| Error::InvalidData)?;
        raw.try_into().map_err(|_| Error::InvalidData)
    }

    pub fn is_expired(&self) -> bool {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.expires_at != 0 && self.expires_at <= now + 60
    }
}

/// PSN OAuth token response.
#[derive(Debug, Clone, Deserialize)]
pub struct PsnTokenResponse {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub expires_in: u64,
}

/// Build the PSN login URL the user opens in a browser (includes the DUID).
pub fn psn_login_url(duid: &str) -> String {
    let scope = PSN_SCOPE.replace(' ', "%20");
    format!(
        "{}?service_entity=urn:service-entity:psn&response_type=code&client_id={}&redirect_uri={}&scope={}&duid={}&request_locale=en_US&ui=pr&service_logo=ps&layout_type=popup&smcid=remoteplay&prompt=always&PlatformPrivacyWs1=minimal&",
        PSN_AUTH_URL, PSN_CLIENT_ID, PSN_REDIRECT_URI, scope, duid
    )
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hi = (bytes[i + 1] as char).to_digit(16);
                let lo = (bytes[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (hi, lo) {
                    out.push((h * 16 + l) as u8);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Extract the `code` query parameter from the PSN redirect URL pasted by
/// the user.
pub fn extract_oauth_code(redirect_url: &str) -> Result<String> {
    let url = redirect_url.trim();
    if !url.starts_with(PSN_REDIRECT_URI) {
        return Err(Error::Protocol(format!(
            "redirect URL must start with {PSN_REDIRECT_URI}"
        )));
    }
    let Some((_, query)) = url.split_once('?') else {
        return Err(Error::InvalidData);
    };
    let query = query.split('#').next().unwrap_or(query);
    for pair in query.split('&') {
        if let Some(value) = pair.strip_prefix("code=") {
            let code = percent_decode(value);
            if !code.is_empty() {
                return Ok(code);
            }
        }
    }
    Err(Error::Protocol(
        "redirect URL does not contain a code parameter".into(),
    ))
}

fn basic_auth_header() -> String {
    use base64::Engine;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD
            .encode(format!("{PSN_CLIENT_ID}:{PSN_CLIENT_SECRET}"))
    )
}

fn new_agent() -> ureq::Agent {
    ensure_tls();
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(15)))
            .build(),
    )
}

fn map_ureq_err(e: ureq::Error) -> Error {
    match e {
        ureq::Error::StatusCode(code) => Error::HttpNonOk(code),
        other => Error::Protocol(format!("PSN request failed: {other}")),
    }
}

fn post_token_form(agent: &ureq::Agent, body: &str) -> Result<PsnTokenResponse> {
    let mut resp = agent
        .post(PSN_TOKEN_URL)
        .header("Authorization", &basic_auth_header())
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(body)
        .map_err(map_ureq_err)?;
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| Error::Protocol(format!("PSN token response: {e}")))?;
    serde_json::from_str::<PsnTokenResponse>(&text).map_err(|_| Error::InvalidResponse)
}

/// Exchange the OAuth `code` from the redirect URL for access/refresh tokens.
pub fn exchange_oauth_code(code: &str) -> Result<PsnTokenResponse> {
    let agent = new_agent();
    let body = format!(
        "grant_type=authorization_code&code={}&scope={}&redirect_uri={}&",
        code,
        PSN_SCOPE.replace(' ', "%20"),
        PSN_REDIRECT_URI
    );
    post_token_form(&agent, &body)
}

/// Refresh an expired access token.
pub fn refresh_oauth_token(refresh_token: &str) -> Result<PsnTokenResponse> {
    let agent = new_agent();
    let body = format!(
        "grant_type=refresh_token&refresh_token={}&scope={}&redirect_uri={}&",
        refresh_token,
        PSN_SCOPE.replace(' ', "%20"),
        PSN_REDIRECT_URI
    );
    post_token_form(&agent, &body)
}

/// Fetch the PSN `user_id` for an access token (GET `/oauth/token/<token>`).
pub fn fetch_psn_user_id(access_token: &str) -> Result<u64> {
    let agent = new_agent();
    let url = format!("{PSN_TOKEN_URL}/{access_token}");
    let mut resp = agent
        .get(&url)
        .header("Authorization", &basic_auth_header())
        .call()
        .map_err(map_ureq_err)?;
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| Error::Protocol(format!("PSN account response: {e}")))?;
    let v: Value = serde_json::from_str(&text).map_err(|_| Error::InvalidResponse)?;
    let user_id = v
        .get("user_id")
        .and_then(|val| {
            val.as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .or_else(|| val.as_u64())
        })
        .ok_or(Error::InvalidResponse)?;
    Ok(user_id)
}

/// Complete the PSN login: parse the redirect URL, exchange the code, fetch
/// the account id and build [`PsnCredentials`].
pub fn login_with_redirect(redirect_url: &str, duid: &str) -> Result<PsnCredentials> {
    let code = extract_oauth_code(redirect_url)?;
    let token = exchange_oauth_code(&code)?;
    let user_id = fetch_psn_user_id(&token.access_token)?;
    let account_bytes = user_id.to_le_bytes();
    let account_id = base64::engine::general_purpose::STANDARD.encode(account_bytes);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Ok(PsnCredentials {
        duid: duid.to_string(),
        access_token: token.access_token,
        refresh_token: token.refresh_token,
        expires_at: now + token.expires_in,
        account_id,
        user_id,
        online_id: None,
    })
}

/// PSN REST client authenticated with a [`PsnCredentials`].
#[derive(Debug, Clone)]
pub struct PsnClient {
    pub creds: PsnCredentials,
    agent: ureq::Agent,
}

impl PsnClient {
    pub fn new(creds: PsnCredentials) -> Self {
        Self {
            creds,
            agent: new_agent(),
        }
    }

    /// Refresh the access token if it is about to expire. Errors are logged
    /// and the existing token is kept.
    pub fn refresh_if_needed(&mut self) {
        if !self.creds.is_expired() || self.creds.refresh_token.is_empty() {
            return;
        }
        match refresh_oauth_token(&self.creds.refresh_token) {
            Ok(tok) => {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                self.creds.access_token = tok.access_token;
                if !tok.refresh_token.is_empty() {
                    self.creds.refresh_token = tok.refresh_token;
                }
                self.creds.expires_at = now + tok.expires_in;
                log::info!(target: "kairo::psn", "refreshed PSN access token");
            }
            Err(e) => log::warn!(target: "kairo::psn", "PSN token refresh failed: {e}"),
        }
    }

    fn bearer(&self) -> String {
        format!("Bearer {}", self.creds.access_token)
    }

    /// Query the PSN device list for `console_type`.
    pub fn list_devices(&self, console_type: PsnConsoleType) -> Result<Vec<PsnDevice>> {
        let url = device_list_url(console_type);
        let mut resp = self
            .agent
            .get(&url)
            .header("Authorization", &self.bearer())
            .header("Accept-Language", "jp")
            .call()
            .map_err(map_ureq_err)?;
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| Error::Protocol(format!("PSN device list: {e}")))?;
        parse_device_list(&text, console_type)
    }

    /// Fetch the push notification WebSocket FQDN.
    pub fn get_websocket_fqdn(&self) -> Result<String> {
        let mut resp = self
            .agent
            .get(WS_FQDN_API_URL)
            .header("Authorization", &self.bearer())
            .call()
            .map_err(map_ureq_err)?;
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| Error::Protocol(format!("PSN ws fqdn: {e}")))?;
        let v: Value = serde_json::from_str(&text).map_err(|_| Error::InvalidResponse)?;
        v.get("fqdn")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or(Error::InvalidResponse)
    }

    pub fn post_json(&self, url: &str, body: &str, user_agent: Option<&str>) -> Result<String> {
        let mut req = self
            .agent
            .post(url)
            .header("Authorization", &self.bearer())
            .header("Content-Type", "application/json; charset=utf-8");
        if let Some(ua) = user_agent {
            req = req.header("User-Agent", ua);
        }
        let mut resp = req.send(body).map_err(map_ureq_err)?;
        resp.body_mut()
            .read_to_string()
            .map_err(|e| Error::Protocol(format!("PSN POST {url}: {e}")))
    }

    pub fn get_text(&self, url: &str) -> Result<String> {
        let mut resp = self
            .agent
            .get(url)
            .header("Authorization", &self.bearer())
            .call()
            .map_err(map_ureq_err)?;
        resp.body_mut()
            .read_to_string()
            .map_err(|e| Error::Protocol(format!("PSN GET {url}: {e}")))
    }

    pub fn delete(&self, url: &str) -> Result<()> {
        let resp = self
            .agent
            .delete(url)
            .header("Authorization", &self.bearer())
            .header("Content-Type", "application/json; charset=utf-8")
            .call()
            .map_err(map_ureq_err)?;
        drop(resp);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// STUN
// ---------------------------------------------------------------------------

/// Encode a 20-byte STUN binding request.
pub fn encode_stun_binding_request(
    transaction_id: &[u8; STUN_TRANSACTION_ID_LEN],
) -> [u8; STUN_HEADER_SIZE] {
    let mut req = [0u8; STUN_HEADER_SIZE];
    req[0..2].copy_from_slice(&STUN_MSG_TYPE_BINDING_REQUEST.to_be_bytes());
    req[2..4].copy_from_slice(&0u16.to_be_bytes());
    req[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    req[8..20].copy_from_slice(transaction_id);
    req
}

/// Parse a STUN binding response and return the reflexive transport address.
pub fn parse_stun_binding_response(
    resp: &[u8],
    transaction_id: &[u8; STUN_TRANSACTION_ID_LEN],
) -> Result<SocketAddr> {
    if resp.len() < STUN_HEADER_SIZE {
        return Err(Error::BufferTooSmall);
    }
    let msg_type = u16::from_be_bytes([resp[0], resp[1]]);
    if msg_type != STUN_MSG_TYPE_BINDING_RESPONSE {
        return Err(Error::InvalidResponse);
    }
    let length = u16::from_be_bytes([resp[2], resp[3]]) as usize;
    if resp.len() != STUN_HEADER_SIZE + length {
        return Err(Error::InvalidResponse);
    }
    if u32::from_be_bytes([resp[4], resp[5], resp[6], resp[7]]) != STUN_MAGIC_COOKIE {
        return Err(Error::InvalidResponse);
    }
    if &resp[8..20] != transaction_id {
        return Err(Error::InvalidResponse);
    }
    let mut pos = STUN_HEADER_SIZE;
    while pos + 4 <= resp.len() {
        let attr_type = u16::from_be_bytes([resp[pos], resp[pos + 1]]);
        let attr_len = u16::from_be_bytes([resp[pos + 2], resp[pos + 3]]) as usize;
        if attr_len > resp.len() - pos - 4 {
            return Err(Error::InvalidData);
        }
        let val = &resp[pos + 4..pos + 4 + attr_len];
        if attr_type == STUN_ATTR_MAPPED_ADDRESS || attr_type == STUN_ATTR_XOR_MAPPED_ADDRESS {
            if val.len() < 8 {
                return Err(Error::InvalidData);
            }
            let xored = attr_type == STUN_ATTR_XOR_MAPPED_ADDRESS;
            let family = val[1];
            let mut port = u16::from_be_bytes([val[2], val[3]]);
            if xored {
                port ^= (STUN_MAGIC_COOKIE >> 16) as u16;
            }
            let ip: std::net::IpAddr = match family {
                STUN_FAMILY_IPV4 => {
                    if val.len() != 8 {
                        return Err(Error::InvalidData);
                    }
                    let mut octets = [val[4], val[5], val[6], val[7]];
                    if xored {
                        let cookie = STUN_MAGIC_COOKIE.to_be_bytes();
                        for i in 0..4 {
                            octets[i] ^= cookie[i];
                        }
                    }
                    Ipv4Addr::from(octets).into()
                }
                STUN_FAMILY_IPV6 => {
                    if val.len() != 20 {
                        return Err(Error::InvalidData);
                    }
                    let mut octets = [0u8; 16];
                    octets.copy_from_slice(&val[4..20]);
                    if xored {
                        let mut mask = [0u8; 16];
                        mask[0..4].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
                        mask[4..16].copy_from_slice(transaction_id);
                        for i in 0..16 {
                            octets[i] ^= mask[i];
                        }
                    }
                    Ipv6Addr::from(octets).into()
                }
                _ => return Err(Error::InvalidData),
            };
            return Ok(SocketAddr::new(ip, port));
        }
        pos += 4 + ((attr_len + 3) & !3);
    }
    Err(Error::InvalidResponse)
}

/// Perform a STUN binding request against `server` using `sock`.
pub fn stun_binding(sock: &UdpSocket, server: SocketAddr, timeout: Duration) -> Result<SocketAddr> {
    let mut txid = [0u8; STUN_TRANSACTION_ID_LEN];
    kairo_crypto::random_bytes(&mut txid)?;
    let req = encode_stun_binding_request(&txid);
    sock.send_to(&req, server).map_err(|_| Error::Network)?;
    let deadline = std::time::Instant::now() + timeout;
    let mut buf = [0u8; 256];
    loop {
        let now = std::time::Instant::now();
        if now >= deadline {
            return Err(Error::Timeout);
        }
        let remaining = (deadline - now).max(Duration::from_millis(1));
        let _ = sock.set_read_timeout(Some(remaining));
        match sock.recv_from(&mut buf) {
            Ok((n, from)) if from == server => {
                match parse_stun_binding_response(&buf[..n], &txid) {
                    Ok(addr) => return Ok(addr),
                    Err(_) => continue,
                }
            }
            Ok(_) => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(Error::Timeout);
            }
            Err(_) => return Err(Error::Network),
        }
    }
}

/// Discover our public address/port by querying the STUN servers in order.
/// `ipv6` selects an IPv6 socket; IPv4 is used otherwise.
pub fn stun_get_external_address(ipv6: bool) -> Result<SocketAddr> {
    let bind = if ipv6 { "[::]:0" } else { "0.0.0.0:0" };
    let sock = UdpSocket::bind(bind).map_err(|_| Error::Network)?;
    for (host, port) in STUN_SERVERS {
        let addrs: Vec<SocketAddr> = (*host, *port)
            .to_socket_addrs()
            .map_err(|_| Error::Network)?
            .filter(|a| a.is_ipv6() == ipv6)
            .collect();
        for server in addrs {
            if let Ok(addr) = stun_binding(&sock, server, STUN_REPLY_TIMEOUT) {
                return Ok(addr);
            }
        }
    }
    Err(Error::Network)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duid_has_prefix_and_48_lowercase_hex_chars() {
        let duid = generate_client_duid().unwrap();
        assert_eq!(duid.len(), DUID_LEN);
        assert!(duid.starts_with(DUID_PREFIX));
        assert!(
            duid[DUID_PREFIX.len()..]
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert_ne!(duid, generate_client_duid().unwrap());
    }

    #[test]
    fn parses_psn_device_list() {
        let body = r#"{
            "clients": [
                {
                    "duid": "0000000700410080AABBCCDDEEFF00112233445566778899",
                    "device": {
                        "name": "Living Room PS5",
                        "enabledFeatures": ["remotePlay", "cloudGaming"]
                    }
                },
                {
                    "duid": "0000000700410080AABBCCDDEEFF001122334455667788AA",
                    "device": { "name": "Bedroom PS5", "enabledFeatures": [] }
                }
            ]
        }"#;
        let devices = parse_device_list(body, PsnConsoleType::Ps5).unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0].name, "Living Room PS5");
        assert!(devices[0].remote_play_enabled);
        assert_eq!(devices[0].device_uid.len(), 24);
        assert_eq!(devices[0].device_uid[8], 0xAA);
        assert!(!devices[1].remote_play_enabled);
        assert_eq!(
            device_list_url(PsnConsoleType::Ps5),
            DEVICE_LIST_URL_FMT.replace("%s", "PS5")
        );
    }

    #[test]
    fn builds_psn_payloads() {
        let create = session_create_body("push-ctx-1");
        let v: Value = serde_json::from_str(&create).unwrap();
        assert_eq!(
            v["remotePlaySessions"][0]["members"][0]["pushContexts"][0]["pushContextId"],
            "push-ctx-1"
        );

        let initial = session_start_initial_params(123456, "sess-1", &[1u8; 16], &[2u8; 16]);
        let start = session_start_body("0000000700410080deadbeef", &initial, "PS5");
        let v: Value = serde_json::from_str(&start).unwrap();
        assert_eq!(v["commandDetail"]["commandType"], "remotePlay");
        assert_eq!(v["commandDetail"]["platform"], "PS5");
        // initialParams is a string containing JSON.
        let params: Value = serde_json::from_str(
            v["commandDetail"]["parameters"]["initialParams"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(params["accountId"], 123456);
        assert_eq!(params["sessionId"], "sess-1");

        let wake = session_wakeup_body(&[3u8; 16], &[4u8; 16], "sess-1");
        let v: Value = serde_json::from_str(&wake).unwrap();
        assert_eq!(v["data"]["sessionId"], "sess-1");
        assert_eq!(v["data"]["protocolVer"], "10.0");

        let cand = Candidate {
            kind: "STATIC".into(),
            addr: "192.168.1.2".into(),
            mapped_addr: "203.0.113.5".into(),
            port: 9295,
            mapped_port: 40000,
        };
        let conn = connection_request_json(
            1,
            2,
            &[9u8; 16],
            1,
            &[cand],
            "aa:bb:cc:dd:ee:ff",
            Some(42),
            "PROSPERO",
            &[7u8; 16],
        );
        assert!(conn.contains("\"sid\":1"));
        assert!(
            conn.contains("\"localPeerAddr\":{\"accountId\":\"42\",\"platform\":\"PROSPERO\"}")
        );
        let msg = session_message_body(42, "duid", "PS5", "OFFER", 1, 0, &conn);
        let v: Value = serde_json::from_str(&msg).unwrap();
        assert_eq!(v["channel"], "remote_play:1");
        assert!(v["payload"].as_str().unwrap().contains("action"));
    }

    #[test]
    fn login_url_and_redirect_code_parsing() {
        let duid = generate_client_duid().unwrap();
        let url = psn_login_url(&duid);
        assert!(url.contains("client_id=ba495a24-818c-472b-b12d-ff231c1b5745"));
        assert!(url.contains(&format!("duid={duid}")));
        assert!(
            url.contains("redirect_uri=https://remoteplay.dl.playstation.net/remoteplay/redirect")
        );
        assert!(!url.contains(' '), "scope spaces must be percent-encoded");
        let redirect =
            "https://remoteplay.dl.playstation.net/remoteplay/redirect?code=ABC123%2Fxyz&state=foo";
        assert_eq!(extract_oauth_code(redirect).unwrap(), "ABC123/xyz");
        assert!(extract_oauth_code("https://example.com/?code=abc").is_err());
        assert!(
            extract_oauth_code("https://remoteplay.dl.playstation.net/remoteplay/redirect?foo=bar")
                .is_err()
        );
    }

    #[test]
    fn account_id_is_eight_byte_little_endian() {
        let user_id: u64 = 0x0102030405060708;
        let account = base64::engine::general_purpose::STANDARD.encode(user_id.to_le_bytes());
        let creds = PsnCredentials {
            duid: "0000000700410080".into(),
            access_token: "token".into(),
            refresh_token: String::new(),
            expires_at: 0,
            account_id: account.clone(),
            user_id,
            online_id: None,
        };
        assert_eq!(creds.account_id_bytes().unwrap(), [8, 7, 6, 5, 4, 3, 2, 1]);
        assert!(!creds.is_expired());
    }

    #[test]
    fn stun_binding_against_local_server() {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        let server_addr = server.local_addr().unwrap();
        let server_thread = std::thread::spawn(move || {
            let mut buf = [0u8; 64];
            let (n, from) = server.recv_from(&mut buf).unwrap();
            assert_eq!(n, STUN_HEADER_SIZE);
            assert_eq!(
                u16::from_be_bytes([buf[0], buf[1]]),
                STUN_MSG_TYPE_BINDING_REQUEST
            );
            let txid: [u8; 12] = buf[8..20].try_into().unwrap();
            // Respond with XOR-MAPPED-ADDRESS for the client's observed address.
            let mut resp = Vec::new();
            resp.extend_from_slice(&STUN_MSG_TYPE_BINDING_RESPONSE.to_be_bytes());
            let attr_len = 8u16;
            resp.extend_from_slice(&(attr_len + 4).to_be_bytes());
            resp.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
            resp.extend_from_slice(&txid);
            resp.extend_from_slice(&STUN_ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
            resp.extend_from_slice(&attr_len.to_be_bytes());
            resp.extend_from_slice(&[0, STUN_FAMILY_IPV4]);
            let port = from.port() ^ 0x2112;
            resp.extend_from_slice(&port.to_be_bytes());
            let mut ip = match from.ip() {
                std::net::IpAddr::V4(v4) => v4.octets(),
                _ => [127, 0, 0, 1],
            };
            let cookie = STUN_MAGIC_COOKIE.to_be_bytes();
            for i in 0..4 {
                ip[i] ^= cookie[i];
            }
            resp.extend_from_slice(&ip);
            server.send_to(&resp, from).unwrap();
            from
        });
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        let observed = stun_binding(&client, server_addr, Duration::from_secs(2)).unwrap();
        let expected = server_thread.join().unwrap();
        assert_eq!(observed, expected);
    }
}
