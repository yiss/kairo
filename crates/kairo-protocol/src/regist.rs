//! Local registration: pairing with a console using the 8-digit PIN shown
//! on the TV.
//!
//! The client POSTs a 0x1e0-byte blob ("aeropause" fields embedded at fixed
//! offsets) plus an RPCrypt-encrypted inner header to port 9295. The console
//! answers with an encrypted header block containing the long-term
//! credentials `RP-RegistKey` (16 bytes, "regist key") and `RP-Key` (16
//! bytes, "morning") plus the console MAC and nickname.
//!
//! Ported from chiaki-ng's `lib/src/regist.c` (AGPL-3.0-only-OpenSSL).

use base64::Engine;
use kairo_core::{Error, Result, Target};
use kairo_crypto::rpcrypt::{self, Rpcrypt};

/// Port used for registration (same as the session/CTRL port).
pub const REGIST_PORT: u16 = 9295;

/// Inner encrypted header starts at this offset inside the payload.
const PAYLOAD_PREFIX_LEN: usize = 0x1e0;

/// Long-term client type identifier sent for PS4 >= 10 / PS5 registration.
pub const CLIENT_TYPE: &str = "dabfa2ec873de5839bee8d3f4c0239c4282c07c25c6077a2931afcf0adc0d34f";
/// Client type for pre-10 PS4 registration.
pub const CLIENT_TYPE_PS4_PRE10: &str = "Windows";

/// Path of the registration endpoint.
pub fn request_path(target: Target) -> &'static str {
    match target {
        Target::Ps4_8 | Target::Ps4_9 => "/sce/rp/regist",
        t if t.is_ps5() => "/sie/ps5/rp/sess/rgst",
        _ => "/sie/ps4/rp/sess/rgst",
    }
}

/// Build the outer HTTP request header for a registration POST.
///
/// Note the duplicated ` HTTP/1.1` on the request line: this is what the
/// official client (and chiaki) send and what the console expects.
pub fn build_request_header(
    target: Target,
    local_addr: &str,
    payload_size: usize,
) -> Result<String> {
    let mut s = format!(
        "POST {} HTTP/1.1\r\n HTTP/1.1\r\nHOST: {}\r\nUser-Agent: remoteplay Windows\r\nConnection: close\r\nContent-Length: {}\r\n",
        request_path(target),
        local_addr,
        payload_size
    );
    if target >= Target::Ps4_9 {
        let rp_version = target.rp_version().ok_or(Error::InvalidData)?;
        s.push_str(&format!("RP-Version: {}\r\n", rp_version));
    }
    s.push_str("\r\n");
    Ok(s)
}

