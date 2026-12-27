//! Remote Play session request (`GET /sie/{ps4,ps5}/rp/sess/init`).
//!
//! This is the first TCP exchange with the console (port 9295). On success
//! the console returns a base64 16-byte `RP-Nonce` used to derive the RP
//! crypt keys from the long-term `RP-Key` ("morning"). On failure it may
//! report an application reason and its own `RP-Version`, in which case the
//! request must be retried with the console's version.
//!
//! Ported from chiaki-ng's `lib/src/session.c` (`session_thread_request_session`).

use base64::Engine;
use kairo_core::{Error, Result, Target};

use crate::http::HttpResponse;

pub const SESSION_PORT: u16 = 9295;

pub const RP_APPLICATION_REASON_REGIST_FAILED: u32 = 0x8010_8b09;
pub const RP_APPLICATION_REASON_INVALID_PSN_ID: u32 = 0x8010_8b02;
pub const RP_APPLICATION_REASON_IN_USE: u32 = 0x8010_8b10;
pub const RP_APPLICATION_REASON_CRASH: u32 = 0x8010_8b15;
pub const RP_APPLICATION_REASON_RP_VERSION: u32 = 0x8010_8b11;
pub const RP_APPLICATION_REASON_UNKNOWN: u32 = 0x8010_8bff;

pub fn application_reason_string(code: u32) -> &'static str {
    match code {
        RP_APPLICATION_REASON_REGIST_FAILED => "Registration failed",
        RP_APPLICATION_REASON_INVALID_PSN_ID => "Invalid PSN ID",
        RP_APPLICATION_REASON_IN_USE => "Remote Play is already in use",
        RP_APPLICATION_REASON_CRASH => "Remote Play crashed",
        RP_APPLICATION_REASON_RP_VERSION => "RP-Version mismatch",
        RP_APPLICATION_REASON_UNKNOWN => "Unknown error",
        _ => "Unrecognized application reason",
    }
}

/// Request path for the session-init exchange.
pub fn request_path(target: Target) -> &'static str {
    match target {
        Target::Ps4_8 | Target::Ps4_9 => "/sce/rp/session",
        t if t.is_ps5() => "/sie/ps5/rp/sess/init",
        _ => "/sie/ps4/rp/sess/init",
    }
}

/// Hex-encode the registration key the way the console expects: up to the
/// first NUL byte (matching chiaki's `strlen`-style trimming).
pub fn regist_key_hex(regist_key: &[u8]) -> String {
    let len = regist_key
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(regist_key.len());
    kairo_crypto::hex_encode(&regist_key[..len])
}

/// Build the HTTP request for the session-init exchange.
///
/// `hostname` is the console's IP/hostname and is used both in the `Host`
/// header and (by the caller) as the TCP destination.
pub fn build_request(
    target: Target,
    hostname: &str,
    port: u16,
    regist_key: &[u8],
) -> Result<String> {
    let rp_version = target.rp_version().ok_or(Error::InvalidData)?;
    let key_hex = regist_key_hex(regist_key);
    Ok(format!(
        "GET {} HTTP/1.1\r\nHost: {}:{}\r\nUser-Agent: remoteplay Windows\r\nConnection: close\r\nContent-Length: 0\r\nRP-Registkey: {}\r\nRp-Version: {}\r\n\r\n",
        request_path(target),
        hostname,
        port,
        key_hex,
        rp_version
    ))
}

/// Parsed session-init response.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionResponse {
    /// 16-byte nonce on success.
    pub nonce: Option<[u8; 16]>,
    /// Console's `RP-Version` (present on version mismatch).
    pub rp_version: Option<String>,
    /// `RP-Application-Reason`, 0 if absent.
    pub error_code: u32,
    pub success: bool,
}

/// Parse the session-init response headers.
pub fn parse_response(resp: &HttpResponse) -> Result<SessionResponse> {
    let mut out = SessionResponse::default();
    for (key, value) in &resp.headers {
        if key == "RP-Nonce" {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(value.trim())
                .map_err(|_| Error::InvalidData)?;
            if decoded.len() == 16 {
                let mut nonce = [0u8; 16];
                nonce.copy_from_slice(&decoded);
                out.nonce = Some(nonce);
            }
        } else if key.eq_ignore_ascii_case("RP-Version") {
            out.rp_version = Some(value.clone());
        } else if key == "RP-Application-Reason" {
            let trimmed = value.trim();
            let trimmed = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
                .unwrap_or(trimmed);
            out.error_code = u32::from_str_radix(trimmed, 16).unwrap_or(0);
        }
    }
    out.success = resp.code == 200 && out.nonce.is_some();
    Ok(out)
}

