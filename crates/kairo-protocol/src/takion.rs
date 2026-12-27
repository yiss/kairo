//! Takion: the UDP transport used for the Remote Play media stream (port
//! 9296 for the stream, 9297 for the Senkusha MTU probe).
//!
//! This module contains the packet-level codec: the Takion handshake
//! (INIT/INIT_ACK/COOKIE/COOKIE_ACK), control data messages with
//! acknowledgement, congestion/feedback packets and AV packet headers for
//! protocol versions 7, 9 (PS4) and 12 (PS5).
//!
//! Ported from chiaki-ng's `lib/src/takion.c` (AGPL-3.0-only-OpenSSL).

use kairo_core::{ControllerState, Error, Result};
use kairo_crypto::gkcrypt::{GKCRYPT_BLOCK_SIZE, GKCRYPT_GMAC_SIZE, GkCrypt, KeyState};

use crate::feedback;

/// Advertised receiver window credit.
pub const TAKION_A_RWND: u32 = 0x19000;
pub const TAKION_OUTBOUND_STREAMS: u16 = 0x64;
pub const TAKION_INBOUND_STREAMS: u16 = 0x64;
pub const TAKION_MESSAGE_HEADER_SIZE: usize = 0x10;
pub const TAKION_PACKET_BASE_TYPE_MASK: u8 = 0xf;
pub const TAKION_COOKIE_SIZE: usize = 0x20;
pub const TAKION_CONGESTION_PACKET_SIZE: usize = 0xf;
pub const TAKION_AV_REORDER_TIMEOUT_US: u64 = 16_000;

/// Base packet types (lower nibble of the first byte).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PacketType {
    Control = 0,
    FeedbackHistory = 1,
    Video = 2,
    Audio = 3,
    Handshake = 4,
    Congestion = 5,
    FeedbackState = 6,
    ClientInfo = 8,
}

impl PacketType {
    pub fn from_byte(b: u8) -> u8 {
        b & TAKION_PACKET_BASE_TYPE_MASK
    }

    /// Offset of the 4-byte GMAC inside a packet, if the packet is
    /// authenticated.
    pub const fn mac_offset(base_type: u8) -> Option<usize> {
        match base_type {
            0 => Some(5),
            2 | 3 => Some(0xa),
            5 => Some(7),
            _ => None,
        }
    }

    /// Offset of the 4-byte key position inside a packet, if present.
    pub const fn key_pos_offset(base_type: u8) -> Option<usize> {
        match base_type {
            0 => Some(0x9),
            2 | 3 => Some(0xe),
            5 => Some(0xb),
            _ => None,
        }
    }
}

/// Message chunk types carried inside CONTROL packets.
pub mod chunk_type {
    pub const DATA: u8 = 0;
    pub const INIT: u8 = 1;
    pub const INIT_ACK: u8 = 2;
    pub const DATA_ACK: u8 = 3;
    pub const COOKIE: u8 = 0xa;
    pub const COOKIE_ACK: u8 = 0xb;
}

/// Data types of Takion data messages (byte 8 of the data message payload).
pub mod data_type {
    pub const PROTOBUF: u8 = 0;
    pub const RUMBLE: u8 = 7;
    pub const PAD_INFO: u8 = 9;
    pub const TRIGGER_EFFECTS: u8 = 11;
}

/// Takion protocol version for a console generation.
pub fn protocol_version_for(is_ps5: bool) -> u8 {
    if is_ps5 { 12 } else { 9 }
}

/// Advance a local key position by the amount chiaki uses for `data_size`
/// bytes of payload (note: `n + n % 16`, not rounded up).
pub fn key_pos_advance(data_size: usize) -> u64 {
    let n = data_size as u64;
    n + n % GKCRYPT_BLOCK_SIZE as u64
}

// ---------------------------------------------------------------------------
// AV packets
// ---------------------------------------------------------------------------

/// Parsed AV packet header. `data` is not owned: use [`AvPacket::data`] with
/// the buffer it was parsed from.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AvPacket {
    pub packet_index: u16,
    pub frame_index: u16,
    pub uses_nalu_info_structs: bool,
    pub is_video: bool,
    pub is_haptics: bool,
    pub unit_index: u16,
    /// Source units + FEC units.
    pub units_in_frame_total: u16,
    pub units_in_frame_fec: u16,
    pub codec: u8,
    pub word_at_0x18: u16,
    pub adaptive_stream_index: u8,
    pub byte_at_0x2c: u8,
    pub key_pos: u64,
    /// Offset of the payload inside the packet buffer.
    pub data_offset: usize,
    pub data_size: usize,
}

impl AvPacket {
    /// Payload slice inside the buffer this packet was parsed from.
    pub fn data<'a>(&self, packet_buf: &'a [u8]) -> &'a [u8] {
        &packet_buf[self.data_offset..self.data_offset + self.data_size]
    }

    /// For audio packets: the size of one audio unit.
    pub fn audio_unit_size(&self) -> u8 {
        (self.units_in_frame_fec >> 8) as u8
    }

    /// For audio packets: number of source (non-FEC) audio units.
    pub fn audio_source_units_count(&self) -> u8 {
        (self.units_in_frame_fec & 0xf) as u8
    }

    /// For audio packets: number of FEC audio units.
    pub fn audio_fec_units_count(&self) -> u8 {
        ((self.units_in_frame_fec >> 4) & 0xf) as u8
    }
}

fn be16(buf: &[u8], off: usize) -> u16 {
    u16::from_be_bytes([buf[off], buf[off + 1]])
}

