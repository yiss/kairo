//! Session orchestration: session request, CTRL, stream thread lifecycle and
//! the public [`Session`] handle.

use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, select, unbounded};
use kairo_core::{AudioHeader, ControllerState, Error, Result, Target};
use kairo_crypto::{Ecdh, Rpcrypt};
use kairo_protocol::ctrl as ctrl_proto;
use kairo_protocol::http;
use kairo_protocol::receiver::{AudioEvent, VideoEvent, VideoProfileHeader};
use kairo_protocol::session::{self as session_proto, SessionOutcome};
use kairo_protocol::tkproto::ConnectionQualityPayload;
use log::{debug, info, warn};

use crate::config::{ConnectConfig, PsnConnectConfig};
use crate::ctrl::{self, CtrlCommand, CtrlEvent, CtrlParams};
use crate::stream::{self, StreamCommand, StreamEvent, StreamParams};

/// DualSense adaptive trigger effect packet from the console.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TriggerEffects {
    pub type_left: u8,
    pub type_right: u8,
    pub left: [u8; 10],
    pub right: [u8; 10],
}

impl TriggerEffects {
    /// Parse the payload of a Takion `TRIGGER_EFFECTS` data message
    /// (chiaki-ng layout: type at bytes 1/2, effect data at 5..15 and 15..25).
    pub fn parse(data: &[u8]) -> Option<Self> {
        if data.len() < 25 {
            return None;
        }
        let mut left = [0u8; 10];
        let mut right = [0u8; 10];
        left.copy_from_slice(&data[5..15]);
        right.copy_from_slice(&data[15..25]);
        Some(Self {
            type_left: data[1],
            type_right: data[2],
            left,
            right,
        })
    }
}

/// Events emitted by a [`Session`].
#[derive(Debug, Clone)]
pub enum Event {
    /// The console asks for the 8-digit login PIN shown on its screen.
    /// Reply with [`Session::send_pin`] / [`Command::Pin`].
    PinRequest { incorrect: bool },
    /// The stream is up and media frames will follow.
    Connected {
        session_id: String,
        video_profiles: Vec<VideoProfileHeader>,
        audio_header: AudioHeader,
    },
    /// Video receiver event: profile switch, complete frame, IDR/corrupt
    /// frame notifications.
    Video(VideoEvent),
    /// Audio receiver event: Opus frame or loss concealment.
    Audio(AudioEvent),
    /// PS5 haptics frame.
    Haptics { frame_index: u16, data: Vec<u8> },
    /// Rumble request from the console.
    Rumble { unknown: u8, left: u8, right: u8 },
    /// DualSense adaptive trigger effect update from the console.
    TriggerEffects(TriggerEffects),
    /// Periodic connection quality report from the console.
    ConnectionQuality(ConnectionQualityPayload),
    /// The session ended (for any reason). No further events follow.
    Disconnected { reason: String },
}

/// Commands accepted by a [`Session`].
#[derive(Debug, Clone)]
pub enum Command {
    /// Answer a [`Event::PinRequest`] with the 8-digit PIN.
    Pin(String),
    /// Update the controller state sent to the console.
    ControllerState(ControllerState),
    /// Stop the session.
    Stop,
}

/// Handle to a running Remote Play session.
///
/// Dropping the handle stops the session.
pub struct Session {
    events: Receiver<Event>,
    commands: Sender<Command>,
}

impl Session {
    /// Connect to the console described by `config`.
    ///
    /// Returns immediately; progress is reported through [`Event`]s. The
    /// first event is either [`Event::PinRequest`] (answer it with
    /// [`Self::send_pin`]) or [`Event::Disconnected`].
    pub fn connect(config: ConnectConfig) -> Result<Session> {
        let (app_tx, app_rx) = unbounded();
        let (cmd_tx, cmd_rx) = unbounded();
        std::thread::Builder::new()
            .name("kairo-session".into())
            .spawn(move || manager_thread(config, app_tx, cmd_rx))
            .map_err(|_| Error::Unknown)?;
        Ok(Session {
            events: app_rx,
            commands: cmd_tx,
        })
    }

