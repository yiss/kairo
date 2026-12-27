//! Minimal protobuf codec for the `tkproto.TakionMessage` schema.
//!
//! The Takion data channel carries protobuf messages (schema in chiaki-ng's
//! `lib/protobuf/takion.proto`). Only the messages used by a streaming client
//! are modelled here; unknown fields and unknown payload types are skipped
//! gracefully. Hand-written wire encoding keeps the crate dependency-free
//! and gives exact control over what goes on the wire.

use kairo_core::{Error, Result};

// ---------------------------------------------------------------------------
// Wire primitives
// ---------------------------------------------------------------------------

/// Protobuf wire types.
pub const WIRE_VARINT: u8 = 0;
pub const WIRE_FIXED64: u8 = 1;
pub const WIRE_BYTES: u8 = 2;
pub const WIRE_FIXED32: u8 = 5;

/// A decoded protobuf value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Varint(u64),
    Fixed64(u64),
    Bytes(Vec<u8>),
    Fixed32(u32),
}

impl Value {
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Value::Varint(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_u32(&self) -> Option<u32> {
        self.as_u64().and_then(|v| u32::try_from(v).ok())
    }

    pub fn as_bool(&self) -> Option<bool> {
        self.as_u64().map(|v| v != 0)
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Value::Bytes(b) => Some(b),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        self.as_bytes().and_then(|b| std::str::from_utf8(b).ok())
    }

    pub fn as_f32(&self) -> Option<f32> {
        match self {
            Value::Fixed32(v) => Some(f32::from_bits(*v)),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Fixed64(v) => Some(f64::from_bits(*v)),
            _ => None,
        }
    }
}

/// Decode all fields of a protobuf message (in wire order).
pub fn parse_fields(mut buf: &[u8]) -> Result<Vec<(u32, Value)>> {
    let mut fields = Vec::new();
    while !buf.is_empty() {
        let (tag, rest) = read_varint(buf)?;
        buf = rest;
        let field_number = (tag >> 3) as u32;
        let wire_type = (tag & 7) as u8;
        if field_number == 0 {
            return Err(Error::InvalidData);
        }
        let value = match wire_type {
            WIRE_VARINT => {
                let (v, rest) = read_varint(buf)?;
                buf = rest;
                Value::Varint(v)
            }
            WIRE_FIXED64 => {
                if buf.len() < 8 {
                    return Err(Error::BufferTooSmall);
                }
                let v = u64::from_le_bytes(buf[..8].try_into().unwrap());
                buf = &buf[8..];
                Value::Fixed64(v)
            }
            WIRE_BYTES => {
                let (len, rest) = read_varint(buf)?;
                buf = rest;
                let len = usize::try_from(len).map_err(|_| Error::InvalidData)?;
                if buf.len() < len {
                    return Err(Error::BufferTooSmall);
                }
                let v = buf[..len].to_vec();
                buf = &buf[len..];
                Value::Bytes(v)
            }
            WIRE_FIXED32 => {
                if buf.len() < 4 {
                    return Err(Error::BufferTooSmall);
                }
                let v = u32::from_le_bytes(buf[..4].try_into().unwrap());
                buf = &buf[4..];
                Value::Fixed32(v)
            }
            _ => return Err(Error::InvalidData),
        };
        fields.push((field_number, value));
    }
    Ok(fields)
}

fn read_varint(buf: &[u8]) -> Result<(u64, &[u8])> {
    let mut result = 0u64;
    for (i, &b) in buf.iter().enumerate().take(10) {
        result |= ((b & 0x7f) as u64) << (7 * i);
        if b & 0x80 == 0 {
            return Ok((result, &buf[i + 1..]));
        }
    }
    Err(Error::InvalidData)
}

pub fn field(fields: &[(u32, Value)], number: u32) -> Option<&Value> {
    fields.iter().find(|(n, _)| *n == number).map(|(_, v)| v)
}

pub fn all_fields(fields: &[(u32, Value)], number: u32) -> impl Iterator<Item = &Value> {
    fields
        .iter()
        .filter(move |(n, _)| *n == number)
        .map(|(_, v)| v)
}

/// Protobuf encoder writing into a `Vec<u8>`.
#[derive(Debug, Default)]
pub struct Encoder {
    buf: Vec<u8>,
}

impl Encoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    pub fn bytes(&self) -> &[u8] {
        &self.buf
    }

