//! SCE RUDP: the reliable UDP wrapper used by PlayStation "Remote Play over
//! Internet" (PSN remote play).
//!
//! RUDP runs over a UDP socket pair created by the PSN hole-punching exchange.
//! It carries an HTTP-like registration exchange and the encrypted CTRL
//! messages, and uses an automatic resend buffer for reliable delivery.
//!
//! Ported from chiaki-ng's `lib/src/remote/rudp.c` and `rudpsendbuffer.c`
//! (AGPL-3.0-only-OpenSSL).

use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kairo_core::seq::seq16_lt;
use kairo_core::{Error, Result};

/// Magic constant at bytes 2..6 of every RUDP packet.
pub const RUDP_CONSTANT: u32 = 0x244F_244F;
/// Common RUDP header size.
pub const RUDP_HEADER_SIZE: usize = 8;
/// Number of packets kept in the reliable send buffer.
pub const RUDP_SEND_BUFFER_SIZE: usize = 16;
pub const RUDP_DATA_RESEND_TIMEOUT_MS: u64 = 400;
pub const RUDP_DATA_RESEND_WAKEUP_MS: u64 = 200;
pub const RUDP_DATA_RESEND_TRIES_MAX: u32 = 25;
pub const RUDP_EXPECT_TIMEOUT_MS: u64 = 1000;

/// RUDP packet types (big-endian on the wire).
pub mod packet_type {
    pub const INIT_REQUEST: u16 = 0x8030;
    pub const INIT_RESPONSE: u16 = 0xD000;
    pub const COOKIE_REQUEST: u16 = 0x9030;
    pub const COOKIE_RESPONSE: u16 = 0xA030;
    pub const SESSION_MESSAGE: u16 = 0x2030;
    pub const STREAM_CONNECTION_SWITCH_ACK: u16 = 0x242E;
    pub const ACK: u16 = 0x2430;
    pub const CTRL_MESSAGE: u16 = 0x0230;
    pub const UNKNOWN: u16 = 0x022F;
    pub const OFFSET8: u16 = 0x1230;
    pub const OFFSET10: u16 = 0x2630;
    pub const FINISH: u16 = 0xC000;
}

/// A parsed or constructed RUDP message (optionally with one nested
/// sub-message, as used by `SESSION_MESSAGE` carrying a `CTRL_MESSAGE`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RudpMessage {
    /// High byte of the packet type (e.g. `0xD0` for `INIT_RESPONSE`).
    pub subtype: u8,
    /// Full 16-bit packet type.
    pub kind: u16,
    /// Header size field (high nibble `0xC`, low 12 bits = 8 + data length).
    pub size: u16,
    pub data: Vec<u8>,
    /// `big_endian_u16(data[0..2]) + 1` when `data` has at least 2 bytes.
    pub remote_counter: u16,
    pub sub_message: Option<Box<RudpMessage>>,
}

impl RudpMessage {
    /// Build a message with the standard `0xC` size prefix.
    pub fn new(kind: u16, data: Vec<u8>, sub_message: Option<RudpMessage>) -> Self {
        let remote_counter = if data.len() >= 2 {
            u16::from_be_bytes([data[0], data[1]]).wrapping_add(1)
        } else {
            0
        };
        Self {
            subtype: (kind >> 8) as u8,
            kind,
            size: 0xC000 | (8 + data.len() as u16),
            data,
            remote_counter,
            sub_message: sub_message.map(Box::new),
        }
    }

