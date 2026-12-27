//! A minimal in-process mock of a PS4 console.
//!
//! It speaks enough of the Remote Play protocol for the real client to go
//! through the complete flow: session request -> CTRL handshake with PIN ->
//! Takion handshake -> BIG/BANG/STREAMINFO -> encrypted H.264 video frames
//! (generated with OpenH264) -> disconnect.
//!
//! It is used by integration tests and is handy for UI development without a
//! console. It listens on the standard ports (TCP 9295, UDP 9296) on all
//! interfaces, so it needs those ports to be free.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use base64::Engine;
use kairo_core::{AudioHeader, Target};
use kairo_crypto::gkcrypt::{GKCRYPT_BLOCK_SIZE, GkCrypt, KeyState};
use kairo_crypto::{Ecdh, Rpcrypt};
use kairo_protocol::takion::{self, PacketType, chunk_type};
use kairo_protocol::tkproto::{self, Encoder};

/// Configuration of the mock console.
#[derive(Debug, Clone)]
pub struct MockConfig {
    pub target: Target,
    /// PIN the mock console expects.
    pub pin: String,
    pub regist_key: [u8; 16],
    /// Long-term RP-Key ("morning").
    pub morning: [u8; 16],
    pub session_id: String,
    /// Width/height of the generated H.264 test video (must be even).
    pub width: usize,
    pub height: usize,
    /// Number of video frames to send after the stream is set up.
    /// `0` means stream continuously until stopped (used for demos).
    pub frames: usize,
}

impl Default for MockConfig {
    fn default() -> Self {
        Self {
            target: Target::Ps4_10,
            pin: "12345678".into(),
            regist_key: [0x11; 16],
            morning: [0x22; 16],
            session_id: "MockSessionId0123456789abcdef".into(),
            width: 128,
            height: 96,
            frames: 3,
        }
    }
}

/// Handle to a running mock console.
pub struct MockConsole {
    pub config: MockConfig,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl MockConsole {
    /// Start listening on TCP 9295 and UDP 9296.
    pub fn start(config: MockConfig) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let tcp_stop = stop.clone();
        let tcp_config = config.clone();
        let tcp = std::thread::Builder::new()
            .name("mock-console-tcp".into())
            .spawn(move || {
                if let Err(e) = tcp_main(tcp_config, tcp_stop) {
                    log::warn!("mock tcp thread ended: {e}");
                }
            })?;
        let udp_stop = stop.clone();
        let udp_config = config.clone();
        let udp = std::thread::Builder::new()
            .name("mock-console-udp".into())
            .spawn(move || {
                if let Err(e) = udp_main(udp_config, udp_stop) {
                    log::warn!("mock udp thread ended: {e}");
                }
            })?;
        let disc_stop = stop.clone();
        let disc_config = config.clone();
        let disc = std::thread::Builder::new()
            .name("mock-console-discovery".into())
            .spawn(move || {
                if let Err(e) = discovery_main(disc_config, disc_stop) {
                    log::warn!("mock discovery thread ended: {e}");
                }
            })?;
        let senkusha_stop = stop.clone();
        let senkusha_config = config.clone();
        let senkusha = std::thread::Builder::new()
            .name("mock-console-senkusha".into())
            .spawn(move || {
                if let Err(e) = senkusha_main(senkusha_config, senkusha_stop) {
                    log::warn!("mock senkusha thread ended: {e}");
                }
            })?;
        Ok(Self {
            config,
            stop,
            threads: vec![tcp, udp, disc, senkusha],
        })
    }

    /// Stop the mock console and wait for its threads.
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

impl Drop for MockConsole {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn accept_timeout(
    listener: &TcpListener,
    stop: &AtomicBool,
    timeout: Duration,
) -> Option<TcpStream> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline && !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => return Some(stream),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    }
    None
}

fn read_request(stream: &mut TcpStream) -> Option<String> {
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    let mut buf = Vec::new();
    let mut tmp = [0u8; 512];
    loop {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    String::from_utf8(buf).ok()
}

fn header_value<'a>(request: &'a str, name: &str) -> Option<&'a str> {
    request.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        if k.trim().eq_ignore_ascii_case(name) {
            Some(v.trim())
        } else {
            None
        }
    })
}

