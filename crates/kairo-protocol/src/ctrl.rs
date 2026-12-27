//! CTRL channel: the encrypted control connection to TCP port 9295.
//!
//! After the session-init request the client opens a second TCP connection
//! (or reuses the session for RUDP) and sends a `GET .../sess/ctrl` request
//! whose `RP-*` headers are encrypted with RPCrypt. From then on both sides
//! exchange length-prefixed messages:
//!
//! ```text
//! [payload_len: u32 BE][type: u16 BE][0u16][payload: payload_len bytes]
//! ```
//!
//! Payloads are encrypted in place with RPCrypt using independent local and
//! remote counters (starting at 0 for received messages). CTRL carries the
//! login PIN challenge, the session id, heartbeat requests and feature
//! toggles.
//!
//! Ported from chiaki-ng's `lib/src/ctrl.c` (AGPL-3.0-only-OpenSSL).

use base64::Engine;
use kairo_core::{Codec, Error, Result, Target, VideoProfile};
use kairo_crypto::Rpcrypt;

pub const SESSION_CTRL_PORT: u16 = 9295;
pub const SESSION_OSTYPE: &str = "Win10.0.0";

/// Size of the client device id sent in `RP-Did`.
pub const RP_DID_SIZE: usize = 32;

/// CTRL message types (u16 on the wire).
pub mod msg_type {
    pub const SESSION_ID: u16 = 0x33;
    pub const HEARTBEAT_REQ: u16 = 0xfe;
    pub const HEARTBEAT_REP: u16 = 0x1fe;
    pub const LOGIN_PIN_REQ: u16 = 0x4;
    pub const LOGIN_PIN_REP: u16 = 0x8004;
    pub const LOGIN: u16 = 0x5;
    pub const GOTO_BED: u16 = 0x50;
    pub const KEYBOARD_ENABLE: u16 = 0xd;
    pub const KEYBOARD_ENABLE_TOGGLE: u16 = 0x20;
    pub const KEYBOARD_OPEN: u16 = 0x21;
    pub const KEYBOARD_CLOSE_REMOTE: u16 = 0x22;
    pub const KEYBOARD_TEXT_CHANGE_REQ: u16 = 0x23;
    pub const KEYBOARD_TEXT_CHANGE_RES: u16 = 0x24;
    pub const KEYBOARD_CLOSE_REQ: u16 = 0x25;
    pub const ENABLE_DUALSENSE_FEATURES: u16 = 0x13;
    pub const GO_HOME: u16 = 0x14;
    pub const DISPLAYA: u16 = 0x1;
    pub const DISPLAYB: u16 = 0x16;
    pub const MIC_CONNECT: u16 = 0x30;
    pub const MIC_TOGGLE: u16 = 0x36;
    pub const DISPLAY_DEVICES: u16 = 0x910;
    pub const SWITCH_TO_STREAM_CONNECTION: u16 = 0x34;
}

/// Path of the CTRL endpoint.
pub fn request_path(target: Target) -> &'static str {
    match target {
        Target::Ps4_8 | Target::Ps4_9 => "/sce/rp/session/ctrl",
        t if t.is_ps5() => "/sie/ps5/rp/sess/ctrl",
        _ => "/sie/ps4/rp/sess/ctrl",
    }
}

/// Generate a random client device id with the same 10-byte prefix and 6-byte
/// zero suffix that chiaki/the official client use.
pub fn generate_did() -> Result<[u8; RP_DID_SIZE]> {
    let mut did = [0u8; RP_DID_SIZE];
    let prefix: [u8; 10] = [0x00, 0x18, 0x00, 0x00, 0x00, 0x07, 0x00, 0x40, 0x00, 0x80];
    did[..prefix.len()].copy_from_slice(&prefix);
    let random_len = RP_DID_SIZE - prefix.len() - 6;
    kairo_crypto::random_bytes(&mut did[prefix.len()..prefix.len() + random_len])?;
    // Last 6 bytes stay zero (chiaki's did_suffix).
    Ok(did)
}

/// Result of building the CTRL handshake request.
#[derive(Debug, Clone)]
pub struct HandshakeRequest {
    pub request: String,
    /// Value of the local crypt counter after the handshake fields.
    pub next_local_counter: u64,
}

