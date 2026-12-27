//! macOS Metal GPU pipeline for 4K/120 Hz presentation.
//!
//! Decoded frames are uploaded once as RGBA textures. Compute shaders do
//! motion estimation, midpoint frame generation, separable upscaling
//! (Nearest/Bilinear/Bicubic/Lanczos3) and BT.601 full-range NV12 conversion
//! directly into IOSurface-backed `CVPixelBuffer`s. The GPUI desktop app
//! presents those buffers with `gpui::surface(...)` on the same Metal device
//! with no CPU readback or RGBA copy.

use std::ffi::c_void;
use std::ptr::NonNull;

use kairo_core::Error;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFType};
use objc2_core_video::{
    CVMetalTexture, CVMetalTextureCache, CVMetalTextureGetTexture, CVPixelBuffer,
    CVPixelBufferPool, kCVPixelBufferHeightKey, kCVPixelBufferIOSurfacePropertiesKey,
    kCVPixelBufferMetalCompatibilityKey, kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferWidthKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, kCVReturnSuccess,
};
use objc2_foundation::NSString;
use objc2_metal::{
    MTLBarrierScope, MTLBuffer, MTLCommandBuffer, MTLCommandBufferStatus, MTLCommandEncoder,
    MTLCommandQueue, MTLComputeCommandEncoder, MTLComputePipelineState,
    MTLCreateSystemDefaultDevice, MTLDevice, MTLLibrary, MTLPixelFormat, MTLResourceOptions,
    MTLSize, MTLStorageMode, MTLTexture, MTLTextureDescriptor, MTLTextureUsage,
};

use crate::{FrameGenMode, OutputMode, OutputResolution, ScaleFilter, VideoFrame};