    /// Parse a RUDP packet (possibly with a nested sub-message).
    pub fn parse(buf: &[u8]) -> Result<Self> {
        if buf.len() < RUDP_HEADER_SIZE {
            return Err(Error::BufferTooSmall);
        }
        let raw_size = u16::from_be_bytes([buf[0], buf[1]]);
        let kind = u16::from_be_bytes([buf[6], buf[7]]);
        let length = (raw_size & 0x0FFF) as usize;
        let remaining = buf.len() - RUDP_HEADER_SIZE;
        let mut data_size = length.saturating_sub(RUDP_HEADER_SIZE);
        if data_size > remaining {
            data_size = remaining;
        }
        let data = buf[RUDP_HEADER_SIZE..RUDP_HEADER_SIZE + data_size].to_vec();
        let remote_counter = if data.len() >= 2 {
            u16::from_be_bytes([data[0], data[1]]).wrapping_add(1)
        } else {
            0
        };
        let sub_remaining = remaining - data_size;
        let sub_message = if sub_remaining >= RUDP_HEADER_SIZE {
            Some(Box::new(Self::parse(&buf[RUDP_HEADER_SIZE + data_size..])?))
        } else {
            None
        };
        Ok(Self {
            subtype: buf[6],
            kind,
            size: raw_size,
            data,
            remote_counter,
            sub_message,
        })
    }

    /// Serialize this message (and any sub-message) to wire bytes.
    pub fn serialize(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(RUDP_HEADER_SIZE + self.data.len() + 64);
        self.serialize_into(&mut out);
        out
    }

    fn serialize_into(&self, out: &mut Vec<u8>) {
        let size = 0xC000u16 | (RUDP_HEADER_SIZE as u16 + self.data.len() as u16);
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(&RUDP_CONSTANT.to_be_bytes());
        out.extend_from_slice(&self.kind.to_be_bytes());
        out.extend_from_slice(&self.data);
        if let Some(sub) = &self.sub_message {
            sub.serialize_into(out);
        }
    }

    /// Unwrap one level of sub-message, dropping the outer data.
    pub fn unwrap_submessage(&mut self) -> bool {
        if let Some(sub) = self.sub_message.take() {
            *self = *sub;
            true
        } else {
            false
        }
    }
}

struct SendPacket {
    seq_num: u16,
    tries: u32,
    last_send_ms: u64,
    buf: Vec<u8>,
}

struct SendBuffer {
    packets: Mutex<Vec<SendPacket>>,
    cv: Condvar,
    sock: Arc<UdpSocket>,
    stop: Arc<AtomicBool>,
    start: Instant,
}

impl SendBuffer {
    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    fn push(&self, seq_num: u16, buf: Vec<u8>) -> Result<()> {
        let mut packets = self.packets.lock().map_err(|_| Error::Unknown)?;
        if packets.len() >= RUDP_SEND_BUFFER_SIZE {
            return Err(Error::BufferTooSmall);
        }
        if packets.iter().any(|p| p.seq_num == seq_num) {
            return Err(Error::InvalidData);
        }
        let was_empty = packets.is_empty();
        packets.push(SendPacket {
            seq_num,
            tries: 0,
            last_send_ms: self.now_ms(),
            buf,
        });
        if was_empty {
            self.cv.notify_all();
        }
        Ok(())
    }

    /// Acknowledge all packets up to and including `seq_num`; returns the
    /// sequence numbers removed.
    fn ack(&self, seq_num: u16) -> Vec<u16> {
        let mut packets = match self.packets.lock() {
            Ok(p) => p,
            Err(_) => return Vec::new(),
        };
        let mut acked = Vec::new();
        packets.retain(|p| {
            if p.seq_num == seq_num || seq16_lt(p.seq_num, seq_num) {
                acked.push(p.seq_num);
                false
            } else {
                true
            }
        });
        let _ = &mut packets;
        acked
    }

    fn run(self: Arc<Self>) {
        loop {
            let mut packets = match self.packets.lock() {
                Ok(p) => p,
                Err(_) => break,
            };
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            if packets.is_empty() {
                let (guard, _) = match self.cv.wait_timeout(packets, Duration::from_millis(500)) {
                    Ok(v) => v,
                    Err(_) => break,
                };
                packets = guard;
                if self.stop.load(Ordering::SeqCst) {
                    break;
                }
                if packets.is_empty() {
                    continue;
                }
            }
            let (guard, _) = match self
                .cv
                .wait_timeout(packets, Duration::from_millis(RUDP_DATA_RESEND_WAKEUP_MS))
            {
                Ok(v) => v,
                Err(_) => break,
            };
            packets = guard;
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            let now = self.now_ms();
            let mut i = 0;
            while i < packets.len() {
                if now.saturating_sub(packets[i].last_send_ms) > RUDP_DATA_RESEND_TIMEOUT_MS {
                    if packets[i].tries >= RUDP_DATA_RESEND_TRIES_MAX {
                        packets.remove(i);
                        continue;
                    }
                    packets[i].last_send_ms = now;
                    packets[i].tries += 1;
                    let _ = self.sock.send(&packets[i].buf);
                }
                i += 1;
            }
        }
    }
}