/// Build the CTRL handshake request (encrypting its header fields).
pub fn build_handshake_request(
    target: Target,
    hostname: &str,
    port: u16,
    rpcrypt: &Rpcrypt,
    regist_key: &[u8; 16],
    did: &[u8; RP_DID_SIZE],
    video_profile: &VideoProfile,
) -> Result<HandshakeRequest> {
    let rp_version = target.rp_version().ok_or(Error::InvalidData)?;
    let b64 = |data: &[u8]| base64::engine::general_purpose::STANDARD.encode(data);

    let mut counter = 0u64;
    let auth_enc = rpcrypt.encrypt(counter, regist_key)?;
    counter += 1;
    let did_enc = rpcrypt.encrypt(counter, did)?;
    counter += 1;
    // The C string includes its NUL terminator in the encrypted data.
    let mut ostype = SESSION_OSTYPE.as_bytes().to_vec();
    ostype.push(0);
    let ostype_enc = rpcrypt.encrypt(counter, &ostype)?;
    counter += 1;

    let mut extra = String::new();
    let have_bitrate = target >= Target::Ps4_10;
    if have_bitrate {
        let bitrate_enc = rpcrypt.encrypt(counter, &[0u8; 4])?;
        counter += 1;
        extra.push_str(&format!("RP-StartBitrate: {}\r\n", b64(&bitrate_enc)));
    }
    if target.is_ps5() {
        let streaming_type: u32 = match video_profile.codec {
            Codec::H265 => 2,
            Codec::H265Hdr => 3,
            Codec::H264 => 1,
        };
        let streaming_type_enc = rpcrypt.encrypt(counter, &streaming_type.to_le_bytes())?;
        counter += 1;
        extra.push_str(&format!(
            "RP-StreamingType: {}\r\n",
            b64(&streaming_type_enc)
        ));
    }

    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}:{}\r\nUser-Agent: remoteplay Windows\r\nConnection: keep-alive\r\nContent-Length: 0\r\nRP-Auth: {}\r\nRP-Version: {}\r\nRP-Did: {}\r\nRP-ControllerType: 3\r\nRP-ClientType: 11\r\nRP-OSType: {}\r\nRP-ConPath: 1\r\n{}{}",
        request_path(target),
        hostname,
        port,
        b64(&auth_enc),
        rp_version,
        b64(&did_enc),
        b64(&ostype_enc),
        if target.is_ps5() {
            "RP-PadProcNo: 3\r\n"
        } else {
            ""
        },
        extra,
    ) + "\r\n";
    Ok(HandshakeRequest {
        request,
        next_local_counter: counter,
    })
}

/// Encode one CTRL message. `counter` is the local crypt counter to use for
/// the payload; the counter is not incremented here (empty payloads are sent
/// unencrypted and do not consume a counter).
pub fn encode_message(
    rpcrypt: &Rpcrypt,
    counter: u64,
    msg_type: u16,
    payload: &[u8],
) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(&msg_type.to_be_bytes());
    out.extend_from_slice(&0u16.to_be_bytes());
    if !payload.is_empty() {
        let mut enc = payload.to_vec();
        rpcrypt.encrypt_in_place(counter, &mut enc);
        out.extend_from_slice(&enc);
    }
    Ok(out)
}

/// Parse an 8-byte CTRL message header: `(payload_len, msg_type)`.
pub fn parse_header(header: &[u8]) -> Result<(u32, u16)> {
    if header.len() < 8 {
        return Err(Error::BufferTooSmall);
    }
    let len = u32::from_be_bytes(header[0..4].try_into().unwrap());
    let msg_type = u16::from_be_bytes(header[4..6].try_into().unwrap());
    Ok((len, msg_type))
}

/// Decrypt a received CTRL payload in place (if non-empty).
pub fn decrypt_payload(rpcrypt: &Rpcrypt, counter: u64, payload: &mut [u8]) {
    if !payload.is_empty() {
        rpcrypt.decrypt_in_place(counter, payload);
    }
}