fn tcp_main(config: MockConfig, stop: Arc<AtomicBool>) -> std::io::Result<()> {
    let listener = TcpListener::bind(("0.0.0.0", 9295))?;
    listener.set_nonblocking(true)?;

    // ---- 1. Session request ------------------------------------------
    // Wait until stopped (the desktop app may sit on the home screen for a
    // while before the user starts a session).
    let mut stream = loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        if let Some(s) = accept_timeout(&listener, &stop, Duration::from_millis(250)) {
            break s;
        }
    };
    let request = match read_request(&mut stream) {
        Some(r) => r,
        None => return Ok(()),
    };
    let first_line = request.lines().next().unwrap_or("");
    log::info!(target: "mock", "session request: {first_line}");
    let key_hex = header_value(&request, "RP-Registkey").unwrap_or("");
    let key_matches = kairo_crypto::hex_decode(key_hex)
        .map(|k| k == config.regist_key[..k.len()].to_vec())
        .unwrap_or(false);
    if !key_matches {
        let _ = stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nRP-Application-Reason: 0x80108b09\r\n\r\n");
        return Ok(());
    }
    let nonce = [0x5au8; 16];
    let nonce_b64 = base64::engine::general_purpose::STANDARD.encode(nonce);
    let rp_version = config.target.rp_version().unwrap_or("10.0");
    let response = format!(
        "HTTP/1.1 200 OK\r\nRP-Nonce: {nonce_b64}\r\nRP-Version: {rp_version}\r\nContent-Length: 0\r\n\r\n"
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
    drop(stream);

    // ---- 2. CTRL connection -----------------------------------------
    let Some(mut stream) = accept_timeout(&listener, &stop, Duration::from_secs(20)) else {
        return Ok(());
    };
    let request = match read_request(&mut stream) {
        Some(r) => r,
        None => return Ok(()),
    };
    let rpcrypt = Rpcrypt::init_auth(config.target, &nonce, &config.morning)
        .map_err(|_| std::io::Error::other("rpcrypt init"))?;
    // Verify the RP-Auth header (RPCrypt counter 0) decrypts to the regist key.
    let auth_ok = header_value(&request, "RP-Auth")
        .and_then(|v| base64::engine::general_purpose::STANDARD.decode(v).ok())
        .map(|enc| {
            rpcrypt
                .decrypt(0, &enc)
                .map(|d| d == config.regist_key)
                .unwrap_or(false)
        })
        .unwrap_or(false);
    if !auth_ok {
        log::warn!(target: "mock", "CTRL handshake: bad RP-Auth");
        let _ = stream.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n");
        return Ok(());
    }
    stream.write_all(b"HTTP/1.1 200 OK\r\nRP-Version: 10.0\r\n\r\n")?;
    stream.flush()?;
    stream.set_read_timeout(Some(Duration::from_millis(50)))?;
    log::info!(target: "mock", "CTRL connected");

    let mut local_counter = 0u64;
    // The client's handshake consumed auth(0), did(1), ostype(2), bitrate(3)
    // and, on PS5, streaming type(4).
    let mut remote_counter = 4 + config.target.is_ps5() as u64;
    let mut recv_buf: Vec<u8> = Vec::new();

    // Ask for the PIN.
    send_ctrl(&mut stream, 0x4, &[], &rpcrypt, &mut local_counter)?;

    let mut logged_in = false;
    let mut session_id_sent = false;
    let deadline = Instant::now() + Duration::from_secs(20);
    while !stop.load(Ordering::SeqCst) && (config.frames == 0 || Instant::now() < deadline) {
        // Read available bytes.
        let mut tmp = [0u8; 1024];
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => recv_buf.extend_from_slice(&tmp[..n]),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock
                        | std::io::ErrorKind::TimedOut
                        | std::io::ErrorKind::Interrupted
                ) => {}
            Err(_) => break,
        }
        while recv_buf.len() >= 8 {
            let len = u32::from_be_bytes(recv_buf[0..4].try_into().unwrap()) as usize;
            if recv_buf.len() < 8 + len {
                break;
            }
            let msg_type = u16::from_be_bytes(recv_buf[4..6].try_into().unwrap());
            let mut payload = recv_buf[8..8 + len].to_vec();
            recv_buf.drain(..8 + len);
            if !payload.is_empty() {
                rpcrypt.decrypt_in_place(remote_counter, &mut payload);
                remote_counter += 1;
            }
            if msg_type == 0x8004 && !logged_in {
                let pin = String::from_utf8_lossy(&payload).to_string();
                if pin == config.pin {
                    log::info!(target: "mock", "CTRL PIN accepted");
                    logged_in = true;
                    send_ctrl(&mut stream, 0x5, &[0], &rpcrypt, &mut local_counter)?;
                } else {
                    log::info!(target: "mock", "CTRL PIN rejected: {pin}");
                    send_ctrl(&mut stream, 0x5, &[1], &rpcrypt, &mut local_counter)?;
                }
            }
            if logged_in && !session_id_sent {
                let mut payload = vec![0x4a];
                payload.extend_from_slice(config.session_id.as_bytes());
                send_ctrl(&mut stream, 0x33, &payload, &rpcrypt, &mut local_counter)?;
                session_id_sent = true;
                log::info!(target: "mock", "CTRL session id sent");
            }
        }
    }
    Ok(())
}

fn send_ctrl(
    stream: &mut TcpStream,
    msg_type: u16,
    payload: &[u8],
    rpcrypt: &Rpcrypt,
    counter: &mut u64,
) -> std::io::Result<()> {
    let bytes = kairo_protocol::ctrl::encode_message(rpcrypt, *counter, msg_type, payload)
        .map_err(|_| std::io::Error::other("encode_message"))?;
    if !payload.is_empty() {
        *counter += 1;
    }
    stream.write_all(&bytes)
}