    /// Blocking receive of the next event. Returns `None` once the session
    /// has fully shut down.
    pub fn recv(&self) -> Option<Event> {
        self.events.recv().ok()
    }

    /// Receive the next event, waiting at most `timeout`.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<Event> {
        self.events.recv_timeout(timeout).ok()
    }

    /// Access the raw event channel (useful for `select!`).
    pub fn events(&self) -> &Receiver<Event> {
        &self.events
    }

    /// Access the raw command channel.
    pub fn commands(&self) -> &Sender<Command> {
        &self.commands
    }

    /// Answer a login PIN request.
    pub fn send_pin(&self, pin: impl Into<String>) {
        let _ = self.commands.send(Command::Pin(pin.into()));
    }

    /// Send a new controller state to the console.
    pub fn set_controller_state(&self, state: ControllerState) {
        let _ = self.commands.send(Command::ControllerState(state));
    }

    /// Ask the session to stop.
    pub fn stop(&self) {
        let _ = self.commands.send(Command::Stop);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Stop);
    }
}

/// Perform one session-init request against `host` and return the parsed
/// response. `host` may be an IP address or a hostname.
pub(crate) fn session_request_once(
    host: &str,
    target: Target,
    regist_key: &[u8],
    timeout: Duration,
) -> Result<session_proto::SessionResponse> {
    let addr = (host, session_proto::SESSION_PORT)
        .to_socket_addrs()?
        .next()
        .ok_or(Error::InvalidData)?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let request =
        session_proto::build_request(target, host, session_proto::SESSION_PORT, regist_key)?;
    stream.write_all(request.as_bytes())?;
    let mut buf = Vec::new();
    let header_len = http::read_http_header(&mut stream, &mut buf)?;
    let (resp, _) = http::parse_response(&buf[..header_len])?;
    session_proto::parse_response(&resp)
}

struct PsnRuntime {
    holepunch: crate::psn_holepunch::HolepunchSession,
    rudp: Arc<kairo_protocol::rudp::Rudp>,
    host: String,
    ctrl_port: u16,
    nonce: [u8; 16],
}