/// Identity sent in the inner header of a registration request.
#[derive(Debug, Clone, Copy)]
pub enum RegistIdentity<'a> {
    /// Base64-encoded 8-byte PSN account id (required for PS4 >= 10 / PS5).
    AccountId(&'a [u8; 8]),
    /// PSN online id (only accepted by pre-10 PS4 consoles).
    OnlineId(&'a str),
}

/// Format the registration payload.
///
/// `ambassador` is 16 random bytes chosen by the client, `pin` is the
/// 8-digit code displayed by the console, and `identity` identifies the PSN
/// account (see [`RegistIdentity`]).
///
/// Returns the payload and the `Rpcrypt` context needed to decrypt the
/// console's response (always counter 0).
pub fn build_request_payload(
    target: Target,
    ambassador: &[u8; 16],
    pin: u32,
    identity: RegistIdentity<'_>,
) -> Result<(Vec<u8>, Rpcrypt)> {
    let mut buf = vec![b'A'; PAYLOAD_PREFIX_LEN];

    let crypt = if target < Target::Ps4_10 {
        let crypt = Rpcrypt::init_regist_ps4_pre10(ambassador, pin);
        let aeropause = aeropause_ps4_pre10(ambassador);
        buf[0x11c..0x12c].copy_from_slice(&aeropause);
        crypt
    } else {
        let key_0_off = (buf[0x18d] & 0x1f) as usize;
        let key_1_off = (buf[0] >> 3) as usize;
        let crypt = Rpcrypt::init_regist(target, ambassador, key_0_off, pin)?;
        let aeropause = rpcrypt::aeropause(target, key_1_off, ambassador)?;
        buf[0xc7..0xcf].copy_from_slice(&aeropause[8..16]);
        buf[0x191..0x199].copy_from_slice(&aeropause[0..8]);
        crypt
    };

    // Inner header. PS4 >= 10 / PS5 always use the Client-Type + Np-AccountId
    // form; older PS4s accept either the OnlineId or AccountId form.
    let inner = match identity {
        RegistIdentity::OnlineId(online_id) if target < Target::Ps4_10 => {
            format!("Client-Type: Windows\r\nNp-Online-Id: {}\r\n", online_id)
        }
        RegistIdentity::OnlineId(_) => {
            return Err(Error::InvalidData);
        }
        RegistIdentity::AccountId(account_id) => {
            let account_b64 = base64::engine::general_purpose::STANDARD.encode(account_id);
            let client_type = if target < Target::Ps4_10 {
                CLIENT_TYPE_PS4_PRE10
            } else {
                CLIENT_TYPE
            };
            format!(
                "Client-Type: {}\r\nNp-AccountId: {}\r\n",
                client_type, account_b64
            )
        }
    };
    let mut inner = inner.into_bytes();
    crypt.encrypt_in_place(0, &mut inner);
    buf.extend_from_slice(&inner);
    Ok((buf, crypt))
}

/// Build the registration payload for PSN (remote) registration.
///
/// Unlike local registration this does not use the 8-digit console PIN; the
/// RPCrypt context is derived from `custom_data1`/`data1`/`data2` received
/// through the PSN hole-punch session. Only PS4 >= 10 and PS5 support it.
pub fn build_psn_request_payload(
    target: Target,
    ambassador: &[u8; 16],
    custom_data1: &[u8; 16],
    data1: &[u8; 16],
    data2: &[u8; 16],
    account_id: &[u8; 8],
) -> Result<(Vec<u8>, Rpcrypt)> {
    if target < Target::Ps4_10 {
        return Err(Error::NotSupported(
            "PSN registration requires PS4 >= 10 or PS5".into(),
        ));
    }
    let mut buf = vec![b'A'; PAYLOAD_PREFIX_LEN];
    let key_0_off = (buf[0x18d] & 0x1f) as usize;
    let key_1_off = (buf[0] >> 3) as usize;
    let crypt =
        Rpcrypt::init_regist_psn(target, ambassador, key_0_off, custom_data1, data1, data2)?;
    let aeropause = rpcrypt::aeropause_psn(target, key_1_off, ambassador)?;
    buf[0xc7..0xcf].copy_from_slice(&aeropause[8..16]);
    buf[0x191..0x199].copy_from_slice(&aeropause[0..8]);
    let account_b64 = base64::engine::general_purpose::STANDARD.encode(account_id);
    let mut inner = format!(
        "Client-Type: {}\r\nNp-AccountId: {}\r\n",
        CLIENT_TYPE, account_b64
    )
    .into_bytes();
    crypt.encrypt_in_place(0, &mut inner);
    buf.extend_from_slice(&inner);
    Ok((buf, crypt))
}

/// Pre-10 PS4 aeropause derivation (kept here because it is only used by
/// registration).
fn aeropause_ps4_pre10(ambassador: &[u8; 16]) -> [u8; 16] {
    // Mirrors chiaki_rpcrypt_aeropause_ps4_pre10. The echo_b table is private
    // to rpcrypt, so recompute it through the public pre-10 crypt path.
    // echo_b = { e1 ec 9c 3a dd bd 08 85 fc 0e 1d 78 90 32 c0 04 }
    const ECHO_B: [u8; 16] = [
        0xe1, 0xec, 0x9c, 0x3a, 0xdd, 0xbd, 0x08, 0x85, 0xfc, 0x0e, 0x1d, 0x78, 0x90, 0x32, 0xc0,
        0x04,
    ];
    let mut out = [0u8; 16];
    for i in 0..16usize {
        let mut v = ambassador[i];
        v = v.wrapping_sub(i as u8);
        v = v.wrapping_sub(0x29);
        v ^= ECHO_B[i];
        out[i] = v;
    }
    out
}

/// Console credentials obtained from registration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RegisteredHost {
    pub target: Target,
    /// `RP-RegistKey` (16 bytes).
    pub rp_regist_key: [u8; 16],
    /// `RP-Key` ("morning", 16 bytes).
    pub rp_key: [u8; 16],
    /// Console MAC address.
    pub server_mac: [u8; 6],
    pub rp_key_type: u32,
    pub ap_ssid: Option<String>,
    pub ap_bssid: Option<String>,
    pub ap_key: Option<String>,
    pub ap_name: Option<String>,
    pub server_nickname: Option<String>,
}