    pub fn write_varint(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.buf.push((v as u8) | 0x80);
            v >>= 7;
        }
        self.buf.push(v as u8);
    }

    pub fn write_tag(&mut self, number: u32, wire_type: u8) {
        self.write_varint(((number as u64) << 3) | wire_type as u64);
    }

    pub fn varint_field(&mut self, number: u32, v: u64) {
        self.write_tag(number, WIRE_VARINT);
        self.write_varint(v);
    }

    pub fn bool_field(&mut self, number: u32, v: bool) {
        self.varint_field(number, v as u64);
    }

    pub fn bytes_field(&mut self, number: u32, data: &[u8]) {
        self.write_tag(number, WIRE_BYTES);
        self.write_varint(data.len() as u64);
        self.buf.extend_from_slice(data);
    }

    pub fn string_field(&mut self, number: u32, s: &str) {
        self.bytes_field(number, s.as_bytes());
    }

    pub fn message_field(&mut self, number: u32, message: &[u8]) {
        self.bytes_field(number, message);
    }

    pub fn fixed32_field(&mut self, number: u32, v: u32) {
        self.write_tag(number, WIRE_FIXED32);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn fixed64_field(&mut self, number: u32, v: u64) {
        self.write_tag(number, WIRE_FIXED64);
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn float_field(&mut self, number: u32, v: f32) {
        self.fixed32_field(number, v.to_bits());
    }

    pub fn double_field(&mut self, number: u32, v: f64) {
        self.fixed64_field(number, v.to_bits());
    }
}

// ---------------------------------------------------------------------------
// tkproto.TakionMessage
// ---------------------------------------------------------------------------

/// `TakionMessage.PayloadType` values.
pub mod msg_type {
    pub const BIG: u32 = 0;
    pub const BANG: u32 = 1;
    pub const INFO: u32 = 2;
    pub const HEARTBEAT: u32 = 3;
    pub const PACKETLOSS: u32 = 4;
    pub const CORRUPTFRAME: u32 = 5;
    pub const CURSOR: u32 = 6;
    pub const TIMER: u32 = 7;
    pub const DISCONNECT: u32 = 8;
    pub const LOG: u32 = 9;
    pub const HEADERREQUEST: u32 = 10;
    pub const DEBUG: u32 = 11;
    pub const SENKUSHA: u32 = 12;
    pub const STREAMINFO: u32 = 13;
    pub const STREAMINFOACK: u32 = 14;
    pub const XMBCOMMAND: u32 = 15;
    pub const CONNECTIONQUALITY: u32 = 16;
    pub const CLIENTMETRIC: u32 = 17;
    pub const PLAYTIMELEFT: u32 = 18;
    pub const SERVERMESSAGE: u32 = 19;
    pub const FPSCHANGE: u32 = 20;
    pub const CONTROLLERCONNECTION: u32 = 21;
    pub const CLIENTINFO: u32 = 22;
    pub const VIDEOCAPTURE: u32 = 23;
    pub const AUDIOCAPTURE: u32 = 24;
    pub const IDRREQUEST: u32 = 25;
    pub const GKTRACE: u32 = 26;
    pub const PERIODICTIMESTAMP: u32 = 27;
    pub const SERVERSETTINGS: u32 = 28;
    pub const DIRECTMESSAGE: u32 = 29;
    pub const MICCONNECTION: u32 = 30;
    pub const TAKIONPROTOCOLREQUEST: u32 = 31;
    pub const TAKIONPROTOCOLREQUESTACK: u32 = 32;
}

/// `ControllerConnectionPayload.ControllerType`.
pub mod controller_type {
    pub const NOTSET: u32 = 0;
    pub const DUALSHOCK3: u32 = 1;
    pub const DUALSHOCK4: u32 = 2;
    pub const VITA: u32 = 3;
    pub const XINPUT: u32 = 4;
    pub const MOBILE: u32 = 5;
    pub const DUALSENSE: u32 = 6;
    pub const VR2SENSE: u32 = 7;
}

/// `SenkushaPayload.Command`.
pub mod senkusha_command {
    pub const ECHO_COMMAND: u32 = 0;
    pub const MTU_COMMAND: u32 = 1;
    pub const BANDWIDTH_COMMAND: u32 = 3;
    pub const CLIENT_MTU_COMMAND: u32 = 4;
}

/// Decoded `BangPayload` (field 3 of `BANG`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BangPayload {
    pub server_version: u32,
    pub token: u32,
    pub encrypted_key_accepted: bool,
    pub version_accepted: bool,
    pub session_key: String,
    pub server_version_string: Option<String>,
    pub ecdh_pub_key: Vec<u8>,
    pub ecdh_sig: Vec<u8>,
}

