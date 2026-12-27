//! FFmpeg-backed video decoder: H.264 and H.265/HEVC, with optional hardware
//! acceleration through VAAPI / CUDA / VDPAU / D3D11VA / VideoToolbox.
//!
//! Only compiled when the `ffmpeg` feature is enabled (it links against the
//! system FFmpeg libraries via `ffmpeg-next`). The decoder is configured for
//! low latency: frames are returned as soon as FFmpeg produces them and
//! converted directly to packed RGBA with `swscale`.

use std::os::raw::c_void;

use ffmpeg::codec::{self, Id, decoder::Video as VideoDecoderCtx};
use ffmpeg::format::Pixel;
use ffmpeg::software::scaling::{Context as SwsContext, Flags};
use ffmpeg::util::frame::Video as FfmpegFrame;
use ffmpeg_next as ffmpeg;
use kairo_core::{Codec, Error, Result};

use crate::{VideoDecoder, VideoFrame};

/// `swscale::Context` wraps a raw pointer and is not `Send` in ffmpeg-next;
/// the decoder owns it exclusively on the decode thread, so sending it is safe.
struct SendScaler(SwsContext);
unsafe impl Send for SendScaler {}

/// FFmpeg decoder for H.264 and H.265/HEVC streams.
pub struct FfmpegDecoder {
    codec: Codec,
    decoder: VideoDecoderCtx,
    scaler: Option<(Pixel, u32, u32, SendScaler)>,
    hw_name: &'static str,
}

impl FfmpegDecoder {
    /// Create an FFmpeg decoder for `codec`, trying hardware acceleration
    /// first unless `KAIRO_FFMPEG_HW=0` is set.
    pub fn new(codec: Codec) -> Result<Self> {
        ffmpeg::init().map_err(|_| Error::Unknown)?;
        let id = match codec {
            Codec::H264 => Id::H264,
            Codec::H265 | Codec::H265Hdr => Id::HEVC,
        };
        let codec_desc = codec::decoder::find(id)
            .ok_or_else(|| Error::NotSupported(format!("FFmpeg decoder for {codec:?}")))?;
        let mut ctx = codec::context::Context::new_with_codec(codec_desc);
        let hw_name = unsafe { configure_hwaccel(&mut ctx)? };
        let decoder = ctx
            .decoder()
            .open_as(codec_desc)
            .map_err(|e| {
                log::warn!(target: "kairo::video", "FFmpeg open_as failed: {e}");
                Error::Unknown
            })?
            .video()
            .map_err(|_| Error::Unknown)?;
        log::info!(target: "kairo::video", "FFmpeg decoder ready for {codec:?} ({hw_name})");
        Ok(Self {
            codec,
            decoder,
            scaler: None,
            hw_name,
        })
    }

    /// Human-readable description of the active acceleration mode.
    pub fn hw_name(&self) -> &'static str {
        self.hw_name
    }

    fn convert_frame(&mut self, frame: &FfmpegFrame) -> Result<VideoFrame> {
        // Hardware surfaces must be downloaded to system memory before swscale.
        let cpu_frame;
        let frame = if is_hw_format(frame.format()) {
            let mut sw = FfmpegFrame::empty();
            let r = unsafe {
                ffmpeg::ffi::av_hwframe_transfer_data(sw.as_mut_ptr(), frame.as_ptr(), 0)
            };
            if r < 0 {
                log::warn!(target: "kairo::video", "av_hwframe_transfer_data failed: {r}");
                return Err(Error::Unknown);
            }
            cpu_frame = sw;
            &cpu_frame
        } else {
            frame
        };
        let (w, h) = (frame.width(), frame.height());
        let fmt = frame.format();
        if w == 0 || h == 0 {
            return Err(Error::InvalidData);
        }
        let needs_new = match &self.scaler {
            Some((f, sw, sh, _)) => *f != fmt || *sw != w || *sh != h,
            None => true,
        };
        if needs_new {
            let scaler = SwsContext::get(fmt, w, h, Pixel::RGBA, w, h, Flags::BILINEAR)
                .map_err(|_| Error::Unknown)?;
            self.scaler = Some((fmt, w, h, SendScaler(scaler)));
        }
        let (_, _, _, scaler) = self.scaler.as_mut().unwrap();
        let mut rgba = FfmpegFrame::empty();
        scaler.0.run(frame, &mut rgba).map_err(|e| {
            log::warn!(target: "kairo::video", "swscale failed: {e}");
            Error::Unknown
        })?;
        let stride = rgba.stride(0);
        let row_bytes = w as usize * 4;
        let src = rgba.data(0);
        let mut out = Vec::with_capacity(row_bytes * h as usize);
        for y in 0..h as usize {
            let start = y * stride;
            if start + row_bytes > src.len() {
                return Err(Error::InvalidData);
            }
            out.extend_from_slice(&src[start..start + row_bytes]);
        }
        Ok(VideoFrame {
            width: w,
            height: h,
            rgba: out,
        })
    }
}

