//! VideoToolbox H.264 hardware encoder (macOS)
//!
//! Uses Apple's VideoToolbox framework for GPU-accelerated H.264 encoding.
//! Accepts BGRA pixel data and outputs Annex B H.264 NAL units.

use anyhow::Result;
use bytes::Bytes;
use std::ffi::c_void;
use std::sync::Arc;

use crate::color_convert::{check_bgra_rows, VImageConverter};
use crate::{warn_limited, Avc444EncodedFrame, EncodedFrame, VideoEncoder, LIMITED_RANGE};

// --- FFI declarations ---

type CVPixelBufferRef = *mut c_void;
type VTCompressionSessionRef = *mut c_void;
type CMSampleBufferRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFStringRef = *const c_void;
type CFTypeRef = *const c_void;
type CFAllocatorRef = *const c_void;
type OSStatus = i32;
type VTEncodeInfoFlags = u32;

#[repr(C)]
#[derive(Copy, Clone)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

impl CMTime {
    fn make(value: i64, timescale: i32) -> Self {
        Self { value, timescale, flags: 1, epoch: 0 } // flags=1 = valid
    }
}

type VTCompressionOutputCallback = extern "C" fn(
    output_callback_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OSStatus,
    info_flags: VTEncodeInfoFlags,
    sample_buffer: CMSampleBufferRef,
);

#[link(name = "VideoToolbox", kind = "framework")]
#[link(name = "CoreMedia", kind = "framework")]
#[link(name = "CoreVideo", kind = "framework")]
#[link(name = "CoreFoundation", kind = "framework")]
#[allow(dead_code, clippy::duplicated_attributes)]
extern "C" {
    fn VTCompressionSessionCreate(
        allocator: CFAllocatorRef, width: i32, height: i32, codec_type: u32,
        encoder_specification: CFDictionaryRef,
        source_image_buffer_attributes: CFDictionaryRef,
        compressed_data_allocator: CFAllocatorRef,
        output_callback: Option<VTCompressionOutputCallback>,
        output_callback_ref_con: *mut c_void,
        compression_session_out: *mut VTCompressionSessionRef,
    ) -> OSStatus;
    fn VTSessionSetProperty(session: VTCompressionSessionRef, key: CFStringRef, value: CFTypeRef) -> OSStatus;
    fn VTCompressionSessionPrepareToEncodeFrames(session: VTCompressionSessionRef) -> OSStatus;
    fn VTCompressionSessionEncodeFrame(
        session: VTCompressionSessionRef, image_buffer: CVPixelBufferRef,
        pts: CMTime, duration: CMTime, frame_properties: CFDictionaryRef,
        source_frame_refcon: *mut c_void, info_flags_out: *mut VTEncodeInfoFlags,
    ) -> OSStatus;
    fn VTCompressionSessionCompleteFrames(
        session: VTCompressionSessionRef, complete_until_pts: CMTime,
    ) -> OSStatus;
    fn VTCompressionSessionInvalidate(session: VTCompressionSessionRef);

    fn CMSampleBufferGetDataBuffer(sbuf: CMSampleBufferRef) -> *mut c_void;
    fn CMBlockBufferGetDataPointer(
        buf: *mut c_void, offset: usize, length_at_offset_out: *mut usize,
        total_length_out: *mut usize, data_pointer_out: *mut *mut u8,
    ) -> OSStatus;
    fn CMBlockBufferGetDataLength(buf: *mut c_void) -> usize;
    fn CMBlockBufferCopyDataBytes(
        the_source_buffer: *mut c_void, offset_to_data: usize, data_length: usize, destination: *mut c_void,
    ) -> OSStatus;
    fn CMSampleBufferGetFormatDescription(sbuf: CMSampleBufferRef) -> *const c_void;
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        video_desc: *const c_void, index: usize,
        parameter_set_pointer_out: *mut *const u8, parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize, nal_unit_header_length_out: *mut i32,
    ) -> OSStatus;

    fn CVPixelBufferCreateWithBytes(
        allocator: CFAllocatorRef, width: usize, height: usize,
        pixel_format: u32, base_address: *mut c_void, bytes_per_row: usize,
        release_callback: *const c_void, release_ref_con: *mut c_void,
        pixel_buffer_attributes: CFDictionaryRef,
        pixel_buffer_out: *mut CVPixelBufferRef,
    ) -> OSStatus;
    fn CVPixelBufferCreateWithPlanarBytes(
        allocator: CFAllocatorRef, width: usize, height: usize,
        pixel_format_type: u32,
        data_ptr: *mut c_void,        // top-level data pointer (NULL for biplanar)
        data_size: usize,             // total data size
        number_of_planes: usize,
        plane_base_address: *const *mut c_void,
        plane_width: *const usize,
        plane_height: *const usize,
        plane_bytes_per_row: *const usize,
        release_callback: *const c_void,
        release_ref_con: *mut c_void,
        pixel_buffer_attributes: CFDictionaryRef,
        pixel_buffer_out: *mut CVPixelBufferRef,
    ) -> OSStatus;
    fn CVPixelBufferCreate(
        allocator: CFAllocatorRef, width: usize, height: usize,
        pixel_format_type: u32, pixel_buffer_attributes: CFDictionaryRef,
        pixel_buffer_out: *mut CVPixelBufferRef,
    ) -> OSStatus;
    fn CVPixelBufferLockBaseAddress(pixel_buffer: CVPixelBufferRef, lock_flags: u64) -> OSStatus;
    fn CVPixelBufferUnlockBaseAddress(pixel_buffer: CVPixelBufferRef, lock_flags: u64) -> OSStatus;
    fn CVPixelBufferGetBaseAddress(pixel_buffer: CVPixelBufferRef) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRow(pixel_buffer: CVPixelBufferRef) -> usize;
    fn CVPixelBufferRelease(pixel_buffer: CVPixelBufferRef);
    fn CVPixelBufferGetBaseAddressOfPlane(pixel_buffer: CVPixelBufferRef, plane_idx: usize) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRowOfPlane(pixel_buffer: CVPixelBufferRef, plane_idx: usize) -> usize;
    fn VTCompressionSessionGetPixelBufferPool(session: VTCompressionSessionRef) -> *mut c_void; // CVPixelBufferPoolRef
    fn CVPixelBufferPoolCreatePixelBuffer(
        allocator: CFAllocatorRef,
        pool: *mut c_void, // CVPixelBufferPoolRef
        pixel_buffer_out: *mut CVPixelBufferRef,
    ) -> OSStatus;

    static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
    static kCVPixelBufferWidthKey: CFStringRef;
    static kCVPixelBufferHeightKey: CFStringRef;

    static kCVPixelBufferIOSurfacePropertiesKey: CFStringRef;
    static kVTCompressionPropertyKey_RealTime: CFStringRef;
    static kVTCompressionPropertyKey_ProfileLevel: CFStringRef;
    static kVTCompressionPropertyKey_AllowFrameReordering: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: CFStringRef;
    static kVTCompressionPropertyKey_MaxAllowedFrameQP: CFStringRef;
    static kVTCompressionPropertyKey_ExpectedFrameRate: CFStringRef;
    static kVTCompressionPropertyKey_MaxFrameDelayCount: CFStringRef;
    static kVTCompressionPropertyKey_AverageBitRate: CFStringRef;
    static kVTCompressionPropertyKey_H264EntropyMode: CFStringRef;
    static kVTCompressionPropertyKey_AllowOpenGOP: CFStringRef;
    static kVTCompressionPropertyKey_AllowTemporalCompression: CFStringRef;
    static kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: CFStringRef;
    static kVTVideoEncoderSpecification_EnableLowLatencyRateControl: CFStringRef;
    static kVTProfileLevel_H264_High_AutoLevel: CFStringRef;
    static kVTProfileLevel_H264_Main_AutoLevel: CFStringRef;
    static kVTProfileLevel_H264_Baseline_AutoLevel: CFStringRef;
    static kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel: CFStringRef;
    static kVTH264EntropyMode_CABAC: CFStringRef;
    static kVTH264EntropyMode_CAVLC: CFStringRef;

    static kCFBooleanTrue: CFTypeRef;
    static kCFBooleanFalse: CFTypeRef;

    fn CFNumberCreate(allocator: CFAllocatorRef, the_type: i64, value: *const c_void) -> CFTypeRef;
    fn CFDictionaryCreate(
        allocator: CFAllocatorRef, keys: *const CFTypeRef, values: *const CFTypeRef,
        num_values: isize, key_callbacks: *const c_void, value_callbacks: *const c_void,
    ) -> CFDictionaryRef;
    fn CFArrayCreate(
        allocator: CFAllocatorRef, values: *const *const c_void,
        num_values: isize, callbacks: *const c_void,
    ) -> CFTypeRef;
    fn CFRelease(cf: *const c_void);
    fn CFStringCreateWithCString(alloc: CFAllocatorRef, c_str: *const i8, encoding: u32) -> CFStringRef;

    static kCFTypeArrayCallBacks: c_void;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: CFStringRef;
    static kVTCompressionPropertyKey_DataRateLimits: CFStringRef;
    static kVTCompressionPropertyKey_ColorPrimaries: CFStringRef;
    static kVTCompressionPropertyKey_TransferFunction: CFStringRef;
    static kVTCompressionPropertyKey_YCbCrMatrix: CFStringRef;
    static kCMFormatDescriptionExtension_FullRangeVideo: CFStringRef;
    static kCMFormatDescriptionYCbCrMatrix_ITU_R_601_4: CFStringRef;
    static kCMFormatDescriptionColorPrimaries_ITU_R_709_2: CFStringRef;
    static kCMFormatDescriptionTransferFunction_ITU_R_709_2: CFStringRef;
}