/// Parse a SESSION_ID message payload.
///
/// The payload starts with a 0x4a marker byte, followed by 24..=79
/// alphanumeric characters. Returns the session id or an error if the payload
/// is malformed (the caller should then use [`fallback_session_id`]).
pub fn parse_session_id(payload: &[u8]) -> Result<String> {
    if payload.len() < 2 {
        return Err(Error::InvalidData);
    }
    let body = &payload[1..];
    if body.len() < 24 || body.len() >= 79 {
        return Err(Error::InvalidData);
    }
    if !body.iter().all(|c| c.is_ascii_alphanumeric()) {
        return Err(Error::InvalidData);
    }
    Ok(String::from_utf8(body.to_vec())?)
}

/// Generate a fallback session id (used when the console's SESSION_ID message
/// is missing or malformed): seconds since the Unix epoch followed by 64
/// base64 characters of randomness.
pub fn fallback_session_id() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut random = [0u8; 48];
    let _ = kairo_crypto::random_bytes(&mut random);
    format!(
        "{}{}",
        secs,
        base64::engine::general_purpose::STANDARD.encode(random)
    )
}

/// The "login state" carried by a LOGIN message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginState {
    Success,
    PinIncorrect,
    Other(u8),
}

impl LoginState {
    pub fn from_byte(b: u8) -> Self {
        match b {
            0 => LoginState::Success,
            1 => LoginState::PinIncorrect,
            other => LoginState::Other(other),
        }
    }
}

/// A decoded CTRL message (payload already decrypted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CtrlMessage {
    SessionId(Vec<u8>),
    HeartbeatReq,
    LoginPinReq,
    Login(LoginState),
    DisplayA(Vec<u8>),
    DisplayB(Vec<u8>),
    SwitchToStreamConnection,
    KeyboardOpen(Vec<u8>),
    KeyboardClose,
    KeyboardTextChange(Vec<u8>),
    Other { msg_type: u16, payload: Vec<u8> },
}

/// Classify a decrypted CTRL message.
pub fn classify_message(msg_type: u16, payload: Vec<u8>) -> CtrlMessage {
    match msg_type {
        msg_type::SESSION_ID => CtrlMessage::SessionId(payload),
        msg_type::HEARTBEAT_REQ => CtrlMessage::HeartbeatReq,
        msg_type::LOGIN_PIN_REQ => CtrlMessage::LoginPinReq,
        msg_type::LOGIN => CtrlMessage::Login(LoginState::from_byte(
            payload.first().copied().unwrap_or(0xff),
        )),
        msg_type::DISPLAYA => CtrlMessage::DisplayA(payload),
        msg_type::DISPLAYB => CtrlMessage::DisplayB(payload),
        msg_type::SWITCH_TO_STREAM_CONNECTION => CtrlMessage::SwitchToStreamConnection,
        msg_type::KEYBOARD_OPEN => CtrlMessage::KeyboardOpen(payload),
        msg_type::KEYBOARD_CLOSE_REMOTE => CtrlMessage::KeyboardClose,
        msg_type::KEYBOARD_TEXT_CHANGE_RES => CtrlMessage::KeyboardTextChange(payload),
        _ => CtrlMessage::Other { msg_type, payload },
    }
}

/// One outbound CTRL message to send (type + plaintext payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outgoing {
    pub msg_type: u16,
    pub payload: Vec<u8>,
}

impl Outgoing {
    pub fn new(msg_type: u16, payload: Vec<u8>) -> Self {
        Self { msg_type, payload }
    }

    pub fn empty(msg_type: u16) -> Self {
        Self {
            msg_type,
            payload: Vec::new(),
        }
    }
}

/// The message sequence chiaki sends once the session id has been received.
pub fn enable_features(enable_dualsense: bool, enable_keyboard: bool) -> Vec<Outgoing> {
    let mut out = Vec::new();
    if enable_dualsense {
        out.push(Outgoing::new(
            msg_type::ENABLE_DUALSENSE_FEATURES,
            vec![0x00, 0x40, 0x00],
        ));
        out.push(Outgoing::new(
            0x11,
            vec![
                0xa0, 0xab, 0x51, 0xbd, 0xd1, 0x7e, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0x00,
                0x00, 0x00,
            ],
        ));
    }
    if enable_keyboard {
        out.push(Outgoing::new(
            msg_type::KEYBOARD_ENABLE,
            vec![
                0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x05, 0xae, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00,
            ],
        ));
        out.push(Outgoing::new(msg_type::KEYBOARD_ENABLE_TOGGLE, vec![1]));
    }
    out.push(toggle_microphone(false));
    out.push(toggle_microphone(false));
    out.push(Outgoing::new(msg_type::DISPLAY_DEVICES, vec![0, 0, 0, 0]));
    out
}