fn be32(buf: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

/// Parse a v9 (PS4) AV packet.
pub fn parse_av_packet_v9(key_state: &mut KeyState, buf: &[u8]) -> Result<AvPacket> {
    parse_av_packet(false, key_state, buf)
}

/// Parse a v12 (PS5) AV packet.
pub fn parse_av_packet_v12(key_state: &mut KeyState, buf: &[u8]) -> Result<AvPacket> {
    parse_av_packet(true, key_state, buf)
}

/// Parse a v7 (Senkusha) AV packet. Key positions are not encrypted and are
/// stored directly.
pub fn parse_av_packet_v7(buf: &[u8]) -> Result<AvPacket> {
    if buf.is_empty() {
        return Err(Error::BufferTooSmall);
    }
    let base_type = PacketType::from_byte(buf[0]);
    if base_type != PacketType::Video as u8 && base_type != PacketType::Audio as u8 {
        return Err(Error::InvalidData);
    }
    let mut p = AvPacket {
        is_video: base_type == PacketType::Video as u8,
        uses_nalu_info_structs: ((buf[0] >> 4) & 1) != 0,
        ..Default::default()
    };
    let mut header_size = 0x12usize;
    if p.is_video {
        header_size += 3;
    }
    if p.uses_nalu_info_structs {
        header_size += 3;
    }
    if buf.len() < header_size {
        return Err(Error::BufferTooSmall);
    }
    p.packet_index = be16(buf, 1);
    p.frame_index = be16(buf, 3);
    let dword = be32(buf, 5);
    p.unit_index = ((dword >> 0x15) & 0x7ff) as u16;
    p.units_in_frame_total = (((dword >> 0xa) & 0x7ff) + 1) as u16;
    p.units_in_frame_fec = (dword & 0x3ff) as u16;
    p.codec = buf[9];
    p.key_pos = be32(buf, 0xe) as u64;
    let mut off = 0x12usize;
    if p.is_video {
        p.word_at_0x18 = be16(buf, off);
        p.adaptive_stream_index = buf[off + 2] >> 5;
        off += 3;
    }
    if p.uses_nalu_info_structs {
        off += 3;
    }
    p.data_offset = off;
    p.data_size = buf.len() - off;
    Ok(p)
}

fn parse_av_packet(v12: bool, key_state: &mut KeyState, buf: &[u8]) -> Result<AvPacket> {
    if buf.is_empty() {
        return Err(Error::BufferTooSmall);
    }
    let base_type = PacketType::from_byte(buf[0]);
    if base_type != PacketType::Video as u8 && base_type != PacketType::Audio as u8 {
        return Err(Error::InvalidData);
    }
    let mut p = AvPacket {
        is_video: base_type == PacketType::Video as u8,
        uses_nalu_info_structs: ((buf[0] >> 4) & 1) != 0,
        ..Default::default()
    };

    let av = &buf[1..];
    let av_size = av.len();
    let header_size = match (v12, p.is_video) {
        (true, true) => 0x17,
        (true, false) => 0x13,
        (false, true) => 0x17,
        (false, false) => 0x12,
    };
    if av_size < header_size + 1 {
        return Err(Error::BufferTooSmall);
    }

    p.packet_index = be16(av, 0);
    p.frame_index = be16(av, 2);
    let dword = be32(av, 4);
    if p.is_video {
        p.unit_index = ((dword >> 0x15) & 0x7ff) as u16;
        p.units_in_frame_total = (((dword >> 0xa) & 0x7ff) + 1) as u16;
        p.units_in_frame_fec = (dword & 0x3ff) as u16;
    } else {
        p.unit_index = ((dword >> 0x18) & 0xff) as u16;
        p.units_in_frame_total = (((dword >> 0x10) & 0xff) + 1) as u16;
        p.units_in_frame_fec = (dword & 0xffff) as u16;
    }
    p.codec = av[8];
    let key_pos_low = be32(av, 0xd);
    p.key_pos = key_state.request_pos(key_pos_low, true);

    // Skip the common 0x11-byte part (av[0x11] is an unknown byte).
    let mut pos = 0x11usize;
    if p.is_video {
        p.word_at_0x18 = be16(av, pos);
        p.adaptive_stream_index = av[pos + 2] >> 5;
        pos += 3;
        p.byte_at_0x2c = av[pos];
    } else {
        pos += 1;
    }
    if p.uses_nalu_info_structs {
        pos += 3;
    }
    if v12 && !p.is_video {
        p.is_haptics = av[pos] == 0x02;
        pos += 1;
    }
    p.data_offset = 1 + pos;
    p.data_size = buf.len() - p.data_offset;
    Ok(p)
}

/// Format a v7 AV packet header (used by Senkusha and tests). Returns the
/// header size written.
pub fn format_av_packet_header_v7(p: &AvPacket, buf: &mut [u8]) -> Result<usize> {
    let mut header_size = 0x12usize;
    if p.is_video {
        header_size += 3;
    }
    if p.uses_nalu_info_structs {
        header_size += 3;
    }
    if header_size > buf.len() {
        return Err(Error::BufferTooSmall);
    }
    buf[0] = if p.is_video {
        PacketType::Video as u8
    } else {
        PacketType::Audio as u8
    };
    if p.uses_nalu_info_structs {
        buf[0] |= 0x10;
    }
    buf[1..3].copy_from_slice(&p.packet_index.to_be_bytes());
    buf[3..5].copy_from_slice(&p.frame_index.to_be_bytes());
    let dword = ((p.units_in_frame_fec as u32) & 0x3ff)
        | ((((p.units_in_frame_total.wrapping_sub(1)) as u32) & 0x7ff) << 0xa)
        | (((p.unit_index as u32) & 0xffff) << 0x15);
    buf[5..9].copy_from_slice(&dword.to_be_bytes());
    buf[9] = p.codec;
    buf[10..14].copy_from_slice(&0u32.to_be_bytes());
    buf[14..18].copy_from_slice(&(p.key_pos as u32).to_be_bytes());
    let mut cur = 18usize;
    if p.is_video {
        buf[cur..cur + 2].copy_from_slice(&p.word_at_0x18.to_be_bytes());
        buf[cur + 2] = p.adaptive_stream_index << 5;
        cur += 3;
    }
    if p.uses_nalu_info_structs {
        buf[cur..cur + 3].copy_from_slice(&[0, 0, 0]);
    }
    Ok(header_size)
}

// ---------------------------------------------------------------------------
// Control messages
// ---------------------------------------------------------------------------

/// A parsed Takion control message header. `payload` is a range into the
/// message bytes passed to [`parse_message`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TakionMessage {
    pub tag: u32,
    pub key_pos: u64,
    pub chunk_type: u8,
    pub chunk_flags: u8,
    /// Offset of the payload inside the buffer (after the 16-byte header).
    pub payload_offset: usize,
    pub payload_size: usize,
}