/// A RUDP session over a connected UDP socket.
pub struct Rudp {
    sock: Arc<UdpSocket>,
    counter: AtomicU16,
    header: u32,
    send: Arc<SendBuffer>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

fn random_u32() -> u32 {
    let mut b = [0u8; 4];
    let _ = kairo_crypto::random_bytes(&mut b);
    u32::from_ne_bytes(b)
}

impl Rudp {
    /// Wrap `sock` in a RUDP session. The socket should be connected to the
    /// remote peer (as chiaki's hole-punched control socket is).
    pub fn new(sock: UdpSocket) -> Result<Self> {
        let sock = Arc::new(sock);
        let stop = Arc::new(AtomicBool::new(false));
        let send = Arc::new(SendBuffer {
            packets: Mutex::new(Vec::with_capacity(RUDP_SEND_BUFFER_SIZE)),
            cv: Condvar::new(),
            sock: sock.clone(),
            stop: stop.clone(),
            start: Instant::now(),
        });
        let thread = {
            let sb = send.clone();
            std::thread::Builder::new()
                .name("kairo-rudp-send".into())
                .spawn(move || sb.run())
                .ok()
        };
        let mut rudp = Self {
            sock,
            counter: AtomicU16::new(0),
            header: 0,
            send,
            stop,
            thread,
        };
        rudp.reset_counter_header();
        Ok(rudp)
    }

    /// Reset the local counter and header to random values (as chiaki does
    /// before sending a fresh INIT_REQUEST).
    pub fn reset_counter_header(&mut self) {
        let counter = (random_u32() % 0x5E00 + 0x1FF) as u16;
        self.counter.store(counter, Ordering::SeqCst);
        self.header = random_u32().wrapping_add(0x8000);
    }

    /// Current local counter (the next value to be used).
    pub fn local_counter(&self) -> u16 {
        self.counter.load(Ordering::SeqCst)
    }

    fn next_counter(&self) -> u16 {
        let tmp = self.counter.load(Ordering::SeqCst);
        let next = if tmp == u16::MAX { 0 } else { tmp + 1 };
        self.counter.store(next, Ordering::SeqCst);
        tmp
    }

    /// Send raw bytes over the RUDP socket.
    pub fn send_raw(&self, buf: &[u8]) -> Result<()> {
        self.sock.send(buf).map(|_| ()).map_err(|_| Error::Network)
    }

    /// Build the 14-byte INIT_REQUEST / COOKIE_REQUEST prefix.
    fn init_data(&self, counter: u16) -> Vec<u8> {
        let mut data = Vec::with_capacity(14);
        data.extend_from_slice(&counter.to_be_bytes());
        data.extend_from_slice(&[0x0B, 0x01, 0x01, 0x00, 0x01, 0x00]);
        data.extend_from_slice(&self.header.to_be_bytes());
        data.extend_from_slice(&[0x05, 0x82]);
        data
    }

    pub fn send_init_message(&self) -> Result<()> {
        let local_counter = self.next_counter();
        let msg = RudpMessage::new(
            packet_type::INIT_REQUEST,
            self.init_data(local_counter),
            None,
        );
        self.send_raw(&msg.serialize())
    }

    pub fn send_cookie_message(&self, response_buf: &[u8]) -> Result<()> {
        let local_counter = self.next_counter();
        let mut data = self.init_data(local_counter);
        data.extend_from_slice(response_buf);
        let msg = RudpMessage::new(packet_type::COOKIE_REQUEST, data, None);
        self.send_raw(&msg.serialize())
    }