/// `ResolutionPayload`: one video resolution and its SPS/PPS header.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolutionPayload {
    pub width: u32,
    pub height: u32,
    pub video_header: Vec<u8>,
}

/// `StreamInfoPayload` (field 15 of `STREAMINFO`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamInfoPayload {
    pub resolutions: Vec<ResolutionPayload>,
    pub audio_header: Vec<u8>,
    pub start_timeout: Option<u32>,
    pub afk_timeout: Option<u32>,
    pub afk_timeout_disconnect: Option<u32>,
    pub congestion_control_interval: Option<u32>,
}

/// `ConnectionQualityPayload` (field 17 of `CONNECTIONQUALITY`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ConnectionQualityPayload {
    pub target_bitrate: Option<u32>,
    pub upstream_bitrate: Option<u32>,
    pub upstream_loss: Option<f32>,
    pub disable_upstream_audio: Option<bool>,
    pub rtt: Option<f64>,
    pub loss: Option<u64>,
}

/// `InfoPayload` (field 4 of `INFO`), sent by the console after BIG.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InfoPayload {
    pub effective_bw: u32,
    pub bitrate: u32,
    pub min_bitrate: u32,
    pub target_bitrate: u32,
    pub corrupt_frame_freq: u32,
    pub mtu: u32,
    pub fps: u32,
    pub monitor_interval: u32,
    pub ext_overhead: u32,
    pub int_overhead: u32,
    pub timeout_interval: u32,
    pub min_resume_quality: u32,
    pub min_fps: u32,
}

/// `SenkushaMtuCommand` (field 3 of `SenkushaPayload`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SenkushaMtuCommand {
    pub id: u32,
    pub mtu_req: u32,
    pub mtu_sent: Option<u32>,
    pub num: Option<u32>,
}

/// `SenkushaClientMtuCommand` (field 5 of `SenkushaPayload`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SenkushaClientMtuCommand {
    pub id: u32,
    pub mtu_req: u32,
    pub state: bool,
    pub mtu_down: Option<u32>,
}

/// `SenkushaPayload` (field 14 of `SENKUSHA`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SenkushaPayload {
    pub command: u32,
    pub echo_state: Option<bool>,
    pub mtu_command: Option<SenkushaMtuCommand>,
    pub client_mtu_command: Option<SenkushaClientMtuCommand>,
}

/// A decoded `TakionMessage` payload.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Big,
    Bang(BangPayload),
    Info(InfoPayload),
    Heartbeat,
    PacketLoss {
        start: u32,
        end: u32,
        packets_received: u32,
    },
    CorruptFrame {
        start: u32,
        end: u32,
    },
    Disconnect {
        reason: String,
    },
    Senkusha(SenkushaPayload),
    StreamInfo(StreamInfoPayload),
    StreamInfoAck,
    ConnectionQuality(ConnectionQualityPayload),
    ControllerConnection {
        connected: bool,
        controller_type: u32,
    },
    ClientInfo {
        session_key: String,
        gcm_tag: Option<u32>,
        key_pos: Option<u32>,
    },
    IdrRequest,
    TakionProtocolRequest {
        versions: Vec<u32>,
    },
    TakionProtocolRequestAck {
        version: Option<u32>,
    },
    /// Any payload type we do not model (or a message without payload).
    Other(u32),
}