impl TakionMessage {
    pub fn payload<'a>(&self, msg_buf: &'a [u8]) -> &'a [u8] {
        &msg_buf[self.payload_offset..self.payload_offset + self.payload_size]
    }
}

/// Write a 16-byte Takion message header.
///
/// `payload_data_size` is the size of the actual data (excluding the
/// 4-byte type_a/type_b/size trailer accounted for on the wire).
pub fn write_message_header(
    buf: &mut [u8],
    tag: u32,
    key_pos: u64,
    chunk_type: u8,
    chunk_flags: u8,
    payload_data_size: usize,
) -> Result<()> {
    if buf.len() < TAKION_MESSAGE_HEADER_SIZE {
        return Err(Error::BufferTooSmall);
    }
    buf[0..4].copy_from_slice(&tag.to_be_bytes());
    buf[4..8].fill(0); // GMAC placeholder
    buf[8..12].copy_from_slice(&(key_pos as u32).to_be_bytes());
    buf[12] = chunk_type;
    buf[13] = chunk_flags;
    buf[14..16].copy_from_slice(&((payload_data_size + 4) as u16).to_be_bytes());
    Ok(())
}

/// Parse a Takion message (starting at the message header, i.e. the byte
/// after the packet type). `buf` must be exactly one message.
pub fn parse_message(
    buf: &[u8],
    tag_local: u32,
    key_state: &mut KeyState,
) -> Result<TakionMessage> {
    if buf.len() < TAKION_MESSAGE_HEADER_SIZE {
        return Err(Error::InvalidData);
    }
    let tag = be32(buf, 0);
    let key_pos_low = be32(buf, 8);
    let key_pos = key_state.request_pos(key_pos_low, true);
    let chunk_type = buf[12];
    let chunk_flags = buf[13];
    let wire_payload_size = be16(buf, 14) as usize;
    if tag != tag_local {
        return Err(Error::InvalidData);
    }
    if buf.len() != wire_payload_size + 0xc {
        return Err(Error::InvalidData);
    }
    let payload_size = wire_payload_size.wrapping_sub(4);
    let payload_offset = TAKION_MESSAGE_HEADER_SIZE;
    if payload_size > 0 && payload_offset + payload_size > buf.len() {
        return Err(Error::InvalidData);
    }
    Ok(TakionMessage {
        tag,
        key_pos,
        chunk_type,
        chunk_flags,
        payload_offset,
        payload_size: if wire_payload_size >= 4 {
            payload_size
        } else {
            0
        },
    })
}

/// Parameters of the INIT message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InitPayload {
    pub tag: u32,
    pub a_rwnd: u32,
    pub outbound_streams: u16,
    pub inbound_streams: u16,
    pub initial_seq_num: u32,
}

/// Build the 27-byte INIT packet (packet type byte + header + payload).
pub fn build_init(p: &InitPayload) -> [u8; 1 + TAKION_MESSAGE_HEADER_SIZE + 0x10] {
    let mut msg = [0u8; 1 + TAKION_MESSAGE_HEADER_SIZE + 0x10];
    msg[0] = PacketType::Control as u8;
    write_message_header(&mut msg[1..], 0, 0, chunk_type::INIT, 0, 0x10).unwrap();
    let pl = &mut msg[1 + TAKION_MESSAGE_HEADER_SIZE..];
    pl[0..4].copy_from_slice(&p.tag.to_be_bytes());
    pl[4..8].copy_from_slice(&p.a_rwnd.to_be_bytes());
    pl[8..10].copy_from_slice(&p.outbound_streams.to_be_bytes());
    pl[10..12].copy_from_slice(&p.inbound_streams.to_be_bytes());
    pl[12..16].copy_from_slice(&p.initial_seq_num.to_be_bytes());
    msg
}

/// Build the 49-byte COOKIE packet (packet type byte + header + cookie).
pub fn build_cookie(
    tag_remote: u32,
    cookie: &[u8; TAKION_COOKIE_SIZE],
) -> [u8; 1 + TAKION_MESSAGE_HEADER_SIZE + TAKION_COOKIE_SIZE] {
    let mut msg = [0u8; 1 + TAKION_MESSAGE_HEADER_SIZE + TAKION_COOKIE_SIZE];
    msg[0] = PacketType::Control as u8;
    write_message_header(
        &mut msg[1..],
        tag_remote,
        0,
        chunk_type::COOKIE,
        0,
        TAKION_COOKIE_SIZE,
    )
    .unwrap();
    msg[1 + TAKION_MESSAGE_HEADER_SIZE..].copy_from_slice(cookie);
    msg
}

/// Parsed INIT_ACK payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InitAck {
    pub tag: u32,
    pub a_rwnd: u32,
    pub outbound_streams: u16,
    pub inbound_streams: u16,
    pub initial_seq_num: u32,
    pub cookie: [u8; TAKION_COOKIE_SIZE],
}