const SHADER_SOURCE: &str = include_str!("metal_shaders.metal");

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MotionParams {
    src_w: u32,
    src_h: u32,
    down_w: u32,
    down_h: u32,
    step: u32,
    blocks_x: u32,
    blocks_y: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MidParams {
    src_w: u32,
    src_h: u32,
    step: u32,
    blocks_x: u32,
    blocks_y: u32,
    mode: u32,
    pad0: u32,
    pad1: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ScaleParams {
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    filter: u32,
    pad0: u32,
    pad1: u32,
    pad2: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ConvertParams {
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
}

type MetalTexture = Retained<ProtocolObject<dyn MTLTexture>>;
type MetalBuffer = Retained<ProtocolObject<dyn MTLBuffer>>;
type MetalPipeline = Retained<ProtocolObject<dyn MTLComputePipelineState>>;
type SizedTexture = (u32, u32, MetalTexture);
type LumaTextures = (u32, u32, MetalTexture, MetalTexture);
type SizedBuffer = (u32, u32, MetalBuffer);
type PlaneTexture = (CFRetained<CVMetalTexture>, MetalTexture);

struct Pipelines {
    luma: MetalPipeline,
    motion: MetalPipeline,
    midpoint: MetalPipeline,
    scale_h: MetalPipeline,
    scale_v: MetalPipeline,
    convert: MetalPipeline,
}

struct OutputPool {
    width: u32,
    height: u32,
    pool: CFRetained<CVPixelBufferPool>,
}

struct OutputPlanes {
    _y_wrapper: CFRetained<CVMetalTexture>,
    y: MetalTexture,
    _c_wrapper: CFRetained<CVMetalTexture>,
    c: MetalTexture,
}

/// A GPU-produced NV12 frame ready for zero-copy presentation in GPUI.
///
/// The wrapped `CVPixelBuffer` is IOSurface-backed and can be handed to
/// `gpui::surface(...)` directly on macOS.
pub struct MetalFrame {
    buffer: CFRetained<CVPixelBuffer>,
    pub width: u32,
    pub height: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub generated: bool,
}

// SAFETY: CVPixelBuffer refcounting is thread-safe, and the frame contents
// are immutable once published (the GPU write is waited on before return) and
// only read by the GPU/UI.
unsafe impl Send for MetalFrame {}
unsafe impl Sync for MetalFrame {}

impl std::fmt::Debug for MetalFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MetalFrame")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("source_width", &self.source_width)
            .field("source_height", &self.source_height)
            .field("generated", &self.generated)
            .finish()
    }
}

impl MetalFrame {
    /// Clone the underlying `CVPixelBuffer` reference for presentation.
    pub fn clone_buffer(&self) -> CFRetained<CVPixelBuffer> {
        self.buffer.clone()
    }

    /// Borrow the underlying `CVPixelBuffer`.
    pub fn buffer(&self) -> &CVPixelBuffer {
        &self.buffer
    }
}

/// Metal-backed video presentation pipeline.
pub struct MetalVideoProcessor {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    texture_cache: CFRetained<CVMetalTextureCache>,
    pipelines: Pipelines,
    source_tex: [Option<MetalTexture>; 2],
    source_dims: (u32, u32),
    prev_index: usize,
    prev_valid: bool,
    mid_tex: Option<SizedTexture>,
    horiz_tex: Option<SizedTexture>,
    target_tex: Option<SizedTexture>,
    luma_tex: Option<LumaTextures>,
    motion_buf: Option<SizedBuffer>,
    dummy_motion: MetalBuffer,
    pool: Option<OutputPool>,
    frames_submitted: u64,
}

impl MetalVideoProcessor {
    /// Create the Metal device, command queue and compute pipelines.
    pub fn new() -> Result<Self, Error> {
        let device = MTLCreateSystemDefaultDevice()
            .ok_or(Error::NotSupported("no Metal device available".into()))?;
        let queue = device.newCommandQueue().ok_or(Error::Unknown)?;
        let source = NSString::from_str(SHADER_SOURCE);
        let library = device
            .newLibraryWithSource_options_error(&source, None)
            .map_err(|e| {
                log::warn!(target: "kairo::gpu", "Metal shader compile failed: {e:?}");
                Error::Unknown
            })?;
        let pipeline = |name: &str| -> Result<MetalPipeline, Error> {
            let name = NSString::from_str(name);
            let func = library.newFunctionWithName(&name).ok_or(Error::Unknown)?;
            device
                .newComputePipelineStateWithFunction_error(&func)
                .map_err(|e| {
                    log::warn!(target: "kairo::gpu", "Metal pipeline creation failed: {e:?}");
                    Error::Unknown
                })
        };
        let pipelines = Pipelines {
            luma: pipeline("luma_downsample")?,
            motion: pipeline("motion_estimate")?,
            midpoint: pipeline("midpoint")?,
            scale_h: pipeline("scale_horizontal")?,
            scale_v: pipeline("scale_vertical")?,
            convert: pipeline("convert_nv12")?,
        };

        let mut cache_ptr: *mut CVMetalTextureCache = std::ptr::null_mut();
        let status = unsafe {
            CVMetalTextureCache::create(None, None, &device, None, NonNull::from(&mut cache_ptr))
        };
        if status != kCVReturnSuccess {
            return Err(Error::Unknown);
        }
        let texture_cache =
            unsafe { CFRetained::from_raw(NonNull::new(cache_ptr).ok_or(Error::Unknown)?) };
        let dummy_motion = device
            .newBufferWithLength_options(16, MTLResourceOptions::StorageModePrivate)
            .ok_or(Error::Unknown)?;

        Ok(Self {
            device,
            queue,
            texture_cache,
            pipelines,
            source_tex: [None, None],
            source_dims: (0, 0),
            prev_index: 0,
            prev_valid: false,
            mid_tex: None,
            horiz_tex: None,
            target_tex: None,
            luma_tex: None,
            motion_buf: None,
            dummy_motion,
            pool: None,
            frames_submitted: 0,
        })
    }

    /// Human-readable name of the active Metal GPU (e.g. "Apple M3 Pro").
    pub fn device_name(&self) -> String {
        self.device.name().to_string()
    }

    /// Forget the previous source frame (for example after a stream reset).
    pub fn reset(&mut self) {
        self.prev_valid = false;
    }

    fn make_texture(
        &self,
        format: MTLPixelFormat,
        width: u32,
        height: u32,
        storage: MTLStorageMode,
        usage: MTLTextureUsage,
    ) -> Result<MetalTexture, Error> {
        let desc = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                format,
                width as usize,
                height as usize,
                false,
            )
        };
        desc.setStorageMode(storage);
        desc.setUsage(usage);
        self.device
            .newTextureWithDescriptor(&desc)
            .ok_or(Error::Unknown)
    }

    fn make_rgba_texture(
        &self,
        width: u32,
        height: u32,
        shared: bool,
    ) -> Result<MetalTexture, Error> {
        let storage = if shared {
            MTLStorageMode::Shared
        } else {
            MTLStorageMode::Private
        };
        let usage = if shared {
            MTLTextureUsage::ShaderRead
        } else {
            MTLTextureUsage::ShaderRead | MTLTextureUsage::ShaderWrite
        };
        self.make_texture(MTLPixelFormat::RGBA8Unorm, width, height, storage, usage)
    }

    fn make_luma_texture(&self, width: u32, height: u32) -> Result<MetalTexture, Error> {
        self.make_texture(
            MTLPixelFormat::R8Unorm,
            width,
            height,
            MTLStorageMode::Private,
            MTLTextureUsage::ShaderRead | MTLTextureUsage::ShaderWrite,
        )
    }

    fn ensure_pool(&mut self, width: u32, height: u32) -> Result<(), Error> {
        if let Some(pool) = &self.pool
            && pool.width == width
            && pool.height == height
        {
            return Ok(());
        }
        let width_num = CFNumber::new_i64(width as i64);
        let height_num = CFNumber::new_i64(height as i64);
        let format_num = CFNumber::new_i64(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange as i64);
        let metal = CFBoolean::new(true);
        let iosurface = CFDictionary::<CFType, CFType>::empty();

        let keys: [&CFType; 5] = unsafe {
            [
                kCVPixelBufferWidthKey.as_ref(),
                kCVPixelBufferHeightKey.as_ref(),
                kCVPixelBufferPixelFormatTypeKey.as_ref(),
                kCVPixelBufferMetalCompatibilityKey.as_ref(),
                kCVPixelBufferIOSurfacePropertiesKey.as_ref(),
            ]
        };
        let values: [&CFType; 5] = [
            width_num.as_ref(),
            height_num.as_ref(),
            format_num.as_ref(),
            metal.as_ref(),
            iosurface.as_ref(),
        ];
        let attributes = CFDictionary::<CFType, CFType>::from_slices(&keys, &values);
        let mut pool_ptr: *mut CVPixelBufferPool = std::ptr::null_mut();
        let status = unsafe {
            CVPixelBufferPool::create(
                None,
                None,
                Some(attributes.as_opaque()),
                NonNull::from(&mut pool_ptr),
            )
        };
        if status != kCVReturnSuccess {
            return Err(Error::Unknown);
        }
        let pool = unsafe { CFRetained::from_raw(NonNull::new(pool_ptr).ok_or(Error::Unknown)?) };
        self.pool = Some(OutputPool {
            width,
            height,
            pool,
        });
        Ok(())
    }

    fn create_output_buffer(&self) -> Result<CFRetained<CVPixelBuffer>, Error> {
        let pool = &self.pool.as_ref().ok_or(Error::Unknown)?.pool;
        let mut buffer_ptr: *mut CVPixelBuffer = std::ptr::null_mut();
        let status = unsafe {
            CVPixelBufferPool::create_pixel_buffer(None, pool, NonNull::from(&mut buffer_ptr))
        };
        if status != kCVReturnSuccess {
            return Err(Error::Unknown);
        }
        Ok(unsafe { CFRetained::from_raw(NonNull::new(buffer_ptr).ok_or(Error::Unknown)?) })
    }

    fn output_planes(
        &self,
        buffer: &CVPixelBuffer,
        width: u32,
        height: u32,
    ) -> Result<OutputPlanes, Error> {
        let plane_texture = |format, w, h, plane| -> Result<PlaneTexture, Error> {
            let mut texture_ptr: *mut CVMetalTexture = std::ptr::null_mut();
            let status = unsafe {
                CVMetalTextureCache::create_texture_from_image(
                    None,
                    &self.texture_cache,
                    buffer,
                    None,
                    format,
                    w as usize,
                    h as usize,
                    plane,
                    NonNull::from(&mut texture_ptr),
                )
            };
            if status != kCVReturnSuccess {
                return Err(Error::Unknown);
            }
            let wrapper =
                unsafe { CFRetained::from_raw(NonNull::new(texture_ptr).ok_or(Error::Unknown)?) };
            let metal = CVMetalTextureGetTexture(&wrapper).ok_or(Error::Unknown)?;
            Ok((wrapper, metal))
        };
        let (y_wrapper, y) = plane_texture(MTLPixelFormat::R8Unorm, width, height, 0)?;
        let (c_wrapper, c) = plane_texture(MTLPixelFormat::RG8Unorm, width / 2, height / 2, 1)?;
        Ok(OutputPlanes {
            _y_wrapper: y_wrapper,
            y,
            _c_wrapper: c_wrapper,
            c,
        })
    }

    fn ensure_mid_texture(&mut self, width: u32, height: u32) -> Result<(), Error> {
        if let Some((w, h, _)) = &self.mid_tex
            && *w == width
            && *h == height
        {
            return Ok(());
        }
        let tex = self.make_rgba_texture(width, height, false)?;
        self.mid_tex = Some((width, height, tex));
        Ok(())
    }

    fn ensure_scale_textures(&mut self, src_h: u32, dst_w: u32, dst_h: u32) -> Result<(), Error> {
        if !matches!(&self.horiz_tex, Some((w, h, _)) if *w == dst_w && *h == src_h) {
            let tex = self.make_rgba_texture(dst_w, src_h, false)?;
            self.horiz_tex = Some((dst_w, src_h, tex));
        }
        if !matches!(&self.target_tex, Some((w, h, _)) if *w == dst_w && *h == dst_h) {
            let tex = self.make_rgba_texture(dst_w, dst_h, false)?;
            self.target_tex = Some((dst_w, dst_h, tex));
        }
        Ok(())
    }

    fn ensure_luma(&mut self, src_w: u32, src_h: u32) -> Result<(u32, u32, u32, u32, u32), Error> {
        let step = src_w.div_ceil(480).max(1);
        let down_w = src_w.div_ceil(step);
        let down_h = src_h.div_ceil(step);
        let blocks_x = down_w.div_ceil(8);
        let blocks_y = down_h.div_ceil(8);
        if let Some((w, h, _, _)) = &self.luma_tex
            && *w == down_w
            && *h == down_h
            && matches!(&self.motion_buf, Some((bx, by, _)) if *bx == blocks_x && *by == blocks_y)
        {
            return Ok((step, down_w, down_h, blocks_x, blocks_y));
        }
        let prev = self.make_luma_texture(down_w, down_h)?;
        let next = self.make_luma_texture(down_w, down_h)?;
        self.luma_tex = Some((down_w, down_h, prev, next));
        let bytes = (blocks_x as usize) * (blocks_y as usize) * 16;
        let buffer = self
            .device
            .newBufferWithLength_options(bytes, MTLResourceOptions::StorageModePrivate)
            .ok_or(Error::Unknown)?;
        self.motion_buf = Some((blocks_x, blocks_y, buffer));
        Ok((step, down_w, down_h, blocks_x, blocks_y))
    }

    fn upload_source(&mut self, frame: &VideoFrame, index: usize) -> Result<(), Error> {
        let tex = self.source_tex[index].as_ref().ok_or(Error::Unknown)?;
        let region = objc2_metal::MTLRegion {
            origin: objc2_metal::MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width: frame.width as usize,
                height: frame.height as usize,
                depth: 1,
            },
        };
        let ptr = NonNull::new(frame.rgba.as_ptr() as *mut c_void).ok_or(Error::InvalidData)?;
        unsafe {
            tex.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                region,
                0,
                ptr,
                (frame.width as usize) * 4,
            );
        }
        Ok(())
    }

    /// Process one decoded RGBA frame.
    ///
    /// Returns `[midpoint, real]` when frame generation is enabled and a
    /// previous frame is available, otherwise just `[real]`. The returned
    /// frames are NV12 `CVPixelBuffer`s at the selected output resolution.
    pub fn process(
        &mut self,
        frame: &VideoFrame,
        mode: OutputMode,
    ) -> Result<Vec<MetalFrame>, Error> {
        let (src_w, src_h) = (frame.width, frame.height);
        if src_w == 0 || src_h == 0 || frame.rgba.len() != (src_w as usize) * (src_h as usize) * 4 {
            return Err(Error::InvalidData);
        }

        if self.source_dims != (src_w, src_h) || self.source_tex[0].is_none() {
            let tex0 = self.make_rgba_texture(src_w, src_h, true)?;
            let tex1 = self.make_rgba_texture(src_w, src_h, true)?;
            self.source_tex = [Some(tex0), Some(tex1)];
            self.source_dims = (src_w, src_h);
            self.prev_valid = false;
            self.mid_tex = None;
            self.luma_tex = None;
            self.motion_buf = None;
        }

        let cur_index = if self.prev_valid {
            1 - self.prev_index
        } else {
            0
        };
        let prev_index = self.prev_index;
        let has_prev = self.prev_valid;
        self.upload_source(frame, cur_index)?;

        let fg_enabled = mode.framegen.is_enabled();
        let generate_mid = fg_enabled && has_prev;

        let (req_w, req_h) = mode.resolution.dimensions().unwrap_or((src_w, src_h));
        let out_w = (req_w.max(2) + 1) & !1;
        let out_h = (req_h.max(2) + 1) & !1;
        let needs_scale = matches!(
            mode.resolution,
            OutputResolution::Hd1080 | OutputResolution::Qhd1440 | OutputResolution::Uhd4k
        ) && (out_w != src_w || out_h != src_h);

        self.ensure_pool(out_w, out_h)?;
        if generate_mid {
            self.ensure_mid_texture(src_w, src_h)?;
        }
        if needs_scale {
            self.ensure_scale_textures(src_h, out_w, out_h)?;
        }

        let motion_params = if generate_mid && mode.framegen == FrameGenMode::Motion {
            let (step, down_w, down_h, blocks_x, blocks_y) = self.ensure_luma(src_w, src_h)?;
            Some(MotionParams {
                src_w,
                src_h,
                down_w,
                down_h,
                step,
                blocks_x,
                blocks_y,
                pad: 0,
            })
        } else {
            None
        };

        let midpoint_buffer = if generate_mid {
            Some(self.create_output_buffer()?)
        } else {
            None
        };
        let real_buffer = self.create_output_buffer()?;

        let midpoint_planes = if let Some(buf) = &midpoint_buffer {
            Some(self.output_planes(buf, out_w, out_h)?)
        } else {
            None
        };
        let real_planes = self.output_planes(&real_buffer, out_w, out_h)?;

        let command_buffer = self.queue.commandBuffer().ok_or(Error::Unknown)?;
        let encoder = command_buffer
            .computeCommandEncoder()
            .ok_or(Error::Unknown)?;

        let scale_params = ScaleParams {
            src_w,
            src_h,
            dst_w: out_w,
            dst_h: out_h,
            filter: filter_id(mode.filter),
            ..Default::default()
        };
        let scale_h_params = ScaleParams {
            src_w,
            src_h,
            dst_w: out_w,
            dst_h: src_h,
            filter: filter_id(mode.filter),
            ..Default::default()
        };
        let convert_scaled = ConvertParams {
            src_w: out_w,
            src_h: out_h,
            dst_w: out_w,
            dst_h: out_h,
        };
        let convert_native = ConvertParams {
            src_w,
            src_h,
            dst_w: out_w,
            dst_h: out_h,
        };

        // Midpoint frame.
        if generate_mid {
            let mid_tex = self
                .mid_tex
                .as_ref()
                .map(|(_, _, tex)| tex)
                .ok_or(Error::Unknown)?;
            let prev_tex = self.source_tex[prev_index].as_ref().ok_or(Error::Unknown)?;
            let cur_tex = self.source_tex[cur_index].as_ref().ok_or(Error::Unknown)?;
            if let Some(mp) = motion_params {
                let (_, _, luma_prev, luma_next) = self.luma_tex.as_ref().ok_or(Error::Unknown)?;
                let (_, _, motion_buffer) = self.motion_buf.as_ref().ok_or(Error::Unknown)?;
                encode(
                    &encoder,
                    &self.pipelines.luma,
                    &[prev_tex, luma_prev],
                    &[],
                    &mp,
                    (mp.down_w, mp.down_h),
                );
                encode(
                    &encoder,
                    &self.pipelines.luma,
                    &[cur_tex, luma_next],
                    &[],
                    &mp,
                    (mp.down_w, mp.down_h),
                );
                barrier(&encoder);
                encode(
                    &encoder,
                    &self.pipelines.motion,
                    &[luma_prev, luma_next],
                    &[(motion_buffer, 0)],
                    &mp,
                    (mp.blocks_x, mp.blocks_y),
                );
                barrier(&encoder);
            }
            let mid_params = MidParams {
                src_w,
                src_h,
                step: motion_params.map(|m| m.step).unwrap_or(1),
                blocks_x: motion_params.map(|m| m.blocks_x).unwrap_or(0),
                blocks_y: motion_params.map(|m| m.blocks_y).unwrap_or(0),
                mode: if motion_params.is_some() { 1 } else { 0 },
                ..Default::default()
            };
            let buffers: &[(&ProtocolObject<dyn MTLBuffer>, usize)] = if motion_params.is_some() {
                let (_, _, motion_buffer) = self.motion_buf.as_ref().ok_or(Error::Unknown)?;
                &[(motion_buffer, 0)]
            } else {
                &[(&self.dummy_motion, 0)]
            };
            encode(
                &encoder,
                &self.pipelines.midpoint,
                &[prev_tex, cur_tex, mid_tex],
                buffers,
                &mid_params,
                (src_w, src_h),
            );
            barrier(&encoder);
            let planes = midpoint_planes.as_ref().ok_or(Error::Unknown)?;
            if needs_scale {
                let horiz = self
                    .horiz_tex
                    .as_ref()
                    .map(|(_, _, t)| t)
                    .ok_or(Error::Unknown)?;
                let target = self
                    .target_tex
                    .as_ref()
                    .map(|(_, _, t)| t)
                    .ok_or(Error::Unknown)?;
                encode(
                    &encoder,
                    &self.pipelines.scale_h,
                    &[mid_tex, horiz],
                    &[],
                    &scale_h_params,
                    (out_w, src_h),
                );
                barrier(&encoder);
                encode(
                    &encoder,
                    &self.pipelines.scale_v,
                    &[horiz, target],
                    &[],
                    &scale_params,
                    (out_w, out_h),
                );
                barrier(&encoder);
                encode(
                    &encoder,
                    &self.pipelines.convert,
                    &[target, &planes.y, &planes.c],
                    &[],
                    &convert_scaled,
                    (out_w / 2, out_h / 2),
                );
            } else {
                encode(
                    &encoder,
                    &self.pipelines.convert,
                    &[mid_tex, &planes.y, &planes.c],
                    &[],
                    &convert_native,
                    (out_w / 2, out_h / 2),
                );
            }
            barrier(&encoder);
        }

        // Real (decoded) frame.
        {
            let cur_tex = self.source_tex[cur_index].as_ref().ok_or(Error::Unknown)?;
            if needs_scale {
                let horiz = self
                    .horiz_tex
                    .as_ref()
                    .map(|(_, _, t)| t)
                    .ok_or(Error::Unknown)?;
                let target = self
                    .target_tex
                    .as_ref()
                    .map(|(_, _, t)| t)
                    .ok_or(Error::Unknown)?;
                encode(
                    &encoder,
                    &self.pipelines.scale_h,
                    &[cur_tex, horiz],
                    &[],
                    &scale_h_params,
                    (out_w, src_h),
                );
                barrier(&encoder);
                encode(
                    &encoder,
                    &self.pipelines.scale_v,
                    &[horiz, target],
                    &[],
                    &scale_params,
                    (out_w, out_h),
                );
                barrier(&encoder);
                encode(
                    &encoder,
                    &self.pipelines.convert,
                    &[target, &real_planes.y, &real_planes.c],
                    &[],
                    &convert_scaled,
                    (out_w / 2, out_h / 2),
                );
            } else {
                encode(
                    &encoder,
                    &self.pipelines.convert,
                    &[cur_tex, &real_planes.y, &real_planes.c],
                    &[],
                    &convert_native,
                    (out_w / 2, out_h / 2),
                );
            }
        }

        encoder.endEncoding();
        command_buffer.commit();
        command_buffer.waitUntilCompleted();
        if command_buffer.status() != MTLCommandBufferStatus::Completed {
            log::warn!(
                target: "kairo::gpu",
                "Metal command buffer failed with status {:?}",
                command_buffer.status()
            );
            return Err(Error::Unknown);
        }

        // Wrappers must stay alive until the GPU work completes; dropping
        // them here (after waitUntilCompleted) releases the CoreVideo refs.
        drop(midpoint_planes);
        drop(real_planes);

        self.prev_index = cur_index;
        self.prev_valid = true;
        self.frames_submitted += 1;
        if self.frames_submitted % 120 == 0 {
            self.texture_cache.flush(0);
        }

        let mut out = Vec::with_capacity(if generate_mid { 2 } else { 1 });
        if let Some(buf) = midpoint_buffer {
            out.push(MetalFrame {
                buffer: buf,
                width: out_w,
                height: out_h,
                source_width: src_w,
                source_height: src_h,
                generated: true,
            });
        }
        out.push(MetalFrame {
            buffer: real_buffer,
            width: out_w,
            height: out_h,
            source_width: src_w,
            source_height: src_h,
            generated: false,
        });
        Ok(out)
    }
}