/// Decode a `TakionMessage` from protobuf bytes.
pub fn decode_message(buf: &[u8]) -> Result<Message> {
    let fields = parse_fields(buf)?;
    let msg_type = field(&fields, 1)
        .and_then(Value::as_u32)
        .ok_or(Error::InvalidData)?;
    let payload = match msg_type {
        msg_type::BIG => Message::Big,
        msg_type::BANG => {
            let sub = field(&fields, 3)
                .and_then(Value::as_bytes)
                .ok_or(Error::InvalidData)?;
            let f = parse_fields(sub)?;
            Message::Bang(BangPayload {
                server_version: field(&f, 1).and_then(Value::as_u32).unwrap_or(0),
                token: field(&f, 2).and_then(Value::as_u32).unwrap_or(0),
                encrypted_key_accepted: field(&f, 3).and_then(Value::as_bool).unwrap_or(false),
                version_accepted: field(&f, 4).and_then(Value::as_bool).unwrap_or(false),
                session_key: field(&f, 5)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                server_version_string: field(&f, 7).and_then(Value::as_str).map(str::to_string),
                ecdh_pub_key: field(&f, 8)
                    .and_then(Value::as_bytes)
                    .unwrap_or(&[])
                    .to_vec(),
                ecdh_sig: field(&f, 9)
                    .and_then(Value::as_bytes)
                    .unwrap_or(&[])
                    .to_vec(),
            })
        }
        msg_type::INFO => {
            let sub = field(&fields, 4).and_then(Value::as_bytes).unwrap_or(&[]);
            let f = parse_fields(sub)?;
            let g = |n| field(&f, n).and_then(Value::as_u32).unwrap_or(0);
            Message::Info(InfoPayload {
                effective_bw: g(1),
                bitrate: g(2),
                min_bitrate: g(3),
                target_bitrate: g(4),
                corrupt_frame_freq: g(5),
                mtu: g(6),
                fps: g(7),
                monitor_interval: g(8),
                ext_overhead: g(9),
                int_overhead: g(10),
                timeout_interval: g(11),
                min_resume_quality: g(12),
                min_fps: g(13),
            })
        }
        msg_type::HEARTBEAT => Message::Heartbeat,
        msg_type::PACKETLOSS => {
            let sub = field(&fields, 5).and_then(Value::as_bytes).unwrap_or(&[]);
            let f = parse_fields(sub)?;
            Message::PacketLoss {
                start: field(&f, 1).and_then(Value::as_u32).unwrap_or(0),
                end: field(&f, 2).and_then(Value::as_u32).unwrap_or(0),
                packets_received: field(&f, 3).and_then(Value::as_u32).unwrap_or(0),
            }
        }
        msg_type::CORRUPTFRAME => {
            let sub = field(&fields, 6).and_then(Value::as_bytes).unwrap_or(&[]);
            let f = parse_fields(sub)?;
            Message::CorruptFrame {
                start: field(&f, 1).and_then(Value::as_u32).unwrap_or(0),
                end: field(&f, 2).and_then(Value::as_u32).unwrap_or(0),
            }
        }
        msg_type::DISCONNECT => {
            let sub = field(&fields, 10).and_then(Value::as_bytes).unwrap_or(&[]);
            let f = parse_fields(sub)?;
            Message::Disconnect {
                reason: field(&f, 1)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            }
        }
        msg_type::SENKUSHA => {
            let sub = field(&fields, 14).and_then(Value::as_bytes).unwrap_or(&[]);
            let f = parse_fields(sub)?;
            let command = field(&f, 1).and_then(Value::as_u32).unwrap_or(0);
            let echo_state = field(&f, 2)
                .and_then(Value::as_bytes)
                .and_then(|b| parse_fields(b).ok())
                .and_then(|ef| field(&ef, 1).and_then(Value::as_bool));
            let mtu_command = field(&f, 3).and_then(Value::as_bytes).and_then(|b| {
                let mf = parse_fields(b).ok()?;
                Some(SenkushaMtuCommand {
                    id: field(&mf, 1).and_then(Value::as_u32).unwrap_or(0),
                    mtu_req: field(&mf, 2).and_then(Value::as_u32).unwrap_or(0),
                    mtu_sent: field(&mf, 3).and_then(Value::as_u32),
                    num: field(&mf, 4).and_then(Value::as_u32),
                })
            });
            let client_mtu_command = field(&f, 5).and_then(Value::as_bytes).and_then(|b| {
                let mf = parse_fields(b).ok()?;
                Some(SenkushaClientMtuCommand {
                    id: field(&mf, 1).and_then(Value::as_u32).unwrap_or(0),
                    mtu_req: field(&mf, 2).and_then(Value::as_u32).unwrap_or(0),
                    state: field(&mf, 3).and_then(Value::as_bool).unwrap_or(false),
                    mtu_down: field(&mf, 4).and_then(Value::as_u32),
                })
            });
            Message::Senkusha(SenkushaPayload {
                command,
                echo_state,
                mtu_command,
                client_mtu_command,
            })
        }
        msg_type::STREAMINFO => {
            let sub = field(&fields, 15).and_then(Value::as_bytes).unwrap_or(&[]);
            let f = parse_fields(sub)?;
            let mut resolutions = Vec::new();
            for v in all_fields(&f, 1) {
                if let Some(bytes) = v.as_bytes() {
                    let rf = parse_fields(bytes)?;
                    resolutions.push(ResolutionPayload {
                        width: field(&rf, 1).and_then(Value::as_u32).unwrap_or(0),
                        height: field(&rf, 2).and_then(Value::as_u32).unwrap_or(0),
                        video_header: field(&rf, 3)
                            .and_then(Value::as_bytes)
                            .unwrap_or(&[])
                            .to_vec(),
                    });
                }
            }
            Message::StreamInfo(StreamInfoPayload {
                resolutions,
                audio_header: field(&f, 2)
                    .and_then(Value::as_bytes)
                    .unwrap_or(&[])
                    .to_vec(),
                start_timeout: field(&f, 3).and_then(Value::as_u32),
                afk_timeout: field(&f, 4).and_then(Value::as_u32),
                afk_timeout_disconnect: field(&f, 5).and_then(Value::as_u32),
                congestion_control_interval: field(&f, 6).and_then(Value::as_u32),
            })
        }
        msg_type::STREAMINFOACK => Message::StreamInfoAck,
        msg_type::CONNECTIONQUALITY => {
            let sub = field(&fields, 17).and_then(Value::as_bytes).unwrap_or(&[]);
            let f = parse_fields(sub)?;
            Message::ConnectionQuality(ConnectionQualityPayload {
                target_bitrate: field(&f, 1).and_then(Value::as_u32),
                upstream_bitrate: field(&f, 2).and_then(Value::as_u32),
                upstream_loss: field(&f, 3).and_then(Value::as_f32),
                disable_upstream_audio: field(&f, 4).and_then(Value::as_bool),
                rtt: field(&f, 5).and_then(Value::as_f64),
                loss: field(&f, 6).and_then(Value::as_u64),
            })
        }
        msg_type::CONTROLLERCONNECTION => {
            let sub = field(&fields, 22).and_then(Value::as_bytes).unwrap_or(&[]);
            let f = parse_fields(sub)?;
            Message::ControllerConnection {
                connected: field(&f, 2).and_then(Value::as_bool).unwrap_or(false),
                controller_type: field(&f, 3).and_then(Value::as_u32).unwrap_or(0),
            }
        }
        msg_type::CLIENTINFO => {
            let sub = field(&fields, 23).and_then(Value::as_bytes).unwrap_or(&[]);
            let f = parse_fields(sub)?;
            Message::ClientInfo {
                session_key: field(&f, 1)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                gcm_tag: field(&f, 2).and_then(Value::as_u32),
                key_pos: field(&f, 3).and_then(Value::as_u32),
            }
        }
        msg_type::IDRREQUEST => Message::IdrRequest,
        msg_type::TAKIONPROTOCOLREQUEST => {
            let sub = field(&fields, 31).and_then(Value::as_bytes).unwrap_or(&[]);
            let f = parse_fields(sub)?;
            let mut versions = Vec::new();
            for v in all_fields(&f, 1) {
                match v {
                    Value::Varint(n) => versions.push(*n as u32),
                    Value::Bytes(b) => {
                        // Accept packed encoding too.
                        let mut slice = b.as_slice();
                        while let Ok((n, rest)) = read_varint(slice) {
                            versions.push(n as u32);
                            slice = rest;
                        }
                    }
                    _ => {}
                }
            }
            Message::TakionProtocolRequest { versions }
        }
        msg_type::TAKIONPROTOCOLREQUESTACK => {
            let sub = field(&fields, 32).and_then(Value::as_bytes).unwrap_or(&[]);
            let f = parse_fields(sub)?;
            Message::TakionProtocolRequestAck {
                version: field(&f, 1).and_then(Value::as_u32),
            }
        }
        other => Message::Other(other),
    };
    Ok(payload)
}