/// Result of interpreting a session-init response at the protocol level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionOutcome {
    /// Session accepted; `nonce` seeds the RP crypt.
    Accepted { nonce: [u8; 16] },
    /// Console asked for a different RP-Version; retry with `target`.
    VersionMismatch { target: Target, rp_version: String },
    /// Session rejected (already in use, registration failed, ...).
    Rejected { reason: u32, message: &'static str },
}

/// Interpret a parsed response against the target we requested with.
///
/// This mirrors chiaki's logic: a failed request whose application reason is
/// "RP-Version" or "unknown" and whose reported `RP-Version` differs from
/// ours is a version mismatch, not a hard failure.
pub fn interpret_response(requested: Target, resp: &SessionResponse) -> SessionOutcome {
    if resp.success {
        return SessionOutcome::Accepted {
            nonce: resp.nonce.unwrap_or([0u8; 16]),
        };
    }
    if (resp.error_code == RP_APPLICATION_REASON_RP_VERSION
        || resp.error_code == RP_APPLICATION_REASON_UNKNOWN)
        && let Some(reported) = &resp.rp_version
        && requested.rp_version() != Some(reported.as_str())
    {
        let is_ps5 = requested.is_ps5();
        let mut target = Target::from_rp_version(reported, is_ps5);
        if target.is_unknown() && reported == "5.0" {
            // Some consoles report a bogus 5.0; chiaki retries with 9.0.
            target = Target::Ps4_9;
        }
        if !target.is_unknown() {
            return SessionOutcome::VersionMismatch {
                target,
                rp_version: reported.clone(),
            };
        }
    }
    SessionOutcome::Rejected {
        reason: resp.error_code,
        message: application_reason_string(resp.error_code),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::parse_response as parse_http;

    #[test]
    fn request_format_ps4_10() {
        let key = [
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
            0xff, 0x00,
        ];
        let req = build_request(Target::Ps4_10, "192.168.1.50", 9295, &key).unwrap();
        assert_eq!(
            req,
            "GET /sie/ps4/rp/sess/init HTTP/1.1\r\nHost: 192.168.1.50:9295\r\nUser-Agent: remoteplay Windows\r\nConnection: close\r\nContent-Length: 0\r\nRP-Registkey: 112233445566778899aabbccddeeff\r\nRp-Version: 10.0\r\n\r\n"
        );
    }

    #[test]
    fn request_paths() {
        assert_eq!(request_path(Target::Ps4_8), "/sce/rp/session");
        assert_eq!(request_path(Target::Ps4_9), "/sce/rp/session");
        assert_eq!(request_path(Target::Ps4_10), "/sie/ps4/rp/sess/init");
        assert_eq!(request_path(Target::Ps5_1), "/sie/ps5/rp/sess/init");
    }

    #[test]
    fn parse_success() {
        let raw =
            b"HTTP/1.1 200 OK\r\nRP-Nonce: AQIDBAUGBwgJCgsMDQ4PEA==\r\nRP-Version: 10.0\r\n\r\n";
        let (http, _) = parse_http(raw).unwrap();
        let resp = parse_response(&http).unwrap();
        assert!(resp.success);
        assert_eq!(
            resp.nonce,
            Some([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16])
        );
        assert!(matches!(
            interpret_response(Target::Ps4_10, &resp),
            SessionOutcome::Accepted { .. }
        ));
    }

    #[test]
    fn version_mismatch() {
        let raw = b"HTTP/1.1 403 Forbidden\r\nRP-Application-Reason: 0x80108b11\r\nRP-Version: 9.0\r\n\r\n";
        let (http, _) = parse_http(raw).unwrap();
        let resp = parse_response(&http).unwrap();
        assert!(!resp.success);
        assert_eq!(resp.error_code, RP_APPLICATION_REASON_RP_VERSION);
        assert_eq!(
            interpret_response(Target::Ps4_10, &resp),
            SessionOutcome::VersionMismatch {
                target: Target::Ps4_9,
                rp_version: "9.0".into()
            }
        );
    }

    #[test]
    fn in_use_is_rejected() {
        let raw = b"HTTP/1.1 403 Forbidden\r\nRP-Application-Reason: 0x80108b10\r\n\r\n";
        let (http, _) = parse_http(raw).unwrap();
        let resp = parse_response(&http).unwrap();
        assert_eq!(
            interpret_response(Target::Ps4_10, &resp),
            SessionOutcome::Rejected {
                reason: RP_APPLICATION_REASON_IN_USE,
                message: "Remote Play is already in use"
            }
        );
    }
}
