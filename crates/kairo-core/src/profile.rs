use serde::{Deserialize, Serialize};

/// Video codec negotiated with the console.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[repr(u8)]
pub enum Codec {
    #[default]
    H264 = 0,
    H265 = 1,
    H265Hdr = 2,
}

impl Codec {
    pub const fn is_h265(self) -> bool {
        matches!(self, Codec::H265 | Codec::H265Hdr)
    }

    pub const fn is_hdr(self) -> bool {
        matches!(self, Codec::H265Hdr)
    }

    pub const fn name(self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::H265 => "H.265",
            Codec::H265Hdr => "H.265 HDR",
        }
    }
}

/// Resolution preset values (kept equal to the values understood by the
/// Remote Play session setup so they can be sent on the wire unchanged).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u32)]
pub enum ResolutionPreset {
    P360 = 1,
    P540 = 2,
    P720 = 3,
    P1080 = 4,
}

/// Frames-per-second preset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u32)]
pub enum FpsPreset {
    Fps30 = 30,
    Fps60 = 60,
}

/// Video stream parameters requested from the console.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoProfile {
    pub width: u32,
    pub height: u32,
    pub max_fps: u32,
    /// Target bitrate in kbit/s.
    pub bitrate: u32,
    pub codec: Codec,
}

impl Default for VideoProfile {
    /// 1080p @ 60 fps, H.264, 15 Mbit/s — the primary target of this project.
    fn default() -> Self {
        Self::preset(ResolutionPreset::P1080, FpsPreset::Fps60)
    }
}

impl VideoProfile {
    pub const fn preset(resolution: ResolutionPreset, fps: FpsPreset) -> Self {
        let (width, height, bitrate) = match resolution {
            ResolutionPreset::P360 => (640, 360, 2000),
            ResolutionPreset::P540 => (960, 540, 6000),
            ResolutionPreset::P720 => (1280, 720, 10000),
            ResolutionPreset::P1080 => (1920, 1080, 15000),
        };
        VideoProfile {
            width,
            height,
            max_fps: fps as u32,
            bitrate,
            codec: Codec::H264,
        }
    }

    /// A 1080p60 profile with a custom bitrate (kbit/s).
    pub const fn p1080_60(bitrate_kbps: u32) -> Self {
        VideoProfile {
            width: 1920,
            height: 1080,
            max_fps: 60,
            bitrate: bitrate_kbps,
            codec: Codec::H264,
        }
    }
}
