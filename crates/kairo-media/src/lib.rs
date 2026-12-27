//! Video decoding for Remote Play streams.
//!
//! The client delivers complete Annex-B access units (SPS/PPS header first,
//! then one frame). [`VideoDecoder`] turns them into RGBA frames ready for
//! display. The default backend is Cisco OpenH264 (software, H.264 only),
//! configured for single-threaded, flush-after-every-frame decoding to keep
//! latency low.
//!
//! Hardware decoders (VideoToolbox, D3D11VA, VAAPI/NVDEC via FFmpeg) and
//! H.265 support for PS5 streams are the next step; they plug in behind the
//! same trait.
//!
//! Audio packets from the console are Opus; [`audio`] decodes them to 16-bit
//! PCM with a pure-Rust Opus implementation (`opus1`) and defines an
//! [`audio::AudioSink`] for output backends.
//!
//! [`upscale`] resamples decoded frames to 1440p or 4K (3840x2160) for
//! high-resolution / 120 Hz presentation.

pub mod audio;
pub mod audio_out;
#[cfg(feature = "ffmpeg")]
pub mod ffmpeg_dec;
pub mod framegen;
#[cfg(target_os = "macos")]
pub mod metal;
pub mod upscale;

pub use framegen::{FrameGenMode, FrameGenerator};
use kairo_core::Error;
#[cfg(target_os = "macos")]
pub use metal::{MetalFrame, MetalVideoProcessor};
pub use upscale::{OutputMode, OutputResolution, ScaleFilter, Upscaler};

/// A decoded video frame in packed RGBA8 format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` bytes, row-major RGBA.
    pub rgba: Vec<u8>,
}

impl VideoFrame {
    /// Size of the frame buffer in bytes.
    pub fn byte_len(&self) -> usize {
        self.rgba.len()
    }

    /// Convert to BGRA8 in place order (for APIs that expect BGRA, such as
    /// some GPU upload paths).
    pub fn to_bgra(&self) -> Vec<u8> {
        let mut out = self.rgba.clone();
        for px in out.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        out
    }
}

/// Decodes complete H.264/H.265 access units.
pub trait VideoDecoder: Send {
    /// Feed one complete access unit. Returns a frame when one was produced.
    fn decode(&mut self, access_unit: &[u8]) -> Result<Option<VideoFrame>, Error>;

    /// Flush any frames buffered inside the decoder (end of stream).
    fn flush(&mut self) -> Result<Vec<VideoFrame>, Error> {
        Ok(Vec::new())
    }

    /// Reset decoder state (for example after switching video profiles).
    fn reset(&mut self) {}
}

/// Software H.264 decoder backed by OpenH264.
#[cfg(feature = "openh264")]
pub struct OpenH264Decoder {
    decoder: openh264::decoder::Decoder,
    frame_count: u64,
}

#[cfg(feature = "openh264")]
impl OpenH264Decoder {
    /// Create a decoder with the OpenH264 defaults (flush after every frame,
    /// which keeps latency low).
    ///
    /// Note: forcing `num_threads(1)` through `DecoderConfig` crashes the
    /// bundled OpenH264 build in some environments, so the library default
    /// is used.
    pub fn new() -> Result<Self, Error> {
        let decoder = openh264::decoder::Decoder::new().map_err(|_| Error::Crypto)?;
        Ok(Self {
            decoder,
            frame_count: 0,
        })
    }

    /// Number of frames produced since creation.
    pub fn frame_count(&self) -> u64 {
        self.frame_count
    }
}

#[cfg(feature = "openh264")]
impl VideoDecoder for OpenH264Decoder {
    fn decode(&mut self, access_unit: &[u8]) -> Result<Option<VideoFrame>, Error> {
        use openh264::formats::YUVSource;
        let decoded = match self.decoder.decode(access_unit) {
            Ok(Some(yuv)) => yuv,
            Ok(None) => return Ok(None),
            Err(_) => return Err(Error::InvalidData),
        };
        let (w, h) = decoded.dimensions();
        if w == 0 || h == 0 {
            return Ok(None);
        }
        let mut rgba = vec![0u8; w * h * 4];
        decoded.write_rgba8(&mut rgba);
        self.frame_count += 1;
        Ok(Some(VideoFrame {
            width: w as u32,
            height: h as u32,
            rgba,
        }))
    }

    fn flush(&mut self) -> Result<Vec<VideoFrame>, Error> {
        use openh264::formats::YUVSource;
        let frames = self
            .decoder
            .flush_remaining()
            .map_err(|_| Error::InvalidData)?;
        let mut out = Vec::with_capacity(frames.len());
        for yuv in frames {
            let (w, h) = yuv.dimensions();
            if w == 0 || h == 0 {
                continue;
            }
            let mut rgba = vec![0u8; w * h * 4];
            yuv.write_rgba8(&mut rgba);
            out.push(VideoFrame {
                width: w as u32,
                height: h as u32,
                rgba,
            });
        }
        Ok(out)
    }

    fn reset(&mut self) {
        if let Ok(decoder) = Self::new() {
            *self = decoder;
        }
    }
}

/// Create the default video decoder for the given codec.
///
/// When the `ffmpeg` feature is enabled, FFmpeg is preferred: it decodes both
/// H.264 and H.265/HEVC and uses hardware acceleration (VAAPI, D3D11VA,
/// VideoToolbox, CUDA/NVDEC) when a device is available. Otherwise H.264
/// falls back to OpenH264 and H.265 is reported as unsupported.
pub fn default_decoder(codec: kairo_core::Codec) -> Result<Box<dyn VideoDecoder>, Error> {
    #[cfg(feature = "ffmpeg")]
    {
        ffmpeg_dec::FfmpegDecoder::new(codec).map(|d| Box::new(d) as Box<dyn VideoDecoder>)
    }
    #[cfg(not(feature = "ffmpeg"))]
    {
        if codec.is_h265() {
            return Err(Error::NotSupported(
                "H.265 decoding requires the `ffmpeg` feature (FFmpeg backend)".into(),
            ));
        }
        #[cfg(feature = "openh264")]
        {
            Ok(Box::new(OpenH264Decoder::new()?))
        }
        #[cfg(not(feature = "openh264"))]
        {
            let _ = codec;
            Err(Error::NotSupported(
                "no video decoder backend enabled".into(),
            ))
        }
    }
}

#[cfg(all(test, feature = "openh264"))]
mod tests {
    use super::*;

    #[test]
    fn decoder_constructs() {
        let d = OpenH264Decoder::new().unwrap();
        assert_eq!(d.frame_count(), 0);
    }

    #[test]
    #[cfg(not(feature = "ffmpeg"))]
    fn h265_requires_ffmpeg_feature() {
        assert!(matches!(
            default_decoder(kairo_core::Codec::H265),
            Err(Error::NotSupported(_))
        ));
    }

    #[test]
    #[cfg(feature = "ffmpeg")]
    fn default_decoder_handles_h265_with_ffmpeg() {
        assert!(default_decoder(kairo_core::Codec::H265).is_ok());
    }
}
