//! Senkusha: MTU and RTT probing over UDP 9297.
//!
//! Before the real stream starts, chiaki's Senkusha exchange measures the
//! path to the console with a bare Takion (protocol version 7, unencrypted)
//! connection:
//!
//! 1. protocol version negotiation (`TAKIONPROTOCOLREQUEST` → `ACK`),
//! 2. an empty BIG → BANG,
//! 3. an echo command plus 10 small AV ping/pong round trips for the RTT,
//! 4. a binary search for the largest inbound MTU (console echoes a video
//!    packet of the requested size),
//! 5. a binary search for the largest outbound MTU (console echoes our raw
//!    AV pings of increasing size).
//!
//! Ported from chiaki-ng's `lib/src/senkusha.c` (AGPL-3.0-only-OpenSSL).

use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

use kairo_core::{Error, Result, Target};
use kairo_crypto::KeyState;
use kairo_protocol::takion::{self, AvPacket, PacketType, chunk_type, data_type};
use kairo_protocol::tkproto::{self, Encoder, Message};

pub const SENKUSHA_PORT: u16 = 9297;
const EXPECT_TIMEOUT: Duration = Duration::from_secs(5);
const PONG_TIMEOUT: Duration = Duration::from_millis(1000);
const PING_COUNT: usize = 10;
const MTU_MIN: u32 = 576;
const MTU_MAX: u32 = 1454;
const MTU_RETRIES: usize = 3;
/// IPv4 (20) + UDP (8) header overhead.
const UDP_OVERHEAD: u32 = 0x1c;
/// v7 AV header sizes (audio without NALU info / video without NALU info).
const V7_AUDIO_HEADER: usize = 0x12;
const V7_VIDEO_HEADER: usize = 0x15;
const AV_HEADER_ADD: u32 = V7_AUDIO_HEADER as u32;

/// Result of a successful Senkusha probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SenkushaResult {
    /// Largest datagram size (bytes) the console can send to us.
    pub mtu_in: u32,
    /// Largest datagram size (bytes) we can send to the console.
    pub mtu_out: u32,
    /// Average round-trip time in microseconds.
    pub rtt_us: u64,
}

struct Probe<'a> {
    sock: &'a UdpSocket,
    tag_local: u32,
    tag_remote: u32,
    seq_num_local: u32,
    key_state: KeyState,
    buf: Vec<u8>,
}

fn random_u32() -> u32 {
    let mut b = [0u8; 4];
    let _ = kairo_crypto::random_bytes(&mut b);
    let v = u32::from_ne_bytes(b);
    if v == 0 { 0x53454e4b } else { v }
}

impl<'a> Probe<'a> {
    fn on_socket(sock: &'a UdpSocket) -> Result<Self> {
        sock.set_read_timeout(Some(Duration::from_millis(20)))?;
        let tag_local = random_u32();
        let mut p = Self {
            sock,
            tag_local,
            tag_remote: 0,
            seq_num_local: tag_local,
            key_state: KeyState::new(),
            buf: vec![0u8; 4096],
        };
        p.handshake()?;
        Ok(p)
    }