/// Parse an INIT_ACK packet (full packet including the leading type byte).
pub fn parse_init_ack(packet: &[u8], tag_local: u32, key_state: &mut KeyState) -> Result<InitAck> {
    if packet.len() < 1 + TAKION_MESSAGE_HEADER_SIZE + 0x10 + TAKION_COOKIE_SIZE {
        return Err(Error::InvalidResponse);
    }
    if packet[0] != PacketType::Control as u8 {
        return Err(Error::InvalidResponse);
    }
    let msg =
        parse_message(&packet[1..], tag_local, key_state).map_err(|_| Error::InvalidResponse)?;
    if msg.chunk_type != chunk_type::INIT_ACK || msg.chunk_flags != 0 {
        return Err(Error::InvalidResponse);
    }
    if msg.payload_size != 0x10 + TAKION_COOKIE_SIZE {
        return Err(Error::InvalidResponse);
    }
    let pl = msg.payload(&packet[1..]);
    let mut cookie = [0u8; TAKION_COOKIE_SIZE];
    cookie.copy_from_slice(&pl[0x10..0x30]);
    Ok(InitAck {
        tag: be32(pl, 0),
        a_rwnd: be32(pl, 4),
        outbound_streams: be16(pl, 8),
        inbound_streams: be16(pl, 10),
        initial_seq_num: be32(pl, 12),
        cookie,
    })
}

/// Parse a COOKIE_ACK packet (full packet including the leading type byte).
///
/// Some consoles send a second INIT_ACK right before the COOKIE_ACK; this
/// helper returns `Ok(false)` for such a packet so the caller can read the
/// next datagram (mirroring chiaki).
pub fn parse_cookie_ack(packet: &[u8], tag_local: u32, key_state: &mut KeyState) -> Result<bool> {
    if packet.len() < 1 + TAKION_MESSAGE_HEADER_SIZE {
        return Err(Error::InvalidResponse);
    }
    if packet[0] != PacketType::Control as u8 {
        return Err(Error::InvalidResponse);
    }
    // chiaki checks message byte 0xd of the raw packet, which is chunk_type
    // (packet[1 + 12]).
    if packet.get(13) == Some(&chunk_type::INIT_ACK) {
        return Ok(false);
    }
    let msg =
        parse_message(&packet[1..], tag_local, key_state).map_err(|_| Error::InvalidResponse)?;
    if msg.chunk_type != chunk_type::COOKIE_ACK || msg.chunk_flags != 0 {
        return Err(Error::InvalidResponse);
    }
    if msg.payload_size != 0 {
        return Err(Error::InvalidResponse);
    }
    Ok(true)
}

/// Build a DATA message packet (control packet with data payload, 9-byte
/// data header).
///
/// `payload` is the message payload (for protobuf messages: the encoded
/// `TakionMessage`).
pub fn build_message_data(
    tag_remote: u32,
    key_pos: u64,
    chunk_flags: u8,
    seq_num: u32,
    channel: u16,
    payload: &[u8],
) -> Vec<u8> {
    let mut out = vec![0u8; 1 + TAKION_MESSAGE_HEADER_SIZE + 9 + payload.len()];
    out[0] = PacketType::Control as u8;
    write_message_header(
        &mut out[1..],
        tag_remote,
        key_pos,
        chunk_type::DATA,
        chunk_flags,
        9 + payload.len(),
    )
    .unwrap();
    let pl = &mut out[1 + TAKION_MESSAGE_HEADER_SIZE..];
    pl[0..4].copy_from_slice(&seq_num.to_be_bytes());
    pl[4..6].copy_from_slice(&channel.to_be_bytes());
    pl[6..8].copy_from_slice(&0u16.to_be_bytes());
    pl[8] = 0;
    pl[9..].copy_from_slice(payload);
    out
}

/// Build a DATA continuation packet (8-byte data header without the type
/// byte).
pub fn build_message_data_cont(
    tag_remote: u32,
    key_pos: u64,
    chunk_flags: u8,
    seq_num: u32,
    channel: u16,
    payload: &[u8],
) -> Vec<u8> {
    let mut out = vec![0u8; 1 + TAKION_MESSAGE_HEADER_SIZE + 8 + payload.len()];
    out[0] = PacketType::Control as u8;
    write_message_header(
        &mut out[1..],
        tag_remote,
        key_pos,
        chunk_type::DATA,
        chunk_flags,
        8 + payload.len(),
    )
    .unwrap();
    let pl = &mut out[1 + TAKION_MESSAGE_HEADER_SIZE..];
    pl[0..4].copy_from_slice(&seq_num.to_be_bytes());
    pl[4..6].copy_from_slice(&channel.to_be_bytes());
    pl[6..8].copy_from_slice(&0u16.to_be_bytes());
    pl[8..].copy_from_slice(payload);
    out
}

/// Build a DATA_ACK packet (29 bytes).
pub fn build_message_data_ack(
    tag_remote: u32,
    key_pos: u64,
    seq_num: u32,
    a_rwnd: u32,
) -> [u8; 1 + TAKION_MESSAGE_HEADER_SIZE + 0xc] {
    let mut out = [0u8; 1 + TAKION_MESSAGE_HEADER_SIZE + 0xc];
    out[0] = PacketType::Control as u8;
    write_message_header(
        &mut out[1..],
        tag_remote,
        key_pos,
        chunk_type::DATA_ACK,
        0,
        0xc,
    )
    .unwrap();
    let pl = &mut out[1 + TAKION_MESSAGE_HEADER_SIZE..];
    pl[0..4].copy_from_slice(&seq_num.to_be_bytes());
    pl[4..8].copy_from_slice(&a_rwnd.to_be_bytes());
    pl[8..12].fill(0);
    out
}

/// Congestion feedback packet contents.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CongestionPacket {
    pub word_0: u16,
    pub received: u16,
    pub lost: u16,
}