/// Establish a PSN remote play session up to the RUDP session-init exchange:
/// create the PSN session, punch the control hole, register over RUDP and
/// request a Remote Play session (with RP-Version negotiation).
fn setup_psn(
    psn_cfg: PsnConnectConfig,
    target: &mut Target,
    regist_key: &mut [u8; 16],
    morning: &mut [u8; 16],
    fail_reason: &mut String,
) -> std::result::Result<PsnRuntime, ()> {
    use crate::psn::PsnClient;
    use crate::psn_holepunch::{self, HolepunchPortType, HolepunchSession};

    macro_rules! psn_try {
        ($expr:expr, $what:expr) => {
            match $expr {
                Ok(v) => v,
                Err(e) => {
                    *fail_reason = format!("PSN remote play ({}): {e}", $what);
                    return Err(());
                }
            }
        };
    }

    let account_id = psn_try!(psn_cfg.credentials.account_id_bytes(), "account id");
    let console_uid = psn_try!(
        psn_holepunch::decode_duid(&psn_cfg.console_duid),
        "console DUID"
    );
    // A console in rest mode may answer the PSN session with an OFFER and then
    // TERMINATE after ~10 s if it has not finished waking enough to answer the
    // UDP pairing packet. Retry with a fresh session so the wake command has
    // time to take effect (this is what the official client's "Waking console"
    // phase effectively does).
    let mut attempt = 0u32;
    let (holepunch, ctrl_sock) = loop {
        attempt += 1;
        let client = PsnClient::new(psn_cfg.credentials.clone());
        let mut holepunch = HolepunchSession::new(client, psn_cfg.console_type);
        info!(target: "kairo::session", "PSN: creating remote play session for {:?} (attempt {attempt})", psn_cfg.console_type);
        if let Err(e) = holepunch.create() {
            *fail_reason = format!("PSN remote play (create session): {e}");
            return Err(());
        }
        if let Err(e) = holepunch.create_offer(HolepunchPortType::Ctrl) {
            *fail_reason = format!("PSN remote play (control offer): {e}");
            return Err(());
        }
        if let Err(e) = holepunch.start(&console_uid, psn_cfg.console_type) {
            *fail_reason = format!("PSN remote play (start session): {e}");
            return Err(());
        }
        match holepunch.punch_hole(HolepunchPortType::Ctrl) {
            Ok(()) => {
                let Some(sock) = holepunch.take_ctrl_socket() else {
                    *fail_reason = "PSN remote play: no control socket after hole punch".into();
                    return Err(());
                };
                break (holepunch, sock);
            }
            Err(e) => {
                if attempt >= 3 {
                    *fail_reason = format!("PSN remote play (punch control hole): {e}");
                    return Err(());
                }
                warn!(target: "kairo::session", "PSN: control hole punch attempt {attempt} failed ({e}); retrying while console wakes");
                holepunch.fini();
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    };
    let rudp = Arc::new(psn_try!(
        kairo_protocol::rudp::Rudp::new(ctrl_sock),
        "RUDP init"
    ));

    // Register over RUDP (refreshes regist key / morning for this session).
    let registered = psn_try!(
        psn_holepunch::psn_register(&rudp, *target, &account_id, &holepunch.regist_info()),
        "RUDP registration"
    );
    *regist_key = registered.rp_regist_key_or(*regist_key);
    *morning = registered.rp_key;
    let ps_ip = holepunch.selected_ip().to_string();
    let ctrl_port = holepunch.ctrl_port();
    info!(target: "kairo::session", "PSN: control channel {}:{} registered; requesting session", ps_ip, ctrl_port);

    // Session-init over RUDP with RP-Version negotiation.
    let mut nonce = None;
    for _ in 0..3 {
        let resp = psn_try!(
            psn_holepunch::psn_session_request_once(&rudp, *target, &ps_ip, ctrl_port, regist_key),
            "session request"
        );
        match session_proto::interpret_response(*target, &resp) {
            SessionOutcome::Accepted { nonce: n } => {
                nonce = Some(n);
                break;
            }
            SessionOutcome::VersionMismatch {
                target: new_target,
                rp_version,
            } => {
                info!(target: "kairo::session", "console reports RP-Version {rp_version}; retrying as {new_target:?}");
                *target = new_target;
                *fail_reason = format!("RP-Version mismatch (console reports {rp_version})");
                continue;
            }
            SessionOutcome::Rejected { reason, message } => {
                *fail_reason = format!("session rejected: {message} ({reason:#x})");
                return Err(());
            }
        }
    }
    let Some(nonce) = nonce else {
        return Err(());
    };
    info!(target: "kairo::session", "PSN session accepted by {target:?}; starting CTRL over RUDP");
    Ok(PsnRuntime {
        holepunch,
        rudp,
        host: ps_ip,
        ctrl_port,
        nonce,
    })
}

struct PsnEstablished {
    psn_ctx: PsnRuntime,
    rpcrypt: Rpcrypt,
    ctrl_evt_rx: Receiver<CtrlEvent>,
    ctrl_cmd_tx: Sender<CtrlCommand>,
    session_id: String,
    data_socket: UdpSocket,
}

/// Establish the complete PSN path (control + CTRL session + data hole punch),
/// retrying whole sessions while a waking console is still bringing up its
/// Remote Play UDP endpoints.
#[allow(clippy::too_many_arguments)]
fn establish_psn(
    config: &ConnectConfig,
    psn_cfg: PsnConnectConfig,
    target: &mut Target,
    regist_key: &mut [u8; 16],
    morning: &mut [u8; 16],
    app_tx: &Sender<Event>,
    cmd_rx: &Receiver<Command>,
    fail_reason: &mut String,
) -> std::result::Result<PsnEstablished, ()> {
    use crate::psn_holepunch::HolepunchPortType;
    for outer in 1..=3u32 {
        info!(target: "kairo::session", "PSN: establishing remote play session (outer attempt {outer})");
        let mut rt = setup_psn(psn_cfg.clone(), target, regist_key, morning, fail_reason)?;
        let rpcrypt = match Rpcrypt::init_auth(*target, &rt.nonce, morning) {
            Ok(r) => r,
            Err(e) => {
                *fail_reason = format!("failed to derive session keys: {e}");
                rt.holepunch.fini();
                return Err(());
            }
        };
        let did = ctrl_proto::generate_did().unwrap_or([0u8; ctrl_proto::RP_DID_SIZE]);
        let (ctrl_evt_tx, ctrl_evt_rx) = unbounded();
        let (ctrl_cmd_tx, ctrl_cmd_rx) = unbounded();
        ctrl::spawn(
            CtrlParams {
                host: rt.host.clone(),
                port: rt.ctrl_port,
                target: *target,
                rpcrypt: rpcrypt.clone(),
                regist_key: *regist_key,
                did,
                video_profile: config.video_profile,
                enable_dualsense: config.enable_dualsense,
                enable_keyboard: config.enable_keyboard,
                connect_timeout: config.connect_timeout,
                psn_rudp: Some(rt.rudp.clone()),
            },
            ctrl_evt_tx,
            ctrl_cmd_rx,
        );

        let mut session_id: Option<String> = None;
        let mut stop = false;
        let mut retry = false;
        while session_id.is_none() && !stop && !retry {
            select! {
                recv(ctrl_evt_rx) -> ev => match ev {
                    Ok(CtrlEvent::SessionId(id)) => session_id = Some(id),
                    Ok(CtrlEvent::PinRequest { incorrect }) => {
                        let _ = app_tx.send(Event::PinRequest { incorrect });
                    }
                    Ok(CtrlEvent::StreamConnectionSwitched) => {}
                    Ok(CtrlEvent::Failed(reason)) => {
                        *fail_reason = format!("CTRL failed: {reason}");
                        retry = true;
                    }
                    Err(_) => {
                        *fail_reason = "CTRL connection closed".into();
                        retry = true;
                    }
                },
                recv(cmd_rx) -> cmd => match cmd {
                    Ok(Command::Pin(pin)) => { let _ = ctrl_cmd_tx.send(CtrlCommand::Pin(pin)); }
                    Ok(Command::ControllerState(_)) => {}
                    Ok(Command::Stop) => {
                        let _ = ctrl_cmd_tx.send(CtrlCommand::Stop);
                        let _ = app_tx.send(Event::Disconnected { reason: "Stopped".into() });
                        stop = true;
                    }
                    Err(_) => {
                        let _ = ctrl_cmd_tx.send(CtrlCommand::Stop);
                        stop = true;
                    }
                }
            }
        }
        if stop {
            let _ = ctrl_cmd_tx.send(CtrlCommand::Stop);
            rt.holepunch.fini();
            return Err(());
        }
        let Some(session_id) = session_id else {
            let _ = ctrl_cmd_tx.send(CtrlCommand::Stop);
            rt.holepunch.fini();
            if outer < 3 {
                warn!(target: "kairo::session", "PSN: CTRL session attempt {outer} failed ({fail_reason}); retrying");
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            return Err(());
        };
        info!(target: "kairo::session", "session id received; probing MTU/RTT");

        let res = rt
            .holepunch
            .create_offer(HolepunchPortType::Data)
            .and_then(|_| rt.holepunch.punch_hole(HolepunchPortType::Data));
        if let Err(e) = res {
            let _ = ctrl_cmd_tx.send(CtrlCommand::Stop);
            rt.holepunch.fini();
            if outer < 3 {
                warn!(target: "kairo::session", "PSN: data hole punch attempt {outer} failed ({e}); retrying whole session");
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            *fail_reason = format!("PSN remote play (data hole punch): {e}");
            return Err(());
        }
        let Some(data_socket) = rt.holepunch.take_data_socket() else {
            let _ = ctrl_cmd_tx.send(CtrlCommand::Stop);
            rt.holepunch.fini();
            *fail_reason = "PSN remote play: no data socket after hole punch".into();
            return Err(());
        };
        return Ok(PsnEstablished {
            psn_ctx: rt,
            rpcrypt,
            ctrl_evt_rx,
            ctrl_cmd_tx,
            session_id,
            data_socket,
        });
    }
    Err(())
}

trait RegisteredExt {
    fn rp_regist_key_or(&self, fallback: [u8; 16]) -> [u8; 16];
}
impl RegisteredExt for kairo_protocol::regist::RegisteredHost {
    fn rp_regist_key_or(&self, fallback: [u8; 16]) -> [u8; 16] {
        if self.rp_regist_key == [0u8; 16] {
            fallback
        } else {
            self.rp_regist_key
        }
    }
}

fn manager_thread(config: ConnectConfig, app_tx: Sender<Event>, cmd_rx: Receiver<Command>) {
    // -------------------------------------------------------------
    // 1. Session request (with RP-Version negotiation)
    // -------------------------------------------------------------
    let mut target = config.target;
    let mut regist_key = config.regist_key;
    let mut morning = config.morning;
    let mut fail_reason = String::from("session request failed");

    let psn_established = if let Some(psn_cfg) = config.psn.clone() {
        match establish_psn(
            &config,
            psn_cfg,
            &mut target,
            &mut regist_key,
            &mut morning,
            &app_tx,
            &cmd_rx,
            &mut fail_reason,
        ) {
            Ok(est) => Some(est),
            Err(()) => {
                let _ = app_tx.send(Event::Disconnected {
                    reason: fail_reason,
                });
                return;
            }
        }
    } else {
        None
    };

    let rpcrypt: Rpcrypt;
    let ctrl_evt_rx: Receiver<CtrlEvent>;
    let ctrl_cmd_tx: Sender<CtrlCommand>;
    let mut session_id: Option<String>;
    let mut data_socket: Option<UdpSocket> = None;
    let mut psn_ctx: Option<PsnRuntime> = None;

    if let Some(est) = psn_established {
        let PsnEstablished {
            psn_ctx: ctx,
            rpcrypt: rc,
            ctrl_evt_rx: evt_rx,
            ctrl_cmd_tx: cmd_tx,
            session_id: sid,
            data_socket: ds,
        } = est;
        psn_ctx = Some(ctx);
        rpcrypt = rc;
        ctrl_evt_rx = evt_rx;
        ctrl_cmd_tx = cmd_tx;
        session_id = Some(sid);
        data_socket = Some(ds);
    } else {
        let mut nonce = None;
        for attempt in 0..3 {
            match session_request_once(&config.host, target, &regist_key, config.connect_timeout) {
                Ok(resp) => match session_proto::interpret_response(target, &resp) {
                    SessionOutcome::Accepted { nonce: n } => {
                        nonce = Some(n);
                        break;
                    }
                    SessionOutcome::VersionMismatch {
                        target: new_target,
                        rp_version,
                    } => {
                        info!(target: "kairo::session", "console reports RP-Version {rp_version}; retrying as {new_target:?}");
                        target = new_target;
                        fail_reason = format!("RP-Version mismatch (console reports {rp_version})");
                        let _ = attempt;
                        continue;
                    }
                    SessionOutcome::Rejected { reason, message } => {
                        fail_reason = format!("session rejected: {message} ({reason:#x})");
                        break;
                    }
                },
                Err(e) => {
                    fail_reason = format!("session request failed: {e}");
                    break;
                }
            }
        }
        let Some(n) = nonce else {
            let _ = app_tx.send(Event::Disconnected {
                reason: fail_reason,
            });
            return;
        };
        info!(target: "kairo::session", "session accepted by {target:?}; starting CTRL");
        rpcrypt = match Rpcrypt::init_auth(target, &n, &morning) {
            Ok(r) => r,
            Err(e) => {
                let _ = app_tx.send(Event::Disconnected {
                    reason: format!("failed to derive session keys: {e}"),
                });
                return;
            }
        };
        let did = ctrl_proto::generate_did().unwrap_or([0u8; ctrl_proto::RP_DID_SIZE]);
        let (ctrl_evt_tx, evt_rx) = unbounded();
        let (cmd_tx, ctrl_cmd_rx) = unbounded();
        ctrl::spawn(
            CtrlParams {
                host: config.host.clone(),
                port: ctrl_proto::SESSION_CTRL_PORT,
                target,
                rpcrypt: rpcrypt.clone(),
                regist_key,
                did,
                video_profile: config.video_profile,
                enable_dualsense: config.enable_dualsense,
                enable_keyboard: config.enable_keyboard,
                connect_timeout: config.connect_timeout,
                psn_rudp: None,
            },
            ctrl_evt_tx,
            ctrl_cmd_rx,
        );
        ctrl_evt_rx = evt_rx;
        ctrl_cmd_tx = cmd_tx;
        session_id = None;
        let mut stop = false;
        while session_id.is_none() && !stop {
            select! {
                recv(ctrl_evt_rx) -> ev => match ev {
                    Ok(CtrlEvent::SessionId(id)) => session_id = Some(id),
                    Ok(CtrlEvent::PinRequest { incorrect }) => {
                        let _ = app_tx.send(Event::PinRequest { incorrect });
                    }
                    Ok(CtrlEvent::StreamConnectionSwitched) => {}
                    Ok(CtrlEvent::Failed(reason)) => {
                        let _ = app_tx.send(Event::Disconnected { reason: format!("CTRL failed: {reason}") });
                        stop = true;
                    }
                    Err(_) => {
                        let _ = app_tx.send(Event::Disconnected { reason: "CTRL connection closed".into() });
                        stop = true;
                    }
                },
                recv(cmd_rx) -> cmd => match cmd {
                    Ok(Command::Pin(pin)) => { let _ = ctrl_cmd_tx.send(CtrlCommand::Pin(pin)); }
                    Ok(Command::ControllerState(_)) => {}
                    Ok(Command::Stop) => {
                        let _ = ctrl_cmd_tx.send(CtrlCommand::Stop);
                        let _ = app_tx.send(Event::Disconnected { reason: "Stopped".into() });
                        stop = true;
                    }
                    Err(_) => {
                        let _ = ctrl_cmd_tx.send(CtrlCommand::Stop);
                        stop = true;
                    }
                }
            }
        }
        if session_id.is_none() {
            return;
        }
        info!(target: "kairo::session", "session id received; probing MTU/RTT");
    }

    // -------------------------------------------------------------
    // 3c. Senkusha: MTU / RTT probe on UDP 9297 (or the PSN data socket)
    // -------------------------------------------------------------
    let senkusha = match data_socket.as_ref() {
        Some(sock) => crate::senkusha::probe_on_socket(sock, target),
        None => crate::senkusha::probe(&config.host, target),
    };
    let senkusha = match senkusha {
        Ok(r) => {
            info!(
                target: "kairo::session",
                "Senkusha: MTU in {} / out {}, RTT {:.2} ms",
                r.mtu_in,
                r.mtu_out,
                r.rtt_us as f64 / 1000.0
            );
            r
        }
        Err(e) => {
            warn!(
                target: "kairo::session",
                "Senkusha failed ({e}); using fallback MTU {} / RTT {} ms",
                config.mtu,
                config.rtt_ms
            );
            crate::senkusha::SenkushaResult {
                mtu_in: config.mtu,
                mtu_out: config.mtu,
                rtt_us: config.rtt_ms as u64 * 1000,
            }
        }
    };
    let stream_mtu = senkusha.mtu_in.min(senkusha.mtu_out).max(576);
    let stream_rtt_ms = senkusha.rtt_us.div_ceil(1000).max(1) as u32;

    // -------------------------------------------------------------
    // 3d. PSN: switch the console's CTRL connection to the stream socket
    // -------------------------------------------------------------
    if let Some(rt) = psn_ctx.as_ref() {
        if let Err(e) = rt.rudp.send_switch_to_stream_connection_message() {
            let _ = ctrl_cmd_tx.send(CtrlCommand::Stop);
            let _ = app_tx.send(Event::Disconnected {
                reason: format!("PSN switch to stream connection failed: {e}"),
            });
            if let Some(rt) = psn_ctx.as_mut() {
                rt.holepunch.fini();
            }
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut switched = false;
        while !switched && Instant::now() < deadline {
            match ctrl_evt_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(CtrlEvent::StreamConnectionSwitched) => switched = true,
                Ok(CtrlEvent::PinRequest { incorrect }) => {
                    let _ = app_tx.send(Event::PinRequest { incorrect });
                }
                Ok(CtrlEvent::Failed(reason)) => {
                    let _ = app_tx.send(Event::Disconnected {
                        reason: format!("CTRL failed: {reason}"),
                    });
                    if let Some(rt) = psn_ctx.as_mut() {
                        rt.holepunch.fini();
                    }
                    return;
                }
                Ok(CtrlEvent::SessionId(id)) => {
                    // The console can send the real session id after we already
                    // fell back to a generated one; prefer the real id for BIG.
                    debug!(target: "kairo::session", "updated session id after fallback");
                    session_id = Some(id);
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                    while let Ok(cmd) = cmd_rx.try_recv() {
                        match cmd {
                            Command::Pin(pin) => {
                                let _ = ctrl_cmd_tx.send(CtrlCommand::Pin(pin));
                            }
                            Command::ControllerState(_) => {}
                            Command::Stop => {
                                let _ = ctrl_cmd_tx.send(CtrlCommand::Stop);
                                let _ = app_tx.send(Event::Disconnected {
                                    reason: "Stopped".into(),
                                });
                                if let Some(rt) = psn_ctx.as_mut() {
                                    rt.holepunch.fini();
                                }
                                return;
                            }
                        }
                    }
                }
                Err(_) => break,
            }
        }
        if !switched {
            let _ = ctrl_cmd_tx.send(CtrlCommand::Stop);
            let _ = app_tx.send(Event::Disconnected {
                reason: "PSN: console did not acknowledge switch to stream connection".into(),
            });
            if let Some(rt) = psn_ctx.as_mut() {
                rt.holepunch.fini();
            }
            return;
        }
        info!(target: "kairo::session", "PSN: console switched to stream connection");
    }

    // -------------------------------------------------------------
    // 4. Stream thread
    // -------------------------------------------------------------
    let mut handshake_key = [0u8; 16];
    if let Err(e) = kairo_crypto::random_bytes(&mut handshake_key) {
        let _ = app_tx.send(Event::Disconnected {
            reason: format!("RNG failure: {e}"),
        });
        if let Some(rt) = psn_ctx.as_mut() {
            rt.holepunch.fini();
        }
        return;
    }
    let ecdh = Ecdh::generate();
    let ctrl_host = match psn_ctx.as_ref() {
        Some(rt) => rt.host.clone(),
        None => config.host.clone(),
    };
    let session_id_str = session_id.clone().unwrap_or_default();
    let (stream_evt_tx, stream_evt_rx) = unbounded();
    let (stream_cmd_tx, stream_cmd_rx) = unbounded();
    stream::spawn(
        StreamParams {
            host: ctrl_host,
            target,
            rpcrypt,
            session_id: session_id_str,
            handshake_key,
            ecdh,
            video_profile: config.video_profile,
            enable_dualsense: config.enable_dualsense,
            enable_idr_on_fec_failure: config.enable_idr_on_fec_failure,
            mtu: stream_mtu,
            rtt_ms: stream_rtt_ms,
            socket: data_socket,
        },
        app_tx.clone(),
        stream_evt_tx,
        stream_cmd_rx,
    );

    // -------------------------------------------------------------
    // 5. Relay loop
    // -------------------------------------------------------------
    loop {
        select! {
            recv(stream_evt_rx) -> ev => match ev {
                Ok(StreamEvent::Connected) => {}
                Ok(StreamEvent::Ended(reason)) => {
                    debug!(target: "kairo::session", "stream ended: {reason}");
                    let _ = ctrl_cmd_tx.send(CtrlCommand::Stop);
                    break;
                }
                Err(_) => {
                    // The stream thread has already emitted Disconnected.
                    let _ = ctrl_cmd_tx.send(CtrlCommand::Stop);
                    break;
                }
            },
            recv(ctrl_evt_rx) -> ev => match ev {
                Ok(CtrlEvent::PinRequest { incorrect }) => {
                    let _ = app_tx.send(Event::PinRequest { incorrect });
                }
                Ok(CtrlEvent::SessionId(_)) => {}
                Ok(CtrlEvent::StreamConnectionSwitched) => {}
                Ok(CtrlEvent::Failed(reason)) => {
                    warn!(target: "kairo::session", "CTRL failed during streaming: {reason}");
                    let _ = stream_cmd_tx.send(StreamCommand::Stop(format!("CTRL failed: {reason}")));
                    break;
                }
                Err(_) => {
                    let _ = stream_cmd_tx.send(StreamCommand::Stop("CTRL connection closed".into()));
                    break;
                }
            },
            recv(cmd_rx) -> cmd => match cmd {
                Ok(Command::Pin(pin)) => { let _ = ctrl_cmd_tx.send(CtrlCommand::Pin(pin)); }
                Ok(Command::ControllerState(state)) => {
                    let _ = stream_cmd_tx.send(StreamCommand::ControllerState(state));
                }
                Ok(Command::Stop) => {
                    let _ = stream_cmd_tx.send(StreamCommand::Stop("Stopped".into()));
                    let _ = ctrl_cmd_tx.send(CtrlCommand::Stop);
                    break;
                }
                Err(_) => {
                    // Session handle dropped.
                    let _ = stream_cmd_tx.send(StreamCommand::Stop("Stopped".into()));
                    let _ = ctrl_cmd_tx.send(CtrlCommand::Stop);
                    break;
                }
            }
        }
    }
    debug!(target: "kairo::session", "session manager exiting");
    if let Some(rt) = psn_ctx.as_mut() {
        rt.holepunch.fini();
    }
    // Dropping ctrl_cmd_tx makes the CTRL thread exit; dropping stream_cmd_tx
    // makes the stream thread exit even if it missed the Stop command.
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigger_effects_parse() {
        let mut data = [0u8; 25];
        data[1] = 0x26;
        data[2] = 0x05;
        data[5..15].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
        data[15..25].copy_from_slice(&[11, 12, 13, 14, 15, 16, 17, 18, 19, 20]);
        let fx = TriggerEffects::parse(&data).unwrap();
        assert_eq!(fx.type_left, 0x26);
        assert_eq!(fx.type_right, 0x05);
        assert_eq!(fx.left, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
        assert_eq!(fx.right, [11, 12, 13, 14, 15, 16, 17, 18, 19, 20]);
        assert!(TriggerEffects::parse(&data[..24]).is_none());
    }
}