    pub fn send_session_message(&self, remote_counter: u16, session_msg: &[u8]) -> Result<()> {
        let local_counter = self.next_counter();
        let mut subdata = Vec::with_capacity(2 + session_msg.len());
        subdata.extend_from_slice(&local_counter.to_be_bytes());
        subdata.extend_from_slice(session_msg);
        let sub = RudpMessage::new(packet_type::CTRL_MESSAGE, subdata, None);
        let mut data = Vec::with_capacity(4);
        data.extend_from_slice(&local_counter.to_be_bytes());
        data.extend_from_slice(&remote_counter.to_be_bytes());
        let msg = RudpMessage::new(packet_type::SESSION_MESSAGE, data, Some(sub));
        self.send_raw(&msg.serialize())
    }

    pub fn send_ack_message(&self, remote_counter: u16) -> Result<()> {
        let counter = self.counter.load(Ordering::SeqCst);
        let mut data = Vec::with_capacity(6);
        data.extend_from_slice(&counter.to_be_bytes());
        data.extend_from_slice(&remote_counter.to_be_bytes());
        data.extend_from_slice(&[0x00, 0x92]);
        let msg = RudpMessage::new(packet_type::ACK, data, None);
        self.send_raw(&msg.serialize())
    }

    pub fn send_ctrl_message(&self, ctrl_message: &[u8]) -> Result<()> {
        let counter = self.next_counter();
        let counter_ack = self.counter.load(Ordering::SeqCst);
        let mut data = Vec::with_capacity(2 + ctrl_message.len());
        data.extend_from_slice(&counter.to_be_bytes());
        data.extend_from_slice(ctrl_message);
        let msg = RudpMessage::new(packet_type::CTRL_MESSAGE, data, None);
        let serialized = msg.serialize();
        self.send_raw(&serialized)?;
        self.send.push(counter_ack, serialized)
    }

    pub fn send_switch_to_stream_connection_message(&self) -> Result<()> {
        let counter = self.next_counter();
        let counter_ack = self.counter.load(Ordering::SeqCst);
        let mut data = Vec::with_capacity(26);
        data.extend_from_slice(&counter.to_be_bytes());
        data.extend_from_slice(&[0x00, 0x00, 0x00, 0x10, 0x00, 0x0D, 0x00, 0x00]);
        let mut random = [0u8; 16];
        let _ = kairo_crypto::random_bytes(&mut random);
        data.extend_from_slice(&random);
        let msg = RudpMessage::new(packet_type::CTRL_MESSAGE, data, None);
        let serialized = msg.serialize();
        self.send_raw(&serialized)?;
        self.send.push(counter_ack, serialized)
    }

    /// Receive one RUDP message, waiting up to `timeout_ms`.
    pub fn recv_timeout(&self, timeout_ms: u64) -> Result<RudpMessage> {
        let _ = self
            .sock
            .set_read_timeout(Some(Duration::from_millis(timeout_ms.max(1))));
        let mut buf = [0u8; 2048];
        match self.sock.recv(&mut buf) {
            Ok(n) if n > RUDP_HEADER_SIZE => RudpMessage::parse(&buf[..n]),
            Ok(_) => Err(Error::Network),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                Err(Error::Timeout)
            }
            Err(_) => Err(Error::Network),
        }
    }

    /// Receive a message with the default RUDP timeout (1 s).
    pub fn select_recv(&self) -> Result<RudpMessage> {
        self.recv_timeout(RUDP_EXPECT_TIMEOUT_MS)
    }

    /// Receive without waiting for data beyond the socket's configured timeout.
    pub fn recv_only(&self) -> Result<RudpMessage> {
        let mut buf = [0u8; 2048];
        match self.sock.recv(&mut buf) {
            Ok(n) if n > RUDP_HEADER_SIZE => RudpMessage::parse(&buf[..n]),
            Ok(_) => Err(Error::Network),
            Err(_) => Err(Error::Network),
        }
    }

