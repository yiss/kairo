//! Frame generation for 120 Hz presentation.
//!
//! The console sends at most 60 fps. To present at 120 Hz without simply
//! repeating every frame, [`FrameGenerator`] synthesises the midpoint frame
//! between two consecutive decoded frames:
//!
//! * [`FrameGenMode::Blend`] — fast linear temporal blend (no motion
//!   estimation). Useful on slow CPUs and for mostly static scenes.
//! * [`FrameGenMode::Motion`] — block-based motion-compensated interpolation.
//!   Motion vectors are estimated on a downscaled luma plane, then used to
//!   warp both source frames toward the midpoint and blend them. Blocks with
//!   unreliable matches fall back to a plain blend.
//!
//! The generator works at the decoded (source) resolution; the caller can
//! then upscale both the generated midpoint and the real frame to 1440p/4K.

use kairo_core::Error;

use crate::VideoFrame;

/// Frame generation mode used by the 120 Hz presentation path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FrameGenMode {
    /// Present decoded frames only (no interpolation).
    #[default]
    Off,
    /// Fast linear temporal blend between the two source frames.
    Blend,
    /// Motion-compensated interpolation with block matching.
    Motion,
}

impl FrameGenMode {
    pub const fn label(self) -> &'static str {
        match self {
            FrameGenMode::Off => "Off",
            FrameGenMode::Blend => "Blend",
            FrameGenMode::Motion => "Motion",
        }
    }

    pub const fn is_enabled(self) -> bool {
        !matches!(self, FrameGenMode::Off)
    }

    /// Cycle through the modes (used by the UI toggle).
    pub const fn next(self) -> Self {
        match self {
            FrameGenMode::Off => FrameGenMode::Blend,
            FrameGenMode::Blend => FrameGenMode::Motion,
            FrameGenMode::Motion => FrameGenMode::Off,
        }
    }

    /// Parse a CLI/UI string (`off`, `blend`, `motion`).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "0" => Some(FrameGenMode::Off),
            "blend" | "linear" | "1" => Some(FrameGenMode::Blend),
            "motion" | "flow" | "2" => Some(FrameGenMode::Motion),
            _ => None,
        }
    }
}

/// Width of the downscaled luma plane used for motion estimation.
const MOTION_LUMA_WIDTH: u32 = 480;
/// Block size on the downscaled luma plane.
const BLOCK: usize = 8;
/// Motion search radius in downscaled pixels.
const SEARCH_RADIUS: i32 = 4;
/// Average absolute luma difference above which a block falls back to blend.
const MAX_BLOCK_SAD: u32 = (BLOCK * BLOCK) as u32 * 24;

#[derive(Debug, Clone, Copy, Default)]
struct BlockMotion {
    /// Half of the full-resolution motion vector (midpoint warp offset).
    hx: i32,
    hy: i32,
    /// True when the block match was unreliable; use plain blend.
    blend_only: bool,
}

/// Stateful midpoint frame generator.
pub struct FrameGenerator {
    mode: FrameGenMode,
    // Scratch buffers reused across frames to avoid per-frame allocations.
    luma_prev: Vec<u8>,
    luma_next: Vec<u8>,
    vectors: Vec<BlockMotion>,
}

impl Default for FrameGenerator {
    fn default() -> Self {
        Self::new(FrameGenMode::Off)
    }
}

impl FrameGenerator {
    pub fn new(mode: FrameGenMode) -> Self {
        Self {
            mode,
            luma_prev: Vec::new(),
            luma_next: Vec::new(),
            vectors: Vec::new(),
        }
    }