fn udp_main(config: MockConfig, stop: Arc<AtomicBool>) -> std::io::Result<()> {
    let sock = UdpSocket::bind(("0.0.0.0", 9296))?;
    sock.set_read_timeout(Some(Duration::from_millis(50)))?;
    let mut buf = vec![0u8; 4096];
    // Same fixed nonce as the session request above.
    let nonce = [0x5au8; 16];
    let rpcrypt = Rpcrypt::init_auth(config.target, &nonce, &config.morning)
        .map_err(|_| std::io::Error::other("rpcrypt init"))?;

    // ---- Takion handshake --------------------------------------------
    let (client_addr, client_tag) = loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let Ok((n, addr)) = sock.recv_from(&mut buf) else {
            continue;
        };
        if n < 21 || buf[0] & 0xf != PacketType::Control as u8 || buf[13] != chunk_type::INIT {
            continue;
        }
        // INIT payload starts at offset 17: tag(4), a_rwnd(4), out(2), in(2), seq(4)
        let client_tag = u32::from_be_bytes(buf[17..21].try_into().unwrap());
        break (addr, client_tag);
    };
    let server_tag: u32 = 0x4d4f434b; // "MOCK"
    let cookie = [0x42u8; 32];
    let mut ack = vec![0u8; 1 + 16 + 0x30];
    ack[0] = PacketType::Control as u8;
    takion::write_message_header(&mut ack[1..], client_tag, 0, chunk_type::INIT_ACK, 0, 0x30)
        .unwrap();
    {
        let pl = &mut ack[17..];
        pl[0..4].copy_from_slice(&server_tag.to_be_bytes());
        pl[4..8].copy_from_slice(&takion::TAKION_A_RWND.to_be_bytes());
        pl[8..10].copy_from_slice(&0x64u16.to_be_bytes());
        pl[10..12].copy_from_slice(&0x64u16.to_be_bytes());
        pl[12..16].copy_from_slice(&server_tag.to_be_bytes());
        pl[16..48].copy_from_slice(&cookie);
    }
    sock.send_to(&ack, client_addr)?;

    // Wait for COOKIE (resend INIT_ACK if the client retries INIT).
    loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let Ok((n, addr)) = sock.recv_from(&mut buf) else {
            continue;
        };
        if addr != client_addr || n < 17 {
            continue;
        }
        if buf[13] == chunk_type::INIT {
            sock.send_to(&ack, client_addr)?;
            continue;
        }
        if buf[13] == chunk_type::COOKIE {
            break;
        }
    }
    let mut cookie_ack = vec![0u8; 1 + 16];
    cookie_ack[0] = PacketType::Control as u8;
    takion::write_message_header(
        &mut cookie_ack[1..],
        client_tag,
        0,
        chunk_type::COOKIE_ACK,
        0,
        0,
    )
    .unwrap();
    sock.send_to(&cookie_ack, client_addr)?;
    log::info!(target: "mock", "Takion handshake done with {client_addr}");

    let mut key_state = KeyState::new();
    let mut gk_to_client: Option<GkCrypt> = None;
    let mut seq_num_local = server_tag;
    let mut key_pos_to_client = 0u64;

    // ---- Collect BIG (reassemble DATA chunks) -------------------------
    let mut big_buf: Vec<u8> = Vec::new();
    let mut big: Option<tkproto::Message> = None;
    let deadline = Instant::now() + Duration::from_secs(10);
    while big.is_none() && Instant::now() < deadline && !stop.load(Ordering::SeqCst) {
        let Ok((n, addr)) = sock.recv_from(&mut buf) else {
            continue;
        };
        if addr != client_addr || n < 17 {
            continue;
        }
        if buf[0] & 0xf != PacketType::Control as u8 {
            continue;
        }
        // Messages from the client carry *our* tag (the receiver's tag_local).
        let msg = match takion_parse(&buf[1..n], server_tag, &mut key_state) {
            Ok(m) => m,
            Err(e) => {
                log::debug!(target: "mock", "BIG wait: parse failed for {n}-byte packet type {:#x}: {e}", buf[0]);
                continue;
            }
        };
        log::debug!(target: "mock", "BIG wait: chunk_type {:#x} flags {:#x} payload {}", msg.chunk_type, msg.chunk_flags, msg.payload_size);
        if msg.chunk_type == chunk_type::DATA {
            let payload = msg.payload(&buf[1..n]);
            let Ok(dm) = takion_parse_data(payload) else {
                continue;
            };
            if dm.data_type != takion::data_type::PROTOBUF {
                continue;
            }
            big_buf.extend_from_slice(dm.data);
            if msg.chunk_flags & 1 != 0 {
                big = Some(
                    tkproto::decode_message(&big_buf)
                        .map_err(|_| std::io::Error::other("decode BIG"))?,
                );
            }
        }
    }
    let Some(tkproto::Message::Big) = big else {
        log::warn!(target: "mock", "no BIG received");
        return Ok(());
    };

    // ---- Parse BIG, derive ECDH secret, send BANG ---------------------
    // Re-decode the accumulated bytes manually to get the BIG fields.
    let big_fields =
        tkproto::parse_fields(&big_buf).map_err(|_| std::io::Error::other("parse BIG"))?;
    let big_payload = tkproto::field(&big_fields, 2)
        .and_then(|v| v.as_bytes())
        .ok_or_else(|| std::io::Error::other("BIG payload"))?;
    let big_fields = tkproto::parse_fields(big_payload)
        .map_err(|_| std::io::Error::other("parse BIG payload"))?;
    let session_key = tkproto::field(&big_fields, 2)
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let launch_spec_b64 = tkproto::field(&big_fields, 3)
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let client_pub = tkproto::field(&big_fields, 5)
        .and_then(|v| v.as_bytes())
        .unwrap_or(&[]);
    let client_sig = tkproto::field(&big_fields, 6)
        .and_then(|v| v.as_bytes())
        .unwrap_or(&[]);
    if session_key != config.session_id {
        log::warn!(target: "mock", "BIG session key mismatch: {session_key}");
    }
    // The launch spec field is encrypted like chiaki-ng: the client encrypts
    // a zero buffer with counter 0 and XORs the JSON plaintext into the
    // keystream. Encrypting zeros recovers that keystream; XORing it back
    // recovers the JSON plaintext.
    let enc = base64::engine::general_purpose::STANDARD
        .decode(launch_spec_b64)
        .unwrap_or_default();
    let keystream = rpcrypt
        .encrypt(0, &vec![0u8; enc.len()])
        .map_err(|_| std::io::Error::other("launchspec decrypt"))?;
    let json: Vec<u8> = enc
        .iter()
        .zip(keystream.iter())
        .map(|(a, b)| a ^ b)
        .collect();
    let json_text = String::from_utf8_lossy(&json)
        .trim_end_matches('\0')
        .to_string();
    log::info!(target: "mock", "BIG launch spec: {}", json_text.chars().take(120).collect::<String>());
    let hk_b64 = json_text
        .split("\"handshakeKey\":\"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .ok_or_else(|| std::io::Error::other("handshakeKey missing"))?;
    let hk_vec = base64::engine::general_purpose::STANDARD
        .decode(hk_b64)
        .unwrap_or_default();
    let hk: [u8; 16] = hk_vec
        .try_into()
        .map_err(|_| std::io::Error::other("handshakeKey size"))?;

    let ecdh = Ecdh::generate();
    let secret = ecdh
        .derive_secret(client_pub, &hk, client_sig)
        .map_err(|_| std::io::Error::other("client ECDH signature invalid"))?;
    let (server_pub, server_sig) = ecdh.local_pub_key(&hk);
    let mut bang = Encoder::new();
    bang.varint_field(1, 9);
    bang.varint_field(2, 0x1234);
    bang.bool_field(3, true);
    bang.bool_field(4, true);
    bang.string_field(5, &config.session_id);
    bang.bytes_field(8, &server_pub);
    bang.bytes_field(9, &server_sig);
    let mut bang_msg = Encoder::new();
    bang_msg.varint_field(1, 1);
    bang_msg.message_field(3, bang.bytes());
    mock_send_data(
        &sock,
        client_addr,
        client_tag,
        &mut seq_num_local,
        &mut key_pos_to_client,
        &mut gk_to_client,
        1,
        1,
        bang_msg.bytes(),
    )?;
    log::info!(target: "mock", "BANG sent");

    // From now on both directions are encrypted.
    let mut gk_from_client = GkCrypt::new(2, &hk, &secret);
    gk_to_client = Some(GkCrypt::new(3, &hk, &secret));
    key_pos_to_client = 0;

    // ---- Generate H.264 test frames and build STREAMINFO --------------
    let frame_pool = if config.frames == 0 { 5 } else { config.frames };
    let frames = generate_h264_frames(config.width, config.height, frame_pool);
    if frames.is_empty() {
        log::warn!(target: "mock", "OpenH264 produced no frames");
        return Ok(());
    }
    // STREAMINFO carries only the SPS/PPS header (a few dozen bytes), not
    // the whole first IDR frame. Extract the parameter sets from the first
    // encoded access unit.
    let profile_header = sps_pps_from_annexb(&frames[0]);
    let audio_header = AudioHeader::new(2, 16, 48000, 480).serialize();

    let mut resolution = Encoder::new();
    resolution.varint_field(1, config.width as u64);
    resolution.varint_field(2, config.height as u64);
    resolution.bytes_field(3, &profile_header);
    let mut streaminfo = Encoder::new();
    streaminfo.message_field(1, resolution.bytes());
    streaminfo.bytes_field(2, &audio_header);
    let mut streaminfo_msg = Encoder::new();
    streaminfo_msg.varint_field(1, tkproto::msg_type::STREAMINFO as u64);
    streaminfo_msg.message_field(15, streaminfo.bytes());
    mock_send_data(
        &sock,
        client_addr,
        client_tag,
        &mut seq_num_local,
        &mut key_pos_to_client,
        &mut gk_to_client,
        1,
        1,
        streaminfo_msg.bytes(),
    )?;
    log::info!(target: "mock", "STREAMINFO sent ({} bytes header, {} frames)", profile_header.len(), frames.len());

    // ---- Receive client acknowledgements, then send video -------------
    let mut client_packets_ok = 0usize;
    let mut client_packets_bad = 0usize;
    let mut_until = Instant::now() + Duration::from_millis(250);
    while Instant::now() < mut_until && !stop.load(Ordering::SeqCst) {
        let Ok((n, addr)) = sock.recv_from(&mut buf) else {
            continue;
        };
        if addr != client_addr || n == 0 {
            continue;
        }
        match takion::verify_packet_mac(Some(&mut gk_from_client), &mut key_state, &mut buf[..n]) {
            Ok(()) => client_packets_ok += 1,
            Err(e) => {
                client_packets_bad += 1;
                log::debug!(target: "mock", "rejected client packet: {n} bytes, type {:#x}, err {e}, head {:02x?}", buf[0], &buf[..buf.len().min(24)]);
            }
        }
    }
    log::info!(target: "mock", "client packets: {client_packets_ok} authenticated, {client_packets_bad} rejected");

    let mut packet_index: u16 = 0;
    let mut frame_index: u16 = 1;
    let mut audio_frame_index: u16 = 1;
    let mut audio_sent: usize = 0;
    let mut audio_accum: f64 = 0.0;
    // Continuous 440 Hz stereo tone (10 ms Opus frames), looped for the
    // lifetime of the mock stream so desktop demos have audible audio.
    let opus_frames = kairo_media::audio::encode_test_tone(440.0, 120, 480, 2).unwrap_or_default();
    let total_frames = if config.frames == 0 {
        usize::MAX
    } else {
        config.frames
    };
    for i in 0..total_frames {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        let frame = &frames[i % frames.len()];
        // AV payload: 16-bit padding field (2) followed by the Annex-B frame.
        let mut plaintext = Vec::with_capacity(2 + frame.len());
        plaintext.extend_from_slice(&2u16.to_be_bytes());
        plaintext.extend_from_slice(frame);

        let key_pos = key_pos_to_client;
        key_pos_to_client += takion::key_pos_advance(plaintext.len());
        let mut encrypted = plaintext.clone();
        gk_to_client
            .as_mut()
            .unwrap()
            .encrypt(key_pos + GKCRYPT_BLOCK_SIZE as u64, &mut encrypted)
            .map_err(|_| std::io::Error::other("encrypt"))?;

        let mut pkt = build_av_packet_v9(packet_index, frame_index, 0, 1, 0, key_pos, &encrypted);
        takion::packet_mac(gk_to_client.as_mut(), &mut pkt, key_pos)
            .map_err(|_| std::io::Error::other("mac"))?;
        sock.send_to(&pkt, client_addr)?;
        packet_index = packet_index.wrapping_add(1);
        frame_index = frame_index.wrapping_add(1);

        // Interleave audio at ~1.6 frames per 16 ms video frame (10 ms each).
        audio_accum += 0.016 * 100.0;
        while audio_accum >= 1.0 && !opus_frames.is_empty() {
            audio_accum -= 1.0;
            let frame = &opus_frames[audio_sent % opus_frames.len()];
            audio_sent += 1;
            let key_pos = key_pos_to_client;
            key_pos_to_client += takion::key_pos_advance(frame.len());
            let mut encrypted = frame.clone();
            gk_to_client
                .as_mut()
                .unwrap()
                .encrypt(key_pos + GKCRYPT_BLOCK_SIZE as u64, &mut encrypted)
                .map_err(|_| std::io::Error::other("encrypt"))?;
            let mut pkt = build_av_packet_v9_audio(
                packet_index,
                audio_frame_index,
                frame.len() as u8,
                1,
                0,
                key_pos,
                &encrypted,
            );
            takion::packet_mac(gk_to_client.as_mut(), &mut pkt, key_pos)
                .map_err(|_| std::io::Error::other("mac"))?;
            sock.send_to(&pkt, client_addr)?;
            packet_index = packet_index.wrapping_add(1);
            audio_frame_index = audio_frame_index.wrapping_add(1);
        }
        std::thread::sleep(Duration::from_millis(16));
    }
    log::info!(target: "mock", "finished sending video frames");

    // Let the client consume the frames, answering any DATA packets it
    // sends (acks/heartbeats) with MAC verification.
    let deadline = Instant::now() + Duration::from_millis(300);
    while Instant::now() < deadline && !stop.load(Ordering::SeqCst) {
        let Ok((n, addr)) = sock.recv_from(&mut buf) else {
            continue;
        };
        if addr == client_addr && n > 0 {
            let _ =
                takion::verify_packet_mac(Some(&mut gk_from_client), &mut key_state, &mut buf[..n]);
        }
    }

    // Disconnect politely.
    let disconnect = tkproto::encode_disconnect("Mock console shutting down");
    let _ = mock_send_data(
        &sock,
        client_addr,
        client_tag,
        &mut seq_num_local,
        &mut key_pos_to_client,
        &mut gk_to_client,
        1,
        1,
        &disconnect,
    );

    // Stay alive (answering nothing) until stopped.
    while !stop.load(Ordering::SeqCst) {
        let _ = sock.recv_from(&mut buf);
    }
    Ok(())
}