fn filter_id(filter: ScaleFilter) -> u32 {
    match filter {
        ScaleFilter::Nearest => 0,
        ScaleFilter::Bilinear => 1,
        ScaleFilter::Bicubic => 2,
        ScaleFilter::Lanczos3 => 3,
    }
}

fn barrier(encoder: &Retained<ProtocolObject<dyn MTLComputeCommandEncoder>>) {
    encoder.memoryBarrierWithScope(MTLBarrierScope::Textures | MTLBarrierScope::Buffers);
}

fn encode<T: Copy>(
    encoder: &Retained<ProtocolObject<dyn MTLComputeCommandEncoder>>,
    pipeline: &ProtocolObject<dyn MTLComputePipelineState>,
    textures: &[&ProtocolObject<dyn MTLTexture>],
    buffers: &[(&ProtocolObject<dyn MTLBuffer>, usize)],
    params: &T,
    grid: (u32, u32),
) {
    if grid.0 == 0 || grid.1 == 0 {
        return;
    }
    unsafe {
        encoder.setComputePipelineState(pipeline);
        for (index, texture) in textures.iter().enumerate() {
            encoder.setTexture_atIndex(Some(texture), index);
        }
        let param_bytes =
            std::slice::from_raw_parts((params as *const T).cast::<u8>(), std::mem::size_of::<T>());
        let ptr = NonNull::from(params).cast::<c_void>();
        encoder.setBytes_length_atIndex(ptr, param_bytes.len(), 0);
        for (index, (buffer, offset)) in buffers.iter().enumerate() {
            encoder.setBuffer_offset_atIndex(Some(buffer), *offset, index + 1);
        }
        let threads_per_threadgroup = MTLSize {
            width: 16,
            height: 16,
            depth: 1,
        };
        encoder.dispatchThreads_threadsPerThreadgroup(
            MTLSize {
                width: grid.0 as usize,
                height: grid.1 as usize,
                depth: 1,
            },
            threads_per_threadgroup,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_video::{
        CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
        CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetPlaneCount,
        CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
        CVPixelBufferUnlockBaseAddress,
    };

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

    fn read_planes(frame: &MetalFrame) -> (Vec<u8>, Vec<u8>) {
        let buffer = frame.buffer();
        assert_eq!(CVPixelBufferGetPlaneCount(buffer), 2);
        unsafe {
            assert_eq!(
                CVPixelBufferLockBaseAddress(buffer, CVPixelBufferLockFlags::empty()),
                kCVReturnSuccess
            );
            let y_ptr = CVPixelBufferGetBaseAddressOfPlane(buffer, 0).cast::<u8>();
            let y_stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, 0);
            let y_h = CVPixelBufferGetHeight(buffer);
            let y = std::slice::from_raw_parts(y_ptr, y_stride * y_h).to_vec();

            let c_ptr = CVPixelBufferGetBaseAddressOfPlane(buffer, 1).cast::<u8>();
            let c_stride = CVPixelBufferGetBytesPerRowOfPlane(buffer, 1);
            let c_h = y_h / 2;
            let c = std::slice::from_raw_parts(c_ptr, c_stride * c_h).to_vec();

            assert_eq!(
                CVPixelBufferUnlockBaseAddress(buffer, CVPixelBufferLockFlags::empty()),
                kCVReturnSuccess
            );
            (y, c)
        }
    }

    #[test]
    fn metal_pipeline_converts_rgba_to_full_range_nv12() {
        let Ok(mut processor) = MetalVideoProcessor::new() else {
            eprintln!("skipping Metal test: no Metal device");
            return;
        };
        let frame = solid(64, 36, [255, 0, 0, 255]);
        let out = processor
            .process(&frame, OutputMode::native())
            .expect("process");
        assert_eq!(out.len(), 1);
        let presented = &out[0];
        assert_eq!((presented.width, presented.height), (64, 36));
        assert_eq!(
            CVPixelBufferGetPixelFormatType(presented.buffer()),
            kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
        );
        let (y, c) = read_planes(presented);
        assert_eq!(CVPixelBufferGetWidth(presented.buffer()), 64);
        // Full-range BT.601 red: Y=76, Cb=85, Cr=255.
        assert!((y[0] as i32 - 76).abs() <= 3, "Y={}", y[0]);
        assert!((c[0] as i32 - 85).abs() <= 4, "Cb={}", c[0]);
        assert!((c[1] as i32 - 255).abs() <= 4, "Cr={}", c[1]);
    }

    #[test]
    fn metal_pipeline_upscales_and_generates_midpoint() {
        let Ok(mut processor) = MetalVideoProcessor::new() else {
            eprintln!("skipping Metal test: no Metal device");
            return;
        };
        let mode = OutputMode {
            resolution: OutputResolution::Hd1080,
            filter: ScaleFilter::Bilinear,
            framegen: FrameGenMode::Blend,
        };
        let black = solid(32, 18, [0, 0, 0, 255]);
        let white = solid(32, 18, [255, 255, 255, 255]);
        let first = processor.process(&black, mode).expect("first");
        assert_eq!(first.len(), 1);
        assert_eq!((first[0].width, first[0].height), (1920, 1080));
        let second = processor.process(&white, mode).expect("second");
        assert_eq!(second.len(), 2);
        assert!(second[0].generated);
        assert!(!second[1].generated);
        assert_eq!((second[0].width, second[0].height), (1920, 1080));
        let (mid_y, _) = read_planes(&second[0]);
        let (real_y, _) = read_planes(&second[1]);
        // Midpoint of black/white is ~128 luma; real frame is ~255.
        assert!((mid_y[0] as i32 - 128).abs() <= 3, "mid Y={}", mid_y[0]);
        assert!(real_y[0] >= 250, "real Y={}", real_y[0]);
    }

    #[test]
    fn metal_pipeline_motion_mode_moves_square_to_midpoint() {
        let Ok(mut processor) = MetalVideoProcessor::new() else {
            eprintln!("skipping Metal test: no Metal device");
            return;
        };
        let (w, h) = (96u32, 64u32);
        let square = |sx: u32| {
            let mut f = solid(w, h, [0, 0, 0, 255]);
            for y in 24..40 {
                for x in sx..(sx + 16) {
                    let i = ((y * w + x) * 4) as usize;
                    f.rgba[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
                }
            }
            f
        };
        let mode = OutputMode {
            resolution: OutputResolution::Native,
            filter: ScaleFilter::Nearest,
            framegen: FrameGenMode::Motion,
        };
        let _ = processor.process(&square(24), mode).expect("first");
        let out = processor.process(&square(28), mode).expect("second");
        assert_eq!(out.len(), 2);
        let (y, _) = read_planes(&out[0]);
        let stride = CVPixelBufferGetBytesPerRowOfPlane(out[0].buffer(), 0);
        let luma = |x: u32, yy: u32| y[(yy as usize) * stride + x as usize];
        // Leading edge should be shifted halfway (2 px) into the new square.
        assert!(luma(26, 32) > 180, "leading edge luma={}", luma(26, 32));
        assert!(luma(34, 32) > 180, "trailing edge luma={}", luma(34, 32));
        assert!(luma(22, 32) < 40, "outside left luma={}", luma(22, 32));
        assert!(luma(46, 32) < 40, "outside right luma={}", luma(46, 32));
    }
}