    /// Send a handshake message and wait for a matching response, retrying
    /// up to `tries` times. Mirrors `chiaki_rudp_send_recv`.
    pub fn send_recv(
        &self,
        buf: &[u8],
        remote_counter: u16,
        send_type: u16,
        recv_type: u16,
        min_data_size: usize,
        tries: usize,
    ) -> Result<RudpMessage> {
        for _ in 0..tries {
            match send_type {
                packet_type::INIT_REQUEST => self.send_init_message()?,
                packet_type::COOKIE_REQUEST => self.send_cookie_message(buf)?,
                packet_type::ACK => self.send_ack_message(remote_counter)?,
                packet_type::SESSION_MESSAGE => self.send_session_message(remote_counter, buf)?,
                other => return Err(Error::NotSupported(format!("RUDP send type {other:#06x}"))),
            }
            let mut msg = match self.select_recv() {
                Ok(m) => m,
                Err(Error::Timeout) => continue,
                Err(e) => return Err(e),
            };
            // Check the response type, unwrapping sub-messages as needed.
            loop {
                let matched = match recv_type {
                    packet_type::INIT_RESPONSE => msg.subtype == 0xD0,
                    packet_type::COOKIE_RESPONSE => msg.subtype == 0xA0,
                    packet_type::CTRL_MESSAGE => {
                        (msg.subtype & 0x0F) == 0x2 || (msg.subtype & 0x0F) == 0x6
                    }
                    packet_type::FINISH => msg.subtype == 0xC0,
                    other => {
                        return Err(Error::NotSupported(format!("RUDP recv type {other:#06x}")));
                    }
                };
                if matched {
                    break;
                }
                if !msg.unwrap_submessage() {
                    break;
                }
            }
            let matched = match recv_type {
                packet_type::INIT_RESPONSE => msg.subtype == 0xD0,
                packet_type::COOKIE_RESPONSE => msg.subtype == 0xA0,
                packet_type::CTRL_MESSAGE => {
                    (msg.subtype & 0x0F) == 0x2 || (msg.subtype & 0x0F) == 0x6
                }
                packet_type::FINISH => msg.subtype == 0xC0,
                _ => false,
            };
            if !matched || msg.data.len() < min_data_size {
                continue;
            }
            return Ok(msg);
        }
        Err(Error::InvalidResponse)
    }

    /// Acknowledge a remote counter, removing acknowledged packets from the
    /// resend buffer.
    pub fn ack_packet(&self, counter_to_ack: u16) -> Vec<u16> {
        self.send.ack(counter_to_ack)
    }

    /// Number of packets currently awaiting acknowledgement (tests/diagnostics).
    pub fn pending_packets(&self) -> usize {
        self.send.packets.lock().map(|p| p.len()).unwrap_or(0)
    }

    /// Peer address if the socket is connected.
    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.sock.peer_addr().ok()
    }
}