// ---------------------------------------------------------------------------
// Encoders
// ---------------------------------------------------------------------------

fn wrap(msg_type: u32, payload_field: Option<(u32, Vec<u8>)>) -> Vec<u8> {
    let mut e = Encoder::new();
    e.varint_field(1, msg_type as u64);
    if let Some((number, bytes)) = payload_field {
        e.message_field(number, &bytes);
    }
    e.into_bytes()
}

/// Encode `BIG` (payload field 2).
pub fn encode_big(
    client_version: u32,
    session_key: &str,
    launch_spec_b64: &str,
    ecdh_pub_key: &[u8],
    ecdh_sig: &[u8],
) -> Vec<u8> {
    let mut p = Encoder::new();
    p.varint_field(1, client_version as u64);
    p.string_field(2, session_key);
    p.string_field(3, launch_spec_b64);
    p.bytes_field(4, &[0, 0, 0, 0]);
    p.bytes_field(5, ecdh_pub_key);
    p.bytes_field(6, ecdh_sig);
    wrap(msg_type::BIG, Some((2, p.into_bytes())))
}

/// Encode `HEARTBEAT`.
pub fn encode_heartbeat() -> Vec<u8> {
    wrap(msg_type::HEARTBEAT, None)
}

/// Encode `STREAMINFOACK`.
pub fn encode_streaminfo_ack() -> Vec<u8> {
    wrap(msg_type::STREAMINFOACK, None)
}

