//! Client configuration and persisted credentials.

use std::time::Duration;

use kairo_core::{Target, VideoProfile};
use serde::{Deserialize, Serialize};

/// Long-term credentials for a registered console.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Credentials {
    /// Console generation / protocol revision discovered at registration.
    pub target: Target,
    /// Console address (IP or hostname).
    pub host: String,
    /// `RP-RegistKey` (16 bytes, hex in JSON).
    #[serde(with = "hex16")]
    pub rp_regist_key: [u8; 16],
    /// `RP-Key` ("morning", 16 bytes, hex in JSON).
    #[serde(with = "hex16")]
    pub rp_key: [u8; 16],
    /// Console MAC address, when known.
    #[serde(default, with = "hex6_opt")]
    pub server_mac: Option<[u8; 6]>,
    /// Console nickname, when known.
    #[serde(default)]
    pub nickname: Option<String>,
}

impl Credentials {
    /// Credential used in wake-up packets.
    pub fn wakeup_credential(&self) -> u64 {
        u64::from_be_bytes(self.rp_regist_key[..8].try_into().unwrap())
    }
}

/// PSN remote play connection parameters (in addition to the locally
/// registered console credentials).
#[derive(Debug, Clone)]
pub struct PsnConnectConfig {
    /// PSN OAuth credentials (token, account id, DUID).
    pub credentials: crate::psn::PsnCredentials,
    /// Console DUID from the PSN device list (lowercase hex).
    pub console_duid: String,
    /// Console generation (PS4/PS5) used for the PSN session commands.
    pub console_type: crate::psn::PsnConsoleType,
}

/// Parameters for opening a streaming session.
#[derive(Debug, Clone)]
pub struct ConnectConfig {
    pub host: String,
    /// Requested target; may be adjusted if the console reports a different
    /// `RP-Version`.
    pub target: Target,
    pub regist_key: [u8; 16],
    /// Long-term `RP-Key` ("morning").
    pub morning: [u8; 16],
    /// Requested video stream parameters (defaults to 1080p60 @ 15 Mbit/s).
    pub video_profile: VideoProfile,
    /// Enable DualSense-specific features.
    pub enable_dualsense: bool,
    /// Enable keyboard input support on the console.
    pub enable_keyboard: bool,
    /// Request a fresh IDR frame when FEC fails for a frame.
    pub enable_idr_on_fec_failure: bool,
    /// Fallback MTU (bytes) used when the Senkusha UDP 9297 probe fails.
    /// On success the probed `min(mtu_in, mtu_out)` is advertised in the
    /// LaunchSpec instead.
    pub mtu: u32,
    /// Fallback RTT (milliseconds) used when Senkusha fails.
    pub rtt_ms: u32,
    /// TCP connect timeout.
    pub connect_timeout: Duration,
    /// When set, connect over PSN remote play (hole punching + RUDP) instead
    /// of directly to the console on the local network.
    pub psn: Option<PsnConnectConfig>,
}

impl ConnectConfig {
    /// Build a config from stored credentials, requesting 1080p60 by default.
    pub fn from_credentials(creds: &Credentials) -> Self {
        Self {
            host: creds.host.clone(),
            target: creds.target,
            regist_key: creds.rp_regist_key,
            morning: creds.rp_key,
            video_profile: VideoProfile::default(),
            enable_dualsense: creds.target.is_ps5(),
            // Keep disabled by default: PS5 treats CTRL 0x0d (KEYBOARD_ENABLE)
            // like an early switch-to-stream request, which crashes Remote Play
            // (0x80108b15). chiaki-ng likewise sets enable_keyboard = false.
            enable_keyboard: false,
            enable_idr_on_fec_failure: true,
            mtu: 1454,
            rtt_ms: 1,
            connect_timeout: Duration::from_secs(5),
            psn: None,
        }
    }
}

/// Serde helper: fixed 16-byte arrays as lower-case hex strings.
mod hex16 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &[u8; 16], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&kairo_crypto::hex_encode(v))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 16], D::Error> {
        let s = String::deserialize(d)?;
        let bytes = kairo_crypto::hex_decode(s.trim()).map_err(serde::de::Error::custom)?;
        bytes
            .try_into()
            .map_err(|_| serde::de::Error::custom("expected 16 bytes of hex"))
    }
}

/// Serde helper: optional 6-byte MAC as hex string.
mod hex6_opt {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &Option<[u8; 6]>, s: S) -> Result<S::Ok, S::Error> {
        match v {
            Some(mac) => s.serialize_some(&kairo_crypto::hex_encode(mac)),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<[u8; 6]>, D::Error> {
        let opt = Option::<String>::deserialize(d)?;
        match opt {
            None => Ok(None),
            Some(s) => {
                let bytes = kairo_crypto::hex_decode(s.trim()).map_err(serde::de::Error::custom)?;
                let mac: [u8; 6] = bytes
                    .try_into()
                    .map_err(|_| serde::de::Error::custom("expected 6 bytes of hex"))?;
                Ok(Some(mac))
            }
        }
    }
}