/// Build a 15-byte congestion packet.
pub fn build_congestion(
    packet: &CongestionPacket,
    key_pos: u64,
) -> [u8; TAKION_CONGESTION_PACKET_SIZE] {
    let mut buf = [0u8; TAKION_CONGESTION_PACKET_SIZE];
    buf[0] = PacketType::Congestion as u8;
    buf[1..3].copy_from_slice(&packet.word_0.to_be_bytes());
    buf[3..5].copy_from_slice(&packet.received.to_be_bytes());
    buf[5..7].copy_from_slice(&packet.lost.to_be_bytes());
    buf[7..11].fill(0); // GMAC placeholder
    buf[11..15].copy_from_slice(&(key_pos as u32).to_be_bytes());
    buf
}

/// Build a feedback-state packet with placeholder key_pos/GMAC and the
/// formatted state payload. Call [`seal_feedback_packet`] afterwards.
pub fn build_feedback_state(seq_num: u16, state: &ControllerState, version: u8) -> Vec<u8> {
    let payload_size = if version <= 9 {
        feedback::FEEDBACK_STATE_BUF_SIZE_V9
    } else {
        feedback::FEEDBACK_STATE_BUF_SIZE_V12
    };
    let mut buf = vec![0u8; 0xc + payload_size];
    buf[0] = PacketType::FeedbackState as u8;
    buf[1..3].copy_from_slice(&seq_num.to_be_bytes());
    buf[3] = 0; // number of states in the packet less one
    buf[4..12].fill(0);
    if version <= 9 {
        buf[12..].copy_from_slice(&feedback::format_state_v9(state));
    } else {
        buf[12..].copy_from_slice(&feedback::format_state_v12(state));
    }
    buf
}

/// Build a feedback-history packet with placeholder key_pos/GMAC. Call
/// [`seal_feedback_packet`] afterwards.
pub fn build_feedback_history(seq_num: u16, event_count: u8, payload: &[u8]) -> Vec<u8> {
    let mut buf = vec![0u8; 0xc + payload.len()];
    buf[0] = PacketType::FeedbackHistory as u8;
    buf[1..3].copy_from_slice(&seq_num.to_be_bytes());
    // Number of events less one (the console adds one back).
    buf[3] = if event_count > 0 { event_count - 1 } else { 0 };
    buf[4..12].fill(0);
    buf[12..].copy_from_slice(payload);
    buf
}

/// Encrypt the payload of a feedback packet, write its key position and GMAC
/// into the header. Mirrors `takion_send_feedback_packet`.
pub fn seal_feedback_packet(gkcrypt: &mut GkCrypt, key_pos: u64, buf: &mut [u8]) -> Result<()> {
    if buf.len() < 0xc {
        return Err(Error::BufferTooSmall);
    }
    let payload = &mut buf[0xc..];
    gkcrypt.encrypt(key_pos + GKCRYPT_BLOCK_SIZE as u64, payload)?;
    buf[4..8].copy_from_slice(&(key_pos as u32).to_be_bytes());
    let mac = gkcrypt.gmac(key_pos, buf)?;
    buf[8..12].copy_from_slice(&mac);
    Ok(())
}

// ---------------------------------------------------------------------------
// MAC / key position helpers
// ---------------------------------------------------------------------------

/// Read the 32-bit key position low word from a packet and resolve it via
/// `key_state` without committing it.
pub fn packet_read_key_pos(key_state: &mut KeyState, buf: &[u8]) -> Result<u64> {
    if buf.is_empty() {
        return Err(Error::BufferTooSmall);
    }
    let base_type = PacketType::from_byte(buf[0]);
    let offset = PacketType::key_pos_offset(base_type).ok_or(Error::InvalidData)?;
    if buf.len() < offset + 4 {
        return Err(Error::BufferTooSmall);
    }
    let low = be32(buf, offset);
    Ok(key_state.request_pos(low, false))
}

/// Compute and install the GMAC of a Takion packet in place.
///
/// * For CONTROL and CONGESTION packets the key position field is
///   temporarily zeroed during MAC computation (matching the console).
/// * Returns `(new_mac, old_mac)`; `old_mac` is the value that was in the
///   packet before overwriting it (the tag to compare against when verifying
///   a received packet).
pub fn packet_mac(
    crypt: Option<&mut GkCrypt>,
    buf: &mut [u8],
    key_pos: u64,
) -> Result<([u8; GKCRYPT_GMAC_SIZE], [u8; GKCRYPT_GMAC_SIZE])> {
    if buf.is_empty() {
        return Err(Error::BufferTooSmall);
    }
    let base_type = PacketType::from_byte(buf[0]);
    let mac_offset = PacketType::mac_offset(base_type).ok_or(Error::InvalidData)?;
    let key_pos_offset = PacketType::key_pos_offset(base_type).ok_or(Error::InvalidData)?;
    if buf.len() < mac_offset + GKCRYPT_GMAC_SIZE || buf.len() < key_pos_offset + 4 {
        return Err(Error::BufferTooSmall);
    }
    let mut old_mac = [0u8; GKCRYPT_GMAC_SIZE];
    old_mac.copy_from_slice(&buf[mac_offset..mac_offset + GKCRYPT_GMAC_SIZE]);
    buf[mac_offset..mac_offset + GKCRYPT_GMAC_SIZE].fill(0);

    let mut new_mac = [0u8; GKCRYPT_GMAC_SIZE];
    if let Some(crypt) = crypt {
        let zero_key_pos =
            base_type == PacketType::Control as u8 || base_type == PacketType::Congestion as u8;
        let saved = if zero_key_pos {
            let s = [
                buf[key_pos_offset],
                buf[key_pos_offset + 1],
                buf[key_pos_offset + 2],
                buf[key_pos_offset + 3],
            ];
            buf[key_pos_offset..key_pos_offset + 4].fill(0);
            Some(s)
        } else {
            None
        };
        let mac = crypt.gmac(key_pos, buf)?;
        if let Some(s) = saved {
            buf[key_pos_offset..key_pos_offset + 4].copy_from_slice(&s);
        }
        new_mac = mac;
        buf[mac_offset..mac_offset + GKCRYPT_GMAC_SIZE].copy_from_slice(&mac);
    }
    Ok((new_mac, old_mac))
}