/// Encode `IDRREQUEST`.
pub fn encode_idr_request() -> Vec<u8> {
    wrap(msg_type::IDRREQUEST, None)
}

/// Encode `CORRUPTFRAME` (payload field 6).
pub fn encode_corrupt_frame(start: u16, end: u16) -> Vec<u8> {
    let mut p = Encoder::new();
    p.varint_field(1, start as u64);
    p.varint_field(2, end as u64);
    wrap(msg_type::CORRUPTFRAME, Some((6, p.into_bytes())))
}

/// Encode `DISCONNECT` (payload field 10) with a reason string.
pub fn encode_disconnect(reason: &str) -> Vec<u8> {
    let mut p = Encoder::new();
    p.string_field(1, reason);
    wrap(msg_type::DISCONNECT, Some((10, p.into_bytes())))
}

/// Encode `CONTROLLERCONNECTION` (payload field 22).
pub fn encode_controller_connection(connected: bool, controller_type: u32) -> Vec<u8> {
    let mut p = Encoder::new();
    p.bool_field(2, connected);
    p.varint_field(3, controller_type as u64);
    wrap(msg_type::CONTROLLERCONNECTION, Some((22, p.into_bytes())))
}

/// Encode `STREAMINFO` (payload field 15) carrying only an audio header, as
/// sent by the client to enable microphone input.
pub fn encode_streaminfo_audio_only(audio_header: &[u8; 14]) -> Vec<u8> {
    let mut p = Encoder::new();
    p.bytes_field(2, audio_header);
    wrap(msg_type::STREAMINFO, Some((15, p.into_bytes())))
}

/// Encode `TAKIONPROTOCOLREQUEST` (payload field 31) with unpacked repeated
/// supported versions.
pub fn encode_takion_protocol_request(versions: &[u32]) -> Vec<u8> {
    let mut p = Encoder::new();
    for &v in versions {
        p.varint_field(1, v as u64);
    }
    wrap(msg_type::TAKIONPROTOCOLREQUEST, Some((31, p.into_bytes())))
}