    pub fn mode(&self) -> FrameGenMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: FrameGenMode) {
        self.mode = mode;
    }

    /// Generate the midpoint frame between `prev` and `next`.
    ///
    /// Returns `Ok(None)` when frame generation is disabled. Both input
    /// frames must have the same dimensions and a valid RGBA buffer.
    pub fn generate(
        &mut self,
        prev: &VideoFrame,
        next: &VideoFrame,
    ) -> Result<Option<VideoFrame>, Error> {
        if !self.mode.is_enabled() {
            return Ok(None);
        }
        if prev.width != next.width
            || prev.height != next.height
            || prev.width == 0
            || prev.height == 0
        {
            return Err(Error::InvalidData);
        }
        let expected = (prev.width as usize) * (prev.height as usize) * 4;
        if prev.rgba.len() != expected || next.rgba.len() != expected {
            return Err(Error::InvalidData);
        }
        let frame = match self.mode {
            FrameGenMode::Off => return Ok(None),
            FrameGenMode::Blend => blend_midpoint(prev, next),
            FrameGenMode::Motion => self.motion_midpoint(prev, next),
        };
        Ok(Some(frame))
    }

    fn motion_midpoint(&mut self, prev: &VideoFrame, next: &VideoFrame) -> VideoFrame {
        let (w, h) = (prev.width as usize, prev.height as usize);
        let step = prev.width.div_ceil(MOTION_LUMA_WIDTH).max(1) as usize;
        let dw = w.div_ceil(step);
        let dh = h.div_ceil(step);

        self.luma_prev.clear();
        self.luma_prev.reserve(dw * dh);
        self.luma_next.clear();
        self.luma_next.reserve(dw * dh);
        for y in 0..dh {
            let sy = (y * step).min(h - 1);
            for x in 0..dw {
                let sx = (x * step).min(w - 1);
                let idx = (sy * w + sx) * 4;
                let l = luma(prev.rgba[idx], prev.rgba[idx + 1], prev.rgba[idx + 2]);
                let n = luma(next.rgba[idx], next.rgba[idx + 1], next.rgba[idx + 2]);
                self.luma_prev.push(l);
                self.luma_next.push(n);
            }
        }

        let blocks_x = dw.div_ceil(BLOCK);
        let blocks_y = dh.div_ceil(BLOCK);
        self.vectors.clear();
        self.vectors
            .resize(blocks_x * blocks_y, BlockMotion::default());

        for by in 0..blocks_y {
            for bx in 0..blocks_x {
                let v = estimate_block(
                    &self.luma_prev,
                    &self.luma_next,
                    dw,
                    dh,
                    bx * BLOCK,
                    by * BLOCK,
                    step as i32,
                );
                self.vectors[by * blocks_x + bx] = v;
            }
        }

        let mut out = vec![0u8; w * h * 4];
        for by in 0..blocks_y {
            let y0 = (by * BLOCK * step).min(h);
            let y1 = ((by + 1) * BLOCK * step).min(h);
            for bx in 0..blocks_x {
                let x0 = (bx * BLOCK * step).min(w);
                let x1 = ((bx + 1) * BLOCK * step).min(w);
                let v = self.vectors[by * blocks_x + bx];
                if v.blend_only || (v.hx == 0 && v.hy == 0) {
                    for y in y0..y1 {
                        let row = y * w;
                        for x in x0..x1 {
                            let idx = (row + x) * 4;
                            out[idx] = ((prev.rgba[idx] as u16 + next.rgba[idx] as u16) >> 1) as u8;
                            out[idx + 1] = ((prev.rgba[idx + 1] as u16 + next.rgba[idx + 1] as u16)
                                >> 1) as u8;
                            out[idx + 2] = ((prev.rgba[idx + 2] as u16 + next.rgba[idx + 2] as u16)
                                >> 1) as u8;
                            out[idx + 3] = 255;
                        }
                    }
                } else {
                    for y in y0..y1 {
                        let py = (y as i32 - v.hy).clamp(0, h as i32 - 1) as usize;
                        let ny = (y as i32 + v.hy).clamp(0, h as i32 - 1) as usize;
                        let prow = py * w;
                        let nrow = ny * w;
                        for x in x0..x1 {
                            let px = (x as i32 - v.hx).clamp(0, w as i32 - 1) as usize;
                            let nx = (x as i32 + v.hx).clamp(0, w as i32 - 1) as usize;
                            let pidx = (prow + px) * 4;
                            let nidx = (nrow + nx) * 4;
                            let idx = (y * w + x) * 4;
                            out[idx] =
                                ((prev.rgba[pidx] as u16 + next.rgba[nidx] as u16) >> 1) as u8;
                            out[idx + 1] = ((prev.rgba[pidx + 1] as u16
                                + next.rgba[nidx + 1] as u16)
                                >> 1) as u8;
                            out[idx + 2] = ((prev.rgba[pidx + 2] as u16
                                + next.rgba[nidx + 2] as u16)
                                >> 1) as u8;
                            out[idx + 3] = 255;
                        }
                    }
                }
            }
        }
        VideoFrame {
            width: prev.width,
            height: prev.height,
            rgba: out,
        }
    }
}

#[inline]
fn luma(r: u8, g: u8, b: u8) -> u8 {
    ((r as u32 * 77 + g as u32 * 150 + b as u32 * 29) >> 8) as u8
}

fn estimate_block(
    prev: &[u8],
    next: &[u8],
    dw: usize,
    dh: usize,
    x0: usize,
    y0: usize,
    step: i32,
) -> BlockMotion {
    let bw = BLOCK.min(dw.saturating_sub(x0));
    let bh = BLOCK.min(dh.saturating_sub(y0));
    if bw == 0 || bh == 0 {
        return BlockMotion {
            blend_only: true,
            ..Default::default()
        };
    }

    let mut zero_sad = 0u32;
    for sy in 0..bh {
        let row = (y0 + sy) * dw + x0;
        for sx in 0..bw {
            zero_sad += (prev[row + sx] as i32 - next[row + sx] as i32).unsigned_abs();
        }
    }
    let mut best_sad = zero_sad;
    let mut best_dx = 0i32;
    let mut best_dy = 0i32;

    for dy in -SEARCH_RADIUS..=SEARCH_RADIUS {
        for dx in -SEARCH_RADIUS..=SEARCH_RADIUS {
            if dx == 0 && dy == 0 {
                continue;
            }
            let mut sad = 0u32;
            let mut valid = true;
            'samples: for sy in 0..bh {
                let py = (y0 + sy) as i32;
                let ny = py + dy;
                if ny < 0 || ny >= dh as i32 {
                    valid = false;
                    break;
                }
                let prow = py as usize * dw + x0;
                let nrow = ny as usize * dw;
                for sx in 0..bw {
                    let px = (x0 + sx) as i32;
                    let nx = px + dx;
                    if nx < 0 || nx >= dw as i32 {
                        valid = false;
                        break 'samples;
                    }
                    sad +=
                        (prev[prow + sx] as i32 - next[nrow + nx as usize] as i32).unsigned_abs();
                    if sad >= best_sad {
                        // Cannot improve on the current best; stop early.
                        valid = false;
                        break 'samples;
                    }
                }
            }
            if valid && sad < best_sad {
                best_sad = sad;
                best_dx = dx;
                best_dy = dy;
            }
        }
    }

    let area = (bw * bh) as u32;
    let blend_only = best_sad > MAX_BLOCK_SAD.min(area * 24);
    // Convert downscaled vector to half of the full-resolution displacement.
    let hx = (best_dx * step) / 2;
    let hy = (best_dy * step) / 2;
    BlockMotion { hx, hy, blend_only }
}