/// Verify a received packet's GMAC and commit its key position on success.
/// Does nothing when `crypt` is `None` (encryption disabled).
pub fn verify_packet_mac(
    crypt: Option<&mut GkCrypt>,
    key_state: &mut KeyState,
    buf: &mut [u8],
) -> Result<()> {
    let Some(crypt) = crypt else {
        return Ok(());
    };
    let key_pos = packet_read_key_pos(key_state, buf)?;
    let (expected, old) = packet_mac(Some(crypt), buf, key_pos)?;
    // Restore the received MAC so the buffer is unchanged on failure (and so
    // the caller sees the original bytes).
    let base_type = PacketType::from_byte(buf[0]);
    if let Some(mac_offset) = PacketType::mac_offset(base_type) {
        buf[mac_offset..mac_offset + GKCRYPT_GMAC_SIZE].copy_from_slice(&old);
    }
    if expected != old {
        return Err(Error::InvalidMac);
    }
    key_state.commit(key_pos);
    Ok(())
}

// ---------------------------------------------------------------------------
// Data message payload accessors
// ---------------------------------------------------------------------------

/// Parsed data message payload (the part after the 9-byte data header).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataMessage<'a> {
    pub seq_num: u32,
    pub channel: u16,
    pub data_type: u8,
    pub data: &'a [u8],
}

/// Parse the payload of a DATA chunk (9-byte header + data).
pub fn parse_data_message(payload: &[u8]) -> Result<DataMessage<'_>> {
    if payload.len() < 9 {
        return Err(Error::BufferTooSmall);
    }
    Ok(DataMessage {
        seq_num: be32(payload, 0),
        channel: be16(payload, 4),
        data_type: payload[8],
        data: &payload[9..],
    })
}

/// Parsed DATA_ACK payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataAck {
    pub cumulative_seq_num: u32,
    pub a_rwnd: u32,
    pub gap_ack_blocks_count: u16,
    pub dup_tsns_count: u16,
}