// Small aliases so the mock reads clearly without importing every module
// path twice.
fn takion_parse(
    buf: &[u8],
    tag: u32,
    key_state: &mut KeyState,
) -> kairo_core::Result<takion::TakionMessage> {
    takion::parse_message(buf, tag, key_state)
}
fn takion_parse_data(payload: &[u8]) -> kairo_core::Result<takion::DataMessage<'_>> {
    takion::parse_data_message(payload)
}

#[allow(clippy::too_many_arguments)]
fn mock_send_data(
    sock: &UdpSocket,
    addr: SocketAddr,
    client_tag: u32,
    seq_num_local: &mut u32,
    key_pos_local: &mut u64,
    gk: &mut Option<GkCrypt>,
    flags: u8,
    channel: u16,
    payload: &[u8],
) -> std::io::Result<()> {
    let key_pos = if gk.is_some() {
        let p = *key_pos_local;
        *key_pos_local += takion::key_pos_advance(payload.len());
        p
    } else {
        0
    };
    let seq = *seq_num_local;
    *seq_num_local = seq.wrapping_add(1);
    let mut pkt = takion::build_message_data(client_tag, key_pos, flags, seq, channel, payload);
    if let Some(g) = gk.as_mut() {
        takion::packet_mac(Some(g), &mut pkt, key_pos)
            .map_err(|_| std::io::Error::other("packet mac"))?;
    }
    sock.send_to(&pkt, addr)?;
    Ok(())
}