// CFNumber types
const K_CF_NUMBER_SINT32_TYPE: i64 = 3;
const K_CF_NUMBER_FLOAT64_TYPE: i64 = 13;

// Pixel format: NV12 biplanar, tagged to match the crate-wide range (see `LIMITED_RANGE`):
// '420v' (video range, Y 16-235) or '420f' (full range, Y 0-255).
// The zero-copy capture path must deliver the same tag: pick
// `macrdp_capture::CapturePixelFormat::nv12(LIMITED_RANGE)` (Nv12Video / Nv12Full).
const K_CV_PIXEL_FORMAT_NV12: u32 = if LIMITED_RANGE { 0x34323076 } else { 0x34323066 };

// H.264 codec type
const K_CM_VIDEO_CODEC_TYPE_H264: u32 = 0x61766331; // 'avc1'

fn cf_i32(v: i32) -> CFTypeRef {
    unsafe { CFNumberCreate(std::ptr::null(), K_CF_NUMBER_SINT32_TYPE, &v as *const _ as *const c_void) }
}
fn cf_f64(v: f64) -> CFTypeRef {
    unsafe { CFNumberCreate(std::ptr::null(), K_CF_NUMBER_FLOAT64_TYPE, &v as *const _ as *const c_void) }
}

// --- Callback context (shared between encoder thread and VT callback thread) ---

type FrameCallback = Box<dyn FnOnce(Vec<u8>, bool) + Send>;

// VideoToolbox copies sourceFrameRefCon verbatim. Use the strictly increasing
// PTS as an opaque key so a delayed callback cannot complete a later frame.
#[derive(Default)]
struct CallbackCtx(std::sync::Mutex<std::collections::BTreeMap<usize, FrameCallback>>);

extern "C" fn encode_callback(
    ref_con: *mut c_void, source: *mut c_void, status: OSStatus,
    info_flags: VTEncodeInfoFlags, sample_buffer: CMSampleBufferRef,
) {
    let ctx = unsafe { &*(ref_con as *const CallbackCtx) };
    let Some(done) = ctx.0.lock().unwrap().remove(&(source as usize)) else { return };
    let (data, keyframe) = encoded_sample(status, info_flags, sample_buffer).unwrap_or_default();
    done(data, keyframe);
}

fn encoded_sample(status: OSStatus, info_flags: VTEncodeInfoFlags, sample_buffer: CMSampleBufferRef) -> Option<(Vec<u8>, bool)> {
    if status != 0 || sample_buffer.is_null() {
        if status != 0 {
            warn_limited!(status, "VT encode callback error");
        } else {
            static LIMITER: crate::LogLimiter = crate::LogLimiter::new();
            if LIMITER.allow() {
                tracing::debug!(target: "macrdp_perf", info_flags, "VT returned no encoded sample");
            }
        }
        return None;
    }

    let mut annex_b;
    let mut is_keyframe = false;

    unsafe {
        let format_desc = CMSampleBufferGetFormatDescription(sample_buffer);
        let block_buf = CMSampleBufferGetDataBuffer(sample_buffer);
        if block_buf.is_null() {
            warn_limited!("VT sample buffer has no data buffer");
            return None;
        }

        let total_len = CMBlockBufferGetDataLength(block_buf);
        // One exact allocation: Annex B output is ≈ AVCC input (+ SPS/PPS on IDR)
        annex_b = Vec::with_capacity(total_len + 128);
        let mut data_ptr: *mut u8 = std::ptr::null_mut();
        let mut length: usize = 0;
        let st = CMBlockBufferGetDataPointer(block_buf, 0, &mut length, std::ptr::null_mut(), &mut data_ptr);
        if st != 0 {
            warn_limited!(status = st, "CMBlockBufferGetDataPointer failed");
            return None;
        }
        // `length` is the contiguous run at offset 0; a multi-segment block buffer reports
        // less than `total_len`, so gather it into one allocation instead of reading past it.
        let mut contig = Vec::new();
        if length < total_len {
            contig.resize(total_len, 0u8);
            let st = CMBlockBufferCopyDataBytes(block_buf, 0, total_len, contig.as_mut_ptr() as *mut c_void);
            if st != 0 {
                warn_limited!(status = st, "CMBlockBufferCopyDataBytes failed");
                return None;
            }
        }
        let data: &[u8] = if contig.is_empty() { std::slice::from_raw_parts(data_ptr, total_len) } else { &contig };

        // First pass: check if any NAL is IDR (type 5) to determine keyframe
        let mut nal_header_len: i32 = 4;
        {
            let mut param_count: usize = 0;
            let _ = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                format_desc, 0, std::ptr::null_mut(), std::ptr::null_mut(),
                &mut param_count, &mut nal_header_len,
            );
        }
        let nal_len_size = if nal_header_len > 0 { nal_header_len as usize } else { 4 };

        // Scan for IDR NAL to determine if this is a keyframe
        {
            let mut scan_offset = 0;
            while scan_offset + nal_len_size <= total_len {
                let nal_len = u32::from_be_bytes([
                    data[scan_offset], data[scan_offset+1],
                    data[scan_offset+2], data[scan_offset+3],
                ]) as usize;
                scan_offset += nal_len_size;
                if scan_offset + nal_len > total_len { break; }
                if nal_len > 0 {
                    let nal_type = data[scan_offset] & 0x1F;
                    if nal_type == 5 { is_keyframe = true; break; }
                }
                scan_offset += nal_len;
            }
        }

        // SPS/PPS: only prepend for IDR frames (start of new coded video sequence).
        // Sending SPS/PPS before P-frames can cause decoders to reset their
        // reference picture buffer, breaking temporal prediction.
        if is_keyframe {
            let mut param_count: usize = 0;
            if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                format_desc, 0, std::ptr::null_mut(), std::ptr::null_mut(),
                &mut param_count, std::ptr::null_mut(),
            ) == 0 {
                for i in 0..param_count {
                    let mut ptr: *const u8 = std::ptr::null();
                    let mut size: usize = 0;
                    if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                        format_desc, i, &mut ptr, &mut size,
                        std::ptr::null_mut(), std::ptr::null_mut(),
                    ) == 0 {
                        annex_b.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                        let param_data = std::slice::from_raw_parts(ptr, size);
                        annex_b.extend_from_slice(param_data);
                    }
                }
            }
        }

        // AVCC → Annex B conversion
        // Only keep VCL NALs (1=P-slice, 5=IDR) and parameter sets (7=SPS, 8=PPS).
        // Strip ALL other NAL types (SEI, AUD, filler, etc.) — VT's SEI may contain
        // Recovery Point info that causes Windows DXVA decoder to reset reference buffers.
        let mut offset = 0;
        while offset + nal_len_size <= total_len {
            let nal_len = u32::from_be_bytes([
                data[offset], data[offset+1], data[offset+2], data[offset+3],
            ]) as usize;
            offset += nal_len_size;
            if offset + nal_len > total_len { break; }
            if nal_len > 0 {
                let nal_type = data[offset] & 0x1F;
                if matches!(nal_type, 1 | 5 | 7 | 8) {
                    annex_b.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                    annex_b.extend_from_slice(&data[offset..offset + nal_len]);
                }
            }
            offset += nal_len;
        }
    }

    Some((annex_b, is_keyframe))
}

// --- RAII guards: every `?`/early return in the encode paths releases its CF/CV objects ---

/// Owned `CFTypeRef` (null = nothing to release).
struct CfGuard(CFTypeRef);
impl Drop for CfGuard {
    fn drop(&mut self) {
        if !self.0.is_null() { unsafe { CFRelease(self.0); } }
    }
}

/// Owned `CVPixelBufferRef` from the session pool.
struct PixelBufferGuard(CVPixelBufferRef);
impl Drop for PixelBufferGuard {
    fn drop(&mut self) {
        if !self.0.is_null() { unsafe { CVPixelBufferRelease(self.0); } }
    }
}

// --- YUV444 reusable buffers for AVC444 mode ---

struct Yuv444Buffers {
    y444: Vec<u8>,
    u444: Vec<u8>,
    v444: Vec<u8>,
    main_view: crate::yuv444_split::Yuv420Frame,
    aux_view: crate::yuv444_split::Yuv420Frame,
    /// Aux planes of the last aux view actually encoded (swapped with `aux_view`, no alloc).
    prev_aux: crate::yuv444_split::Yuv420Frame,
    /// `prev_aux` holds a view the client has received (main and aux NALs were non-empty).
    prev_aux_valid: bool,
}

impl Yuv444Buffers {
    fn new(width: u32, height: u32) -> Self {
        let full = (width * height) as usize;
        Self {
            y444: vec![0u8; full],
            // Padding columns are never written: keep them neutral (black / no chroma)
            u444: vec![128u8; full],
            v444: vec![128u8; full],
            main_view: crate::yuv444_split::Yuv420Frame::new(width, height),
            aux_view: crate::yuv444_split::Yuv420Frame::new(width, height),
            prev_aux: crate::yuv444_split::Yuv420Frame::new(width, height),
            prev_aux_valid: false,
        }
    }