pub fn parse_data_ack(payload: &[u8]) -> Result<DataAck> {
    if payload.len() != 0xc {
        return Err(Error::InvalidData);
    }
    let ack = DataAck {
        cumulative_seq_num: be32(payload, 0),
        a_rwnd: be32(payload, 4),
        gap_ack_blocks_count: be16(payload, 8),
        dup_tsns_count: be16(payload, 10),
    };
    if payload.len() != ack.gap_ack_blocks_count as usize * 4 + 0xc {
        return Err(Error::InvalidData);
    }
    Ok(ack)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v9_av_packet_parse_chiaki_vector() {
        let packet: [u8; 174] = [
            0x2, 0x0, 0x2d, 0x0, 0x5, 0x0, 0xc0, 0x1c, 0x1, 0x3, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0,
            0xe4, 0x10, 0x3, 0x67, 0x0, 0x29, 0xf3, 0x2f, 0x98, 0xf6, 0x99, 0x82, 0x83, 0x78, 0xdb,
            0x29, 0x43, 0xa9, 0xe5, 0x88, 0xf2, 0x11, 0x4, 0x20, 0xe6, 0x20, 0x96, 0xe9, 0x6, 0xee,
            0xd, 0x27, 0xa1, 0x83, 0x82, 0x88, 0xe6, 0x21, 0x49, 0x2, 0x75, 0x74, 0x32, 0x5b, 0xf6,
            0xe9, 0xdc, 0x93, 0xea, 0x31, 0x88, 0xd, 0x2b, 0x4b, 0x34, 0xf9, 0xec, 0x1b, 0x26,
            0xcc, 0xbb, 0xbb, 0x81, 0xf2, 0xd9, 0x2d, 0x8e, 0xa1, 0xb9, 0xe2, 0xb3, 0xca, 0xb2,
            0x7d, 0xa3, 0x31, 0xf0, 0x42, 0xb7, 0xb6, 0x1e, 0x8f, 0x6d, 0xa2, 0x70, 0x46, 0xfd,
            0x7e, 0x9b, 0x60, 0x85, 0xb0, 0xed, 0x4f, 0x20, 0xb5, 0x1, 0x71, 0xa9, 0xaa, 0x18,
            0x6b, 0x2a, 0x90, 0xf3, 0xa7, 0x84, 0x36, 0xfd, 0x6d, 0x14, 0x83, 0x68, 0xa3, 0x9b,
            0x3a, 0xc8, 0xd4, 0x3a, 0x31, 0xa0, 0x9b, 0x61, 0xde, 0xa7, 0xed, 0x46, 0xb4, 0xa3,
            0xdf, 0x3f, 0x44, 0x8f, 0xad, 0x64, 0x9, 0xfc, 0x7a, 0xe7, 0x24, 0xf0, 0xd2, 0x42,
            0xd3, 0x57, 0x5a, 0x76, 0x0, 0xc5, 0xe0, 0x93, 0xa9, 0xf5, 0x32, 0x5d, 0xee, 0xf7,
            0x9d,
        ];
        let mut ks = KeyState::new();
        let p = parse_av_packet_v9(&mut ks, &packet).unwrap();
        assert!(p.is_video);
        assert_eq!(p.packet_index, 45);
        assert_eq!(p.frame_index, 5);
        assert_eq!(p.unit_index, 6);
        assert_eq!(p.units_in_frame_total, 8);
        assert_eq!(p.units_in_frame_fec, 1);
        assert_eq!(p.codec, 3);
        assert_eq!(p.adaptive_stream_index, 0);
        assert_eq!(p.data_offset, 0x15);
        assert_eq!(p.data_size, 0x99);
        assert_eq!(p.data(&packet), &packet[0x15..0x15 + 0x99]);
        // key_pos low was zero, committed in key state.
        assert_eq!(p.key_pos, 0xe410);
        assert_eq!(ks.request_pos(0xe410, false), 0xe410);
    }

    #[test]
    fn v7_header_roundtrip() {
        let original = AvPacket {
            packet_index: 0x1234,
            frame_index: 0x5678,
            is_video: true,
            uses_nalu_info_structs: false,
            unit_index: 3,
            units_in_frame_total: 7,
            units_in_frame_fec: 2,
            codec: 3,
            word_at_0x18: 0xabcd,
            adaptive_stream_index: 1,
            key_pos: 0xdeadbeef,
            ..Default::default()
        };
        let mut buf = vec![0u8; 0x40];
        let hdr = format_av_packet_header_v7(&original, &mut buf).unwrap();
        assert_eq!(hdr, 0x15);
        let data = b"payload data";
        buf[hdr..hdr + data.len()].copy_from_slice(data);
        let parsed = parse_av_packet_v7(&buf[..hdr + data.len()]).unwrap();
        assert!(parsed.is_video);
        assert_eq!(parsed.packet_index, 0x1234);
        assert_eq!(parsed.frame_index, 0x5678);
        assert_eq!(parsed.unit_index, 3);
        assert_eq!(parsed.units_in_frame_total, 7);
        assert_eq!(parsed.units_in_frame_fec, 2);
        assert_eq!(parsed.codec, 3);
        assert_eq!(parsed.word_at_0x18, 0xabcd);
        assert_eq!(parsed.adaptive_stream_index, 1);
        assert_eq!(parsed.key_pos, 0xdeadbeef);
        assert_eq!(parsed.data(&buf[..hdr + data.len()]), data);
    }

    #[test]
    fn message_header_and_parse() {
        let tag = 0x11223344u32;
        let mut msg = vec![0u8; TAKION_MESSAGE_HEADER_SIZE + 9 + 4];
        write_message_header(&mut msg, tag, 0x55667788, chunk_type::DATA, 1, 13).unwrap();
        msg[16..].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]);
        let mut ks = KeyState::new();
        let parsed = parse_message(&msg, tag, &mut ks).unwrap();
        assert_eq!(parsed.tag, tag);
        assert_eq!(parsed.key_pos, 0x55667788);
        assert_eq!(parsed.chunk_type, chunk_type::DATA);
        assert_eq!(parsed.chunk_flags, 1);
        assert_eq!(parsed.payload_size, 13);
        assert_eq!(parsed.payload(&msg), &msg[16..29]);
        // Wrong local tag is rejected.
        assert!(parse_message(&msg, tag + 1, &mut ks).is_err());
        // Length mismatch is rejected.
        assert!(parse_message(&msg[..20], tag, &mut ks).is_err());
    }

    #[test]
    fn init_and_cookie_handshake_bytes() {
        let init = build_init(&InitPayload {
            tag: 0x01020304,
            a_rwnd: TAKION_A_RWND,
            outbound_streams: TAKION_OUTBOUND_STREAMS,
            inbound_streams: TAKION_INBOUND_STREAMS,
            initial_seq_num: 0x0a0b0c0d,
        });
        assert_eq!(init.len(), 33);
        assert_eq!(init[0], 0);
        assert_eq!(&init[1..5], &0u32.to_be_bytes());
        assert_eq!(&init[13..15], &[chunk_type::INIT, 0]);
        assert_eq!(&init[15..17], &(0x10u16 + 4).to_be_bytes());
        assert_eq!(&init[17..21], &0x01020304u32.to_be_bytes());
        assert_eq!(&init[21..25], &TAKION_A_RWND.to_be_bytes());
        assert_eq!(&init[25..27], &0x0064u16.to_be_bytes());
        assert_eq!(&init[27..29], &0x0064u16.to_be_bytes());
        assert_eq!(&init[29..33], &0x0a0b0c0du32.to_be_bytes());

        let cookie = build_cookie(0x44332211, &[0x5a; 32]);
        assert_eq!(cookie.len(), 49);
        assert_eq!(&cookie[1..5], &0x44332211u32.to_be_bytes());
        assert_eq!(cookie[13], chunk_type::COOKIE);
        assert_eq!(&cookie[17..49], &[0x5a; 32]);
    }

    #[test]
    fn init_ack_parse_roundtrip() {
        // Build an INIT_ACK packet the same way the console would.
        let tag_local = 0x01020304u32;
        let mut packet = vec![0u8; 1 + 16 + 0x10 + 0x20];
        packet[0] = 0;
        write_message_header(
            &mut packet[1..],
            tag_local,
            0,
            chunk_type::INIT_ACK,
            0,
            0x30,
        )
        .unwrap();
        let pl = &mut packet[17..];
        pl[0..4].copy_from_slice(&0x99887766u32.to_be_bytes());
        pl[4..8].copy_from_slice(&0x19000u32.to_be_bytes());
        pl[8..10].copy_from_slice(&0x64u16.to_be_bytes());
        pl[10..12].copy_from_slice(&0x64u16.to_be_bytes());
        pl[12..16].copy_from_slice(&0x11111111u32.to_be_bytes());
        pl[16..48].copy_from_slice(&[0x77; 32]);
        let mut ks = KeyState::new();
        let ack = parse_init_ack(&packet, tag_local, &mut ks).unwrap();
        assert_eq!(ack.tag, 0x99887766);
        assert_eq!(ack.a_rwnd, 0x19000);
        assert_eq!(ack.outbound_streams, 0x64);
        assert_eq!(ack.inbound_streams, 0x64);
        assert_eq!(ack.initial_seq_num, 0x11111111);
        assert_eq!(ack.cookie, [0x77; 32]);

        // COOKIE_ACK
        let mut ack_pkt = vec![0u8; 1 + 16];
        ack_pkt[0] = 0;
        write_message_header(
            &mut ack_pkt[1..],
            tag_local,
            0,
            chunk_type::COOKIE_ACK,
            0,
            0,
        )
        .unwrap();
        assert_eq_cookie_ack(&ack_pkt, tag_local, &mut ks, true);
        // A repeated INIT_ACK is reported as "not a cookie ack".
        ack_pkt[13] = chunk_type::INIT_ACK;
        assert!(!parse_cookie_ack(&ack_pkt, tag_local, &mut ks).unwrap());
    }

    fn assert_eq_cookie_ack(pkt: &[u8], tag: u32, ks: &mut KeyState, expected: bool) {
        assert_eq!(parse_cookie_ack(pkt, tag, ks).unwrap(), expected);
    }

    #[test]
    fn data_message_builders() {
        let pkt = build_message_data(0xaa, 0x100, 1, 42, 1, &[9, 9, 9]);
        assert_eq!(pkt.len(), 1 + 16 + 9 + 3);
        assert_eq!(pkt[0], 0);
        assert_eq!(pkt[13], chunk_type::DATA);
        assert_eq!(pkt[14], 1);
        assert_eq!(&pkt[15..17], &((9 + 3 + 4) as u16).to_be_bytes());
        let pl = &pkt[17..];
        assert_eq!(&pl[0..4], &42u32.to_be_bytes());
        assert_eq!(&pl[4..6], &1u16.to_be_bytes());
        assert_eq!(pl[8], 0);
        assert_eq!(&pl[9..], &[9, 9, 9]);
        let dm = parse_data_message(pl).unwrap();
        assert_eq!(dm.seq_num, 42);
        assert_eq!(dm.channel, 1);
        assert_eq!(dm.data_type, data_type::PROTOBUF);
        assert_eq!(dm.data, &[9, 9, 9]);

        let cont = build_message_data_cont(0xaa, 0x100, 0, 43, 1, &[7, 7]);
        assert_eq!(cont.len(), 1 + 16 + 8 + 2);
        assert_eq!(&cont[15..17], &((8 + 2 + 4) as u16).to_be_bytes());
        assert_eq!(&cont[17..21], &43u32.to_be_bytes());
        assert_eq!(&cont[25..], &[7, 7]);

        let ack = build_message_data_ack(0xaa, 0x100, 42, TAKION_A_RWND);
        assert_eq!(ack.len(), 29);
        assert_eq!(ack[13], chunk_type::DATA_ACK);
        assert_eq!(parse_data_ack(&ack[17..]).unwrap().cumulative_seq_num, 42);
        assert_eq!(parse_data_ack(&ack[17..]).unwrap().a_rwnd, TAKION_A_RWND);
    }

    #[test]
    fn congestion_and_feedback_packets() {
        let c = build_congestion(
            &CongestionPacket {
                word_0: 0x1234,
                received: 0x0102,
                lost: 3,
            },
            0xaabbccdd,
        );
        assert_eq!(c[0], PacketType::Congestion as u8);
        assert_eq!(&c[1..3], &0x1234u16.to_be_bytes());
        assert_eq!(&c[3..5], &0x0102u16.to_be_bytes());
        assert_eq!(&c[5..7], &3u16.to_be_bytes());
        assert_eq!(&c[11..15], &0xaabbccddu32.to_be_bytes());
        assert_eq!(PacketType::mac_offset(5), Some(7));
        assert_eq!(PacketType::key_pos_offset(5), Some(0xb));

        let state = ControllerState::idle();
        let fs9 = build_feedback_state(7, &state, 9);
        assert_eq!(fs9.len(), 0xc + 0x19);
        assert_eq!(fs9[0], 6);
        assert_eq!(&fs9[1..3], &7u16.to_be_bytes());
        let fs12 = build_feedback_state(7, &state, 12);
        assert_eq!(fs12.len(), 0xc + 0x1c);
        let fh = build_feedback_history(9, 3, &[1, 2, 3, 4, 5]);
        assert_eq!(fh.len(), 0xc + 5);
        assert_eq!(fh[0], 1);
        assert_eq!(fh[3], 2); // event_count - 1
        assert_eq!(&fh[12..], &[1, 2, 3, 4, 5]);
    }

    #[test]
    fn feedback_seal_encrypts_and_authenticates() {
        let mut gk = GkCrypt::new(2, &[3u8; 16], &[4u8; 32]);
        let state = ControllerState::idle();
        let mut pkt = build_feedback_state(1, &state, 9);
        let plain_payload = pkt[0xc..].to_vec();
        seal_feedback_packet(&mut gk, 0x120, &mut pkt).unwrap();
        assert_eq!(&pkt[4..8], &0x120u32.to_be_bytes());
        assert_ne!(&pkt[0xc..], &plain_payload[..]);
        // Verify the MAC with a fresh clone of the crypt (feedback packets
        // use their own layout: key_pos at 4, GMAC at 8, payload at 0xc).
        let mut gk2 = GkCrypt::new(2, &[3u8; 16], &[4u8; 32]);
        let received_mac = pkt[8..12].to_vec();
        pkt[8..12].fill(0);
        let expected = gk2.gmac(0x120, &pkt).unwrap();
        assert_eq!(&received_mac[..], &expected[..]);
        pkt[8..12].copy_from_slice(&received_mac);
        // Decrypting restores the plaintext payload.
        let gk3 = GkCrypt::new(2, &[3u8; 16], &[4u8; 32]);
        gk3.decrypt(0x120 + 16, &mut pkt[0xc..]).unwrap();
        assert_eq!(&pkt[0xc..], &plain_payload[..]);
    }

    #[test]
    fn key_pos_advance_matches_chiaki() {
        assert_eq!(key_pos_advance(0), 0);
        assert_eq!(key_pos_advance(16), 16);
        assert_eq!(key_pos_advance(10), 20);
        assert_eq!(key_pos_advance(17), 18);
        assert_eq!(key_pos_advance(100), 104);
    }
}