/// Reply to a LOGIN_PIN_REQ: send the 8-digit PIN as ASCII text.
pub fn login_pin_reply(pin: &str) -> Outgoing {
    Outgoing::new(msg_type::LOGIN_PIN_REP, pin.as_bytes().to_vec())
}

/// Ask the console to go to the home screen.
pub fn go_home() -> Outgoing {
    let mut payload = vec![0u8; 16];
    payload[0] = 0x00;
    payload[1] = 0xff;
    Outgoing::new(msg_type::GO_HOME, payload)
}

/// Toggle microphone mute state.
pub fn toggle_microphone(muted: bool) -> Outgoing {
    Outgoing::new(
        msg_type::MIC_TOGGLE,
        vec![0, 1, if muted { 0 } else { 1 }, 89],
    )
}

/// Connect the microphone.
pub fn connect_microphone() -> Outgoing {
    Outgoing::new(msg_type::MIC_CONNECT, vec![0, 0])
}

#[cfg(test)]
mod tests {
    use super::*;
    use kairo_crypto::Rpcrypt;

    fn test_rpcrypt() -> Rpcrypt {
        let nonce = [0x11u8; 16];
        let morning = [0x22u8; 16];
        Rpcrypt::init_auth(Target::Ps4_10, &nonce, &morning).unwrap()
    }

    #[test]
    fn handshake_request_fields_and_counters() {
        let rp = test_rpcrypt();
        let key = [0xab; 16];
        let did = [0xcd; 32];
        let profile = VideoProfile::default();
        let req = build_handshake_request(
            Target::Ps4_10,
            "192.168.1.5",
            9295,
            &rp,
            &key,
            &did,
            &profile,
        )
        .unwrap();
        assert_eq!(req.next_local_counter, 4); // auth, did, ostype, bitrate
        assert!(
            req.request
                .starts_with("GET /sie/ps4/rp/sess/ctrl HTTP/1.1\r\nHost: 192.168.1.5:9295\r\n")
        );
        assert!(req.request.contains("RP-ControllerType: 3\r\n"));
        assert!(req.request.contains("RP-ClientType: 11\r\n"));
        assert!(req.request.contains("RP-ConPath: 1\r\n"));
        assert!(req.request.contains("RP-StartBitrate: "));
        assert!(!req.request.contains("RP-StreamingType"));
        assert!(!req.request.contains("RP-PadProcNo"));
        assert!(req.request.ends_with("\r\n\r\n"));

        // RP-Auth decrypts (counter 0) back to the regist key.
        let auth = req
            .request
            .lines()
            .find_map(|l| l.strip_prefix("RP-Auth: "))
            .unwrap();
        let enc = base64::engine::general_purpose::STANDARD
            .decode(auth)
            .unwrap();
        assert_eq!(rp.decrypt(0, &enc).unwrap(), key);

        // RP-OSType decrypts (counter 2) to "Win10.0.0\0".
        let ostype = req
            .request
            .lines()
            .find_map(|l| l.strip_prefix("RP-OSType: "))
            .unwrap();
        let enc = base64::engine::general_purpose::STANDARD
            .decode(ostype)
            .unwrap();
        assert_eq!(rp.decrypt(2, &enc).unwrap(), b"Win10.0.0\0");

        // Bitrate (counter 3) decrypts to four zero bytes.
        let br = req
            .request
            .lines()
            .find_map(|l| l.strip_prefix("RP-StartBitrate: "))
            .unwrap();
        let enc = base64::engine::general_purpose::STANDARD
            .decode(br)
            .unwrap();
        assert_eq!(rp.decrypt(3, &enc).unwrap(), vec![0u8; 4]);
    }