impl RegisteredHost {
    /// Credential used in wake-up packets: the registration key interpreted
    /// as a big-endian 64-bit integer.
    pub fn wakeup_credential(&self) -> u64 {
        u64::from_be_bytes(self.rp_regist_key[..8].try_into().unwrap())
    }
}

/// Parse and validate the decrypted registration response header block.
pub fn parse_response_headers(
    target: Target,
    headers: &[(String, String)],
) -> Result<RegisteredHost> {
    let ps5 = target.is_ps5();
    let mut host = RegisteredHost {
        target,
        ..Default::default()
    };
    let mut regist_key_found = false;
    let mut key_found = false;
    let mut mac_found = false;

    for (key, value) in headers {
        match key.as_str() {
            "AP-Ssid" => host.ap_ssid = Some(value.clone()),
            "AP-Bssid" => host.ap_bssid = Some(value.clone()),
            "AP-Key" => host.ap_key = Some(value.clone()),
            "AP-Name" => host.ap_name = Some(value.clone()),
            "PS5-Nickname" if ps5 => host.server_nickname = Some(value.clone()),
            "PS4-Nickname" if !ps5 => host.server_nickname = Some(value.clone()),
            k if k
                == if ps5 {
                    "PS5-RegistKey"
                } else {
                    "PS4-RegistKey"
                } =>
            {
                // PS5 sends an 8-byte key (16 hex chars); chiaki zero-pads it
                // to the full 16-byte session auth size.
                if let Ok(bytes) = kairo_crypto::hex_decode(value.trim())
                    && !bytes.is_empty()
                    && bytes.len() <= 16
                {
                    host.rp_regist_key = [0u8; 16];
                    host.rp_regist_key[..bytes.len()].copy_from_slice(&bytes);
                    regist_key_found = true;
                }
            }
            "RP-KeyType" => host.rp_key_type = value.trim().parse().unwrap_or(0),
            "RP-Key" => {
                if let Ok(bytes) = kairo_crypto::hex_decode(value.trim())
                    && bytes.len() == 16
                {
                    host.rp_key.copy_from_slice(&bytes);
                    key_found = true;
                }
            }
            k if k == if ps5 { "PS5-Mac" } else { "PS4-Mac" } => {
                if let Ok(bytes) = kairo_crypto::hex_decode(value.trim())
                    && bytes.len() == 6
                {
                    host.server_mac.copy_from_slice(&bytes);
                    mac_found = true;
                }
            }
            _ => {}
        }
    }
    if !regist_key_found {
        return Err(Error::InvalidResponse);
    }
    if !key_found {
        return Err(Error::InvalidResponse);
    }
    if !mac_found {
        return Err(Error::InvalidResponse);
    }
    Ok(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn psn_payload_uses_psn_aeropause_and_account_id() {
        let ambassador = [0x33u8; 16];
        let custom = [0x44u8; 16];
        let data1 = [0x55u8; 16];
        let data2 = [0x66u8; 16];
        let account = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let (payload, _crypt) = build_psn_request_payload(
            Target::Ps5_1,
            &ambassador,
            &custom,
            &data1,
            &data2,
            &account,
        )
        .unwrap();
        assert!(payload.len() > PAYLOAD_PREFIX_LEN);
        let key_1_off = b'A' as usize >> 3;
        let aeropause = rpcrypt::aeropause_psn(Target::Ps5_1, key_1_off, &ambassador).unwrap();
        assert_eq!(&payload[0xc7..0xcf], &aeropause[8..16]);
        assert_eq!(&payload[0x191..0x199], &aeropause[0..8]);
        assert!(
            build_psn_request_payload(
                Target::Ps4_9,
                &ambassador,
                &custom,
                &data1,
                &data2,
                &account
            )
            .is_err()
        );
    }

    #[test]
    fn request_header_ps4_10() {
        let h = build_request_header(Target::Ps4_10, "10.0.2.15", 0x205).unwrap();
        assert_eq!(
            h,
            "POST /sie/ps4/rp/sess/rgst HTTP/1.1\r\n HTTP/1.1\r\nHOST: 10.0.2.15\r\nUser-Agent: remoteplay Windows\r\nConnection: close\r\nContent-Length: 517\r\nRP-Version: 10.0\r\n\r\n"
        );
    }

    #[test]
    fn request_header_ps4_pre10_has_no_rp_version() {
        let h = build_request_header(Target::Ps4_8, "10.0.2.15", 42).unwrap();
        assert!(h.starts_with("POST /sce/rp/regist HTTP/1.1\r\n HTTP/1.1\r\n"));
        assert!(!h.contains("RP-Version"));
        assert!(h.contains("Content-Length: 42\r\n"));
    }

    #[test]
    fn payload_has_expected_size_and_aeropause_fields() {
        let ambassador = [0x11u8; 16];
        let (payload, crypt) = build_request_payload(
            Target::Ps4_10,
            &ambassador,
            12345678,
            RegistIdentity::AccountId(&[0u8; 8]),
        )
        .unwrap();
        assert!(payload.len() > 0x1e0);
        // Fields at 0xc7..0xcf and 0x191..0x199 are the aeropause halves.
        let key_1_off = (b'A' >> 3) as usize;
        let aeropause = rpcrypt::aeropause(Target::Ps4_10, key_1_off, &ambassador).unwrap();
        assert_eq!(&payload[0xc7..0xcf], &aeropause[8..16]);
        assert_eq!(&payload[0x191..0x199], &aeropause[0..8]);
        // Inner header decrypts to a "Client-Type: ..." block.
        let mut inner = payload[0x1e0..].to_vec();
        crypt.decrypt_in_place(0, &mut inner);
        let text = String::from_utf8(inner).unwrap();
        assert!(text.starts_with("Client-Type: dabfa2ec"));
        assert!(text.contains("Np-AccountId: AAAAAAAAAAA="));
        assert_eq!(crypt.target(), Target::Ps4_10);
    }

    #[test]
    fn pre10_payload_uses_fixed_offsets() {
        let ambassador = [0x42u8; 16];
        let (payload, crypt) = build_request_payload(
            Target::Ps4_9,
            &ambassador,
            0x12345678,
            RegistIdentity::OnlineId("test_user"),
        )
        .unwrap();
        let expected = aeropause_ps4_pre10(&ambassador);
        assert_eq!(&payload[0x11c..0x12c], &expected);
        let mut inner = payload[0x1e0..].to_vec();
        crypt.decrypt_in_place(0, &mut inner);
        let text = String::from_utf8(inner).unwrap();
        assert_eq!(text, "Client-Type: Windows\r\nNp-Online-Id: test_user\r\n");
    }

    #[test]
    fn parse_registration_response() {
        let headers = vec![
            (
                "PS4-RegistKey".to_string(),
                "00112233445566778899aabbccddeeff".to_string(),
            ),
            ("RP-KeyType".to_string(), "2".to_string()),
            (
                "RP-Key".to_string(),
                "ffeeddccbbaa99887766554433221100".to_string(),
            ),
            ("PS4-Mac".to_string(), "aabbccddeeff".to_string()),
            ("PS4-Nickname".to_string(), "Living Room".to_string()),
        ];
        let host = parse_response_headers(Target::Ps4_10, &headers).unwrap();
        assert_eq!(host.rp_regist_key[0], 0x00);
        assert_eq!(host.rp_regist_key[15], 0xff);
        assert_eq!(host.rp_key[0], 0xff);
        assert_eq!(host.server_mac, [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);
        assert_eq!(host.rp_key_type, 2);
        assert_eq!(host.server_nickname.as_deref(), Some("Living Room"));
        assert_eq!(host.wakeup_credential(), 0x0011223344556677);

        // Missing fields are rejected.
        assert_eq!(
            parse_response_headers(Target::Ps4_10, &headers[..1]),
            Err(Error::InvalidResponse)
        );
        // PS5 headers require PS5-* names.
        assert_eq!(
            parse_response_headers(Target::Ps5_1, &headers),
            Err(Error::InvalidResponse)
        );
    }
}