/// Encode a `SENKUSHA` message (payload field 14) with an ECHO command.
pub fn encode_senkusha_echo(enable: bool) -> Vec<u8> {
    let mut echo = Encoder::new();
    echo.bool_field(1, enable);
    let mut p = Encoder::new();
    p.varint_field(1, senkusha_command::ECHO_COMMAND as u64);
    p.message_field(2, &echo.into_bytes());
    wrap(msg_type::SENKUSHA, Some((14, p.into_bytes())))
}

/// Encode a `SENKUSHA` message with a CLIENT_MTU_COMMAND (field 5).
pub fn encode_senkusha_client_mtu(
    id: u32,
    mtu_req: u32,
    state: bool,
    mtu_down: Option<u32>,
) -> Vec<u8> {
    let mut cmd = Encoder::new();
    cmd.varint_field(1, id as u64);
    cmd.varint_field(2, mtu_req as u64);
    cmd.bool_field(3, state);
    if let Some(down) = mtu_down {
        cmd.varint_field(4, down as u64);
    }
    let mut p = Encoder::new();
    p.varint_field(1, senkusha_command::CLIENT_MTU_COMMAND as u64);
    p.message_field(5, &cmd.into_bytes());
    wrap(msg_type::SENKUSHA, Some((14, p.into_bytes())))
}

