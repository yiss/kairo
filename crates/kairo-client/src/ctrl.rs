//! CTRL thread: encrypted control channel, over TCP 9295 for LAN sessions or
//! over an SCE RUDP control socket for PSN remote play sessions.

use std::io::{Read, Write};
use std::net::ToSocketAddrs;
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender};
use kairo_core::{Error, Result, Target, VideoProfile};
use kairo_crypto::Rpcrypt;
use kairo_protocol::ctrl::{self as proto, CtrlMessage, Outgoing};
use kairo_protocol::http;
use kairo_protocol::rudp::Rudp;
use log::{debug, info, warn};

use crate::psn_holepunch;

pub(crate) enum CtrlEvent {
    SessionId(String),
    PinRequest { incorrect: bool },
    StreamConnectionSwitched,
    Failed(String),
}

pub(crate) enum CtrlCommand {
    Pin(String),
    Stop,
}

pub(crate) struct CtrlParams {
    pub host: String,
    pub port: u16,
    pub target: Target,
    pub rpcrypt: Rpcrypt,
    pub regist_key: [u8; 16],
    pub did: [u8; proto::RP_DID_SIZE],
    pub video_profile: VideoProfile,
    pub enable_dualsense: bool,
    pub enable_keyboard: bool,
    pub connect_timeout: Duration,
    /// When set, use this PSN RUDP control channel instead of a TCP socket.
    pub psn_rudp: Option<Arc<Rudp>>,
}

pub(crate) fn spawn(
    params: CtrlParams,
    events: Sender<CtrlEvent>,
    commands: Receiver<CtrlCommand>,
) {
    let _ = std::thread::Builder::new()
        .name("kairo-ctrl".into())
        .spawn(move || {
            if let Err(e) = run(params, &events, &commands) {
                warn!(target: "kairo::ctrl", "CTRL thread ended with error: {e}");
                let _ = events.send(CtrlEvent::Failed(e.to_string()));
            }
        });
}

