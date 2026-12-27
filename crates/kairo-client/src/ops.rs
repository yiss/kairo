//! Blocking helper operations used by the CLI and GUI: local registration and
//! session probing.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use kairo_core::{Error, Result, Target};
use kairo_protocol::http;
use kairo_protocol::regist::{self, RegistIdentity, RegisteredHost};
use kairo_protocol::session::{self as session_proto, SessionOutcome};
use log::{info, warn};

use crate::session::session_request_once;

/// Result of [`probe_session`].
#[derive(Debug, Clone)]
pub struct ProbeResult {
    /// Target that succeeded (after any RP-Version negotiation).
    pub target: Target,
    /// Outcome of the last attempt.
    pub outcome: SessionOutcome,
}

/// Try to open a session-init exchange and report the console's answer.
///
/// Automatically retries with the console's `RP-Version` when it reports a
/// mismatch (up to two retries, like chiaki).
pub fn probe_session(host: &str, target: Target, regist_key: &[u8]) -> Result<ProbeResult> {
    let mut target = target;
    for _ in 0..3 {
        let resp = session_request_once(host, target, regist_key, Duration::from_secs(5))?;
        match session_proto::interpret_response(target, &resp) {
            SessionOutcome::VersionMismatch {
                target: new_target,
                rp_version,
            } => {
                info!("console reports RP-Version {rp_version}; retrying as {new_target:?}");
                target = new_target;
            }
            outcome => return Ok(ProbeResult { target, outcome }),
        }
    }
    Err(Error::VersionMismatch)
}

/// Register with a console using the 8-digit PIN shown on screen.
///
/// This is the local (LAN) registration flow; it requires the PSN account id
/// (16 bytes) or, for pre-10 PS4s, the PSN online id. On success the returned
/// [`RegisteredHost`] contains the long-term credentials needed to connect.
pub fn register(
    host: &str,
    target: Target,
    pin: u32,
    identity: RegistIdentity<'_>,
) -> Result<RegisteredHost> {
    register_with_timeout(host, target, pin, identity, Duration::from_secs(5))
}

fn register_with_timeout(
    host: &str,
    target: Target,
    pin: u32,
    identity: RegistIdentity<'_>,
    timeout: Duration,
) -> Result<RegisteredHost> {
    let mut ambassador = [0u8; 16];
    kairo_crypto::random_bytes(&mut ambassador)?;
    let (payload, crypt) = regist::build_request_payload(target, &ambassador, pin, identity)?;
    let header = regist::build_request_header(target, "10.0.2.15", payload.len())?;

    let addr = (host, regist::REGIST_PORT)
        .to_socket_addrs()?
        .next()
        .ok_or(Error::InvalidData)?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    // The PS4 does not accept registration requests immediately after the
    // TCP connection is established.
    std::thread::sleep(Duration::from_millis(100));

    stream.write_all(header.as_bytes())?;
    stream.write_all(&payload)?;
    info!(target: "kairo::regist", "registration request sent to {host}; waiting for response");

    let mut buf = Vec::new();
    let header_len = http::read_http_header(&mut stream, &mut buf)?;
    let (resp, _) = http::parse_response(&buf[..header_len])?;
    if resp.code != 200 {
        if let Some(reason) = resp.header("RP-Application-Reason") {
            let trimmed = reason
                .trim()
                .trim_start_matches("0x")
                .trim_start_matches("0X");
            let code = u32::from_str_radix(trimmed, 16).unwrap_or(0);
            warn!(target: "kairo::regist", "console rejected registration: {reason} ({})", session_proto::application_reason_string(code));
        }
        return Err(Error::HttpNonOk(resp.code));
    }
    let content_len: usize = resp
        .header("Content-Length")
        .and_then(|v| v.trim().parse().ok())
        .ok_or(Error::InvalidResponse)?;
    if content_len == 0 || content_len > 64 * 1024 {
        return Err(Error::InvalidResponse);
    }
    while buf.len() < header_len + content_len {
        let mut tmp = [0u8; 1024];
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            return Err(Error::Disconnected);
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let mut content = buf[header_len..header_len + content_len].to_vec();
    crypt.decrypt_in_place(0, &mut content);
    let headers = http::parse_header_block(&content)?;
    let registered = regist::parse_response_headers(target, &headers)?;
    info!(target: "kairo::regist", "registration succeeded (nickname: {:?})", registered.server_nickname);
    Ok(registered)
}

// Keep the public function name stable while allowing tests to use a shorter
// timeout if needed.
#[allow(dead_code)]
fn _unused() {
    let _ = register_with_timeout;
}