fn blend_midpoint(prev: &VideoFrame, next: &VideoFrame) -> VideoFrame {
    let mut out = vec![0u8; prev.rgba.len()];
    for ((dst, a), b) in out
        .chunks_exact_mut(4)
        .zip(prev.rgba.chunks_exact(4))
        .zip(next.rgba.chunks_exact(4))
    {
        dst[0] = ((a[0] as u16 + b[0] as u16) >> 1) as u8;
        dst[1] = ((a[1] as u16 + b[1] as u16) >> 1) as u8;
        dst[2] = ((a[2] as u16 + b[2] as u16) >> 1) as u8;
        dst[3] = 255;
    }
    VideoFrame {
        width: prev.width,
        height: prev.height,
        rgba: out,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: u32, h: u32, rgba: [u8; 4]) -> VideoFrame {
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

    fn square_frame(w: u32, h: u32, sx: u32, sy: u32, size: u32) -> VideoFrame {
        let mut f = solid(w, h, [0, 0, 0, 255]);
        for y in sy..(sy + size).min(h) {
            for x in sx..(sx + size).min(w) {
                let i = ((y * w + x) * 4) as usize;
                f.rgba[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        f
    }

    fn pixel(f: &VideoFrame, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * f.width + x) * 4) as usize;
        f.rgba[i..i + 4].try_into().unwrap()
    }

    #[test]
    fn off_returns_none() {
        let a = solid(8, 8, [0, 0, 0, 255]);
        let b = solid(8, 8, [255, 255, 255, 255]);
        let mut g = FrameGenerator::default();
        assert_eq!(g.generate(&a, &b), Ok(None));
    }

    #[test]
    fn blend_midpoint_averages_pixels() {
        let a = solid(4, 4, [0, 0, 0, 255]);
        let b = solid(4, 4, [200, 100, 50, 255]);
        let mut g = FrameGenerator::new(FrameGenMode::Blend);
        let out = g.generate(&a, &b).unwrap().unwrap();
        assert_eq!((out.width, out.height), (4, 4));
        assert_eq!(pixel(&out, 0, 0), [100, 50, 25, 255]);
    }

    #[test]
    fn motion_moves_square_to_midpoint() {
        // 16x16 square moves 4 px right between frames. The motion-compensated
        // midpoint should place it 2 px right of its previous position.
        let (w, h) = (96, 64);
        let prev = square_frame(w, h, 24, 24, 16);
        let next = square_frame(w, h, 28, 24, 16);
        let mut g = FrameGenerator::new(FrameGenMode::Motion);
        let out = g.generate(&prev, &next).unwrap().unwrap();
        assert_eq!(
            pixel(&out, 26, 32),
            [255, 255, 255, 255],
            "leading edge should be shifted by half the motion"
        );
        assert_eq!(pixel(&out, 34, 32), [255, 255, 255, 255]);
        assert_eq!(pixel(&out, 22, 32), [0, 0, 0, 255]);
        assert_eq!(pixel(&out, 46, 32), [0, 0, 0, 255]);
    }

    #[test]
    fn rejects_mismatched_frames() {
        let a = solid(8, 8, [0, 0, 0, 255]);
        let b = solid(16, 8, [0, 0, 0, 255]);
        let mut g = FrameGenerator::new(FrameGenMode::Blend);
        assert_eq!(g.generate(&a, &b), Err(Error::InvalidData));
        let mut bad = a.clone();
        bad.rgba.pop();
        assert_eq!(g.generate(&a, &bad), Err(Error::InvalidData));
    }

    #[test]
    fn mode_cycles_and_parses() {
        assert_eq!(FrameGenMode::Off.next(), FrameGenMode::Blend);
        assert_eq!(FrameGenMode::Blend.next(), FrameGenMode::Motion);
        assert_eq!(FrameGenMode::Motion.next(), FrameGenMode::Off);
        assert_eq!(FrameGenMode::parse("Motion"), Some(FrameGenMode::Motion));
        assert_eq!(FrameGenMode::parse("off"), Some(FrameGenMode::Off));
        assert_eq!(FrameGenMode::parse("nope"), None);
    }
}
