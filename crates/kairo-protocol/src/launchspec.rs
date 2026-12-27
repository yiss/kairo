//! `LaunchSpec`: the JSON document sent (RPCrypt-encrypted and base64
//! encoded) in the BIG message. It tells the console which resolution,
//! frame rate, codec and bitrate the client wants, plus the measured MTU/RTT
//! and the handshake key used by GKCrypt.
//!
//! Ported from chiaki-ng's `lib/src/launchspec.c` (AGPL-3.0-only-OpenSSL).

use base64::Engine;
use kairo_core::{Codec, Error, Result, Target};

/// Parameters of a launch specification.
#[derive(Debug, Clone)]
pub struct LaunchSpec<'a> {
    pub target: Target,
    pub mtu: u32,
    /// Round-trip time in milliseconds.
    pub rtt_ms: u32,
    pub handshake_key: &'a [u8; 16],
    pub width: u32,
    pub height: u32,
    pub max_fps: u32,
    pub codec: Codec,
    /// Requested bitrate in kbit/s.
    pub bw_kbps_sent: u32,
}

impl LaunchSpec<'_> {
    /// Format the launch specification JSON exactly like chiaki does.
    pub fn to_json(&self) -> Result<String> {
        if self.target.is_unknown() {
            return Err(Error::InvalidData);
        }
        let handshake_b64 = base64::engine::general_purpose::STANDARD.encode(self.handshake_key);
        // PS5-only extras (note the leading comma of the adaptive-stream one).
        let (adaptive, codec, dynamic_range) = if self.target.is_ps5() {
            (
                ",\"adaptiveStreamMode\": \"resize\"",
                if self.codec.is_h265() {
                    "\"videoCodec\":\"hevc\","
                } else {
                    "\"videoCodec\":\"avc\","
                },
                if self.codec.is_hdr() {
                    "\"dynamicRange\":\"HDR\","
                } else {
                    "\"dynamicRange\":\"SDR\","
                },
            )
        } else {
            ("", "", "")
        };
        let width = self.width;
        let height = self.height;
        let fps = self.max_fps;
        let bw = self.bw_kbps_sent;
        let mtu = self.mtu;
        let rtt = self.rtt_ms;
        Ok(format!(
            "{{\"sessionId\":\"sessionId4321\",\"streamResolutions\":[{{\"resolution\":{{\"width\":{width},\"height\":{height}}},\"maxFps\":{fps},\"score\":10}}],\"network\":{{\"bwKbpsSent\":{bw},\"bwLoss\":0.001000,\"mtu\":{mtu},\"rtt\":{rtt},\"ports\":[53,2053]}},\"slotId\":1,\"appSpecification\":{{\"minFps\":30,\"minBandwidth\":0,\"extTitleId\":\"ps3\",\"version\":1,\"timeLimit\":1,\"startTimeout\":100,\"afkTimeout\":100,\"afkTimeoutDisconnect\":100}},\"konan\":{{\"ps3AccessToken\":\"accessToken\",\"ps3RefreshToken\":\"refreshToken\"}},\"requestGameSpecification\":{{\"model\":\"bravia_tv\",\"platform\":\"android\",\"audioChannels\":\"5.1\",\"language\":\"sp\",\"acceptButton\":\"X\",\"connectedControllers\":[\"xinput\",\"ds3\",\"ds4\"],\"yuvCoefficient\":\"bt601\",\"videoEncoderProfile\":\"hw4.1\",\"audioEncoderProfile\":\"audio1\"{adaptive}}},\"userProfile\":{{\"onlineId\":\"psnId\",\"npId\":\"npId\",\"region\":\"US\",\"languagesUsed\":[\"en\",\"jp\"]}},{codec}{dynamic_range}\"handshakeKey\":\"{handshake_b64}\"}}"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 16] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f,
    ];

    fn spec(target: Target) -> LaunchSpec<'static> {
        LaunchSpec {
            target,
            mtu: 1454,
            rtt_ms: 1,
            handshake_key: &KEY,
            width: 1920,
            height: 1080,
            max_fps: 60,
            codec: Codec::H264,
            bw_kbps_sent: 15000,
        }
    }

    #[test]
    fn ps4_launchspec_is_valid_json_with_expected_fields() {
        let json = spec(Target::Ps4_10).to_json().unwrap();
        // No PS5 extras.
        assert!(!json.contains("adaptiveStreamMode"));
        assert!(!json.contains("videoCodec"));
        assert!(json.contains("\"width\":1920,\"height\":1080},\"maxFps\":60,\"score\":10"));
        assert!(json.contains("\"bwKbpsSent\":15000,\"bwLoss\":0.001000,\"mtu\":1454,\"rtt\":1"));
        assert!(json.ends_with("\"handshakeKey\":\"AAECAwQFBgcICQoLDA0ODw==\"}"));
        // Sanity-check brace balance (a tiny JSON well-formedness check).
        let opens = json.matches('{').count();
        let closes = json.matches('}').count();
        assert_eq!(opens, closes);
        assert!(json.contains("\"requestGameSpecification\":{\"model\":\"bravia_tv\""));
    }

    #[test]
    fn ps5_launchspec_has_codec_extras() {
        let mut s = spec(Target::Ps5_1);
        let json = s.to_json().unwrap();
        assert!(
            json.contains("\"audioEncoderProfile\":\"audio1\",\"adaptiveStreamMode\": \"resize\"}")
        );
        assert!(
            json.contains(",\"videoCodec\":\"avc\",\"dynamicRange\":\"SDR\",\"handshakeKey\":")
        );
        s.codec = Codec::H265Hdr;
        let json = s.to_json().unwrap();
        assert!(json.contains("\"videoCodec\":\"hevc\",\"dynamicRange\":\"HDR\","));
    }

    #[test]
    fn unknown_target_is_rejected() {
        assert!(spec(Target::Ps4Unknown).to_json().is_err());
    }
}
