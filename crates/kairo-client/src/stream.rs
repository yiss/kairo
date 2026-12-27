//! The stream thread: Takion handshake, BIG/BANG/STREAMINFO exchange,
//! AV packet processing, feedback and heartbeat.
//!
//! Everything that touches the encrypted UDP stream lives in this thread, so
//! the GKCrypt contexts, key state and receivers are owned by a single
//! thread and need no locking. The session manager forwards controller
//! state through a channel and receives application [`Event`]s.

use std::collections::VecDeque;
use std::net::{ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use kairo_core::{AudioHeader, ControllerState, Error, Result, Target, VideoProfile, seq};
use kairo_crypto::{Ecdh, GkCrypt, KeyState, Rpcrypt, gkcrypt::GKCRYPT_BLOCK_SIZE};
use kairo_protocol::feedback::{self, HistoryBuffer, HistoryEvent};
use kairo_protocol::launchspec::LaunchSpec;
use kairo_protocol::receiver::{
    AudioReceiver, HapticsReceiver, VideoEvent, VideoProfileHeader, VideoReceiver,
};
use kairo_protocol::reorder::ReorderQueue;
use kairo_protocol::takion::{self, AvPacket, PacketType, chunk_type, data_type};
use kairo_protocol::tkproto::{self, Message as ProtoMessage};
use log::{debug, info, trace};

use crate::session::Event;

/// UDP port of the Takion stream connection.
pub const STREAM_PORT: u16 = 9296;

const TAKION_EXPECT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONNECT_RESENDS: usize = 3;
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(1000);
const FEEDBACK_STATE_INTERVAL: Duration = Duration::from_millis(200);
const FEEDBACK_HISTORY_TAIL_MS: [u64; 4] = [20, 50, 100, 200];
const FEEDBACK_HISTORY_RESEND_EVENT_COUNT: usize = 8;
const VIDEO_REORDER_TIMEOUT: Duration = Duration::from_micros(takion::TAKION_AV_REORDER_TIMEOUT_US);
const VIDEO_QUEUE_SIZE_EXP: u32 = 6; // 64 entries

/// Parameters handed to the stream thread by the session manager.
pub(crate) struct StreamParams {
    pub host: String,
    pub target: Target,
    pub rpcrypt: Rpcrypt,
    pub session_id: String,
    pub handshake_key: [u8; 16],
    pub ecdh: Ecdh,
    pub video_profile: VideoProfile,
    pub enable_dualsense: bool,
    pub enable_idr_on_fec_failure: bool,
    pub mtu: u32,
    pub rtt_ms: u32,
    /// Pre-connected UDP socket to use (PSN remote play data socket).
    pub socket: Option<UdpSocket>,
}

/// Commands from the session manager to the stream thread.
pub(crate) enum StreamCommand {
    ControllerState(ControllerState),
    /// Stop the stream; the string is reported as the disconnect reason.
    Stop(String),
}

/// Lifecycle notifications for the session manager.
pub(crate) enum StreamEvent {
    Connected,
    /// The stream ended (for any reason); the payload is a human-readable
    /// reason. `Disconnected` has already been sent to the application.
    Ended(String),
}

pub(crate) fn spawn(
    params: StreamParams,
    app_tx: Sender<Event>,
    internal_tx: Sender<StreamEvent>,
    commands: Receiver<StreamCommand>,
) {
    let _ = std::thread::Builder::new()
        .name("kairo-stream".into())
        .spawn(move || {
            let mut ctx = match StreamCtx::new(params, app_tx, internal_tx.clone(), commands) {
                Ok(ctx) => ctx,
                Err(e) => {
                    let _ = internal_tx.send(StreamEvent::Ended(e.to_string()));
                    return;
                }
            };
            ctx.run();
        });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamState {
    ExpectBang,
    ExpectStreamInfo,
    Streaming,
}

struct QueuedVideo {
    packet: AvPacket,
    data: Vec<u8>,
}

struct HistoryLast {
    seq_num: u16,
    event_count: u8,
    payload: Vec<u8>,
    sent_at: Instant,
    tail_resends: usize,
}

struct StreamCtx {
    // Configuration
    target: Target,
    version: u8,
    rpcrypt: Rpcrypt,
    session_id: String,
    handshake_key: [u8; 16],
    ecdh: Ecdh,
    video_profile: VideoProfile,
    enable_dualsense: bool,
    mtu: u32,
    rtt_ms: u32,

    // Transport
    sock: UdpSocket,
    tag_local: u32,
    tag_remote: u32,
    seq_num_local: u32,
    a_rwnd: u32,
    key_state: KeyState,
    key_pos_local: u64,
    gkcrypt_local: Option<GkCrypt>,
    gkcrypt_remote: Option<GkCrypt>,

    // Handshake / stream state
    state: StreamState,
    phase_deadline: Option<Instant>,
    early_streaminfo: Option<Vec<u8>>,
    pending_proto: Vec<u8>,
    audio_header: Option<AudioHeader>,

    // Receivers
    video_receiver: VideoReceiver,
    audio_receiver: AudioReceiver,
    haptics_receiver: HapticsReceiver,
    video_queue: Option<ReorderQueue<QueuedVideo>>,
    video_head_wait: Option<(Instant, u16)>,

    // Feedback / keepalive
    controller_state: ControllerState,
    controller_state_prev: ControllerState,
    history_prev: ControllerState,
    state_seq_num: u16,
    history_seq_num: u16,
    history_buf: HistoryBuffer,
    history_dirty: bool,
    history_queue: VecDeque<(u16, u8, Vec<u8>)>,
    history_last: Option<HistoryLast>,
    controller_changed: bool,
    last_feedback_state: Instant,
    last_heartbeat: Instant,

    // Plumbing
    app_tx: Sender<Event>,
    internal_tx: Sender<StreamEvent>,
    commands: Receiver<StreamCommand>,
    stop_requested: bool,
    stop_reason: Option<String>,
    disconnected_reason: Option<String>,
}

impl StreamCtx {
    fn new(
        params: StreamParams,
        app_tx: Sender<Event>,
        internal_tx: Sender<StreamEvent>,
        commands: Receiver<StreamCommand>,
    ) -> Result<Self> {
        let sock = if let Some(sock) = params.socket {
            // PSN remote play: reuse the hole-punched, connected data socket.
            crate::senkusha::prepare_takion_socket(&sock);
            sock.set_read_timeout(Some(Duration::from_millis(2)))?;
            let _ = sock.set_write_timeout(Some(Duration::from_millis(500)));
            sock
        } else {
            let addr = (params.host.as_str(), STREAM_PORT)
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
            // The connected UDP socket receives ICMP port-unreachable as
            // ConnectionRefused on some platforms, which we want to observe.
            sock.set_read_timeout(Some(Duration::from_millis(2)))?;
            let _ = sock.set_write_timeout(Some(Duration::from_millis(500)));
            sock
        };

        let mut tag_bytes = [0u8; 4];
        kairo_crypto::random_bytes(&mut tag_bytes)?;
        let tag_local = u32::from_ne_bytes(tag_bytes);
        let tag_local = if tag_local == 0 { 0x4823 } else { tag_local };

        let version = params.target.takion_version();
        let mut video_receiver = VideoReceiver::new(params.video_profile.codec);
        video_receiver.enable_idr_on_fec_failure(params.enable_idr_on_fec_failure);

        let now = Instant::now();
        Ok(Self {
            target: params.target,
            version,
            rpcrypt: params.rpcrypt,
            session_id: params.session_id,
            handshake_key: params.handshake_key,
            ecdh: params.ecdh,
            video_profile: params.video_profile,
            enable_dualsense: params.enable_dualsense,
            mtu: params.mtu,
            rtt_ms: params.rtt_ms,
            sock,
            tag_local,
            tag_remote: 0,
            seq_num_local: tag_local,
            a_rwnd: takion::TAKION_A_RWND,
            key_state: KeyState::new(),
            key_pos_local: 0,
            gkcrypt_local: None,
            gkcrypt_remote: None,
            state: StreamState::ExpectBang,
            phase_deadline: None,
            early_streaminfo: None,
            pending_proto: Vec::new(),
            audio_header: None,
            video_receiver,
            audio_receiver: AudioReceiver::new(),
            haptics_receiver: HapticsReceiver::new(),
            video_queue: None,
            video_head_wait: None,
            controller_state: ControllerState::idle(),
            controller_state_prev: ControllerState::idle(),
            history_prev: ControllerState::idle(),
            state_seq_num: 0,
            history_seq_num: 0,
            history_buf: HistoryBuffer::new(16),
            history_dirty: false,
            history_queue: VecDeque::new(),
            history_last: None,
            controller_changed: false,
            last_feedback_state: now,
            last_heartbeat: now,
            app_tx,
            internal_tx,
            commands,
            stop_requested: false,
            stop_reason: None,
            disconnected_reason: None,
        })
    }

    fn emit(&self, event: Event) {
        let _ = self.app_tx.send(event);
    }

    // -----------------------------------------------------------------
    // Main loop
    // -----------------------------------------------------------------

    fn run(&mut self) {
        if let Err(e) = self.handshake() {
            self.finish(format!("Takion handshake failed: {e}"));
            return;
        }
        info!(target: "kairo::stream", "Takion handshake complete (remote tag {:#x})", self.tag_remote);

        if let Err(e) = self.send_big() {
            self.finish(format!("failed to send BIG: {e}"));
            return;
        }
        self.phase_deadline = Some(Instant::now() + Duration::from_secs(5));

        // Large enough for any UDP datagram the console may send.
        let mut recv_buf = vec![0u8; 65536];
        while !self.stop_requested && self.disconnected_reason.is_none() {
            // 1. Commands (drain).
            loop {
                match self.commands.try_recv() {
                    Ok(StreamCommand::ControllerState(state)) => self.on_controller_state(state),
                    Ok(StreamCommand::Stop(reason)) => {
                        self.stop_reason = Some(reason);
                        self.stop_requested = true;
                        break;
                    }
                    Err(crossbeam_channel::TryRecvError::Empty) => break,
                    Err(crossbeam_channel::TryRecvError::Disconnected) => {
                        self.stop_requested = true;
                        break;
                    }
                }
            }
            if self.stop_requested || self.disconnected_reason.is_some() {
                break;
            }

            // 2. Timers: heartbeat, feedback, video reorder timeout.
            let now = Instant::now();
            if self.state != StreamState::Streaming && self.phase_deadline.is_some_and(|d| now >= d)
            {
                let what = if self.state == StreamState::ExpectBang {
                    "BANG"
                } else {
                    "STREAMINFO"
                };
                self.disconnected_reason = Some(format!("{what} timeout"));
                break;
            }
            self.tick_keepalive(now);
            self.tick_feedback(now);
            self.flush_video_queue(now);

            // 3. Receive one datagram.
            match self.sock.recv(&mut recv_buf) {
                Ok(n) => {
                    if n > 0 {
                        self.handle_datagram(&mut recv_buf[..n]);
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => {
                    self.disconnected_reason = Some(format!("stream socket error: {e}"));
                }
            }
        }

        // Graceful shutdown: tell the console we are leaving.
        if self.state == StreamState::Streaming && self.gkcrypt_local.is_some() {
            let _ = self.send_proto(1, &tkproto::encode_disconnect("Client Disconnecting"));
        }
        let reason = if let Some(reason) = self.disconnected_reason.take() {
            reason
        } else if let Some(reason) = self.stop_reason.take() {
            reason
        } else {
            "Stopped".to_string()
        };
        self.finish(reason);
    }

    fn finish(&mut self, reason: String) {
        info!(target: "kairo::stream", "stream ended: {reason}");
        self.emit(Event::Disconnected {
            reason: reason.clone(),
        });
        let _ = self.internal_tx.send(StreamEvent::Ended(reason));
    }

    // -----------------------------------------------------------------
    // Low-level packet sending
    // -----------------------------------------------------------------

    fn recv_timeout(&self, buf: &mut [u8], deadline: Instant) -> Result<usize> {
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(Error::Timeout);
            }
            let remaining = deadline - now;
            self.sock
                .set_read_timeout(Some(remaining.max(Duration::from_millis(1))))?;
            match self.sock.recv(buf) {
                Ok(n) => return Ok(n),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                            | std::io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    if Instant::now() >= deadline {
                        return Err(Error::Timeout);
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn handshake(&mut self) -> Result<()> {
        let init = takion::InitPayload {
            tag: self.tag_local,
            a_rwnd: self.a_rwnd,
            outbound_streams: takion::TAKION_OUTBOUND_STREAMS,
            inbound_streams: takion::TAKION_INBOUND_STREAMS,
            initial_seq_num: self.seq_num_local,
        };
        let mut buf = [0u8; 1500];
        let mut ack = None;
        for attempt in 0..MAX_CONNECT_RESENDS {
            if attempt > 0 {
                debug!(target: "kairo::stream", "resending Takion INIT (attempt {})", attempt + 1);
            }
            self.sock.send(&takion::build_init(&init))?;
            let deadline = Instant::now() + TAKION_EXPECT_TIMEOUT;
            loop {
                let n = match self.recv_timeout(&mut buf, deadline) {
                    Ok(n) => n,
                    Err(Error::Timeout) => break,
                    Err(e) => return Err(e),
                };
                debug!(target: "kairo::stream", "Takion handshake recv {n} bytes: {:02x?}", &buf[..n.min(32)]);
                if let Ok(parsed) =
                    takion::parse_init_ack(&buf[..n], self.tag_local, &mut self.key_state)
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
        if ack.tag == 0 {
            return Err(Error::InvalidResponse);
        }
        if ack.outbound_streams == 0
            || ack.inbound_streams == 0
            || ack.outbound_streams > takion::TAKION_INBOUND_STREAMS
            || ack.inbound_streams < takion::TAKION_OUTBOUND_STREAMS
        {
            return Err(Error::InvalidResponse);
        }
        self.tag_remote = ack.tag;

        let cookie_pkt = takion::build_cookie(self.tag_remote, &ack.cookie);
        let mut got_cookie_ack = false;
        for attempt in 0..MAX_CONNECT_RESENDS {
            if attempt > 0 {
                debug!(target: "kairo::stream", "resending Takion COOKIE (attempt {})", attempt + 1);
            }
            self.sock.send(&cookie_pkt)?;
            let deadline = Instant::now() + TAKION_EXPECT_TIMEOUT;
            loop {
                let n = match self.recv_timeout(&mut buf, deadline) {
                    Ok(n) => n,
                    Err(Error::Timeout) => break,
                    Err(e) => return Err(e),
                };
                match takion::parse_cookie_ack(&buf[..n], self.tag_local, &mut self.key_state) {
                    Ok(true) => {
                        got_cookie_ack = true;
                        break;
                    }
                    Ok(false) => continue, // repeated INIT_ACK; read next datagram
                    Err(_) => continue,    // ignore unrelated packets during handshake
                }
            }
            if got_cookie_ack {
                break;
            }
        }
        if !got_cookie_ack {
            return Err(Error::Timeout);
        }
        self.sock.set_read_timeout(Some(Duration::from_millis(2)))?;
        Ok(())
    }

    /// Allocate a local key position for a payload of `data_size` bytes.
    fn alloc_key_pos(&mut self, data_size: usize) -> u64 {
        if self.gkcrypt_local.is_some() {
            let pos = self.key_pos_local;
            self.key_pos_local = self
                .key_pos_local
                .wrapping_add(takion::key_pos_advance(data_size));
            pos
        } else {
            0
        }
    }

    fn send_packet(&mut self, mut buf: Vec<u8>, key_pos: u64) -> Result<()> {
        if let Some(gk) = self.gkcrypt_local.as_mut() {
            takion::packet_mac(Some(gk), &mut buf, key_pos)?;
        } else {
            takion::packet_mac(None, &mut buf, key_pos)?;
        }
        self.sock.send(&buf)?;
        Ok(())
    }

    fn send_data(&mut self, flags: u8, channel: u16, payload: &[u8]) -> Result<()> {
        let key_pos = self.alloc_key_pos(payload.len());
        let seq = self.seq_num_local;
        self.seq_num_local = self.seq_num_local.wrapping_add(1);
        let buf =
            takion::build_message_data(self.tag_remote, key_pos, flags, seq, channel, payload);
        self.send_packet(buf, key_pos)
    }

    fn send_data_cont(&mut self, flags: u8, channel: u16, payload: &[u8]) -> Result<()> {
        let key_pos = self.alloc_key_pos(payload.len());
        let seq = self.seq_num_local;
        self.seq_num_local = self.seq_num_local.wrapping_add(1);
        let buf =
            takion::build_message_data_cont(self.tag_remote, key_pos, flags, seq, channel, payload);
        self.send_packet(buf, key_pos)
    }

    fn send_proto(&mut self, channel: u16, payload: &[u8]) -> Result<()> {
        self.send_data(1, channel, payload)
    }

    fn send_data_ack(&mut self, seq_num: u32) -> Result<()> {
        // chiaki advances the key position by the full 29-byte packet size.
        let key_pos = self.alloc_key_pos(1 + takion::TAKION_MESSAGE_HEADER_SIZE + 0xc);
        let buf = takion::build_message_data_ack(self.tag_remote, key_pos, seq_num, self.a_rwnd);
        self.send_packet(buf.to_vec(), key_pos)
    }

    // -----------------------------------------------------------------
    // Incoming packets
    // -----------------------------------------------------------------

    fn handle_datagram(&mut self, buf: &mut [u8]) {
        if buf.is_empty() {
            return;
        }
        let base_type = PacketType::from_byte(buf[0]);
        if self.state != StreamState::Streaming {
            debug!(
                target: "kairo::stream",
                "recv {} bytes base_type={base_type:#x} state={:?}: {:02x?}",
                buf.len(),
                self.state,
                &buf[..buf.len().min(24)]
            );
        }
        // Authenticate everything that carries a GMAC once the remote crypt
        // is available. Handshake packets (INIT_ACK etc.) are never
        // authenticated.
        if self.gkcrypt_remote.is_some() && PacketType::mac_offset(base_type).is_some() {
            if let Err(e) =
                takion::verify_packet_mac(self.gkcrypt_remote.as_mut(), &mut self.key_state, buf)
            {
                if self.state == StreamState::Streaming {
                    trace!(target: "kairo::stream", "dropping packet with bad MAC (type {base_type:#x}): {e}");
                } else {
                    debug!(target: "kairo::stream", "dropping packet with bad MAC (type {base_type:#x}): {e}");
                }
                return;
            }
        }
        match base_type {
            x if x == PacketType::Control as u8 => self.handle_control(buf),
            x if x == PacketType::Video as u8 || x == PacketType::Audio as u8 => {
                self.handle_av(x, buf)
            }
            x if x == PacketType::Congestion as u8 => {
                // Console -> client congestion reports are informational.
            }
            other => {
                trace!(target: "kairo::stream", "ignoring Takion packet type {other:#x} ({} bytes)", buf.len());
            }
        }
    }

    fn handle_control(&mut self, buf: &[u8]) {
        let msg = match takion::parse_message(&buf[1..], self.tag_local, &mut self.key_state) {
            Ok(m) => m,
            Err(e) => {
                debug!(target: "kairo::stream", "bad Takion control message ({} bytes): {e}", buf.len());
                return;
            }
        };
        let msg_bytes = &buf[1..];
        match msg.chunk_type {
            chunk_type::DATA => {
                let payload = msg.payload(msg_bytes);
                let Ok(dm) = takion::parse_data_message(payload) else {
                    return;
                };
                match dm.data_type {
                    data_type::PROTOBUF => {
                        // Reassemble fragmented protobuf data messages: all
                        // chunks except the last carry flags without bit 0.
                        let is_last = msg.chunk_flags & 1 != 0;
                        if !is_last {
                            self.pending_proto.extend_from_slice(dm.data);
                            // Guard against a peer that never sets the last flag.
                            if self.pending_proto.len() > 256 * 1024 {
                                self.pending_proto.clear();
                            }
                        } else {
                            let data = if self.pending_proto.is_empty() {
                                dm.data.to_vec()
                            } else {
                                let mut data = std::mem::take(&mut self.pending_proto);
                                data.extend_from_slice(dm.data);
                                data
                            };
                            self.handle_proto(&data);
                        }
                    }
                    data_type::RUMBLE => {
                        if dm.data.len() >= 3 {
                            self.emit(Event::Rumble {
                                unknown: dm.data[0],
                                left: dm.data[1],
                                right: dm.data[2],
                            });
                        }
                    }
                    data_type::TRIGGER_EFFECTS => match crate::TriggerEffects::parse(dm.data) {
                        Some(effects) => self.emit(Event::TriggerEffects(effects)),
                        None => debug!(
                            target: "kairo::stream",
                            "short trigger effects packet ({} bytes)",
                            dm.data.len()
                        ),
                    },
                    data_type::PAD_INFO => {
                        trace!(target: "kairo::stream", "pad info packet ({} bytes)", dm.data.len());
                    }
                    other => {
                        trace!(target: "kairo::stream", "data message with type {other:#x}");
                    }
                }
                // Acknowledge every data message we processed.
                let _ = self.send_data_ack(dm.seq_num);
            }
            chunk_type::DATA_ACK => {
                // Our DATA packets (BIG fragments, heartbeats, ...) are
                // acknowledged here; nothing to retransmit for now.
                if let Ok(ack) = takion::parse_data_ack(msg.payload(msg_bytes)) {
                    if self.state != StreamState::Streaming {
                        debug!(target: "kairo::stream", "DATA_ACK cumulative={} rwnd={}", ack.cumulative_seq_num, ack.a_rwnd);
                    }
                }
            }
            other => {
                trace!(target: "kairo::stream", "ignoring control chunk type {other:#x}");
            }
        }
    }

    fn handle_proto(&mut self, data: &[u8]) {
        let message = match tkproto::decode_message(data) {
            Ok(m) => m,
            Err(e) => {
                debug!(target: "kairo::stream", "failed to decode Takion protobuf ({} bytes): {e}", data.len());
                return;
            }
        };
        match message {
            ProtoMessage::Disconnect { reason } => {
                info!(target: "kairo::stream", "console disconnected us: {reason}");
                self.disconnected_reason = Some(if reason.is_empty() {
                    "Remote disconnected".into()
                } else {
                    reason
                });
            }
            ProtoMessage::Bang(bang) => {
                if self.state != StreamState::ExpectBang {
                    trace!(target: "kairo::stream", "ignoring unexpected BANG");
                    return;
                }
                if !bang.version_accepted {
                    self.disconnected_reason =
                        Some("console did not accept the Takion protocol version".into());
                    return;
                }
                if !bang.encrypted_key_accepted {
                    self.disconnected_reason =
                        Some("console did not accept the encrypted handshake key".into());
                    return;
                }
                if bang.ecdh_pub_key.is_empty() || bang.ecdh_sig.is_empty() {
                    self.disconnected_reason =
                        Some("BANG is missing the console's ECDH key".into());
                    return;
                }
                let secret = match self.ecdh.derive_secret(
                    &bang.ecdh_pub_key,
                    &self.handshake_key,
                    &bang.ecdh_sig,
                ) {
                    Ok(s) => s,
                    Err(e) => {
                        self.disconnected_reason =
                            Some(format!("BANG ECDH verification failed: {e}"));
                        return;
                    }
                };
                info!(target: "kairo::stream", "BANG received (server version {}, ECDH secret established)", bang.server_version);
                self.gkcrypt_local = Some(GkCrypt::new(2, &self.handshake_key, &secret));
                self.gkcrypt_remote = Some(GkCrypt::new(3, &self.handshake_key, &secret));
                self.key_pos_local = 0;
                self.state = StreamState::ExpectStreamInfo;
                self.phase_deadline = Some(Instant::now() + Duration::from_secs(5));
                if let Some(early) = self.early_streaminfo.take()
                    && let Ok(ProtoMessage::StreamInfo(si)) = tkproto::decode_message(&early)
                {
                    self.handle_streaminfo(si);
                }
            }
            ProtoMessage::StreamInfo(si) => match self.state {
                StreamState::ExpectBang => {
                    if self.early_streaminfo.is_none() {
                        debug!(target: "kairo::stream", "STREAMINFO arrived before BANG; buffering");
                        self.early_streaminfo = Some(data.to_vec());
                    }
                }
                StreamState::ExpectStreamInfo => self.handle_streaminfo(si),
                StreamState::Streaming => {
                    trace!(target: "kairo::stream", "ignoring extra STREAMINFO")
                }
            },
            ProtoMessage::StreamInfoAck => {
                trace!(target: "kairo::stream", "received STREAMINFOACK")
            }
            ProtoMessage::Heartbeat => trace!(target: "kairo::stream", "received HEARTBEAT"),
            ProtoMessage::Info(info) => {
                debug!(target: "kairo::stream", "console INFO: fps={} bitrate={} target={} min={} effective_bw={} mtu={}", info.fps, info.bitrate, info.target_bitrate, info.min_bitrate, info.effective_bw, info.mtu);
            }
            ProtoMessage::ConnectionQuality(q) => {
                trace!(target: "kairo::stream", "connection quality: target_bitrate={:?} rtt={:?} loss={:?}", q.target_bitrate, q.rtt, q.loss);
                // Reset the stream stats window; the next interval measures
                // the new bitrate.
                self.video_receiver
                    .frame_processor_mut()
                    .stream_stats
                    .reset();
                self.emit(Event::ConnectionQuality(q));
            }
            ProtoMessage::CorruptFrame { start, end } => {
                debug!(target: "kairo::stream", "console reports corrupt frames {start}..={end}");
            }
            ProtoMessage::Other(t) => {
                trace!(target: "kairo::stream", "ignoring protobuf payload type {t}");
            }
            other => {
                trace!(target: "kairo::stream", "ignoring protobuf message: {other:?}");
            }
        }
    }

    fn handle_streaminfo(&mut self, si: tkproto::StreamInfoPayload) {
        if si.audio_header.len() != kairo_core::audio::AUDIO_HEADER_SIZE {
            self.disconnected_reason = Some(format!(
                "STREAMINFO carries an invalid audio header ({} bytes)",
                si.audio_header.len()
            ));
            return;
        }
        let audio_header = match AudioHeader::parse(&si.audio_header) {
            Ok(h) => h,
            Err(e) => {
                self.disconnected_reason = Some(format!("invalid audio header: {e}"));
                return;
            }
        };
        info!(target: "kairo::stream", "STREAMINFO: {} video profile(s), audio {} ch / {} bit / {} Hz, frame {}",
            si.resolutions.len(), audio_header.channels, audio_header.bits, audio_header.rate, audio_header.frame_size);

        let profiles: Vec<VideoProfileHeader> = si
            .resolutions
            .iter()
            .map(|r| VideoProfileHeader {
                width: r.width,
                height: r.height,
                header: r.video_header.clone(),
            })
            .collect();
        self.video_receiver.set_profiles(profiles.clone());
        self.audio_receiver.reset();
        self.audio_header = Some(audio_header);

        // 1. Acknowledge the stream info (channel 9).
        if let Err(e) = self.send_proto(9, &tkproto::encode_streaminfo_ack()) {
            self.disconnected_reason = Some(format!("failed to send STREAMINFOACK: {e}"));
            return;
        }
        // 2. Announce our controller (channel 1).
        let controller_type = if self.enable_dualsense {
            tkproto::controller_type::DUALSENSE
        } else {
            tkproto::controller_type::DUALSHOCK4
        };
        if let Err(e) = self.send_proto(
            1,
            &tkproto::encode_controller_connection(true, controller_type),
        ) {
            self.disconnected_reason = Some(format!("failed to send CONTROLLERCONNECTION: {e}"));
            return;
        }
        // 3. Enable microphone input: announce a 1-channel, 16-bit, 48 kHz
        //    audio stream (channel 1).
        let mic_header = AudioHeader::new(1, 16, 48000, 480).serialize();
        if let Err(e) = self.send_proto(1, &tkproto::encode_streaminfo_audio_only(&mic_header)) {
            self.disconnected_reason = Some(format!("failed to send mic STREAMINFO: {e}"));
            return;
        }

        self.state = StreamState::Streaming;
        self.phase_deadline = None;
        self.last_heartbeat = Instant::now();
        self.last_feedback_state = Instant::now();
        info!(target: "kairo::stream", "stream connected");
        self.emit(Event::Connected {
            session_id: self.session_id.clone(),
            video_profiles: profiles,
            audio_header,
        });
        let _ = self.internal_tx.send(StreamEvent::Connected);
    }

    // -----------------------------------------------------------------
    // BIG message
    // -----------------------------------------------------------------

    fn send_big(&mut self) -> Result<()> {
        let spec = LaunchSpec {
            target: self.target,
            mtu: self.mtu,
            rtt_ms: self.rtt_ms,
            handshake_key: &self.handshake_key,
            width: self.video_profile.width,
            height: self.video_profile.height,
            max_fps: self.video_profile.max_fps,
            codec: self.video_profile.codec,
            bw_kbps_sent: self.video_profile.bitrate,
        };
        let mut json = spec.to_json()?;
        json.push('\0');
        // Match chiaki-ng exactly: encrypt a zero buffer with RPCrypt counter 0
        // and XOR the JSON plaintext into it. With CFB-128 this differs from
        // encrypting the plaintext directly once the payload exceeds one block.
        let mut enc = vec![0u8; json.len()];
        self.rpcrypt.encrypt_in_place(0, &mut enc);
        for (dst, src) in enc.iter_mut().zip(json.as_bytes()) {
            *dst ^= *src;
        }
        let launch_spec_b64 =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &enc);

        let (ecdh_pub_key, ecdh_sig) = self.ecdh.local_pub_key(&self.handshake_key);
        let big = tkproto::encode_big(
            self.version as u32,
            &self.session_id,
            &launch_spec_b64,
            &ecdh_pub_key,
            &ecdh_sig,
        );
        debug!(target: "kairo::stream", "sending BIG ({} bytes protobuf, {} bytes launch spec)", big.len(), json.len());

        // Fragment according to chiaki: first fragment limit = mtu - 26,
        // continuation limit = mtu - 25 (mtu already reduced by 50 bytes of
        // network overhead).
        let mtu = self.mtu.saturating_sub(50).max(128) as usize;
        let first_limit = mtu - 26;
        let cont_limit = mtu - 25;
        let mut pos = 0usize;
        let mut first = true;
        loop {
            let limit = if first { first_limit } else { cont_limit };
            let remaining = big.len() - pos;
            if remaining <= limit {
                let flags = 1;
                if first {
                    self.send_data(flags, 1, &big[pos..])?;
                } else {
                    self.send_data_cont(flags, 1, &big[pos..])?;
                }
                break;
            }
            if first {
                debug!(target: "kairo::stream", "BIG fragment first len={limit}");
                self.send_data(0, 1, &big[pos..pos + limit])?;
                first = false;
            } else {
                debug!(target: "kairo::stream", "BIG fragment cont len={limit}");
                self.send_data_cont(0, 1, &big[pos..pos + limit])?;
            }
            pos += limit;
        }
        Ok(())
    }

    // -----------------------------------------------------------------
    // AV packets
    // -----------------------------------------------------------------

    fn handle_av(&mut self, base_type: u8, buf: &mut [u8]) {
        if self.gkcrypt_remote.is_none() {
            trace!(target: "kairo::stream", "dropping AV packet received before crypt setup");
            return;
        }
        let packet = match self.version {
            12 => takion::parse_av_packet_v12(&mut self.key_state, buf),
            _ => takion::parse_av_packet_v9(&mut self.key_state, buf),
        };
        let packet = match packet {
            Ok(p) => p,
            Err(e) => {
                trace!(target: "kairo::stream", "bad AV packet: {e}");
                return;
            }
        };
        if packet.is_video != (base_type == PacketType::Video as u8) {
            return;
        }
        // Decrypt the AV payload: keystream starts 16 bytes after key_pos.
        let range = packet.data_offset..packet.data_offset + packet.data_size;
        if let Some(gk) = self.gkcrypt_remote.as_mut() {
            if gk
                .decrypt(
                    packet.key_pos + GKCRYPT_BLOCK_SIZE as u64,
                    &mut buf[range.clone()],
                )
                .is_err()
            {
                return;
            }
        }

        if packet.is_video {
            self.queue_video(packet, buf[range].to_vec(), Instant::now());
        } else if packet.is_haptics {
            let haptics = self.haptics_receiver.av_packet(&packet, &buf[range]);
            for (frame_index, data) in haptics {
                self.emit(Event::Haptics { frame_index, data });
            }
        } else {
            let events = self.audio_receiver.av_packet(&packet, &buf[range]);
            for e in events {
                self.emit(Event::Audio(e));
            }
        }
    }

    fn queue_video(&mut self, packet: AvPacket, data: Vec<u8>, now: Instant) {
        if self.video_queue.is_none() {
            let queue_begin = packet.packet_index.wrapping_sub(packet.unit_index);
            self.video_queue = Some(ReorderQueue::new(VIDEO_QUEUE_SIZE_EXP, queue_begin));
            self.video_head_wait = None;
        }
        let queue = self.video_queue.as_mut().unwrap();
        let dropped = queue.push(packet.packet_index, QueuedVideo { packet, data });
        for (seq_num, _) in dropped {
            trace!(target: "kairo::stream", "video reorder queue dropped packet {seq_num}");
        }
        self.flush_video_queue(now);
    }

    fn flush_video_queue(&mut self, now: Instant) {
        loop {
            let mut made_progress = false;
            loop {
                let Some(queue) = self.video_queue.as_mut() else {
                    return;
                };
                let Some((_, item)) = queue.pull() else {
                    break;
                };
                made_progress = true;
                let events = self.video_receiver.av_packet(&item.packet, &item.data);
                self.handle_video_events(events);
            }
            if made_progress {
                self.video_head_wait = None;
            }
            let Some(queue) = self.video_queue.as_ref() else {
                return;
            };
            if queue.count() == 0 {
                return;
            }
            let begin = queue.begin();
            match self.video_head_wait {
                Some((start, wait_seq)) => {
                    if begin != wait_seq {
                        if seq::seq16_gt(begin, wait_seq) {
                            // Missing head advanced within the same loss burst.
                            self.video_head_wait = Some((start, begin));
                        } else {
                            // A new gap appeared: restart the timeout window.
                            self.video_head_wait = Some((now, begin));
                            return;
                        }
                    }
                    let (start, _) = self.video_head_wait.unwrap();
                    if now.duration_since(start) <= VIDEO_REORDER_TIMEOUT {
                        return;
                    }
                }
                None => {
                    self.video_head_wait = Some((now, begin));
                    return;
                }
            }
            // Timeout exceeded: skip directly to the first buffered packet.
            let Some(skipped) = queue.first_buffered_index() else {
                return;
            };
            if skipped == 0 {
                return;
            }
            debug!(target: "kairo::stream", "video reorder timeout: skipping {skipped} missing packet(s) before {:#x}", begin.wrapping_add(skipped as u16));
            let queue = self.video_queue.as_mut().unwrap();
            queue.skip(skipped);
            self.video_head_wait = None;
        }
    }

    fn handle_video_events(&mut self, events: Vec<VideoEvent>) {
        for event in events {
            match &event {
                VideoEvent::CorruptFrames { start, end } => {
                    debug!(target: "kairo::stream", "reporting corrupt frames {start}..={end}");
                    let _ = self.send_proto(2, &tkproto::encode_corrupt_frame(*start, *end));
                }
                VideoEvent::RequestIdr { retry } => {
                    debug!(target: "kairo::stream", "requesting IDR frame (retry: {retry})");
                    let _ = self.send_proto(2, &tkproto::encode_idr_request());
                }
                VideoEvent::ProfileSwitched {
                    profile_index,
                    header,
                } => {
                    info!(target: "kairo::stream", "switched to video profile {profile_index} ({} byte header)", header.len());
                }
                _ => {}
            }
            self.emit(Event::Video(event));
        }
    }

    // -----------------------------------------------------------------
    // Feedback & heartbeat
    // -----------------------------------------------------------------

    fn on_controller_state(&mut self, state: ControllerState) {
        if state == self.controller_state {
            return;
        }
        // Record history events (button/touch changes) from the previous
        // state to the new one. Each event gets its own history packet.
        let events = feedback::record_state(&self.history_prev, &state);
        for event in events {
            self.push_history_event(event);
        }
        self.history_prev = state.clone();
        self.controller_state = state;
        self.controller_changed = true;
    }

    fn push_history_event(&mut self, event: HistoryEvent) {
        self.history_buf.push(event);
        self.history_seq_num = self.history_seq_num.wrapping_add(1);
        self.history_dirty = true;
        self.flush_history();
    }

    fn flush_history(&mut self) {
        if !self.history_dirty {
            return;
        }
        let payload = self.history_buf.format();
        let event_count = self.history_buf.len() as u8;
        let seq_num = self.history_seq_num.wrapping_sub(1);
        self.history_queue
            .push_back((seq_num, event_count, payload));
        // Keep only the newest events for repetition in subsequent packets.
        if self.history_buf.len() > FEEDBACK_HISTORY_RESEND_EVENT_COUNT {
            self.history_buf
                .truncate(FEEDBACK_HISTORY_RESEND_EVENT_COUNT);
        }
        self.history_dirty = false;
    }

    fn send_feedback_state(&mut self, state: &ControllerState, now: Instant) {
        if self.gkcrypt_local.is_none() {
            return;
        }
        let payload_size = if self.version <= 9 {
            feedback::FEEDBACK_STATE_BUF_SIZE_V9
        } else {
            feedback::FEEDBACK_STATE_BUF_SIZE_V12
        };
        let key_pos = self.alloc_key_pos(payload_size + GKCRYPT_BLOCK_SIZE);
        let mut buf = takion::build_feedback_state(self.state_seq_num, state, self.version);
        self.state_seq_num = self.state_seq_num.wrapping_add(1);
        if let Some(gk) = self.gkcrypt_local.as_mut() {
            if takion::seal_feedback_packet(gk, key_pos, &mut buf).is_ok() {
                let _ = self.sock.send(&buf);
            }
        }
        self.last_feedback_state = now;
    }

    fn send_feedback_history(&mut self, seq_num: u16, event_count: u8, payload: &[u8]) {
        if self.gkcrypt_local.is_none() {
            return;
        }
        let key_pos = self.alloc_key_pos(payload.len() + GKCRYPT_BLOCK_SIZE);
        let mut buf = takion::build_feedback_history(seq_num, event_count, payload);
        if let Some(gk) = self.gkcrypt_local.as_mut() {
            if takion::seal_feedback_packet(gk, key_pos, &mut buf).is_ok() {
                let _ = self.sock.send(&buf);
            }
        }
    }

    fn tick_feedback(&mut self, now: Instant) {
        if self.state != StreamState::Streaming || self.gkcrypt_local.is_none() {
            return;
        }
        // Feedback state: on change (if anything state-relevant changed) or
        // periodically every 200 ms.
        let mut send_state =
            now.duration_since(self.last_feedback_state) >= FEEDBACK_STATE_INTERVAL;
        if self.controller_changed {
            self.controller_changed = false;
            if !self
                .controller_state
                .equals_for_feedback_state(&self.controller_state_prev)
            {
                send_state = true;
            }
        }
        if send_state {
            let state = self.controller_state.clone();
            self.send_feedback_state(&state, now);
            self.controller_state_prev = state;
        }

        // History: send queued packets first, otherwise repeat the last one
        // at 20/50/100/200 ms to protect against UDP loss.
        if let Some((seq_num, event_count, payload)) = self.history_queue.pop_front() {
            self.send_feedback_history(seq_num, event_count, &payload);
            self.history_last = Some(HistoryLast {
                seq_num,
                event_count,
                payload,
                sent_at: now,
                tail_resends: 0,
            });
        } else if let Some(last) = self.history_last.as_mut() {
            if last.tail_resends < FEEDBACK_HISTORY_TAIL_MS.len() {
                let due = last.sent_at
                    + Duration::from_millis(FEEDBACK_HISTORY_TAIL_MS[last.tail_resends]);
                if now >= due {
                    let (seq_num, event_count) = (last.seq_num, last.event_count);
                    let payload = last.payload.clone();
                    last.tail_resends += 1;
                    self.send_feedback_history(seq_num, event_count, &payload);
                }
            }
        }
    }

    fn tick_keepalive(&mut self, now: Instant) {
        if self.state != StreamState::Streaming {
            return;
        }
        if now.duration_since(self.last_heartbeat) >= HEARTBEAT_INTERVAL {
            self.last_heartbeat = now;
            if let Err(e) = self.send_proto(1, &tkproto::encode_heartbeat()) {
                debug!(target: "kairo::stream", "failed to send heartbeat: {e}");
            }
        }
    }
}