    fn recv_until(&mut self, deadline: Instant) -> Option<usize> {
        loop {
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let remaining = deadline - now;
            let _ = self.sock.set_read_timeout(Some(
                remaining
                    .min(Duration::from_millis(20))
                    .max(Duration::from_millis(1)),
            ));
            match self.sock.recv(&mut self.buf) {
                Ok(n) if n > 0 => {
                    log::debug!(target: "kairo::senkusha", "recv {n} bytes: {:02x?}", &self.buf[..n.min(24)]);
                    return Some(n);
                }
                Ok(_) => continue,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                            | std::io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    continue;
                }
                Err(e) => {
                    log::debug!(target: "kairo::senkusha", "recv error: {e}");
                    return None;
                }
            }
        }
    }

    fn handshake(&mut self) -> Result<()> {
        let init = takion::build_init(&takion::InitPayload {
            tag: self.tag_local,
            a_rwnd: takion::TAKION_A_RWND,
            outbound_streams: takion::TAKION_OUTBOUND_STREAMS,
            inbound_streams: takion::TAKION_INBOUND_STREAMS,
            initial_seq_num: self.seq_num_local,
        });
        let mut ack = None;
        for _ in 0..3 {
            self.sock.send(&init)?;
            let deadline = Instant::now() + EXPECT_TIMEOUT;
            while let Some(n) = self.recv_until(deadline) {
                if let Ok(parsed) =
                    takion::parse_init_ack(&self.buf[..n], self.tag_local, &mut self.key_state)
                {
                    ack = Some(parsed);
                    break;
                }
            }
            if ack.is_some() {
                break;
            }
        }
        let ack = ack.ok_or(Error::Timeout)?;
        if ack.tag == 0 || ack.outbound_streams == 0 || ack.inbound_streams == 0 {
            return Err(Error::InvalidResponse);
        }
        self.tag_remote = ack.tag;
        let cookie = takion::build_cookie(self.tag_remote, &ack.cookie);
        for _ in 0..3 {
            self.sock.send(&cookie)?;
            let deadline = Instant::now() + EXPECT_TIMEOUT;
            let mut done = false;
            while let Some(n) = self.recv_until(deadline) {
                match takion::parse_cookie_ack(&self.buf[..n], self.tag_local, &mut self.key_state)
                {
                    Ok(true) => {
                        done = true;
                        break;
                    }
                    _ => continue,
                }
            }
            if done {
                return Ok(());
            }
        }
        Err(Error::Timeout)
    }

    fn send_data(&mut self, flags: u8, channel: u16, payload: &[u8]) -> u32 {
        let seq = self.seq_num_local;
        self.seq_num_local = self.seq_num_local.wrapping_add(1);
        let mut pkt = takion::build_message_data(self.tag_remote, 0, flags, seq, channel, payload);
        let _ = takion::packet_mac(None, &mut pkt, 0);
        let _ = self.sock.send(&pkt);
        seq
    }

    fn wait_data_ack(&mut self, seq: u32, deadline: Instant) -> bool {
        while let Some(n) = self.recv_until(deadline) {
            if PacketType::from_byte(self.buf[0]) != PacketType::Control as u8 || n < 17 {
                continue;
            }
            let Ok(msg) =
                takion::parse_message(&self.buf[1..n], self.tag_local, &mut self.key_state)
            else {
                continue;
            };
            if msg.chunk_type == chunk_type::DATA_ACK {
                if let Ok(ack) = takion::parse_data_ack(msg.payload(&self.buf[1..n])) {
                    if ack.cumulative_seq_num == seq {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn wait_proto(&mut self, deadline: Instant, mut pred: impl FnMut(&Message) -> bool) -> bool {
        while let Some(n) = self.recv_until(deadline) {
            if PacketType::from_byte(self.buf[0]) != PacketType::Control as u8 || n < 17 {
                continue;
            }
            let Ok(msg) =
                takion::parse_message(&self.buf[1..n], self.tag_local, &mut self.key_state)
            else {
                continue;
            };
            if msg.chunk_type != chunk_type::DATA {
                continue;
            }
            let Ok(dm) = takion::parse_data_message(msg.payload(&self.buf[1..n])) else {
                continue;
            };
            if dm.data_type != data_type::PROTOBUF {
                continue;
            }
            if let Ok(m) = tkproto::decode_message(dm.data) {
                if pred(&m) {
                    return true;
                }
            }
        }
        false
    }

    fn wait_av(
        &mut self,
        deadline: Instant,
        mut pred: impl FnMut(&AvPacket, &[u8]) -> bool,
    ) -> bool {
        while let Some(n) = self.recv_until(deadline) {
            let base = PacketType::from_byte(self.buf[0]);
            if base != PacketType::Video as u8 && base != PacketType::Audio as u8 {
                continue;
            }
            let data = &self.buf[..n];
            if let Ok(p) = takion::parse_av_packet_v7(data) {
                if pred(&p, data) {
                    return true;
                }
            }
        }
        false
    }

    fn send_echo(&mut self, enable: bool) -> Result<()> {
        let seq = self.send_data(1, 8, &tkproto::encode_senkusha_echo(enable));
        if !self.wait_data_ack(seq, Instant::now() + EXPECT_TIMEOUT) {
            return Err(Error::Timeout);
        }
        Ok(())
    }

    fn rtt_test(&mut self) -> Result<u64> {
        self.send_echo(true)?;
        let mut acc = 0u64;
        let mut ok = 0u64;
        for ping_index in 0..PING_COUNT as u16 {
            let mut pkt = vec![0u8; 0x224];
            let av = AvPacket {
                codec: 0xff,
                is_video: false,
                frame_index: 0,
                unit_index: ping_index,
                units_in_frame_total: 0x800,
                ..Default::default()
            };
            let hdr = takion::format_av_packet_header_v7(&av, &mut pkt)?;
            let tag = random_u32();
            pkt[hdr + 4..hdr + 8].copy_from_slice(&tag.to_be_bytes());
            let start = Instant::now();
            self.sock.send(&pkt)?;
            let got = self.wait_av(Instant::now() + PONG_TIMEOUT, |p, data| {
                !p.is_video
                    && p.frame_index == 0
                    && p.unit_index == ping_index
                    && p.data_size >= 8
                    && u32::from_be_bytes(p.data(data)[4..8].try_into().unwrap()) == tag
            });
            if got {
                acc += start.elapsed().as_micros() as u64;
                ok += 1;
            }
        }
        self.send_echo(false)?;
        if ok == 0 {
            return Err(Error::Timeout);
        }
        Ok(acc / ok)
    }

    fn mtu_in_test(&mut self, timeout_ms: u64) -> u32 {
        let mut min = MTU_MIN;
        let mut max = MTU_MAX;
        let mut cur = max;
        let mut request_id = 0u32;
        while max - min > 1 {
            let mut success = false;
            for _ in 0..MTU_RETRIES {
                request_id += 1;
                let payload = tkproto::encode_senkusha_mtu(request_id, cur, Some(1));
                self.send_data(1, 8, &payload);
                let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                let id = request_id as u16;
                if self.wait_av(deadline, |p, _| p.is_video && p.frame_index == id) {
                    success = true;
                    break;
                }
            }
            if success {
                min = cur;
            } else {
                max = cur;
            }
            cur = min + (max - min) / 2;
        }
        min
    }

    fn mtu_out_test(&mut self, mtu_in: u32, timeout_ms: u64) -> Result<u32> {
        // Announce our inbound MTU and wait for the console's acknowledgement.
        self.send_data(
            1,
            8,
            &tkproto::encode_senkusha_client_mtu(1, mtu_in, true, Some(mtu_in)),
        );
        let got = self.wait_proto(Instant::now() + EXPECT_TIMEOUT, |m| {
            matches!(m, Message::Senkusha(sp)
                if sp.command == tkproto::senkusha_command::CLIENT_MTU_COMMAND
                    && sp.client_mtu_command.map(|c| c.id == 1).unwrap_or(false))
        });
        if !got {
            return Err(Error::Timeout);
        }

        let max_pkt = (MTU_MAX - UDP_OVERHEAD) as usize;
        let mut buf = vec![0u8; max_pkt];
        const PADDING: &[u8] = b"CHIAKI";
        let pad_start = V7_AUDIO_HEADER + 8;
        for (i, b) in buf[pad_start..].iter_mut().enumerate() {
            *b = PADDING[i % PADDING.len()];
        }

        let mut min = MTU_MIN;
        let mut max = MTU_MAX;
        let mut cur = mtu_in;
        while max - min > 1 {
            let mut success = false;
            for attempt in 0..MTU_RETRIES as u16 {
                let tag = random_u32();
                let av = AvPacket {
                    codec: 0xff,
                    is_video: false,
                    frame_index: 0,
                    unit_index: attempt,
                    units_in_frame_total: 0x800,
                    ..Default::default()
                };
                let hdr = takion::format_av_packet_header_v7(&av, &mut buf)?;
                buf[hdr..hdr + 4].fill(0);
                buf[hdr + 4..hdr + 8].copy_from_slice(&tag.to_be_bytes());
                let len = (cur - UDP_OVERHEAD) as usize;
                if len < hdr + 8 || len > buf.len() {
                    continue;
                }
                if self.sock.send(&buf[..len]).is_err() {
                    continue;
                }
                let deadline = Instant::now() + Duration::from_millis(timeout_ms);
                if self.wait_av(deadline, |p, data| {
                    !p.is_video
                        && p.frame_index == 0
                        && p.unit_index == attempt
                        && p.data_size >= 8
                        && u32::from_be_bytes(p.data(data)[4..8].try_into().unwrap()) == tag
                }) {
                    success = true;
                    break;
                }
            }
            if success {
                min = cur;
            } else {
                max = cur;
            }
            cur = min + (max - min) / 2;
        }

        // Final Client MTU command (state = false) with acknowledgement.
        let seq = self.send_data(
            1,
            8,
            &tkproto::encode_senkusha_client_mtu(2, max, false, Some(mtu_in)),
        );
        let _ = self.wait_data_ack(seq, Instant::now() + EXPECT_TIMEOUT);
        Ok(min)
    }
}

/// Probe the console at `host` for MTU (inbound/outbound) and RTT.
///
/// Falls back to chiaki's defaults in the session manager when this fails.
pub fn probe(host: &str, target: Target) -> Result<SenkushaResult> {
    let addr: SocketAddr = (host, SENKUSHA_PORT)
        .to_socket_addrs()?
        .next()
        .ok_or(Error::InvalidData)?;
    let bind_addr = if addr.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let sock = UdpSocket::bind(bind_addr)?;
    sock.connect(addr)?;
    probe_on_socket(&sock, target)
}

/// Configure a hole-punched data socket for Takion and discard any leftover
/// pairing packets. Mirrors chiaki-ng's `chiaki_takion_connect`: set the
/// receive buffer to `TAKION_A_RWND`, enable DF, and drain the socket for up to
/// one second (stopping after 200 ms of silence).
pub(crate) fn prepare_takion_socket(sock: &UdpSocket) {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let fd = sock.as_raw_fd();
        let rcvbuf: libc::c_int = takion::TAKION_A_RWND as libc::c_int;
        unsafe {
            let _ = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_RCVBUF,
                &rcvbuf as *const _ as *const libc::c_void,
                std::mem::size_of_val(&rcvbuf) as libc::socklen_t,
            );
        }
        #[cfg(target_os = "macos")]
        {
            let on: libc::c_int = 1;
            unsafe {
                let _ = libc::setsockopt(
                    fd,
                    libc::IPPROTO_IP,
                    libc::IP_DONTFRAG,
                    &on as *const _ as *const libc::c_void,
                    std::mem::size_of_val(&on) as libc::socklen_t,
                );
            }
        }
    }

    let max = Duration::from_millis(1000);
    let idle = Duration::from_millis(200);
    let started = Instant::now();
    let mut buf = [0u8; 2048];
    let _ = sock.set_read_timeout(Some(idle));
    while started.elapsed() < max {
        match sock.recv(&mut buf) {
            Ok(n) => {
                log::debug!(
                    target: "kairo::senkusha",
                    "discarding {n} leftover bytes before Takion handshake: {:02x?}",
                    &buf[..n.min(24)]
                );
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) =>
            {
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionRefused => continue,
            Err(e) => {
                log::debug!(target: "kairo::senkusha", "drain error: {e}");
                break;
            }
        }
    }
}

/// Run the Senkusha probe over an already-connected UDP socket (used for PSN
/// remote play, where the hole-punched data socket is reused).
pub fn probe_on_socket(sock: &UdpSocket, _target: Target) -> Result<SenkushaResult> {
    prepare_takion_socket(sock);
    let mut p = Probe::on_socket(sock)?;

    // 1. Protocol version negotiation: offer Takion 9.
    let version_req = tkproto::encode_takion_protocol_request(&[9]);
    p.send_data(1, 1, &version_req);
    let ok = p.wait_proto(Instant::now() + EXPECT_TIMEOUT, |m| {
        matches!(m, Message::TakionProtocolRequestAck { .. })
    });
    if !ok {
        return Err(Error::Timeout);
    }

    // 2. Empty BIG -> BANG.
    let mut big = Encoder::new();
    big.varint_field(1, 9);
    big.string_field(2, "");
    big.string_field(3, "");
    big.bytes_field(4, &[]);
    let mut big_msg = Encoder::new();
    big_msg.varint_field(1, tkproto::msg_type::BIG as u64);
    big_msg.message_field(2, big.bytes());
    p.send_data(1, 1, big_msg.bytes());
    let ok = p.wait_proto(Instant::now() + EXPECT_TIMEOUT, |m| {
        matches!(m, Message::Bang(_))
    });
    if !ok {
        return Err(Error::Timeout);
    }

    // 3. RTT.
    let rtt_us = p.rtt_test()?;
    let timeout_ms = ((rtt_us * 5) / 1000).clamp(5, 500);

    // 4. Inbound MTU, 5. outbound MTU.
    let mtu_in = p.mtu_in_test(timeout_ms);
    let mtu_out = p.mtu_out_test(mtu_in, timeout_ms)?;

    // 6. Disconnect.
    let _ = p.send_data(1, 1, &tkproto::encode_disconnect("Client Disconnecting"));

    Ok(SenkushaResult {
        mtu_in,
        mtu_out,
        rtt_us,
    })
}

// Keep the AV header constant referenced so the relationship to MTU math is documented.
const _: () = assert!(AV_HEADER_ADD == 0x12 && V7_VIDEO_HEADER == 0x15);