    /// Aux planes unchanged since the last encoded aux view (memcmp, <1 ms at 4K).
    fn aux_unchanged(&self) -> bool {
        self.prev_aux_valid
            && self.aux_view.y == self.prev_aux.y
            && self.aux_view.u == self.prev_aux.u
            && self.aux_view.v == self.prev_aux.v
    }
}

// --- Encoder ---

pub struct VtEncoder {
    session: VTCompressionSessionRef,
    callback_ctx: Arc<CallbackCtx>,
    /// H.264 profile the session accepted (High → Main → Baseline fallback)
    profile: &'static str,
    width: u32,
    height: u32,
    /// Frames submitted (logs/diagnostics only; PTS comes from the wall clock)
    frame_count: u64,
    /// Wall-clock origin of the PTS timeline (µs timescale), so VT rate control sees the
    /// real inter-frame gaps (SCK only delivers on change) instead of a synthetic 1/fps grid.
    t0: std::time::Instant,
    /// Last PTS handed to VT; keeps the timeline strictly monotonic (+1 µs on collision).
    last_pts_us: i64,
    fps: f32,
    mode_444: bool,
    yuv444_buf: Option<Yuv444Buffers>,
    pending_force_keyframe: bool,
    /// Session rate currently applied (see `session_bitrate`); `set_bitrate` with the same
    /// value is a no-op.
    session_bps: u32,
    /// Frames in a row that came back empty (VT null sample buffer).
    consecutive_drops: u32,
    /// DataRateLimits currently reduced to the 1 s window alone (see `adapt_rate_limits`).
    short_window: bool,
    adaptive_qp: bool,
    qp_limit: u8,
    frames_without_drops: u32,
    /// vImage SIMD converter for BGRA→NV12 acceleration.
    vimage: Option<VImageConverter>,
}

// VTCompressionSession is thread-safe per Apple docs
unsafe impl Send for VtEncoder {}

impl VtEncoder {
    pub fn new(width: u32, height: u32, fps: f32, bitrate: u32, mode_444: bool, max_qp: u8) -> Result<Self> {

        let callback_ctx = Arc::new(CallbackCtx::default());

        // NV12 input for both AVC420 and AVC444 (range per `LIMITED_RANGE`).
        // AVC444 uses this single session for both streams, per MS-RDPEGFX
        // ("MUST be encoded using the same encoder").
        let session_bps = Self::session_bitrate(bitrate, mode_444);
        let (session, profile) = Self::create_session(width, height, fps, session_bps, &callback_ctx, K_CV_PIXEL_FORMAT_NV12, max_qp)?;

        let yuv444_buf = if mode_444 {
            Some(Yuv444Buffers::new(width, height))
        } else {
            None
        };

        let vimage = VImageConverter::new()
            .map_err(|e| tracing::warn!("vImage init failed: {e}"))
            .ok();

        tracing::info!(
            width, height, fps, mode_444, profile,
            bitrate_mbps = bitrate as f64 / 1_000_000.0,
            "VideoToolbox hardware encoder created"
        );

        Ok(Self {
            session,
            callback_ctx,
            profile,
            width,
            height,
            frame_count: 0,
            t0: std::time::Instant::now(),
            last_pts_us: -1,
            fps,
            mode_444,
            yuv444_buf,
            pending_force_keyframe: false,
            session_bps,
            consecutive_drops: 0,
            short_window: false,
            adaptive_qp: false,
            qp_limit: max_qp,
            frames_without_drops: 0,
            vimage,
        })
    }

    /// Rate handed to VT. AVC444 pushes two frames (main + aux) per captured frame through one
    /// session on a real-time PTS axis, so the session rate is 2× the configured rate to keep
    /// the per-view budget at the configured value.
    fn session_bitrate(bitrate: u32, mode_444: bool) -> u32 {
        if mode_444 { bitrate.saturating_mul(2) } else { bitrate }
    }

    /// `VTSessionSetProperty` for a freshly created CFNumber: sets it and releases the number.
    unsafe fn set_num(session: VTCompressionSessionRef, key: CFStringRef, num: CFTypeRef) -> OSStatus {
        let st = VTSessionSetProperty(session, key, num);
        CFRelease(num);
        st
    }

    /// AverageBitRate `bps` plus DataRateLimits: 1.5× over 1 s (long-term ceiling) and 2× over
    /// 100 ms (a single keyframe can no longer eat a whole second's budget and queue up on the
    /// socket). Falls back to the 1 s pair alone if VT rejects the 4-element form.
    unsafe fn apply_bitrate(session: VTCompressionSessionRef, bps: u32) -> Result<()> {
        let st = Self::set_num(session, kVTCompressionPropertyKey_AverageBitRate, cf_i32(bps as i32));
        if st != 0 {
            anyhow::bail!("VT rejected AverageBitRate: {st}");
        }
        Self::set_data_rate_limits(session, bps, false)
    }

    /// DataRateLimits for `bps`: the 1 s pair alone when `short_window`, otherwise 1 s + 100 ms
    /// (falling back to the 1 s pair if VT rejects the 4-element form).
    unsafe fn set_data_rate_limits(session: VTCompressionSessionRef, bps: u32, short_window: bool) -> Result<()> {
        let bytes_per_sec = bps as f64 / 8.0;
        let limits = [
            cf_i32((bytes_per_sec * 1.5) as i32), cf_f64(1.0),
            cf_i32((bytes_per_sec * 2.0 * 0.1) as i32), cf_f64(0.1),
        ];
        let mut st = 0;
        if !short_window {
            let arr = CFArrayCreate(std::ptr::null(), limits.as_ptr(), 4, &kCFTypeArrayCallBacks);
            st = VTSessionSetProperty(session, kVTCompressionPropertyKey_DataRateLimits, arr);
            CFRelease(arr);
            if st != 0 {
                warn_limited!(status = st, "VT rejected 4-element DataRateLimits, using 1 s window only");
            }
        }
        if short_window || st != 0 {
            let arr = CFArrayCreate(std::ptr::null(), limits.as_ptr(), 2, &kCFTypeArrayCallBacks);
            st = VTSessionSetProperty(session, kVTCompressionPropertyKey_DataRateLimits, arr);
            CFRelease(arr);
        }
        for n in limits { CFRelease(n); }
        if st != 0 {
            anyhow::bail!("VT rejected DataRateLimits: {st}");
        }
        Ok(())
    }

    // With too few bits per macroblock, a fixed quality floor makes VT drop
    // motion frames. Start relaxing it below one byte per 16x16 block at the
    // requested cadence. Six QP units double the quantization step. The
    // encoder still chooses the actual QP, and explicit user limits win.
    fn update_qp_ceiling(&mut self, dropped: bool) {
        if !self.adaptive_qp { return; }
        let blocks = self.width.div_ceil(16) * self.height.div_ceil(16);
        let ratio = blocks as f32 * self.fps * 8.0 / self.session_bps as f32;
        let budget_qp = (f32::from(crate::DEFAULT_MAX_QP) + 6.0 * ratio.max(1.0).log2()).round().min(51.0) as u8;
        let qp = if dropped { 51 } else { budget_qp.max(self.qp_limit.saturating_sub(3)) };
        self.frames_without_drops = 0;
        if qp == self.qp_limit { return; }
        let status = unsafe {
            Self::set_num(self.session, kVTCompressionPropertyKey_MaxAllowedFrameQP, cf_i32(i32::from(qp)))
        };
        self.adaptive_qp = status == 0;
        if self.adaptive_qp { self.qp_limit = qp; }
        tracing::debug!(target: "macrdp_perf", qp, status, "VT motion quantization");
    }

    /// Track empty results (VT dropped the frame, typically a forced IDR that overran the
    /// 100 ms DataRateLimits window). Two drops in a row → next frame runs with the 1 s window
    /// alone; the first frame that gets through restores the 100 ms cap.
    fn adapt_rate_limits(&mut self, dropped: bool) {
        if self.adaptive_qp {
            self.frames_without_drops += 1;
            if dropped || self.frames_without_drops >= self.fps as u32 {
                self.update_qp_ceiling(dropped);
            }
        }
        let want_short = if dropped {
            self.consecutive_drops += 1;
            self.consecutive_drops >= 2
        } else {
            self.consecutive_drops = 0;
            false
        };
        if want_short == self.short_window {
            return;
        }
        match unsafe { Self::set_data_rate_limits(self.session, self.session_bps, want_short) } {
            Ok(()) => {
                self.short_window = want_short;
                tracing::debug!(short_window = want_short, drops = self.consecutive_drops, "VT DataRateLimits window switched");
            }
            Err(e) => warn_limited!("VT DataRateLimits window switch failed: {e}"),
        }
    }