impl VideoDecoder for FfmpegDecoder {
    fn decode(&mut self, access_unit: &[u8]) -> Result<Option<VideoFrame>> {
        if access_unit.is_empty() {
            return Ok(None);
        }
        let packet = ffmpeg::Packet::copy(access_unit);
        // EAGAIN means the decoder still has buffered frames; drain them
        // before reporting an error.
        let _ = self.decoder.send_packet(&packet);
        let mut last = None;
        let mut frame = FfmpegFrame::empty();
        loop {
            match self.decoder.receive_frame(&mut frame) {
                Ok(()) => {
                    last = Some(self.convert_frame(&frame)?);
                }
                Err(ffmpeg::Error::Eof) => break,
                Err(_) => break,
            }
        }
        Ok(last)
    }

    fn flush(&mut self) -> Result<Vec<VideoFrame>> {
        let _ = self.decoder.send_eof();
        let mut frames = Vec::new();
        let mut frame = FfmpegFrame::empty();
        while self.decoder.receive_frame(&mut frame).is_ok() {
            if let Ok(f) = self.convert_frame(&frame) {
                frames.push(f);
            }
        }
        Ok(frames)
    }

    fn reset(&mut self) {
        self.scaler = None;
        if let Ok(new) = Self::new(self.codec) {
            self.decoder = new.decoder;
            self.hw_name = new.hw_name;
        }
    }
}

fn is_hw_format(pix: Pixel) -> bool {
    matches!(
        pix,
        Pixel::VAAPI
            | Pixel::CUDA
            | Pixel::VDPAU
            | Pixel::D3D11
            | Pixel::VIDEOTOOLBOX
            | Pixel::DXVA2_VLD
    )
}

fn hw_pixel_format(ty: ffmpeg::ffi::AVHWDeviceType) -> ffmpeg::ffi::AVPixelFormat {
    use ffmpeg::ffi::AVHWDeviceType as T;
    use ffmpeg::ffi::AVPixelFormat as P;
    match ty {
        T::AV_HWDEVICE_TYPE_VAAPI => P::AV_PIX_FMT_VAAPI,
        T::AV_HWDEVICE_TYPE_CUDA => P::AV_PIX_FMT_CUDA,
        T::AV_HWDEVICE_TYPE_VDPAU => P::AV_PIX_FMT_VDPAU,
        T::AV_HWDEVICE_TYPE_D3D11VA => P::AV_PIX_FMT_D3D11,
        T::AV_HWDEVICE_TYPE_DXVA2 => P::AV_PIX_FMT_DXVA2_VLD,
        T::AV_HWDEVICE_TYPE_VIDEOTOOLBOX => P::AV_PIX_FMT_VIDEOTOOLBOX,
        _ => P::AV_PIX_FMT_NONE,
    }
}

unsafe extern "C" fn get_format_cb(
    ctx: *mut ffmpeg::ffi::AVCodecContext,
    fmt: *const ffmpeg::ffi::AVPixelFormat,
) -> ffmpeg::ffi::AVPixelFormat {
    use ffmpeg::ffi::AVPixelFormat as P;
    unsafe {
        let want = (*ctx).opaque as usize as u32;
        let mut p = fmt;
        let mut first = P::AV_PIX_FMT_NONE;
        while *p != P::AV_PIX_FMT_NONE {
            if first == P::AV_PIX_FMT_NONE {
                first = *p;
            }
            if want != 0 && *p as u32 == want {
                return *p;
            }
            p = p.add(1);
        }
        first
    }
}