impl Drop for Rudp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.send.cv.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::UdpSocket;

    fn pair() -> (Rudp, Rudp) {
        let a = UdpSocket::bind("127.0.0.1:0").unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").unwrap();
        a.connect(b.local_addr().unwrap()).unwrap();
        b.connect(a.local_addr().unwrap()).unwrap();
        (Rudp::new(a).unwrap(), Rudp::new(b).unwrap())
    }

    #[test]
    fn message_roundtrip_with_submessage() {
        let sub = RudpMessage::new(packet_type::CTRL_MESSAGE, vec![0x12, 0x34, 1, 2, 3], None);
        let msg = RudpMessage::new(
            packet_type::SESSION_MESSAGE,
            vec![0xAA, 0xBB, 0xCC, 0xDD],
            Some(sub),
        );
        let raw = msg.serialize();
        assert_eq!(&raw[2..6], &RUDP_CONSTANT.to_be_bytes());
        let parsed = RudpMessage::parse(&raw).unwrap();
        assert_eq!(parsed.kind, packet_type::SESSION_MESSAGE);
        assert_eq!(parsed.subtype, 0x20);
        assert_eq!(parsed.data, vec![0xAA, 0xBB, 0xCC, 0xDD]);
        assert_eq!(parsed.remote_counter, 0xAABBu16.wrapping_add(1));
        let sub = parsed.sub_message.expect("submessage");
        assert_eq!(sub.kind, packet_type::CTRL_MESSAGE);
        assert_eq!(sub.data, vec![0x12, 0x34, 1, 2, 3]);
        assert_eq!(sub.remote_counter, 0x1235);
    }

    #[test]
    fn init_cookie_handshake_and_retransmit() {
        let (client, server) = pair();
        // Client sends INIT_REQUEST; server answers with INIT_RESPONSE.
        let server_thread = std::thread::spawn(move || {
            let req = server.select_recv().expect("init request");
            assert_eq!(req.kind, packet_type::INIT_REQUEST);
            assert_eq!(req.data.len(), 14);
            assert_eq!(req.data[2..8], [0x0B, 0x01, 0x01, 0x00, 0x01, 0x00]);
            let resp = RudpMessage::new(packet_type::INIT_RESPONSE, vec![0x42; 12], None);
            server.send_raw(&resp.serialize()).unwrap();
            let cookie = server.select_recv().expect("cookie request");
            assert_eq!(cookie.kind, packet_type::COOKIE_REQUEST);
            assert_eq!(cookie.data.len(), 14 + 4);
            assert_eq!(&cookie.data[14..], &[0xDE, 0xAD, 0xBE, 0xEF]);
            let cookie_resp = RudpMessage::new(
                packet_type::COOKIE_RESPONSE,
                vec![0x01, 0x02, 0x03, 0x04],
                None,
            );
            server.send_raw(&cookie_resp.serialize()).unwrap();
            server
        });
        let init_resp = client
            .send_recv(
                &[],
                0,
                packet_type::INIT_REQUEST,
                packet_type::INIT_RESPONSE,
                8,
                3,
            )
            .expect("init response");
        assert_eq!(init_resp.data, vec![0x42; 12]);
        let cookie_resp = client
            .send_recv(
                &[0xDE, 0xAD, 0xBE, 0xEF],
                0,
                packet_type::COOKIE_REQUEST,
                packet_type::COOKIE_RESPONSE,
                2,
                3,
            )
            .expect("cookie response");
        assert_eq!(cookie_resp.data, vec![1, 2, 3, 4]);
        let _server = server_thread.join().unwrap();
    }

    #[test]
    fn ctrl_message_is_retransmitted_until_acked() {
        let (client, server) = pair();
        client.send_ctrl_message(b"hello").unwrap();
        assert_eq!(client.pending_packets(), 1);
        let msg = server.select_recv().expect("ctrl message");
        assert_eq!(msg.kind, packet_type::CTRL_MESSAGE);
        assert_eq!(msg.data[2..], *b"hello");
        let acked = client.ack_packet(msg.remote_counter);
        assert_eq!(acked.len(), 1);
        assert_eq!(client.pending_packets(), 0);

        // An unacked message is re-sent after the resend timeout.
        client.send_ctrl_message(b"again").unwrap();
        let first = server.select_recv().expect("first copy");
        let second = server.select_recv().expect("resend copy");
        assert_eq!(first.data, second.data);
        client.ack_packet(first.remote_counter);
        assert_eq!(client.pending_packets(), 0);
    }

    #[test]
    fn ack_removes_older_sequence_numbers() {
        let (client, server) = pair();
        client.send_ctrl_message(b"one").unwrap();
        client.send_ctrl_message(b"two").unwrap();
        assert_eq!(client.pending_packets(), 2);
        let m1 = server.select_recv().unwrap();
        let m2 = server.select_recv().unwrap();
        let acked = client.ack_packet(m2.remote_counter);
        assert!(acked.contains(&m1.remote_counter));
        assert!(acked.contains(&m2.remote_counter));
        assert_eq!(client.pending_packets(), 0);
    }
}