    #[test]
    fn ps5_handshake_has_padproc_and_streaming_type() {
        let rp = Rpcrypt::init_auth(Target::Ps5_1, &[1u8; 16], &[2u8; 16]).unwrap();
        let profile = VideoProfile {
            codec: Codec::H265,
            ..VideoProfile::default()
        };
        let req = build_handshake_request(
            Target::Ps5_1,
            "10.0.0.2",
            9295,
            &rp,
            &[0u8; 16],
            &[0u8; 32],
            &profile,
        )
        .unwrap();
        assert_eq!(req.next_local_counter, 5);
        assert!(
            req.request
                .starts_with("GET /sie/ps5/rp/sess/ctrl HTTP/1.1\r\n")
        );
        assert!(req.request.contains("RP-PadProcNo: 3\r\n"));
        let st = req
            .request
            .lines()
            .find_map(|l| l.strip_prefix("RP-StreamingType: "))
            .unwrap();
        let enc = base64::engine::general_purpose::STANDARD
            .decode(st)
            .unwrap();
        assert_eq!(rp.decrypt(4, &enc).unwrap(), 2u32.to_le_bytes());
    }

    #[test]
    fn message_framing_roundtrip() {
        let rp = test_rpcrypt();
        let payload = b"hello ctrl";
        let raw = encode_message(&rp, 7, msg_type::LOGIN_PIN_REP, payload).unwrap();
        assert_eq!(raw.len(), 8 + payload.len());
        let (len, ty) = parse_header(&raw[..8]).unwrap();
        assert_eq!(len as usize, payload.len());
        assert_eq!(ty, msg_type::LOGIN_PIN_REP);
        assert_ne!(&raw[8..], payload); // encrypted
        let mut dec = raw[8..].to_vec();
        decrypt_payload(&rp, 7, &mut dec);
        assert_eq!(&dec, payload);
        // Empty payload is not encrypted.
        let raw = encode_message(&rp, 0, msg_type::HEARTBEAT_REP, &[]).unwrap();
        assert_eq!(raw, vec![0, 0, 0, 0, 0x01, 0xfe, 0, 0]);
    }

    #[test]
    fn session_id_parsing() {
        let id = "aB3dE5fG7hI9jK1lM3nO5pQ7rS9tU1vW";
        let mut payload = vec![0x4a];
        payload.extend_from_slice(id.as_bytes());
        assert_eq!(parse_session_id(&payload).unwrap(), id);
        // Too short / invalid characters / missing marker is skipped.
        assert!(parse_session_id(&[0x4a, b'a', b'b']).is_err());
        let mut bad = payload.clone();
        bad[5] = b'!';
        assert!(parse_session_id(&bad).is_err());
        // The marker byte itself is skipped, not validated.
        let mut other = payload.clone();
        other[0] = 0x00;
        assert_eq!(parse_session_id(&other).unwrap(), id);
        let fallback = fallback_session_id();
        assert!(fallback.len() >= 64 && fallback.len() < 80);
    }

    #[test]
    fn feature_messages() {
        let msgs = enable_features(true, true);
        let types: Vec<u16> = msgs.iter().map(|m| m.msg_type).collect();
        assert_eq!(
            types,
            vec![
                msg_type::ENABLE_DUALSENSE_FEATURES,
                0x11,
                msg_type::KEYBOARD_ENABLE,
                msg_type::KEYBOARD_ENABLE_TOGGLE,
                msg_type::MIC_TOGGLE,
                msg_type::MIC_TOGGLE,
                msg_type::DISPLAY_DEVICES,
            ]
        );
        assert_eq!(msgs[0].payload, vec![0x00, 0x40, 0x00]);
        assert_eq!(msgs[1].payload.len(), 16);
        assert_eq!(msgs[4].payload, vec![0, 1, 1, 89]);
        assert_eq!(enable_features(false, false).len(), 3);
        assert_eq!(login_pin_reply("12345678").payload, b"12345678");
        assert_eq!(
            classify_message(msg_type::LOGIN, vec![1]),
            CtrlMessage::Login(LoginState::PinIncorrect)
        );
        assert_eq!(
            classify_message(msg_type::LOGIN, vec![0]),
            CtrlMessage::Login(LoginState::Success)
        );
    }
}
