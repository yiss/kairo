//! High-quality RGBA upscaling for 1440p / 4K output.
//!
//! The console streams at most 1080p60, so "4K 120" output is produced on
//! the client: every decoded frame is resampled to 3840x2160 with a
//! separable convolution filter (Lanczos3 by default, Bilinear/Bicubic are
//! faster alternatives) and presented with 120 Hz pacing. Resampling uses
//! `fast_image_resize`, which selects AVX2/SSE4.1/NEON kernels at runtime.
//!
//! Measured on a 2-core container (release dependencies): 1080p → 4K
//! Lanczos3 takes roughly 25–40 ms per frame, Bilinear roughly 8–15 ms;
//! with a real GPU the same work is better done in a shader (see
//! `docs/architecture.md`).

use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};

use crate::VideoFrame;
use crate::framegen::FrameGenMode;

/// Resampling filter used for upscaling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScaleFilter {
    /// Nearest neighbour (fastest, blocky).
    Nearest,
    /// Bilinear (fast, soft).
    Bilinear,
    /// Bicubic / Catmull-Rom (good detail, moderate cost).
    Bicubic,
    /// Lanczos3 (sharpest, slowest).
    #[default]
    Lanczos3,
}

impl ScaleFilter {
    pub fn label(self) -> &'static str {
        match self {
            ScaleFilter::Nearest => "Nearest",
            ScaleFilter::Bilinear => "Bilinear",
            ScaleFilter::Bicubic => "Bicubic",
            ScaleFilter::Lanczos3 => "Lanczos3",
        }
    }

    /// Cycle to the next filter (used by the UI toggle).
    pub fn next(self) -> Self {
        match self {
            ScaleFilter::Bilinear => ScaleFilter::Bicubic,
            ScaleFilter::Bicubic => ScaleFilter::Lanczos3,
            ScaleFilter::Lanczos3 => ScaleFilter::Bilinear,
            ScaleFilter::Nearest => ScaleFilter::Bilinear,
        }
    }

    fn alg(self) -> ResizeAlg {
        match self {
            ScaleFilter::Nearest => ResizeAlg::Nearest,
            ScaleFilter::Bilinear => ResizeAlg::Convolution(FilterType::Bilinear),
            ScaleFilter::Bicubic => ResizeAlg::Convolution(FilterType::CatmullRom),
            ScaleFilter::Lanczos3 => ResizeAlg::Convolution(FilterType::Lanczos3),
        }
    }
}

/// Output resolution of the presentation pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputResolution {
    /// Keep the decoded stream resolution (no upscaling).
    #[default]
    Native,
    /// 1920x1080.
    Hd1080,
    /// 2560x1440.
    Qhd1440,
    /// 3840x2160 ("4K").
    Uhd4k,
}

impl OutputResolution {
    /// Target pixel dimensions, or `None` for [`OutputResolution::Native`].
    pub const fn dimensions(self) -> Option<(u32, u32)> {
        match self {
            OutputResolution::Native => None,
            OutputResolution::Hd1080 => Some((1920, 1080)),
            OutputResolution::Qhd1440 => Some((2560, 1440)),
            OutputResolution::Uhd4k => Some((3840, 2160)),
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            OutputResolution::Native => "Native",
            OutputResolution::Hd1080 => "1080p",
            OutputResolution::Qhd1440 => "1440p",
            OutputResolution::Uhd4k => "4K",
        }
    }
}

/// Presentation settings: target resolution, resampling filter and frame
/// generation mode for 120 Hz presentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OutputMode {
    pub resolution: OutputResolution,
    pub filter: ScaleFilter,
    pub framegen: FrameGenMode,
}

impl OutputMode {
    pub const fn native() -> Self {
        Self {
            resolution: OutputResolution::Native,
            filter: ScaleFilter::Lanczos3,
            framegen: FrameGenMode::Off,
        }
    }

    /// 4K 120 Hz preset with motion-compensated frame generation.
    pub const fn uhd4k() -> Self {
        Self {
            resolution: OutputResolution::Uhd4k,
            filter: ScaleFilter::Lanczos3,
            framegen: FrameGenMode::Motion,
        }
    }
}

/// Reusable upscaler (keeps the resizer and its allocated buffers alive).
pub struct Upscaler {
    resizer: Resizer,
    mode: OutputMode,
}

impl Default for Upscaler {
    fn default() -> Self {
        Self::new(OutputMode::native())
    }
}

impl Upscaler {
    pub fn new(mode: OutputMode) -> Self {
        Self {
            resizer: Resizer::new(),
            mode,
        }
    }