/// Configure hardware acceleration on `ctx`. Returns a label for logs.
unsafe fn configure_hwaccel(ctx: &mut codec::context::Context) -> Result<&'static str> {
    use ffmpeg::ffi::AVHWDeviceType as T;
    use ffmpeg::ffi::*;
    if std::env::var("KAIRO_FFMPEG_HW")
        .map(|v| v == "0")
        .unwrap_or(false)
    {
        return Ok("software (disabled)");
    }
    #[cfg(target_os = "linux")]
    let candidates: &[T] = &[
        T::AV_HWDEVICE_TYPE_VAAPI,
        T::AV_HWDEVICE_TYPE_CUDA,
        T::AV_HWDEVICE_TYPE_VDPAU,
    ];
    #[cfg(target_os = "windows")]
    let candidates: &[T] = &[
        T::AV_HWDEVICE_TYPE_D3D11VA,
        T::AV_HWDEVICE_TYPE_DXVA2,
        T::AV_HWDEVICE_TYPE_CUDA,
    ];
    #[cfg(target_os = "macos")]
    let candidates: &[T] = &[T::AV_HWDEVICE_TYPE_VIDEOTOOLBOX];
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    let candidates: &[T] = &[];

    for &ty in candidates {
        let mut device: *mut AVBufferRef = std::ptr::null_mut();
        let r = unsafe {
            av_hwdevice_ctx_create(&mut device, ty, std::ptr::null(), std::ptr::null_mut(), 0)
        };
        if r < 0 || device.is_null() {
            continue;
        }
        let ptr = unsafe { ctx.as_mut_ptr() };
        unsafe {
            (*ptr).hw_device_ctx = device;
            let pix = hw_pixel_format(ty);
            (*ptr).opaque = pix as usize as *mut c_void;
            (*ptr).get_format = Some(get_format_cb);
        }
        let name = match ty {
            T::AV_HWDEVICE_TYPE_VAAPI => "VAAPI",
            T::AV_HWDEVICE_TYPE_CUDA => "CUDA/NVDEC",
            T::AV_HWDEVICE_TYPE_VDPAU => "VDPAU",
            T::AV_HWDEVICE_TYPE_D3D11VA => "D3D11VA",
            T::AV_HWDEVICE_TYPE_DXVA2 => "DXVA2",
            T::AV_HWDEVICE_TYPE_VIDEOTOOLBOX => "VideoToolbox",
            _ => "hardware",
        };
        return Ok(name);
    }
    Ok("software")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_h264_frame(w: usize, h: usize) -> Vec<u8> {
        use openh264::encoder::Encoder;
        use openh264::formats::YUVBuffer;
        let mut enc = Encoder::new().expect("openh264 encoder");
        let mut yuv = vec![128u8; w * h + (w * h / 2)];
        for y in 0..h {
            for x in 0..w {
                yuv[y * w + x] = if (x / 8 + y / 8) % 2 == 0 { 200 } else { 60 };
            }
        }
        let buf = YUVBuffer::from_vec(yuv, w, h);
        let bs = enc.encode(&buf).expect("encode");
        let mut out = Vec::new();
        bs.write_vec(&mut out);
        out
    }

    #[test]
    fn constructs_h264_and_hevc_decoders() {
        let h264 = FfmpegDecoder::new(Codec::H264).expect("h264 decoder");
        let hevc = FfmpegDecoder::new(Codec::H265).expect("hevc decoder");
        assert!(!h264.hw_name().is_empty());
        assert!(!hevc.hw_name().is_empty());
    }

    #[test]
    fn decodes_h264_access_unit() {
        let data = make_h264_frame(64, 48);
        let mut dec = FfmpegDecoder::new(Codec::H264).expect("decoder");
        let frame = dec.decode(&data).expect("decode").expect("frame");
        assert_eq!(frame.width, 64);
        assert_eq!(frame.height, 48);
        assert_eq!(frame.rgba.len(), 64 * 48 * 4);
        // The checkerboard must produce both bright and dark pixels.
        let peak = frame.rgba.chunks_exact(4).map(|p| p[0]).max().unwrap_or(0);
        let low = frame
            .rgba
            .chunks_exact(4)
            .map(|p| p[0])
            .min()
            .unwrap_or(255);
        assert!(
            peak > low + 40,
            "decoded frame should have contrast ({low}..{peak})"
        );
    }

    /// Encode a small frame as HEVC with libx265 (if FFmpeg was built with
    /// it) and decode it through [`FfmpegDecoder`].
    #[test]
    fn decodes_h265_access_unit() {
        use ffmpeg::Rational;
        use ffmpeg::format::Pixel as P;
        let Some(codec) = ffmpeg::encoder::find_by_name("libx265") else {
            eprintln!("skipping H.265 decode test: FFmpeg has no libx265 encoder");
            return;
        };
        let mut ctx = ffmpeg::codec::context::Context::new_with_codec(codec);
        ctx.set_time_base(Rational::new(1, 30));
        let mut enc_ctx = ctx.encoder().video().expect("video encoder context");
        let (w, h) = (64u32, 48u32);
        enc_ctx.set_width(w);
        enc_ctx.set_height(h);
        enc_ctx.set_format(P::YUV420P);
        enc_ctx.set_gop(1);
        enc_ctx.set_max_b_frames(0);
        let mut enc = enc_ctx.open_as(codec).expect("open libx265");
        let mut frame = FfmpegFrame::new(P::YUV420P, w, h);
        for y in 0..h as usize {
            for x in 0..w as usize {
                frame.data_mut(0)[y * w as usize + x] =
                    if (x / 8 + y / 8) % 2 == 0 { 210 } else { 50 };
            }
        }
        for p in 1..3 {
            for b in frame.data_mut(p).iter_mut() {
                *b = 128;
            }
        }
        enc.send_frame(&frame).expect("send frame");
        let mut packet = ffmpeg::Packet::empty();
        enc.receive_packet(&mut packet)
            .expect("receive HEVC packet");
        // libx265 output is Annex-B (starts with 00 00 00 01).
        let annexb = packet.data().unwrap_or(&[]).to_vec();
        if annexb.starts_with(&[0, 0, 0, 1]) || annexb.starts_with(&[0, 0, 1]) {
            let mut dec = FfmpegDecoder::new(Codec::H265).expect("hevc decoder");
            let out = dec
                .decode(&annexb)
                .expect("decode HEVC")
                .expect("HEVC frame");
            assert_eq!(out.width, w);
            assert_eq!(out.height, h);
            let peak = out.rgba.chunks_exact(4).map(|p| p[0]).max().unwrap_or(0);
            let low = out.rgba.chunks_exact(4).map(|p| p[0]).min().unwrap_or(255);
            assert!(
                peak > low + 40,
                "decoded HEVC frame should have contrast ({low}..{peak})"
            );
        }
    }
}