fn connect(host: &str, port: u16, timeout: Duration) -> Result<std::net::TcpStream> {
    let addr = (host, port)
        .to_socket_addrs()?
        .next()
        .ok_or(Error::InvalidData)?;
    let stream = std::net::TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

fn send_outgoing(
    stream: Option<&mut std::net::TcpStream>,
    rudp: Option<&Rudp>,
    rpcrypt: &Rpcrypt,
    counter: &mut u64,
    msg: &Outgoing,
) -> Result<()> {
    // Empty payloads are sent unencrypted and do not consume a counter.
    let c = *counter;
    let bytes = proto::encode_message(rpcrypt, c, msg.msg_type, &msg.payload)?;
    debug!(
        target: "kairo::ctrl",
        "CTRL send type={:#x} payload_len={} counter={} bytes={:02x?}",
        msg.msg_type,
        msg.payload.len(),
        c,
        &bytes[..bytes.len().min(40)]
    );
    if !msg.payload.is_empty() {
        *counter += 1;
    }
    if let Some(rudp) = rudp {
        psn_holepunch::rudp_send_ctrl(rudp, &bytes)
    } else if let Some(stream) = stream {
        stream.write_all(&bytes)?;
        Ok(())
    } else {
        Err(Error::Disconnected)
    }
}

fn run(
    params: CtrlParams,
    events: &Sender<CtrlEvent>,
    commands: &Receiver<CtrlCommand>,
) -> Result<()> {
    let handshake = proto::build_handshake_request(
        params.target,
        &params.host,
        params.port,
        &params.rpcrypt,
        &params.regist_key,
        &params.did,
        &params.video_profile,
    )?;
    debug!(target: "kairo::ctrl", "CTRL handshake request:\n{}", handshake.request);
    let mut local_counter = handshake.next_local_counter;
    // chiaki increments the local CTRL crypt counter once for PS5 over PSN RUDP.
    if params.psn_rudp.is_some() && params.target.is_ps5() {
        local_counter += 1;
    }
    let mut remote_counter = 0u64;
    let mut recv_buf: Vec<u8> = Vec::new();
    let mut stream: Option<std::net::TcpStream> = None;
    let psn_rudp = params.psn_rudp.clone();

    let header_bytes = if let Some(rudp) = psn_rudp.as_ref() {
        let (header_bytes, _content, _rc) =
            psn_holepunch::rudp_ctrl_connect(rudp, handshake.request.as_bytes())?;
        info!(target: "kairo::ctrl", "CTRL connected via PSN RUDP to {}:{}", params.host, params.port);
        header_bytes
    } else {
        let mut s = connect(&params.host, params.port, params.connect_timeout)?;
        s.set_write_timeout(Some(Duration::from_secs(5)))?;
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        s.write_all(handshake.request.as_bytes())?;
        let mut buf = Vec::new();
        let header_len = http::read_http_header(&mut s, &mut buf)?;
        recv_buf = buf[header_len..].to_vec();
        s.set_read_timeout(Some(Duration::from_millis(20)))?;
        info!(target: "kairo::ctrl", "CTRL connected to {}:{}", params.host, params.port);
        stream = Some(s);
        buf[..header_len].to_vec()
    };
    let (resp, _) = http::parse_response(&header_bytes)?;
    if resp.code != 200 {
        return Err(Error::HttpNonOk(resp.code));
    }
    if resp
        .header("RP-Prohibit")
        .map(|v| v.trim() == "1")
        .unwrap_or(false)
    {
        return Err(Error::Protocol(
            "console prohibits remote play (RP-Prohibit)".into(),
        ));
    }
    // RP-Server-Type is encrypted and consumes remote crypt counter 0.
    if let Some(value) = resp.header("RP-Server-Type") {
        use base64::Engine;
        if let Ok(mut server_type) = base64::engine::general_purpose::STANDARD.decode(value.trim())
            && server_type.len() == 16
        {
            params
                .rpcrypt
                .decrypt_in_place(remote_counter, &mut server_type);
            remote_counter += 1;
            debug!(target: "kairo::ctrl", "CTRL server type: {}", server_type[0]);
        }
    }

    let mut session_id_received = false;
    let ctrl_started = std::time::Instant::now();
    loop {
        // Like chiaki, fall back to a generated session id if the console
        // does not send one, and enable features in that case.
        if !session_id_received && ctrl_started.elapsed() >= Duration::from_secs(10) {
            let id = proto::fallback_session_id();
            debug!(target: "kairo::ctrl", "no SESSION_ID from console; using fallback session id {id}");
            for msg in proto::enable_features(params.enable_dualsense, params.enable_keyboard) {
                send_outgoing(
                    stream.as_mut(),
                    psn_rudp.as_deref(),
                    &params.rpcrypt,
                    &mut local_counter,
                    &msg,
                )?;
            }
            let _ = events.send(CtrlEvent::SessionId(id));
            session_id_received = true;
        }
        // 1. Outgoing commands.
        loop {
            match commands.try_recv() {
                Ok(CtrlCommand::Pin(pin)) => {
                    send_outgoing(
                        stream.as_mut(),
                        psn_rudp.as_deref(),
                        &params.rpcrypt,
                        &mut local_counter,
                        &proto::login_pin_reply(&pin),
                    )?;
                }
                Ok(CtrlCommand::Stop) => return Ok(()),
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                Err(crossbeam_channel::TryRecvError::Disconnected) => return Ok(()),
            }
        }

        // 2. Read new bytes (TCP) or RUDP frames.
        if let Some(rudp) = psn_rudp.as_ref() {
            match rudp.recv_timeout(20) {
                Ok(msg) => {
                    psn_holepunch::rudp_ctrl_extract(rudp, &msg, &mut recv_buf)?;
                }
                Err(Error::Timeout) => {}
                Err(e) => {
                    debug!(target: "kairo::ctrl", "RUDP receive failed: {e}");
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        } else if let Some(s) = stream.as_mut() {
            let mut tmp = [0u8; 4096];
            match s.read(&mut tmp) {
                Ok(0) => return Err(Error::Disconnected),
                Ok(n) => recv_buf.extend_from_slice(&tmp[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(e.into()),
            }
        }

        // 3. Complete CTRL messages already buffered.
        while recv_buf.len() >= 8 {
            let (payload_len, msg_type) = proto::parse_header(&recv_buf[..8])?;
            let payload_len = payload_len as usize;
            if payload_len > 1_000_000 {
                return Err(Error::InvalidData);
            }
            if recv_buf.len() < 8 + payload_len {
                break;
            }
            let mut payload = recv_buf[8..8 + payload_len].to_vec();
            recv_buf.drain(..8 + payload_len);
            debug!(target: "kairo::ctrl", "CTRL message type={msg_type:#x} payload_len={payload_len} remote_counter={remote_counter}");
            if !payload.is_empty() {
                params
                    .rpcrypt
                    .decrypt_in_place(remote_counter, &mut payload);
                remote_counter += 1;
            }
            match proto::classify_message(msg_type, payload) {
                CtrlMessage::SessionId(p) => {
                    session_id_received = true;
                    let id = match proto::parse_session_id(&p) {
                        Ok(id) => id,
                        Err(_) => {
                            debug!(target: "kairo::ctrl", "SESSION_ID payload malformed; using fallback id");
                            proto::fallback_session_id()
                        }
                    };
                    for msg in
                        proto::enable_features(params.enable_dualsense, params.enable_keyboard)
                    {
                        send_outgoing(
                            stream.as_mut(),
                            psn_rudp.as_deref(),
                            &params.rpcrypt,
                            &mut local_counter,
                            &msg,
                        )?;
                    }
                    let _ = events.send(CtrlEvent::SessionId(id));
                }
                CtrlMessage::HeartbeatReq => {
                    send_outgoing(
                        stream.as_mut(),
                        psn_rudp.as_deref(),
                        &params.rpcrypt,
                        &mut local_counter,
                        &proto::Outgoing::empty(proto::msg_type::HEARTBEAT_REP),
                    )?;
                }
                CtrlMessage::LoginPinReq => {
                    let _ = events.send(CtrlEvent::PinRequest { incorrect: false });
                }
                CtrlMessage::Login(state) => match state {
                    proto::LoginState::PinIncorrect => {
                        let _ = events.send(CtrlEvent::PinRequest { incorrect: true });
                    }
                    proto::LoginState::Success => {
                        debug!(target: "kairo::ctrl", "console accepted the login PIN");
                    }
                    proto::LoginState::Other(v) => {
                        debug!(target: "kairo::ctrl", "unexpected login state {v:#x}");
                    }
                },
                CtrlMessage::SwitchToStreamConnection => {
                    debug!(target: "kairo::ctrl", "console acknowledged switch to stream connection");
                    let _ = events.send(CtrlEvent::StreamConnectionSwitched);
                }
                CtrlMessage::DisplayA(p) => {
                    debug!(target: "kairo::ctrl", "display A state: {:?}", p);
                }
                CtrlMessage::DisplayB(p) => {
                    debug!(target: "kairo::ctrl", "display B state: {:?}", p);
                }
                CtrlMessage::KeyboardOpen(_)
                | CtrlMessage::KeyboardClose
                | CtrlMessage::KeyboardTextChange(_) => {
                    debug!(target: "kairo::ctrl", "keyboard message ignored");
                }
                CtrlMessage::Other { msg_type, payload } => {
                    debug!(target: "kairo::ctrl", "unhandled CTRL message type {msg_type:#x} ({} bytes)", payload.len());
                }
            }
        }
    }
}