/// Build a v9 video AV packet (no nalu-info structs, profile 0).
#[allow(clippy::too_many_arguments)]
fn build_av_packet_v9(
    packet_index: u16,
    frame_index: u16,
    unit_index: u16,
    units_in_frame_total: u16,
    units_in_frame_fec: u16,
    key_pos: u64,
    data: &[u8],
) -> Vec<u8> {
    let mut buf = vec![0u8; 21 + data.len()];
    buf[0] = PacketType::Video as u8;
    buf[1..3].copy_from_slice(&packet_index.to_be_bytes());
    buf[3..5].copy_from_slice(&frame_index.to_be_bytes());
    let dword = ((units_in_frame_fec as u32) & 0x3ff)
        | (((units_in_frame_total.wrapping_sub(1) as u32) & 0x7ff) << 0xa)
        | (((unit_index as u32) & 0x7ff) << 0x15);
    buf[5..9].copy_from_slice(&dword.to_be_bytes());
    buf[9] = 3; // codec H.264
    // bytes 10..14: GMAC placeholder (filled by packet_mac)
    buf[14..18].copy_from_slice(&(key_pos as u32).to_be_bytes());
    // 18: unknown; 19..21: word_at_0x18 (0); 21: adaptive stream index (0)
    buf[21..].copy_from_slice(data);
    buf
}