/// Encode a `SENKUSHA` message with an MTU_COMMAND (field 3).
pub fn encode_senkusha_mtu(id: u32, mtu_req: u32, num: Option<u32>) -> Vec<u8> {
    let mut cmd = Encoder::new();
    cmd.varint_field(1, id as u64);
    cmd.varint_field(2, mtu_req as u64);
    if let Some(n) = num {
        cmd.varint_field(4, n as u64);
    }
    let mut p = Encoder::new();
    p.varint_field(1, senkusha_command::MTU_COMMAND as u64);
    p.message_field(3, &cmd.into_bytes());
    wrap(msg_type::SENKUSHA, Some((14, p.into_bytes())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_messages_match_nanopb_encoding() {
        assert_eq!(encode_heartbeat(), vec![0x08, 0x03]);
        assert_eq!(encode_streaminfo_ack(), vec![0x08, 0x0e]);
        assert_eq!(encode_idr_request(), vec![0x08, 0x19]);
    }

    #[test]
    fn big_roundtrip_fields() {
        let big = encode_big(9, "session-id", "bGF1bmNo", &[1, 2, 3], &[4; 32]);
        let f = parse_fields(&big).unwrap();
        assert_eq!(field(&f, 1).and_then(Value::as_u32), Some(0));
        let sub = parse_fields(field(&f, 2).and_then(Value::as_bytes).unwrap()).unwrap();
        assert_eq!(field(&sub, 1).and_then(Value::as_u32), Some(9));
        assert_eq!(field(&sub, 2).and_then(Value::as_str), Some("session-id"));
        assert_eq!(field(&sub, 3).and_then(Value::as_str), Some("bGF1bmNo"));
        assert_eq!(
            field(&sub, 4).and_then(Value::as_bytes),
            Some(&[0, 0, 0, 0][..])
        );
        assert_eq!(
            field(&sub, 5).and_then(Value::as_bytes),
            Some(&[1, 2, 3][..])
        );
        assert_eq!(
            field(&sub, 6).and_then(Value::as_bytes),
            Some(&[4u8; 32][..])
        );
    }

    #[test]
    fn decode_disconnect() {
        let raw = encode_disconnect("Client Disconnecting");
        assert_eq!(raw[0], 0x08);
        assert_eq!(raw[1], 0x08);
        assert_eq!(raw[2], 0x52); // field 10, wire type 2
        assert_eq!(
            decode_message(&raw).unwrap(),
            Message::Disconnect {
                reason: "Client Disconnecting".into()
            }
        );
    }

    #[test]
    fn decode_bang() {
        // Hand-assemble: type=1, bang_payload { server_version=9, token=7,
        // encrypted_key_accepted=1, version_accepted=1, session_key="abc",
        // ecdh_pub_key=[4,5,6], ecdh_sig=[7;32] }
        let mut bang = Encoder::new();
        bang.varint_field(1, 9);
        bang.varint_field(2, 7);
        bang.bool_field(3, true);
        bang.bool_field(4, true);
        bang.string_field(5, "abc");
        bang.bytes_field(8, &[4, 5, 6]);
        bang.bytes_field(9, &[7u8; 32]);
        let mut msg = Encoder::new();
        msg.varint_field(1, 1);
        msg.message_field(3, bang.bytes());
        let decoded = decode_message(msg.bytes()).unwrap();
        let Message::Bang(b) = decoded else {
            panic!("expected bang")
        };
        assert_eq!(b.server_version, 9);
        assert_eq!(b.token, 7);
        assert!(b.encrypted_key_accepted);
        assert!(b.version_accepted);
        assert_eq!(b.session_key, "abc");
        assert_eq!(b.ecdh_pub_key, vec![4, 5, 6]);
        assert_eq!(b.ecdh_sig, vec![7u8; 32]);
    }

    #[test]
    fn decode_streaminfo() {
        let mut res = Encoder::new();
        res.varint_field(1, 1920);
        res.varint_field(2, 1080);
        res.bytes_field(3, &[0, 0, 0, 1, 0x67]);
        let mut info = Encoder::new();
        info.message_field(1, res.bytes());
        info.bytes_field(2, &[2, 16, 0, 0, 0xbb, 0x80, 0, 0, 0x01, 0xe0, 0, 0, 0, 1]);
        let mut msg = Encoder::new();
        msg.varint_field(1, msg_type::STREAMINFO as u64);
        msg.message_field(15, info.bytes());
        let Message::StreamInfo(si) = decode_message(msg.bytes()).unwrap() else {
            panic!()
        };
        assert_eq!(si.resolutions.len(), 1);
        assert_eq!(si.resolutions[0].width, 1920);
        assert_eq!(si.resolutions[0].height, 1080);
        assert_eq!(si.resolutions[0].video_header, vec![0, 0, 0, 1, 0x67]);
        assert_eq!(si.audio_header.len(), 14);
    }

    #[test]
    fn decode_connection_quality() {
        let mut q = Encoder::new();
        q.varint_field(1, 15000);
        q.varint_field(2, 2000);
        q.float_field(3, 0.25);
        q.bool_field(4, true);
        q.double_field(5, 12.5);
        q.varint_field(6, 3);
        let mut msg = Encoder::new();
        msg.varint_field(1, msg_type::CONNECTIONQUALITY as u64);
        msg.message_field(17, q.bytes());
        let Message::ConnectionQuality(q) = decode_message(msg.bytes()).unwrap() else {
            panic!()
        };
        assert_eq!(q.target_bitrate, Some(15000));
        assert_eq!(q.upstream_bitrate, Some(2000));
        assert_eq!(q.upstream_loss, Some(0.25));
        assert_eq!(q.disable_upstream_audio, Some(true));
        assert_eq!(q.rtt, Some(12.5));
        assert_eq!(q.loss, Some(3));
    }

    #[test]
    fn decode_takion_protocol_messages() {
        let raw = encode_takion_protocol_request(&[9]);
        assert_eq!(
            decode_message(&raw).unwrap(),
            Message::TakionProtocolRequest { versions: vec![9] }
        );
        let mut ack = Encoder::new();
        ack.varint_field(1, 9);
        let mut msg = Encoder::new();
        msg.varint_field(1, msg_type::TAKIONPROTOCOLREQUESTACK as u64);
        msg.message_field(32, ack.bytes());
        assert_eq!(
            decode_message(msg.bytes()).unwrap(),
            Message::TakionProtocolRequestAck { version: Some(9) }
        );
    }

    #[test]
    fn unknown_fields_are_skipped() {
        let mut e = Encoder::new();
        e.varint_field(1, 3); // heartbeat
        e.varint_field(99, 12345);
        e.string_field(100, "future field");
        assert_eq!(decode_message(e.bytes()).unwrap(), Message::Heartbeat);
    }

    #[test]
    fn corrupt_frame_and_controller_roundtrip() {
        let raw = encode_corrupt_frame(5, 8);
        assert_eq!(
            decode_message(&raw).unwrap(),
            Message::CorruptFrame { start: 5, end: 8 }
        );
        let raw = encode_controller_connection(true, controller_type::DUALSENSE);
        assert_eq!(
            decode_message(&raw).unwrap(),
            Message::ControllerConnection {
                connected: true,
                controller_type: 6
            }
        );
    }
}