    pub fn mode(&self) -> OutputMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: OutputMode) {
        self.mode = mode;
    }

    /// The output dimensions for a source frame under the current mode.
    pub fn output_dimensions(&self, src_width: u32, src_height: u32) -> (u32, u32) {
        match self.mode.resolution.dimensions() {
            Some((w, h)) if (w, h) != (src_width, src_height) => (w, h),
            _ => (src_width, src_height),
        }
    }

    /// Upscale `frame` to the configured output resolution.
    ///
    /// Returns `None` when no resampling is needed (native mode, or the
    /// source already matches the target), so the caller can move the
    /// original frame instead of copying it.
    pub fn upscale(&mut self, frame: &VideoFrame) -> Option<Result<VideoFrame, kairo_core::Error>> {
        let (dw, dh) = self.output_dimensions(frame.width, frame.height);
        if (dw, dh) == (frame.width, frame.height) {
            return None;
        }
        Some(self.resize(frame, dw, dh))
    }

    /// Resample `frame` to explicit dimensions.
    pub fn resize(
        &mut self,
        frame: &VideoFrame,
        dw: u32,
        dh: u32,
    ) -> Result<VideoFrame, kairo_core::Error> {
        let expected = (frame.width as usize) * (frame.height as usize) * 4;
        if frame.rgba.len() != expected || dw == 0 || dh == 0 {
            return Err(kairo_core::Error::InvalidData);
        }
        let src = ImageRef::new(frame.width, frame.height, &frame.rgba, PixelType::U8x4)
            .map_err(|_| kairo_core::Error::InvalidData)?;
        let mut dst = Image::new(dw, dh, PixelType::U8x4);
        // Video frames are opaque; skip alpha premultiplication work.
        let mut options = ResizeOptions::new().resize_alg(self.mode.filter.alg());
        options.mul_div_alpha = false;
        self.resizer
            .resize(&src, &mut dst, &options)
            .map_err(|_| kairo_core::Error::InvalidData)?;
        Ok(VideoFrame {
            width: dw,
            height: dh,
            rgba: dst.into_vec(),
        })
    }
}

/// One-shot convenience wrapper.
pub fn upscale(
    frame: &VideoFrame,
    resolution: OutputResolution,
    filter: ScaleFilter,
) -> Option<Result<VideoFrame, kairo_core::Error>> {
    let mut u = Upscaler::new(OutputMode {
        resolution,
        filter,
        framegen: FrameGenMode::Off,
    });
    u.upscale(frame)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_frame(w: u32, h: u32, rgba: [u8; 4]) -> VideoFrame {
        let mut data = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..w * h {
            data.extend_from_slice(&rgba);
        }
        VideoFrame {
            width: w,
            height: h,
            rgba: data,
        }
    }

    #[test]
    fn native_mode_needs_no_resampling() {
        let mut u = Upscaler::default();
        let frame = solid_frame(64, 32, [10, 20, 30, 255]);
        assert!(u.upscale(&frame).is_none());
        assert_eq!(u.output_dimensions(64, 32), (64, 32));
        u.set_mode(OutputMode::uhd4k());
        assert_eq!(u.output_dimensions(64, 32), (3840, 2160));
    }

    #[test]
    fn upscale_to_4k_preserves_solid_colour() {
        let frame = solid_frame(32, 18, [200, 100, 50, 255]);
        for filter in [
            ScaleFilter::Nearest,
            ScaleFilter::Bilinear,
            ScaleFilter::Bicubic,
            ScaleFilter::Lanczos3,
        ] {
            let out = upscale(&frame, OutputResolution::Uhd4k, filter)
                .unwrap()
                .unwrap();
            assert_eq!((out.width, out.height), (3840, 2160));
            assert_eq!(out.rgba.len(), 3840 * 2160 * 4);
            for px in out.rgba.chunks_exact(4) {
                assert_eq!(px, [200, 100, 50, 255], "filter {filter:?}");
            }
        }
    }

    #[test]
    fn upscale_1080p_to_4k_gradient() {
        // Vertical black→white gradient: check monotonicity and endpoints.
        let (sw, sh) = (1920u32, 1080u32);
        let mut rgba = Vec::with_capacity((sw * sh * 4) as usize);
        for y in 0..sh {
            let v = (y * 255 / (sh - 1)) as u8;
            for _ in 0..sw {
                rgba.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let frame = VideoFrame {
            width: sw,
            height: sh,
            rgba,
        };
        let out = upscale(&frame, OutputResolution::Uhd4k, ScaleFilter::Bilinear)
            .unwrap()
            .unwrap();
        assert_eq!((out.width, out.height), (3840, 2160));
        let px = |y: usize| out.rgba[(y * 3840 + 1920) * 4];
        assert!(px(0) <= 1);
        assert!(px(2159) >= 253);
        let mut prev = 0u8;
        for y in (0..2160).step_by(8) {
            let v = px(y);
            assert!(
                v >= prev,
                "gradient must be monotonic at row {y}: {v} < {prev}"
            );
            prev = v;
        }
        // Also exercise the other filters and 1440p.
        let out = upscale(&frame, OutputResolution::Qhd1440, ScaleFilter::Lanczos3)
            .unwrap()
            .unwrap();
        assert_eq!((out.width, out.height), (2560, 1440));
    }
}