/// Encode a few synthetic frames with OpenH264, returning Annex-B bitstreams.
///
/// The frames are a small animated sunset landscape (sky gradient, sun, stars,
/// clouds, layered mountains) so demos and screenshots look like a game
/// stream rather than a test pattern.
fn generate_h264_frames(width: usize, height: usize, count: usize) -> Vec<Vec<u8>> {
    use openh264::encoder::Encoder;
    use openh264::formats::YUVBuffer;
    let mut encoder = match Encoder::new() {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for i in 0..count {
        let t = if count > 1 {
            i as f32 / count as f32
        } else {
            0.0
        };
        let rgb = render_scene(width, height, t);
        let yuv = rgb_to_i420(&rgb, width, height);
        let buffer = YUVBuffer::from_vec(yuv, width, height);
        match encoder.encode(&buffer) {
            Ok(bitstream) => {
                let mut bytes = Vec::new();
                bitstream.write_vec(&mut bytes);
                if !bytes.is_empty() {
                    out.push(bytes);
                }
            }
            Err(e) => log::warn!(target: "mock", "OpenH264 encode failed: {e:?}"),
        }
    }
    out
}

fn lerp3(a: (f32, f32, f32), b: (f32, f32, f32), k: f32) -> (f32, f32, f32) {
    let k = k.clamp(0.0, 1.0);
    (
        a.0 + (b.0 - a.0) * k,
        a.1 + (b.1 - a.1) * k,
        a.2 + (b.2 - a.2) * k,
    )
}

fn mix3(a: (f32, f32, f32), b: (f32, f32, f32), k: f32) -> (f32, f32, f32) {
    lerp3(a, b, k)
}

fn hash01(x: u32, y: u32) -> f32 {
    let mut h = x
        .wrapping_mul(374761393)
        .wrapping_add(y.wrapping_mul(668265263));
    h = (h ^ (h >> 13)).wrapping_mul(1274126177);
    h ^= h >> 16;
    (h & 0xffff) as f32 / 65535.0
}

/// Render one RGB24 frame of the sunset landscape (0 <= t < 1 is the loop phase).
fn render_scene(w: usize, h: usize, t: f32) -> Vec<u8> {
    let mut rgb = vec![0u8; w * h * 3];
    let wf = w as f32;
    let hf = h as f32;
    let aspect = wf / hf;
    let phase = t * std::f32::consts::TAU;
    let horizon = 0.66f32; // fraction of height
    let sun_x = 0.67 + 0.015 * phase.sin();
    let sun_y = horizon - 0.13 - 0.01 * phase.cos();
    let sun_r = 0.075;

    for y in 0..h {
        let fy = (y as f32 + 0.5) / hf;
        for x in 0..w {
            let fx = (x as f32 + 0.5) / wf;
            // ---- sky gradient: deep navy -> violet -> warm orange ----------
            let mut c = if fy < horizon {
                let k = (fy / horizon).powf(1.35);
                let top = (8.0, 14.0, 42.0);
                let mid = (54.0, 36.0, 104.0);
                let low = (250.0, 128.0, 92.0);
                if k < 0.52 {
                    lerp3(top, mid, k / 0.52)
                } else {
                    lerp3(mid, low, (k - 0.52) / 0.48)
                }
            } else {
                // Foreground: dark rolling ground.
                lerp3(
                    (14.0, 20.0, 46.0),
                    (5.0, 8.0, 20.0),
                    ((fy - horizon) / (1.0 - horizon)).powf(0.8),
                )
            };

            // ---- stars (upper sky only) ------------------------------------
            if fy < horizon * 0.55 {
                let cell = 0.035;
                let cx = (fx / cell) as u32;
                let cy = (fy / (cell * aspect)) as u32;
                let rnd = hash01(cx, cy);
                if rnd > 0.86 {
                    let px = (cx as f32 + hash01(cx + 17, cy + 3)) * cell;
                    let py = (cy as f32 + hash01(cx + 5, cy + 29)) * cell * aspect;
                    let d = ((fx - px).powi(2) + ((fy - py) * aspect).powi(2)).sqrt();
                    let twinkle = 0.65 + 0.35 * (phase * 2.0 + rnd * 20.0).sin();
                    let star =
                        (1.0 - (d / 0.0028).min(1.0)) * twinkle * (1.0 - fy / (horizon * 0.55));
                    c = mix3(c, (235.0, 240.0, 255.0), star.clamp(0.0, 1.0) * 0.9);
                }
            }

            // ---- sun disc + glow -------------------------------------------
            let dx = (fx - sun_x) * aspect;
            let dy = fy - sun_y;
            let dist = (dx * dx + dy * dy).sqrt();
            let glow = (1.0 - (dist / (sun_r * 5.0)).min(1.0)).powf(2.2) * 0.5;
            c = mix3(c, (255.0, 170.0, 90.0), glow);
            if dist < sun_r {
                let edge = ((sun_r - dist) / (sun_r * 0.12)).min(1.0);
                c = mix3(c, (255.0, 238.0, 196.0), edge);
            }

            // ---- clouds: a few soft ellipses drifting with the phase --------
            let mut cloud = 0.0f32;
            for (ci, (bx, by, bw, bh, speed)) in [
                (0.18f32, 0.24f32, 0.16f32, 0.022f32, 1.0f32),
                (0.48, 0.17, 0.12, 0.016, -0.6),
                (0.84, 0.30, 0.14, 0.020, 0.8),
                (0.33, 0.38, 0.10, 0.013, -0.4),
            ]
            .iter()
            .enumerate()
            {
                let cx = (bx + speed * 0.035 * phase.sin() + 0.04 * ci as f32) % 1.0;
                let mut ex = (fx - cx).abs();
                if ex > 0.5 {
                    ex = 1.0 - ex;
                }
                let ey = fy - by;
                let d = (ex / bw).powi(2) + (ey / bh).powi(2);
                cloud = cloud.max((1.0 - d).clamp(0.0, 1.0));
            }
            c = mix3(c, (58.0, 44.0, 96.0), cloud * 0.55);

            // ---- far mountains ---------------------------------------------
            let far = horizon
                - 0.09
                - 0.055 * (fx * 6.3 + 0.8).sin()
                - 0.028 * (fx * 15.7 + 1.9).sin()
                - 0.012 * (fx * 31.0).sin();
            if fy > far {
                let depth = ((fy - far) / 0.12).clamp(0.0, 1.0);
                let base = lerp3((52.0, 42.0, 98.0), (34.0, 30.0, 76.0), depth);
                // warm rim light on the ridge facing the sun
                let rim = (1.0 - ((fy - far) / 0.006).min(1.0))
                    * (1.0 - (fx - sun_x).abs() * 2.2).clamp(0.0, 1.0);
                c = mix3(base, (255.0, 150.0, 100.0), rim * 0.5);
            }
            // ---- near hills ------------------------------------------------
            let near =
                horizon + 0.005 - 0.03 * (fx * 3.6 + 2.2).sin() - 0.014 * (fx * 9.0 + 0.4).sin();
            if fy > near {
                let depth = ((fy - near) / 0.3).clamp(0.0, 1.0);
                c = lerp3((16.0, 22.0, 54.0), (4.0, 7.0, 18.0), depth);
                // A few tiny "city lights" on the near hills.
                let lx = (fx * 90.0) as u32;
                let ly = (fy * 90.0) as u32;
                let rnd = hash01(lx, ly);
                if rnd > 0.994 && fy < near + 0.09 {
                    let tw = 0.6 + 0.4 * (phase * 3.0 + rnd * 50.0).sin();
                    c = mix3(c, (255.0, 214.0, 140.0), tw);
                }
            }

            let o = (y * w + x) * 3;
            rgb[o] = c.0.clamp(0.0, 255.0) as u8;
            rgb[o + 1] = c.1.clamp(0.0, 255.0) as u8;
            rgb[o + 2] = c.2.clamp(0.0, 255.0) as u8;
        }
    }
    rgb
}

/// Convert RGB24 to I420 (BT.601 limited range).
fn rgb_to_i420(rgb: &[u8], w: usize, h: usize) -> Vec<u8> {
    let y_size = w * h;
    let c_size = (w / 2) * (h / 2);
    let mut out = vec![0u8; y_size + 2 * c_size];
    for i in 0..y_size {
        let (r, g, b) = (
            rgb[i * 3] as f32,
            rgb[i * 3 + 1] as f32,
            rgb[i * 3 + 2] as f32,
        );
        out[i] = (16.0 + (65.481 * r + 128.553 * g + 24.966 * b) / 255.0).clamp(0.0, 255.0) as u8;
    }
    let (cw, ch) = (w / 2, h / 2);
    for cy in 0..ch {
        for cx in 0..cw {
            let mut u = 0.0f32;
            let mut v = 0.0f32;
            for (ox, oy) in [(0usize, 0usize), (1, 0), (0, 1), (1, 1)] {
                let idx = ((cy * 2 + oy) * w + (cx * 2 + ox)) * 3;
                let (r, g, b) = (rgb[idx] as f32, rgb[idx + 1] as f32, rgb[idx + 2] as f32);
                u += -37.797 * r - 74.203 * g + 112.0 * b;
                v += 112.0 * r - 93.786 * g - 18.214 * b;
            }
            let ci = cy * cw + cx;
            out[y_size + ci] = (128.0 + u / (4.0 * 255.0)).clamp(0.0, 255.0) as u8;
            out[y_size + c_size + ci] = (128.0 + v / (4.0 * 255.0)).clamp(0.0, 255.0) as u8;
        }
    }
    out
}

/// Extract SPS (type 7) and PPS (type 8) NAL units from an Annex-B access
/// unit, preserving their start codes.
fn sps_pps_from_annexb(data: &[u8]) -> Vec<u8> {
    let mut starts: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push((i, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (idx, &(sc_off, nal_off)) in starts.iter().enumerate() {
        if nal_off >= data.len() {
            continue;
        }
        let nal_type = data[nal_off] & 0x1f;
        if nal_type == 7 || nal_type == 8 {
            let end = starts
                .get(idx + 1)
                .map(|&(off, _)| off)
                .unwrap_or(data.len());
            out.extend_from_slice(&data[sc_off..end]);
        }
    }
    if out.is_empty() {
        out = data.to_vec();
    }
    out
}

/// Build a v9 audio AV packet carrying one audio unit.
#[allow(clippy::too_many_arguments)]
fn build_av_packet_v9_audio(
    packet_index: u16,
    frame_index: u16,
    unit_size: u8,
    source_units: u8,
    fec_units: u8,
    key_pos: u64,
    data: &[u8],
) -> Vec<u8> {
    let mut buf = vec![0u8; 19 + data.len()];
    buf[0] = PacketType::Audio as u8;
    buf[1..3].copy_from_slice(&packet_index.to_be_bytes());
    buf[3..5].copy_from_slice(&frame_index.to_be_bytes());
    let units_in_frame_fec =
        ((unit_size as u32) << 8) | ((fec_units as u32 & 0xf) << 4) | (source_units as u32 & 0xf);
    let total = source_units + fec_units;
    let dword = (((total.wrapping_sub(1)) as u32 & 0xff) << 0x10) | units_in_frame_fec;
    buf[5..9].copy_from_slice(&dword.to_be_bytes());
    buf[9] = 5; // audio codec (Opus)
    buf[14..18].copy_from_slice(&(key_pos as u32).to_be_bytes());
    buf[19..].copy_from_slice(data);
    buf
}

/// Senkusha responder on UDP 9297: unencrypted Takion handshake, protocol
/// version / BIG / echo / MTU probing. Mirrors what a console does during
/// `chiaki_senkusha_run`.
fn senkusha_main(_config: MockConfig, stop: Arc<AtomicBool>) -> std::io::Result<()> {
    let sock = match UdpSocket::bind(("0.0.0.0", 9297)) {
        Ok(s) => s,
        Err(e) => {
            log::warn!(target: "mock", "senkusha: cannot bind UDP 9297: {e}");
            return Ok(());
        }
    };
    sock.set_read_timeout(Some(Duration::from_millis(50)))?;
    let mut buf = vec![0u8; 4096];
    let server_tag: u32 = 0x53454e4b; // "SENK"
    let cookie = [0x53u8; 32];

    while !stop.load(Ordering::SeqCst) {
        // ---- Takion handshake ------------------------------------------
        let (client_addr, client_tag) = loop {
            if stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            let Ok((n, addr)) = sock.recv_from(&mut buf) else {
                continue;
            };
            if n < 21 || buf[0] & 0xf != PacketType::Control as u8 || buf[13] != chunk_type::INIT {
                continue;
            }
            let client_tag = u32::from_be_bytes(buf[17..21].try_into().unwrap());
            break (addr, client_tag);
        };
        let mut ack = vec![0u8; 1 + 16 + 0x30];
        ack[0] = PacketType::Control as u8;
        takion::write_message_header(&mut ack[1..], client_tag, 0, chunk_type::INIT_ACK, 0, 0x30)
            .unwrap();
        {
            let pl = &mut ack[17..];
            pl[0..4].copy_from_slice(&server_tag.to_be_bytes());
            pl[4..8].copy_from_slice(&takion::TAKION_A_RWND.to_be_bytes());
            pl[8..10].copy_from_slice(&0x64u16.to_be_bytes());
            pl[10..12].copy_from_slice(&0x64u16.to_be_bytes());
            pl[12..16].copy_from_slice(&server_tag.to_be_bytes());
            pl[16..48].copy_from_slice(&cookie);
        }
        sock.send_to(&ack, client_addr)?;

        let mut got_cookie = false;
        while !got_cookie && !stop.load(Ordering::SeqCst) {
            let Ok((n, addr)) = sock.recv_from(&mut buf) else {
                continue;
            };
            if addr != client_addr || n < 17 {
                continue;
            }
            if buf[13] == chunk_type::INIT {
                sock.send_to(&ack, client_addr)?;
                continue;
            }
            if buf[13] == chunk_type::COOKIE {
                got_cookie = true;
            }
        }
        if !got_cookie {
            continue;
        }
        let mut cookie_ack = vec![0u8; 1 + 16];
        cookie_ack[0] = PacketType::Control as u8;
        takion::write_message_header(
            &mut cookie_ack[1..],
            client_tag,
            0,
            chunk_type::COOKIE_ACK,
            0,
            0,
        )
        .unwrap();
        sock.send_to(&cookie_ack, client_addr)?;
        log::info!(target: "mock", "senkusha: Takion handshake done with {client_addr}");

        // ---- Senkusha exchange -----------------------------------------
        let mut key_state = KeyState::new();
        let mut seq_num_local = server_tag;
        let mut key_pos = 0u64;
        let mut gk: Option<GkCrypt> = None;
        while !stop.load(Ordering::SeqCst) {
            let Ok((n, addr)) = sock.recv_from(&mut buf) else {
                continue;
            };
            if addr != client_addr || n == 0 {
                continue;
            }
            let base = buf[0] & 0xf;
            if base == PacketType::Video as u8 || base == PacketType::Audio as u8 {
                // MTU-out ping: echo the raw v7 AV packet back unchanged so
                // the client sees the same frame/unit index and tag.
                if takion::parse_av_packet_v7(&buf[..n]).is_ok() {
                    sock.send_to(&buf[..n], client_addr)?;
                }
                continue;
            }
            if base != PacketType::Control as u8 || n < 17 {
                continue;
            }
            let Ok(msg) = takion::parse_message(&buf[1..n], server_tag, &mut key_state) else {
                continue;
            };
            if msg.chunk_type != chunk_type::DATA {
                continue;
            }
            let Ok(dm) = takion::parse_data_message(msg.payload(&buf[1..n])) else {
                continue;
            };
            // Acknowledge every data message (echo and client-MTU commands
            // wait for this).
            let data_ack =
                takion::build_message_data_ack(client_tag, 0, dm.seq_num, takion::TAKION_A_RWND);
            sock.send_to(&data_ack, client_addr)?;
            if dm.data_type != takion::data_type::PROTOBUF {
                continue;
            }
            let Ok(parsed) = tkproto::decode_message(dm.data) else {
                continue;
            };
            match parsed {
                tkproto::Message::TakionProtocolRequest { versions } => {
                    let version = versions.first().copied().unwrap_or(9);
                    let mut inner = Encoder::new();
                    inner.varint_field(1, version as u64);
                    let mut m = Encoder::new();
                    m.varint_field(1, tkproto::msg_type::TAKIONPROTOCOLREQUESTACK as u64);
                    m.message_field(32, inner.bytes());
                    mock_send_data(
                        &sock,
                        client_addr,
                        client_tag,
                        &mut seq_num_local,
                        &mut key_pos,
                        &mut gk,
                        1,
                        1,
                        m.bytes(),
                    )?;
                }
                tkproto::Message::Big => {
                    let mut bang = Encoder::new();
                    bang.varint_field(1, 9);
                    bang.varint_field(2, 0x1234);
                    bang.bool_field(3, true);
                    bang.bool_field(4, true);
                    bang.string_field(5, "");
                    let mut m = Encoder::new();
                    m.varint_field(1, tkproto::msg_type::BANG as u64);
                    m.message_field(3, bang.bytes());
                    mock_send_data(
                        &sock,
                        client_addr,
                        client_tag,
                        &mut seq_num_local,
                        &mut key_pos,
                        &mut gk,
                        1,
                        1,
                        m.bytes(),
                    )?;
                }
                tkproto::Message::Senkusha(sp) => match sp.command {
                    tkproto::senkusha_command::MTU_COMMAND => {
                        if let Some(cmd) = sp.mtu_command {
                            // Reply with a v7 video AV packet whose IP-level
                            // size matches the requested MTU (28 bytes of
                            // IPv4+UDP header are not part of the payload).
                            let total = (cmd.mtu_req as usize).clamp(576, 1454);
                            let udp_len = total.saturating_sub(28).max(21);
                            let mut pkt = vec![0u8; udp_len];
                            let av = takion::AvPacket {
                                is_video: true,
                                frame_index: cmd.id as u16,
                                codec: 0xff,
                                ..Default::default()
                            };
                            let _ = takion::format_av_packet_header_v7(&av, &mut pkt);
                            sock.send_to(&pkt, client_addr)?;
                        }
                    }
                    tkproto::senkusha_command::CLIENT_MTU_COMMAND => {
                        if let Some(cmd) = sp.client_mtu_command {
                            let reply = tkproto::encode_senkusha_client_mtu(
                                cmd.id,
                                cmd.mtu_req,
                                cmd.state,
                                cmd.mtu_down,
                            );
                            mock_send_data(
                                &sock,
                                client_addr,
                                client_tag,
                                &mut seq_num_local,
                                &mut key_pos,
                                &mut gk,
                                1,
                                8,
                                &reply,
                            )?;
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }
    Ok(())
}

/// Answer `SRCH` discovery broadcasts on UDP 987 so the mock console shows up
/// in `kairo discover` and in the desktop app's console list.
fn discovery_main(config: MockConfig, stop: Arc<AtomicBool>) -> std::io::Result<()> {
    let sock = match UdpSocket::bind(("0.0.0.0", 987)) {
        Ok(s) => s,
        Err(e) => {
            log::warn!(target: "mock", "discovery: cannot bind UDP 987: {e}");
            return Ok(());
        }
    };
    sock.set_read_timeout(Some(Duration::from_millis(50)))?;
    let mut buf = [0u8; 1024];
    let response = format!(
        "HTTP/1.1 200 Ok\nhost-id: 0011223344556677\nhost-type: {}\nhost-name: Living Room {}\nhost-request-port: 9295\nsystem-version: 08000001\ndevice-discovery-protocol-version: {}\nrunning-app-titleid: CUSA00000\nrunning-app-name: Mock Console\n\n\0",
        if config.target.is_ps5() { "PS5" } else { "PS4" },
        if config.target.is_ps5() { "PS5" } else { "PS4" },
        if config.target.is_ps5() {
            "00030010"
        } else {
            "00020020"
        },
    );
    while !stop.load(Ordering::SeqCst) {
        let Ok((n, addr)) = sock.recv_from(&mut buf) else {
            continue;
        };
        if n >= 4 && &buf[..4] == b"SRCH" {
            let _ = sock.send_to(response.as_bytes(), addr);
        }
    }
    Ok(())
}