    /// Create a VT compression session with the given parameters.
    /// `pixel_format` controls the expected input pixel format (BGRA or NV12).
    /// `bitrate` is the session rate (see `session_bitrate`).
    fn create_session(
        width: u32, height: u32, fps: f32, bitrate: u32,
        callback_ctx: &Arc<CallbackCtx>,
        pixel_format: u32,
        max_qp: u8,
    ) -> Result<(VTCompressionSessionRef, &'static str)> {
        let mut session: VTCompressionSessionRef = std::ptr::null_mut();
        let profile;
        // Low-latency rate control caps AutoLevel at H.264 5.2. Above its frame
        // size or macroblock rate it accepts the session but returns empty frames.
        // The regular hardware encoder selects Level 6+ for those sizes while
        // retaining our realtime/no-reordering configuration.
        let macroblocks = width.div_ceil(16) * height.div_ceil(16);
        let low_latency = macroblocks <= 36_864
            && f64::from(macroblocks) * f64::from(fps) <= 2_073_600.0;

        unsafe {
            let spec_keys = [
                kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
                kVTVideoEncoderSpecification_EnableLowLatencyRateControl,
            ];
            let spec_values = [kCFBooleanTrue, if low_latency { kCFBooleanTrue } else { kCFBooleanFalse }];
            let encoder_spec = CFDictionaryCreate(
                std::ptr::null(), spec_keys.as_ptr(), spec_values.as_ptr(),
                2, std::ptr::null(), std::ptr::null(),
            );

            // Source image buffer attributes — tell VT what pixel format to expect.
            // This allows VT to create a compatible pixel buffer pool.
            let src_keys: [CFTypeRef; 3] = [
                kCVPixelBufferPixelFormatTypeKey as CFTypeRef,
                kCVPixelBufferWidthKey as CFTypeRef,
                kCVPixelBufferHeightKey as CFTypeRef,
            ];
            let fmt_num = cf_i32(pixel_format as i32);
            let w_num = cf_i32(width as i32);
            let h_num = cf_i32(height as i32);
            let src_values: [CFTypeRef; 3] = [fmt_num, w_num, h_num];
            let src_attrs = CFDictionaryCreate(
                std::ptr::null(), src_keys.as_ptr(), src_values.as_ptr(),
                3, std::ptr::null(), std::ptr::null(),
            );

            let status = VTCompressionSessionCreate(
                std::ptr::null(), width as i32, height as i32,
                K_CM_VIDEO_CODEC_TYPE_H264,
                encoder_spec,
                src_attrs,  // source image buffer attributes
                std::ptr::null(),
                Some(encode_callback),
                Arc::as_ptr(callback_ctx) as *mut c_void,
                &mut session,
            );

            CFRelease(encoder_spec as *const _);
            CFRelease(src_attrs as *const _);
            CFRelease(fmt_num);
            CFRelease(w_num);
            CFRelease(h_num);

            if status != 0 || session.is_null() {
                anyhow::bail!("VTCompressionSessionCreate failed: {status}");
            }

            // Profile: prefer High (CABAC, 8x8 transform — best text quality per bit), fall back
            // to Main then Baseline if the low-latency hardware encoder rejects it.
            // Each VTSessionSetProperty return code is checked; the accepted one is logged.
            let candidates: [(CFStringRef, CFStringRef, &'static str); 3] = [
                (kVTProfileLevel_H264_High_AutoLevel, kVTH264EntropyMode_CABAC, "High"),
                (kVTProfileLevel_H264_Main_AutoLevel, kVTH264EntropyMode_CABAC, "Main"),
                (kVTProfileLevel_H264_Baseline_AutoLevel, kVTH264EntropyMode_CAVLC, "Baseline"),
            ];
            let mut accepted = None;
            for (level, entropy, name) in candidates {
                let st = VTSessionSetProperty(session, kVTCompressionPropertyKey_ProfileLevel, level);
                if st != 0 {
                    tracing::warn!(status = st, profile = name, "VT rejected H.264 profile, trying next");
                    continue;
                }
                let st = VTSessionSetProperty(session, kVTCompressionPropertyKey_H264EntropyMode, entropy);
                if st != 0 {
                    tracing::warn!(status = st, profile = name, "VT rejected entropy mode, keeping encoder default");
                }
                accepted = Some(name);
                break;
            }
            profile = match accepted {
                Some(name) => name,
                None => {
                    VTCompressionSessionInvalidate(session);
                    CFRelease(session);
                    anyhow::bail!("VT accepted none of High/Main/Baseline H.264 profiles");
                }
            };
            // Low-latency: no frame reordering, no B-frames, zero delay
            VTSessionSetProperty(session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
            VTSessionSetProperty(session, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
            VTSessionSetProperty(session, kVTCompressionPropertyKey_AllowOpenGOP, kCFBooleanFalse);
            Self::set_num(session, kVTCompressionPropertyKey_MaxFrameDelayCount, cf_i32(0));
            // Temporal compression (P-frames) — do NOT set ReferenceBufferCount
            // (on Apple Silicon, setting it to 1 forces all-IDR)
            VTSessionSetProperty(session, kVTCompressionPropertyKey_AllowTemporalCompression, kCFBooleanTrue);
            // Colour signalling must match what the converters produce: BT.601 matrix here; the
            // range (VUI video_full_range_flag) is taken by VT from the NV12 pixel-format tag of
            // the pool buffers ('420v'/'420f', see `K_CV_PIXEL_FORMAT_NV12`) — setting
            // kCMFormatDescriptionExtension_FullRangeVideo on the session returns -12900 (unsupported).
            let st = VTSessionSetProperty(session, kVTCompressionPropertyKey_YCbCrMatrix, kCMFormatDescriptionYCbCrMatrix_ITU_R_601_4);
            if st != 0 {
                tracing::warn!(status = st, "VT rejected YCbCrMatrix=ITU_R_601_4");
            }
            // Capture is sRGB: same primaries as BT.709, transfer close enough to 709 that
            // every decoder treats them alike. Without these the SPS VUI says "unspecified".
            let st = VTSessionSetProperty(session, kVTCompressionPropertyKey_ColorPrimaries, kCMFormatDescriptionColorPrimaries_ITU_R_709_2);
            if st != 0 {
                tracing::warn!(status = st, "VT rejected ColorPrimaries=ITU_R_709_2");
            }
            let st = VTSessionSetProperty(session, kVTCompressionPropertyKey_TransferFunction, kCMFormatDescriptionTransferFunction_ITU_R_709_2);
            if st != 0 {
                tracing::warn!(status = st, "VT rejected TransferFunction=ITU_R_709_2");
            }

            // Rate control: AverageBitRate target + DataRateLimits ceilings (see `apply_bitrate`).
            Self::set_num(session, kVTCompressionPropertyKey_ExpectedFrameRate, cf_f64(fps as f64));
            if let Err(e) = Self::apply_bitrate(session, bitrate) {
                tracing::warn!("{e}");
            }
            tracing::info!(bitrate_mbps = bitrate as f64 / 1_000_000.0, fps, profile, low_latency, "VT session configured");
            // IDR every 10 seconds — P-frame chains keep bandwidth flat for static desktops
            Self::set_num(session, kVTCompressionPropertyKey_MaxKeyFrameInterval, cf_i32(fps as i32 * 10));
            // QP ceiling: low-latency RC otherwise lets static desktop text drift blurry (macOS 12+).
            let st = Self::set_num(session, kVTCompressionPropertyKey_MaxAllowedFrameQP, cf_i32(max_qp as i32));
            if st != 0 {
                tracing::debug!(status = st, "VT rejected MaxAllowedFrameQP (needs macOS 12+)");
            }

            VTCompressionSessionPrepareToEncodeFrames(session);
        }

        Ok((session, profile))
    }

    /// Lock an NV12 pool buffer and return (pb, y_base, y_bpr, uv_base, uv_bpr).
    unsafe fn lock_pool_nv12(session: VTCompressionSessionRef) -> Result<(CVPixelBufferRef, *mut u8, usize, *mut u8, usize)> {
        let mut pb: CVPixelBufferRef = std::ptr::null_mut();
        let pool = VTCompressionSessionGetPixelBufferPool(session);
        if pool.is_null() { anyhow::bail!("VT pixel buffer pool is null"); }
        let status = CVPixelBufferPoolCreatePixelBuffer(std::ptr::null(), pool, &mut pb);
        if status != 0 || pb.is_null() { anyhow::bail!("Pool alloc failed: {status}"); }

        CVPixelBufferLockBaseAddress(pb, 0);
        let y_base = CVPixelBufferGetBaseAddressOfPlane(pb, 0) as *mut u8;
        let y_bpr = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
        let uv_base = CVPixelBufferGetBaseAddressOfPlane(pb, 1) as *mut u8;
        let uv_bpr = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
        if y_base.is_null() || uv_base.is_null() {
            CVPixelBufferUnlockBaseAddress(pb, 0);
            CVPixelBufferRelease(pb);
            anyhow::bail!("NV12 plane is null");
        }
        Ok((pb, y_base, y_bpr, uv_base, uv_bpr))
    }

    /// Scalar BGRA→NV12 of the even-sized interior (`sw & !1` × `sh & !1`) straight into the
    /// locked NV12 planes. Odd edge column/row are handled by `fill_odd_edges`.
    #[allow(clippy::too_many_arguments)]
    unsafe fn nv12_scalar_interior(
        y_base: *mut u8, y_bpr: usize, uv_base: *mut u8, uv_bpr: usize,
        data: &[u8], sw: usize, sh: usize, stride: usize,
    ) {
        // Single-pass: Y for 2 rows + UV for 1 row per iteration; bounds-free, auto-vectorizable.
        let src = data.as_ptr();
        let uv_w = sw / 2;
        for pr in 0..(sh / 2) {
            let r0 = pr * 2;
            let r1 = r0 + 1;
            let src_r0 = src.add(r0 * stride);
            let src_r1 = src.add(r1 * stride);
            let y_dst0 = y_base.add(r0 * y_bpr);
            let y_dst1 = y_base.add(r1 * y_bpr);
            let uv_dst = uv_base.add(pr * uv_bpr);

            for col in 0..uv_w {
                let c0 = col * 2;
                let c1 = c0 + 1;
                let p00 = src_r0.add(c0 * 4);
                let p01 = src_r0.add(c1 * 4);
                let p10 = src_r1.add(c0 * 4);
                let p11 = src_r1.add(c1 * 4);

                let (b00, g00, r00) = (*p00 as i32, *p00.add(1) as i32, *p00.add(2) as i32);
                let (b01, g01, r01) = (*p01 as i32, *p01.add(1) as i32, *p01.add(2) as i32);
                let (b10, g10, r10) = (*p10 as i32, *p10.add(1) as i32, *p10.add(2) as i32);
                let (b11, g11, r11) = (*p11 as i32, *p11.add(1) as i32, *p11.add(2) as i32);

                *y_dst0.add(c0) = crate::bt601_y(r00, g00, b00);
                *y_dst0.add(c1) = crate::bt601_y(r01, g01, b01);
                *y_dst1.add(c0) = crate::bt601_y(r10, g10, b10);
                *y_dst1.add(c1) = crate::bt601_y(r11, g11, b11);

                let (u, v) = crate::bt601_uv(
                    (r00 + r01 + r10 + r11) >> 2,
                    (g00 + g01 + g10 + g11) >> 2,
                    (b00 + b01 + b10 + b11) >> 2,
                );
                *uv_dst.add(col * 2) = u;
                *uv_dst.add(col * 2 + 1) = v;
            }
        }
    }

    /// Fill the last pixel column (odd `sw`) and/or last pixel row (odd `sh`) of an NV12 buffer
    /// whose even interior is already converted. Chroma cells on that edge are computed from
    /// the real pixels with clamped 2×2 coordinates (edge replication).
    #[allow(clippy::too_many_arguments)]
    unsafe fn fill_odd_edges(
        y_base: *mut u8, y_bpr: usize, uv_base: *mut u8, uv_bpr: usize,
        data: &[u8], sw: usize, sh: usize, stride: usize,
    ) {
        let odd_w = sw % 2 == 1;
        let odd_h = sh % 2 == 1;
        if !odd_w && !odd_h { return; }
        let px = |r: usize, c: usize| -> (i32, i32, i32) {
            let p = r * stride + c * 4;
            (data[p + 2] as i32, data[p + 1] as i32, data[p] as i32)
        };
        let write_uv = |ur: usize, uc: usize| {
            let (r0, r1) = (2 * ur, (2 * ur + 1).min(sh - 1));
            let (c0, c1) = (2 * uc, (2 * uc + 1).min(sw - 1));
            let (mut r, mut g, mut b) = (0, 0, 0);
            for (rr, cc) in [(r0, c0), (r0, c1), (r1, c0), (r1, c1)] {
                let (pr, pg, pb) = px(rr, cc);
                r += pr; g += pg; b += pb;
            }
            let (u, v) = crate::bt601_uv(r >> 2, g >> 2, b >> 2);
            *uv_base.add(ur * uv_bpr + uc * 2) = u;
            *uv_base.add(ur * uv_bpr + uc * 2 + 1) = v;
        };
        if odd_w {
            let c = sw - 1;
            for r in 0..sh {
                let (pr, pg, pb) = px(r, c);
                *y_base.add(r * y_bpr + c) = crate::bt601_y(pr, pg, pb);
            }
            for ur in 0..sh.div_ceil(2) { write_uv(ur, c / 2); }
        }
        if odd_h {
            let r = sh - 1;
            for c in 0..sw {
                let (pr, pg, pb) = px(r, c);
                *y_base.add(r * y_bpr + c) = crate::bt601_y(pr, pg, pb);
            }
            for uc in 0..sw.div_ceil(2) { write_uv(r / 2, uc); }
        }
    }

    /// Black out the NV12 region outside `sw`×`sh` up to `enc_w`×`enc_h` (Y=0, UV=128).
    /// Real content rows/cols are untouched; the caller writes them afterwards.
    #[allow(clippy::too_many_arguments)]
    unsafe fn fill_nv12_padding(
        y_base: *mut u8, y_bpr: usize, uv_base: *mut u8, uv_bpr: usize,
        enc_w: usize, enc_h: usize, sw: usize, sh: usize,
    ) {
        if sw >= enc_w && sh >= enc_h { return; }
        // Y plane
        for row in 0..sh {
            if sw < enc_w { std::ptr::write_bytes(y_base.add(row * y_bpr + sw), 0, enc_w - sw); }
        }
        for row in sh..enc_h {
            std::ptr::write_bytes(y_base.add(row * y_bpr), 0, enc_w);
        }
        // UV plane: interleaved, `enc_w` bytes per row; real content covers ceil(sw/2) cells
        // and ceil(sh/2) rows (odd edges are written by `fill_odd_edges`).
        let uv_w_real = sw.div_ceil(2) * 2;
        let uv_h_real = sh.div_ceil(2);
        for row in 0..uv_h_real {
            if uv_w_real < enc_w { std::ptr::write_bytes(uv_base.add(row * uv_bpr + uv_w_real), 128, enc_w - uv_w_real); }
        }
        for row in uv_h_real..enc_h / 2 {
            std::ptr::write_bytes(uv_base.add(row * uv_bpr), 128, enc_w);
        }
    }

    /// BGRA → NV12 pool buffer. vImage SIMD for the even interior when available (scalar
    /// otherwise), then odd edge column/row via scalar so any frame size encodes.
    #[allow(clippy::too_many_arguments)]
    fn create_nv12_vimage(
        &self,
        session: VTCompressionSessionRef,
        enc_w: u32, enc_h: u32,
        data: &[u8], src_w: u32, src_h: u32, stride: usize,
    ) -> Result<CVPixelBufferRef> {
        let sw = src_w.min(enc_w) as usize;
        let sh = src_h.min(enc_h) as usize;
        let (w, h) = (sw & !1, sh & !1); // even interior
        check_bgra_rows(data, sw, sh, stride).map_err(anyhow::Error::msg)?;
        unsafe {
            let (pb, y_base, y_bpr, uv_base, uv_bpr) = Self::lock_pool_nv12(session)?;
            // Pool buffers rotate and are recycled, so the align16 padding holds whatever the
            // previous user left there. Neutralise it (Y=0, UV=128) whenever the source is
            // smaller than the session; the area is at most 15 rows + 15 columns.
            Self::fill_nv12_padding(y_base, y_bpr, uv_base, uv_bpr, enc_w as usize, enc_h as usize, sw, sh);
            if w > 0 && h > 0 {
                let converted = self.vimage.as_ref().is_some_and(|vimage| {
                    vimage.bgra_to_nv12_strided(data, w, h, stride, (y_base, y_bpr), (uv_base, uv_bpr))
                        .inspect_err(|e| warn_limited!("vImage bgra_to_nv12 failed ({e}), using scalar path"))
                        .is_ok()
                });
                if !converted {
                    Self::nv12_scalar_interior(y_base, y_bpr, uv_base, uv_bpr, data, sw, sh, stride);
                }
            }
            Self::fill_odd_edges(y_base, y_bpr, uv_base, uv_bpr, data, sw, sh, stride);
            CVPixelBufferUnlockBaseAddress(pb, 0);
            Ok(pb)
        }
    }

    /// Allocate NV12 pixel buffer from VT session's pool (IOSurface-backed, hardware compatible)
    /// and fill with I420 plane data.
    fn create_nv12_from_session_pool(
        session: VTCompressionSessionRef,
        width: u32, height: u32,
        y_plane: &[u8], u_plane: &[u8], v_plane: &[u8],
    ) -> Result<CVPixelBufferRef> {
        let mut pb: CVPixelBufferRef = std::ptr::null_mut();
        let w = width as usize;
        let h = height as usize;

        unsafe {
            let pool = VTCompressionSessionGetPixelBufferPool(session);
            if pool.is_null() {
                anyhow::bail!("VTCompressionSessionGetPixelBufferPool returned null");
            }

            let status = CVPixelBufferPoolCreatePixelBuffer(std::ptr::null(), pool, &mut pb);
            if status != 0 || pb.is_null() {
                anyhow::bail!("CVPixelBufferPoolCreatePixelBuffer failed: {status}");
            }

            CVPixelBufferLockBaseAddress(pb, 0);

            // Plane 0: Y
            let y_base = CVPixelBufferGetBaseAddressOfPlane(pb, 0) as *mut u8;
            let y_bpr = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
            if y_base.is_null() {
                CVPixelBufferUnlockBaseAddress(pb, 0);
                CVPixelBufferRelease(pb);
                anyhow::bail!("Pool NV12 Y plane is null");
            }
            for row in 0..h {
                let src_off = row * w;
                let dst_off = row * y_bpr;
                if src_off + w <= y_plane.len() {
                    std::ptr::copy_nonoverlapping(
                        y_plane.as_ptr().add(src_off),
                        y_base.add(dst_off),
                        w.min(y_bpr),
                    );
                }
            }

            // Plane 1: interleaved UV (NV12)
            let uv_base = CVPixelBufferGetBaseAddressOfPlane(pb, 1) as *mut u8;
            let uv_bpr = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
            if uv_base.is_null() {
                CVPixelBufferUnlockBaseAddress(pb, 0);
                CVPixelBufferRelease(pb);
                anyhow::bail!("Pool NV12 UV plane is null");
            }
            let uv_h = h / 2;
            interleave_uv(
                std::slice::from_raw_parts_mut(uv_base, uv_bpr * uv_h), uv_bpr,
                u_plane, v_plane, w / 2,
            );

            CVPixelBufferUnlockBaseAddress(pb, 0);
        }

        Ok(pb)
    }

    fn submit_frame(
        session: VTCompressionSessionRef,
        ctx: &CallbackCtx,
        pixel_buffer: CVPixelBufferRef,
        pts: CMTime,
        duration: CMTime,
        frame_properties: CFDictionaryRef,
        done: FrameCallback,
    ) -> Result<()> {
        let key = pts.value as usize + 1;
        // The callback may run before EncodeFrame returns. Never hold the map
        // lock across the call. VT retains the input buffer until it is done.
        ctx.0.lock().unwrap().insert(key, done);
        let status = unsafe {
            VTCompressionSessionEncodeFrame(
                session, pixel_buffer, pts, duration,
                frame_properties, key as *mut c_void, std::ptr::null_mut(),
            )
        };
        if status != 0 {
            ctx.0.lock().unwrap().remove(&key);
            anyhow::bail!("VTCompressionSessionEncodeFrame failed: {status}");
        }
        Ok(())
    }

    fn encode_session_frame(
        session: VTCompressionSessionRef,
        ctx: &CallbackCtx,
        pixel_buffer: CVPixelBufferRef,
        pts: CMTime,
        duration: CMTime,
        frame_count: u64,
        frame_properties: CFDictionaryRef,
    ) -> Result<(Vec<u8>, bool)> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        Self::submit_frame(session, ctx, pixel_buffer, pts, duration, frame_properties,
            Box::new(move |data, key| { let _ = tx.send((data, key)); }))?;
        if let Ok(frame) = rx.recv_timeout(std::time::Duration::from_millis(32)) {
            return Ok(frame);
        }
        warn_limited!(frame = frame_count, "VT callback timeout — forcing CompleteFrames");
        unsafe { VTCompressionSessionCompleteFrames(session, pts); }
        match rx.recv_timeout(std::time::Duration::from_millis(50)) {
            Ok(frame) => Ok(frame),
            Err(_) => {
                ctx.0.lock().unwrap().remove(&(pts.value as usize + 1));
                anyhow::bail!("VT callback did not complete")
            }
        }
    }

    /// Next (PTS, duration): PTS = real elapsed µs since `t0`, bumped by 1 µs if it would not
    /// exceed the previous one; duration = 1/fps. Rate control then budgets by actual elapsed
    /// time, so a frame after an idle gap gets the bytes the gap accumulated.
    fn next_pts(&mut self) -> (CMTime, CMTime) {
        let now_us = self.t0.elapsed().as_micros() as i64;
        let pts_us = now_us.max(self.last_pts_us + 1);
        self.last_pts_us = pts_us;
        (CMTime::make(pts_us, 1_000_000), CMTime::make((1_000_000.0 / self.fps as f64) as i64, 1_000_000))
    }

    /// Build a force-keyframe properties dict if pending, otherwise a null guard.
    fn make_force_keyframe_props(&mut self) -> CfGuard {
        if self.pending_force_keyframe {
            self.pending_force_keyframe = false;
            unsafe {
                let keys: [CFTypeRef; 1] = [kVTEncodeFrameOptionKey_ForceKeyFrame];
                let values: [CFTypeRef; 1] = [kCFBooleanTrue];
                CfGuard(CFDictionaryCreate(
                    std::ptr::null(), keys.as_ptr(), values.as_ptr(),
                    1, std::ptr::null(), std::ptr::null(),
                ))
            }
        } else {
            CfGuard(std::ptr::null())
        }
    }
}

/// Interleave planar U/V (`uv_w` bytes per row, tight) into NV12 UV rows of `dst_bpr` bytes.
/// Short planes / rows truncate (zip), bytes past `2 * uv_w` in each row are untouched.
fn interleave_uv(dst: &mut [u8], dst_bpr: usize, u: &[u8], v: &[u8], uv_w: usize) {
    for (uv_row, (u_row, v_row)) in dst.chunks_exact_mut(dst_bpr).zip(u.chunks_exact(uv_w).zip(v.chunks_exact(uv_w))) {
        for (cell, (&u8_, &v8_)) in uv_row.chunks_exact_mut(2).zip(u_row.iter().zip(v_row)) {
            cell[0] = u8_;
            cell[1] = v8_;
        }
    }
}

impl VideoEncoder for VtEncoder {
    fn encode_bgra(&mut self, data: &[u8], width: u32, height: u32, stride: usize) -> Result<EncodedFrame> {
        let (pts, duration) = self.next_pts();

        // Convert BGRA → NV12 full-range via vImage SIMD (falls back to scalar).
        let pixel_buffer = PixelBufferGuard(self.create_nv12_vimage(
            self.session, self.width, self.height, data, width, height, stride,
        )?);

        let frame_props = self.make_force_keyframe_props();

        let (nal_data, is_keyframe) = Self::encode_session_frame(
            self.session, &self.callback_ctx, pixel_buffer.0, pts, duration, self.frame_count,
            frame_props.0,
        )?;
        drop((pixel_buffer, frame_props));

        self.frame_count += 1;
        self.adapt_rate_limits(nal_data.is_empty());

        // NAL type diagnostic for first 10 frames
        if self.frame_count <= 10 {
            let mut nal_types = Vec::new();
            let mut profile_info = String::new();
            let mut scan = 0usize;
            while scan + 4 < nal_data.len() {
                if nal_data[scan] == 0 && nal_data[scan+1] == 0 && nal_data[scan+2] == 0 && nal_data[scan+3] == 1 {
                    scan += 4;
                    if scan < nal_data.len() {
                        let nal_type = nal_data[scan] & 0x1F;
                        let nal_name = match nal_type {
                            1 => "P-slice",
                            5 => "IDR",
                            6 => "SEI",
                            7 => "SPS",
                            8 => "PPS",
                            9 => "AUD",
                            _ => "other",
                        };
                        nal_types.push(format!("{}({})", nal_name, nal_type));
                        // Extract SPS profile info
                        if nal_type == 7 && scan + 3 < nal_data.len() {
                            let profile_idc = nal_data[scan + 1];
                            let constraint = nal_data[scan + 2];
                            let level_idc = nal_data[scan + 3];
                            let name = match profile_idc {
                                66 => "Baseline",
                                77 => "Main",
                                100 => "High",
                                _ => "Unknown",
                            };
                            profile_info = format!("{}(idc={},constraint=0x{:02X},level={})",
                                name, profile_idc, constraint, level_idc);
                        }
                    }
                } else {
                    scan += 1;
                }
            }
            tracing::debug!(
                frame = self.frame_count,
                output_bytes = nal_data.len(),
                is_keyframe,
                nal_units = nal_types.join(", "),
                session_profile = self.profile,
                profile = profile_info,
                "VideoToolbox NAL diagnostic"
            );
        }

        if self.frame_count.is_multiple_of(300) {
            tracing::debug!(
                frame = self.frame_count,
                output_bytes = nal_data.len(),
                is_keyframe,
                "VideoToolbox encode result"
            );
        }

        Ok(EncodedFrame {
            data: Bytes::from(nal_data),
            is_keyframe,
            width: self.width,
            height: self.height,
        })
    }

    fn submit_pixel_buffer(
        &mut self, ptr: *mut c_void, force_keyframe: bool,
        done: Box<dyn FnOnce(EncodedFrame) + Send>,
    ) -> Result<()> {
        self.pending_force_keyframe |= force_keyframe;
        let props = self.make_force_keyframe_props();
        let (pts, duration) = self.next_pts();
        let (width, height) = (self.width, self.height);
        Self::submit_frame(self.session, &self.callback_ctx, ptr, pts, duration, props.0,
            Box::new(move |data, is_keyframe| {
                done(EncodedFrame { data: Bytes::from(data), is_keyframe, width, height });
            }))?;
        self.frame_count += 1;
        Ok(())
    }

    fn complete_pending(&mut self) {
        unsafe { VTCompressionSessionCompleteFrames(self.session, CMTime { flags: 0, ..CMTime::make(0, 0) }); }
    }

    fn pixel_buffer_completed(&mut self, dropped: bool) {
        self.adapt_rate_limits(dropped);
    }

    fn enable_adaptive_qp(&mut self) {
        self.adaptive_qp = true;
        self.update_qp_ceiling(false);
    }

    fn encode_pixel_buffer(&mut self, pixel_buffer_ptr: *mut c_void, force_keyframe: bool) -> Result<EncodedFrame> {
        if force_keyframe {
            self.pending_force_keyframe = true;
        }

        let (pts, duration) = self.next_pts();

        let frame_props = self.make_force_keyframe_props();

        // Zero-copy: pass the CVPixelBuffer directly to VT — no color conversion
        let (nal_data, is_keyframe) = Self::encode_session_frame(
            self.session, &self.callback_ctx, pixel_buffer_ptr, pts, duration, self.frame_count,
            frame_props.0,
        )?;
        drop(frame_props);

        self.frame_count += 1;
        self.adapt_rate_limits(nal_data.is_empty());

        Ok(EncodedFrame {
            data: Bytes::from(nal_data),
            is_keyframe,
            width: self.width,
            height: self.height,
        })
    }

    fn encode_bgra_444(&mut self, data: &[u8], width: u32, height: u32, stride: usize) -> Result<Avc444EncodedFrame> {
        // Single encoder session, sequential: main then aux 1 µs later on the real-time axis
        // (session bitrate is 2× for this, see `session_bitrate`).
        let (main_pts, duration) = self.next_pts();
        // Force IDR on both streams when requested
        let frame_props = self.make_force_keyframe_props();

        let bufs = self.yuv444_buf.as_mut()
            .ok_or_else(|| anyhow::anyhow!("AVC444 not enabled: no YUV444 buffers"))?;

        let w = self.width;
        let h = self.height;

        // Step 1: BGRA → YUV444 written with the encoder (align16) row stride so the split
        // below — which reads with that stride — sees rows where it expects them.
        crate::yuv444_split::bgra_to_yuv444_strided(
            data, width, height, stride, w as usize,
            &mut bufs.y444, &mut bufs.u444, &mut bufs.v444,
        );
        // Main view = standard YUV420, aux view = chroma compensation
        crate::yuv444_split::yuv444_split_to_yuv420(
            &bufs.y444, &bufs.u444, &bufs.v444,
            w, h,
            &mut bufs.main_view, &mut bufs.aux_view,
        );
        let aux_unchanged = bufs.aux_unchanged();

        // Step 2: Encode main view — standard YUV420 from B-area split
        let main_pb = PixelBufferGuard(Self::create_nv12_from_session_pool(
            self.session, w, h,
            &bufs.main_view.y, &bufs.main_view.u, &bufs.main_view.v,
        )?);
        let (main_nal, main_keyframe) = Self::encode_session_frame(
            self.session, &self.callback_ctx, main_pb.0, main_pts, duration, self.frame_count,
            frame_props.0,
        )?;
        drop(main_pb);
        self.frame_count += 1;
        let mut dropped = main_nal.is_empty();
        let mut aux_dropped = false;

        // Step 3: Encode aux view — chroma compensation, same encoder (coherent refs).
        // Skipped when the aux planes are byte-identical to the last aux the client got
        // (LC=LUMA on the wire); an IDR always re-sends it. Force IDR on aux too if main
        // was forced, to keep both streams in sync.
        let aux_view = if main_keyframe || !aux_unchanged {
            let aux_pts = CMTime::make(main_pts.value + 1, 1_000_000);
            self.last_pts_us = aux_pts.value;
            let aux_pb = PixelBufferGuard(Self::create_nv12_from_session_pool(
                self.session, w, h,
                &bufs.aux_view.y, &bufs.aux_view.u, &bufs.aux_view.v,
            )?);
            let (aux_nal, aux_keyframe) = Self::encode_session_frame(
                self.session, &self.callback_ctx, aux_pb.0, aux_pts, duration, self.frame_count,
                frame_props.0,
            )?;
            drop(aux_pb);
            self.frame_count += 1;
            // Empty NAL = VT dropped main or aux: the frame never reaches the client.
            bufs.prev_aux_valid = !aux_nal.is_empty() && !main_nal.is_empty();
            std::mem::swap(&mut bufs.aux_view, &mut bufs.prev_aux);
            aux_dropped = aux_nal.is_empty();
            dropped |= aux_dropped;
            // Dropped aux goes out as LC=LUMA (`None`), never as an empty aux stream.
            (!aux_nal.is_empty()).then(|| EncodedFrame {
                data: Bytes::from(aux_nal),
                is_keyframe: aux_keyframe,
                width: w, height: h,
            })
        } else {
            None
        };
        drop(frame_props);
        // Main dropped but aux encoded: the aux is in the DPB yet never reaches the client,
        // so later P frames would reference it. Next encode starts a fresh IDR.
        if main_nal.is_empty() && aux_view.is_some() {
            self.pending_force_keyframe = true;
        }
        self.adapt_rate_limits(dropped);

        tracing::debug!(
            frame = self.frame_count,
            main_bytes = main_nal.len(),
            aux_bytes = aux_view.as_ref().map_or(0, |a| a.data.len()),
            aux_dropped,
            aux_skipped = aux_view.is_none(),
            "AVC444 dual-stream encode"
        );

        Ok(Avc444EncodedFrame {
            main_view: EncodedFrame {
                data: Bytes::from(main_nal),
                is_keyframe: main_keyframe,
                width: w, height: h,
            },
            aux_view,
            aux_dropped,
        })
    }

    fn set_frame_rate(&mut self, fps: u32) {
        // Keep the per-frame rate budget and PTS duration in step with capture.
        // Otherwise at 20 fps VT still budgets each frame for a 60 fps stream.
        if self.fps == fps as f32 { return; }
        let status = unsafe {
            Self::set_num(self.session, kVTCompressionPropertyKey_ExpectedFrameRate, cf_f64(fps as f64))
        };
        if status != 0 {
            warn_limited!(status, "VT rejected live frame rate");
            return;
        }
        self.fps = fps as f32;
        self.update_qp_ceiling(false);
        unsafe {
            Self::set_num(self.session, kVTCompressionPropertyKey_MaxKeyFrameInterval, cf_i32(fps as i32 * 10));
        }
    }

    fn set_bitrate(&mut self, bitrate_bps: u32) {
        let bps = Self::session_bitrate(bitrate_bps, self.mode_444);
        if bps == self.session_bps {
            return;
        }
        if let Err(e) = unsafe { Self::apply_bitrate(self.session, bps) } {
            warn_limited!("VideoToolbox bitrate update failed: {e}");
            return;
        }
        self.session_bps = bps;
        self.update_qp_ceiling(false);
        self.short_window = false;
        tracing::debug!(bitrate_mbps = bitrate_bps as f64 / 1_000_000.0, session_mbps = bps as f64 / 1_000_000.0, "VideoToolbox bitrate updated");
    }

    fn force_keyframe(&mut self) {
        self.pending_force_keyframe = true;
    }

    fn supports_444(&self) -> bool {
        self.mode_444
    }

    fn supports_pixel_buffer(&self) -> bool { true }
}

impl Drop for VtEncoder {
    fn drop(&mut self) {
        unsafe {
            VTCompressionSessionInvalidate(self.session);
            CFRelease(self.session);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 4×4 I420 → NV12 UV with a destination stride wider than 2*uv_w: cells interleave
    /// `[u, v]`, padding bytes stay untouched.
    #[test]
    fn interleave_uv_rows_with_padding() {
        let u = [1u8, 2, 3, 4];
        let v = [11u8, 12, 13, 14];
        let mut dst = [0xAAu8; 2 * 6]; // 2 rows, bpr 6 (> 2*2)
        interleave_uv(&mut dst, 6, &u, &v, 2);
        assert_eq!(dst, [1, 11, 2, 12, 0xAA, 0xAA, 3, 13, 4, 14, 0xAA, 0xAA]);
    }

    /// profile_idc of the first SPS in an Annex B stream (66 Baseline / 77 Main / 100 High)
    fn sps_profile_idc(annex_b: &[u8]) -> Option<u8> {
        annex_b.windows(5)
            .position(|w| w[..4] == [0, 0, 0, 1] && w[4] & 0x1F == 7)
            .map(|i| annex_b[i + 5])
    }

    fn gradient_bgra(w: usize, h: usize) -> Vec<u8> {
        let mut bgra = vec![0u8; w * h * 4];
        for row in 0..h {
            for col in 0..w {
                let p = (row * w + col) * 4;
                bgra[p] = (col % 256) as u8;
                bgra[p + 1] = (row % 256) as u8;
                bgra[p + 2] = ((col ^ row) % 256) as u8;
                bgra[p + 3] = 255;
            }
        }
        bgra
    }

    /// O3/B2 on real hardware: the session must come up (High profile preferred), produce
    /// non-empty frames under low-latency RC, and accept odd-sized BGRA input.
    #[test]
    fn vt_session_profile_and_odd_size_encode() {
        let (ew, eh) = (1280u32, 720u32);
        let mut enc = VtEncoder::new(ew, eh, 30.0, 8_000_000, false, crate::DEFAULT_MAX_QP).expect("VT session");
        let bgra = gradient_bgra(ew as usize, eh as usize);
        let stride = ew as usize * 4;

        let first = enc.encode_bgra(&bgra, ew, eh, stride).unwrap();
        assert!(first.is_keyframe && !first.data.is_empty(), "first frame must be a non-empty IDR");
        let idc = sps_profile_idc(&first.data).expect("SPS present on IDR");
        println!("VT accepted profile: {} (SPS profile_idc={idc})", enc.profile);
        let expected_idc = match enc.profile { "High" => 100, "Main" => 77, _ => 66 };
        assert_eq!(idc, expected_idc, "SPS profile_idc must match the accepted profile");

        let mut empty = 0;
        for _ in 0..30 {
            if enc.encode_bgra(&bgra, ew, eh, stride).unwrap().data.is_empty() { empty += 1; }
        }
        assert_eq!(empty, 0, "{empty}/30 frames came back empty (null sample buffer)");

        // B2: odd width/height must not error and must yield data
        let odd = enc.encode_bgra(&bgra, ew - 1, eh - 1, stride).unwrap();
        assert!(!odd.data.is_empty());
    }

    /// AVC444: an unchanged aux view is not re-encoded (LC=LUMA); a chroma change or an IDR
    /// brings it back. Needs a real VT session.
    #[test]
    fn vt_avc444_skips_unchanged_aux_view() {
        let (w, h) = (1280u32, 720u32);
        let mut enc = VtEncoder::new(w, h, 30.0, 8_000_000, true, crate::DEFAULT_MAX_QP).expect("VT session");
        let mut bgra = gradient_bgra(w as usize, h as usize);
        let stride = w as usize * 4;

        let first = enc.encode_bgra_444(&bgra, w, h, stride).unwrap();
        assert!(first.main_view.is_keyframe && !first.main_view.data.is_empty());
        assert!(first.aux_view.is_some(), "IDR frame must carry the aux view");

        let same = enc.encode_bgra_444(&bgra, w, h, stride).unwrap();
        assert!(!same.main_view.data.is_empty());
        assert!(same.aux_view.is_none(), "identical frame must skip the aux view");

        // Repaint a 64×64 block pure red: chroma (and thus the aux planes) change.
        for row in 100..164 {
            for col in 200..264 {
                let p = (row * w as usize + col) * 4;
                bgra[p..p + 4].copy_from_slice(&[0, 0, 255, 255]);
            }
        }
        let changed = enc.encode_bgra_444(&bgra, w, h, stride).unwrap();
        assert!(changed.aux_view.is_some(), "chroma change must re-encode the aux view");
        assert!(enc.encode_bgra_444(&bgra, w, h, stride).unwrap().aux_view.is_none());

        enc.force_keyframe();
        let idr = enc.encode_bgra_444(&bgra, w, h, stride).unwrap();
        assert!(idr.main_view.is_keyframe, "forced keyframe");
        assert!(idr.aux_view.is_some(), "IDR must re-send the aux view even if unchanged");
        // A view the client never got cannot serve as the LUMA-only reference.
        enc.yuv444_buf.as_mut().unwrap().prev_aux_valid = false;
        assert!(!enc.yuv444_buf.as_ref().unwrap().aux_unchanged());
        assert!(enc.encode_bgra_444(&bgra, w, h, stride).unwrap().aux_view.is_some(),
                "invalid prev_aux must force the aux view back");
    }

    /// Two consecutive VT drops switch DataRateLimits to the 1 s window alone (VT must accept
    /// the 2-element form live); the next delivered frame restores the 100 ms cap. A same-value
    /// `set_bitrate` is a no-op, a new value re-installs the 4-element limits.
    #[test]
    fn vt_drop_recovery_switches_rate_limit_window() {
        let mut enc = VtEncoder::new(640, 360, 30.0, 4_000_000, false, crate::DEFAULT_MAX_QP).expect("VT session");
        enc.adapt_rate_limits(true);
        assert!(!enc.short_window && enc.consecutive_drops == 1, "one drop is noise");
        enc.adapt_rate_limits(true);
        assert!(enc.short_window && enc.consecutive_drops == 2);
        enc.adapt_rate_limits(true);
        assert!(enc.short_window, "stays short while drops continue");
        enc.adapt_rate_limits(false);
        assert!(!enc.short_window && enc.consecutive_drops == 0, "delivered frame restores 4-element limits");

        enc.adapt_rate_limits(true);
        enc.adapt_rate_limits(true);
        assert!(enc.short_window);
        enc.set_bitrate(4_000_000);
        assert!(enc.short_window, "same bitrate must be a no-op");
        enc.set_bitrate(6_000_000);
        assert!(!enc.short_window && enc.session_bps == 6_000_000);

        // The session still encodes after the limit juggling.
        let bgra = gradient_bgra(640, 360);
        assert!(!enc.encode_bgra(&bgra, 640, 360, 640 * 4).unwrap().data.is_empty());
    }

    /// Capture sizes must produce an IDR, including unaligned 1080p, ordinary 4K,
    /// and sizes/rates above Level 5.2 that previously returned empty frames.
    /// Decode within the test decoder's supported levels to check for unwanted scaling.
    /// Skips (prints why) when no hardware encoder exists.
    #[test]
    fn vt_zero_copy_pixel_buffer_decodes_to_visible_size() {
        use openh264::formats::YUVSource;
        for (w, h, fps, bitrate) in [
            (1920u32, 1080u32, 30.0, 8_000_000),
            (3840, 2160, 60.0, 32_000_000),
            (3840, 2560, 60.0, 32_000_000),
            (4096, 2304, 60.0, 32_000_000),
            (5120, 2880, 60.0, 32_000_000),
        ] {
            let mut enc = match crate::create_encoder(crate::EncoderConfig {
                width: w, height: h, fps, quality: crate::Quality::Balanced,
                pref: crate::EncoderPreference::Hardware, mode_444: false, bitrate, max_qp: crate::DEFAULT_MAX_QP,
            }) {
                Ok(e) if e.supports_pixel_buffer() => e,
                _ => { println!("skip: no VideoToolbox hardware encoder available"); return; }
            };

            // NV12 buffer at the capture size, top half white / bottom half black.
            let pb = unsafe {
                let mut pb: CVPixelBufferRef = std::ptr::null_mut();
                let st = CVPixelBufferCreate(std::ptr::null(), w as usize, h as usize, K_CV_PIXEL_FORMAT_NV12, std::ptr::null(), &mut pb);
                assert_eq!(st, 0, "CVPixelBufferCreate failed");
                CVPixelBufferLockBaseAddress(pb, 0);
                let y = CVPixelBufferGetBaseAddressOfPlane(pb, 0) as *mut u8;
                let y_bpr = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
                let uv = CVPixelBufferGetBaseAddressOfPlane(pb, 1) as *mut u8;
                let uv_bpr = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
                for row in 0..h as usize {
                    std::ptr::write_bytes(y.add(row * y_bpr), if row < h as usize / 2 { 235 } else { 16 }, w as usize);
                }
                for row in 0..h as usize / 2 {
                    std::ptr::write_bytes(uv.add(row * uv_bpr), 128, w as usize);
                }
                CVPixelBufferUnlockBaseAddress(pb, 0);
                pb
            };

            let encoded = enc.encode_pixel_buffer(pb as *mut c_void, true).expect("encode_pixel_buffer");
            if (w, h) == (3840, 2160) {
                // Two in-flight frames must not overwrite each other's completion.
                let (tx, rx) = std::sync::mpsc::channel();
                for index in 0..2 {
                    let tx = tx.clone();
                    enc.submit_pixel_buffer(pb, false, Box::new(move |frame| {
                        let _ = tx.send((index, frame));
                    })).unwrap();
                }
                let wait = std::time::Duration::from_secs(2);
                for index in 0..2 {
                    let (received, frame) = rx.recv_timeout(wait).expect("missing VT callback");
                    assert_eq!(received, index);
                    assert!(!frame.data.is_empty());
                }
                enc.set_bitrate(2_000_000);
                enc.set_frame_rate(20);
                enc.submit_pixel_buffer(pb, true, Box::new(move |frame| {
                    let _ = tx.send((2, frame));
                })).unwrap();
                let (_, restart) = rx.recv_timeout(wait).unwrap();
                assert!(restart.is_keyframe && !restart.data.is_empty(), "bitrate and FPS changes must preserve forced IDRs");
            }
            unsafe { CVPixelBufferRelease(pb); }
            assert!(encoded.is_keyframe && !encoded.data.is_empty(), "first zero-copy frame must be a non-empty IDR");
            assert_eq!((encoded.width, encoded.height), (w, h), "encoded dimensions must preserve the capture size");
            let sps = encoded.data.windows(5)
                .position(|nal| nal[..4] == [0, 0, 0, 1] && nal[4] & 0x1F == 7)
                .expect("SPS on IDR");
            let level = encoded.data[sps + 7];
            println!("encoded {w}x{h}@{fps}: {} bytes, H.264 level {level}", encoded.data.len());
            // OpenH264's decoder rejects SPS levels above 5.2 before decoding.
            // Such streams require a decoder that supports Level 6 or later.
            if level > 52 {
                continue;
            }

            let mut dec = openh264::decoder::Decoder::new().expect("OpenH264 decoder");
            let pic = dec.decode(&encoded.data).expect("decode").expect("IDR must yield a picture");
            let (dw, dh) = pic.dimensions();
            let (ys, _, _) = pic.strides();
            let y = pic.y();
            let first_dark = (0..dh).find(|&r| y[r * ys + 100] < 128);
            println!("input {w}x{h}@{fps} NV12 -> encoded.{{width,height}}={}x{}, decoded {dw}x{dh}, {} bytes, white/black edge at row {first_dark:?} (source: {})",
                     encoded.width, encoded.height, encoded.data.len(), h / 2);
            assert_eq!((dw as u32, dh as u32), (w, h), "decoded size must equal the visible capture size");
            assert_eq!((encoded.width, encoded.height), (w, h), "encoded.width/height must report the visible size");

            // Pattern survives unscaled: edge where the source put it, bottom rows (incl. the last 8) dark.
            assert_eq!(first_dark, Some(h as usize / 2), "white/black edge moved: VT scaled the frame");
            assert!(y[10 * ys + 100] > 200, "top must be white, got {}", y[10 * ys + 100]);
            assert!(y[(dh - 4) * ys + 100] < 60, "bottom must be black, got {}", y[(dh - 4) * ys + 100]);
        }
    }
}
