use crate::video::types::{checkout_frame_buffer, RawFrame, VideoFormat};
use anyhow::{anyhow, Context, Result};
use std::ffi::{c_void, CString};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
    Arc, OnceLock,
};
use std::thread;
use std::time::{Duration, Instant};

const VIDEO_OPEN_ATTEMPTS: u8 = 3;
const VIDEO_OPEN_RETRY_DELAY: Duration = Duration::from_millis(250);
const VIDEO_RECONNECT_DELAY: Duration = Duration::from_millis(100);
const VIDEO_READ_RETRY_DELAY: Duration = Duration::from_millis(1);
const VIDEO_STALL_TIMEOUT: Duration = Duration::from_secs(2);
const VIDEO_RECOVERY_TIMEOUT: Duration = Duration::from_secs(6);
const MONOTONIC_BASE_OFFSET_NS: u64 = 3_600 * 1_000_000_000;

pub(crate) fn monotonic_nanos() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let epoch = EPOCH.get_or_init(Instant::now);
    let elapsed_ns = epoch.elapsed().as_nanos().min(u64::MAX as u128) as u64;
    MONOTONIC_BASE_OFFSET_NS.saturating_add(elapsed_ns)
}

#[derive(Debug)]
pub enum VideoThreadEvent {
    Started,
    Failed(String),
    Stopped,
}

pub struct VideoThreadConfig {
    pub queue_drops: Arc<AtomicU64>,
    pub device: String,
    pub format: VideoFormat,
    pub resolution: (u32, u32),
    pub framerate: u32,
    pub scaler_filter: Arc<AtomicU8>,
    pub color_range: Arc<AtomicU8>,
    pub allow_hwdec: bool,
    pub stop_requested: Arc<AtomicBool>,
    pub request_repaint: Arc<dyn Fn() + Send + Sync>,
}

struct VideoInterruptState {
    stop_requested: Arc<AtomicBool>,
    last_progress_ns: AtomicU64,
}

struct VideoFrameProgress {
    last_frame_at: Instant,
    session_started_at: Instant,
}

impl VideoFrameProgress {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            last_frame_at: now,
            session_started_at: now,
        }
    }

    fn mark_session_started(&mut self) {
        self.session_started_at = Instant::now();
    }

    fn mark_frame(&mut self) {
        self.last_frame_at = Instant::now();
    }

    /// Returns `true` when the current capture session has gone `session_timeout` without
    /// decoded frames (measuring from session start after a reopen so the first stalled read
    /// doesn't immediately abort) or when total stall time hits `total_timeout`.
    fn session_stalled(&self, session_timeout: Duration, total_timeout: Duration) -> bool {
        self.last_frame_at.max(self.session_started_at).elapsed() >= session_timeout
            || self.last_frame_at.elapsed() >= total_timeout
    }

    fn ensure_session_progress(
        &self,
        session_timeout: Duration,
        total_timeout: Duration,
    ) -> Result<()> {
        if self.session_stalled(session_timeout, total_timeout) {
            return Err(anyhow!(
                "Video input produced no decoded frames for {:?}",
                session_timeout
            ));
        }
        Ok(())
    }

    fn stalled_for(&self, timeout: Duration) -> bool {
        self.last_frame_at.elapsed() >= timeout
    }
}

impl VideoInterruptState {
    fn new(stop_requested: Arc<AtomicBool>) -> Self {
        Self {
            stop_requested,
            last_progress_ns: AtomicU64::new(monotonic_nanos()),
        }
    }

    fn mark_progress(&self) {
        self.last_progress_ns
            .store(monotonic_nanos(), Ordering::Relaxed);
    }

    fn timed_out(&self) -> bool {
        let last_ns = self.last_progress_ns.load(Ordering::Relaxed);
        monotonic_nanos().saturating_sub(last_ns) >= VIDEO_STALL_TIMEOUT.as_nanos() as u64
    }
}

unsafe extern "C" fn video_interrupt_callback(opaque: *mut c_void) -> libc::c_int {
    let state = unsafe { &*(opaque as *const VideoInterruptState) };
    (state.stop_requested.load(Ordering::Relaxed) || state.timed_out()) as libc::c_int
}

pub(crate) fn renderable_pixel_format(
    format: ffmpeg_next::format::Pixel,
) -> ffmpeg_next::format::Pixel {
    use ffmpeg_next::format::Pixel;

    match format {
        Pixel::YUV422P | Pixel::YUV420P | Pixel::YUVJ422P | Pixel::YUVJ420P | Pixel::YUYV422 => {
            format
        }
        _ => Pixel::YUV420P,
    }
}

fn plane_tight_row_bytes(frame: &ffmpeg_next::frame::Video, plane: usize) -> Result<usize> {
    use ffmpeg_next::format::Pixel;

    match frame.format() {
        Pixel::YUYV422 if plane == 0 => Ok(frame.width() as usize * 2),
        Pixel::YUV422P | Pixel::YUV420P | Pixel::YUVJ422P | Pixel::YUVJ420P => {
            Ok(frame.plane_width(plane) as usize)
        }
        other => Err(anyhow!("Unsupported normalized pixel format: {:?}", other)),
    }
}

struct StridedPlaneLayout {
    plane: usize,
    row_bytes: usize,
    row_count: usize,
    stride: usize,
}

fn frame_tight_byte_len(frame: &ffmpeg_next::frame::Video) -> Result<usize> {
    (0..frame.planes()).try_fold(0usize, |acc, plane| {
        let row_bytes = plane_tight_row_bytes(frame, plane)?;
        let row_count = frame.plane_height(plane) as usize;
        Ok(acc + row_bytes * row_count)
    })
}

fn copy_strided_rows(src: &[u8], dst: &mut [u8], layout: StridedPlaneLayout) -> Result<()> {
    for row in 0..layout.row_count {
        let start = row * layout.stride;
        let end = start + layout.row_bytes;
        let row_data = src.get(start..end).ok_or_else(|| {
            anyhow!(
                "Plane {} row {} is out of bounds: {}..{} of {}",
                layout.plane,
                row,
                start,
                end,
                src.len()
            )
        })?;
        let dst_start = row * layout.row_bytes;
        dst[dst_start..dst_start + layout.row_bytes].copy_from_slice(row_data);
    }
    Ok(())
}

fn copy_contiguous_plane(src: &[u8], dst: &mut [u8], plane: usize) -> Result<()> {
    let plane_bytes = dst.len();
    let slice = src.get(..plane_bytes).ok_or_else(|| {
        anyhow!(
            "Plane {plane} tight slice is out of bounds: 0..{plane_bytes} of {}",
            src.len()
        )
    })?;
    dst.copy_from_slice(slice);
    Ok(())
}

fn copy_plane_tightly(
    frame: &ffmpeg_next::frame::Video,
    plane: usize,
    dst: &mut [u8],
) -> Result<usize> {
    let row_bytes = plane_tight_row_bytes(frame, plane)?;
    let row_count = frame.plane_height(plane) as usize;
    let plane_bytes = row_bytes * row_count;
    if plane_bytes == 0 {
        return Ok(0);
    }
    let stride = frame.stride(plane);
    let plane_data = frame.data(plane);
    if row_bytes > stride {
        return Err(anyhow!(
            "Plane {plane} row width {row_bytes} exceeds stride {stride}"
        ));
    }
    if stride == row_bytes {
        copy_contiguous_plane(plane_data, &mut dst[..plane_bytes], plane)?;
        return Ok(plane_bytes);
    }
    let layout = StridedPlaneLayout {
        plane,
        row_bytes,
        row_count,
        stride,
    };
    copy_strided_rows(plane_data, &mut dst[..plane_bytes], layout)?;
    Ok(plane_bytes)
}

pub(crate) fn copy_frame_tightly(frame: &ffmpeg_next::frame::Video) -> Result<Vec<u8>> {
    let total_bytes = frame_tight_byte_len(frame)?;
    let mut data = checkout_frame_buffer(total_bytes);
    let mut write_offset = 0usize;
    for plane in 0..frame.planes() {
        write_offset += copy_plane_tightly(frame, plane, &mut data[write_offset..])?;
    }
    Ok(data)
}

#[inline]
fn deinterleave_uv_slice(uv_src: &[u8], u_dst: &mut [u8], v_dst: &mut [u8]) {
    let (uv_chunks, uv_rem) = uv_src.as_chunks::<32>();
    let (u_chunks, u_rem) = u_dst.as_chunks_mut::<16>();
    let (v_chunks, v_rem) = v_dst.as_chunks_mut::<16>();

    for ((uv, u_out), v_out) in uv_chunks.iter().zip(u_chunks).zip(v_chunks) {
        for i in 0..16 {
            u_out[i] = uv[i * 2];
            v_out[i] = uv[i * 2 + 1];
        }
    }

    for (i, pair) in uv_rem.as_chunks::<2>().0.iter().enumerate() {
        u_rem[i] = pair[0];
        v_rem[i] = pair[1];
    }
}

struct Nv12Layout {
    y_width: usize,
    y_height: usize,
    c_width: usize,
    c_height: usize,
    y_stride: usize,
    uv_stride: usize,
}

impl Nv12Layout {
    fn from_frame(frame: &ffmpeg_next::frame::Video) -> Result<Self> {
        if frame.format() != ffmpeg_next::format::Pixel::NV12 {
            return Err(anyhow!("Expected NV12 frame, got {:?}", frame.format()));
        }
        let y_width = frame.width() as usize;
        let y_height = frame.height() as usize;
        let c_width = frame.plane_width(1) as usize;
        let c_height = frame.plane_height(1) as usize;
        let y_stride = frame.stride(0);
        let uv_stride = frame.stride(1);
        if y_width > y_stride {
            return Err(anyhow!(
                "NV12 Y row width {y_width} exceeds stride {y_stride}"
            ));
        }
        if c_width * 2 > uv_stride {
            return Err(anyhow!(
                "NV12 UV row bytes {} exceeds stride {uv_stride}",
                c_width * 2
            ));
        }
        Ok(Self {
            y_width,
            y_height,
            c_width,
            c_height,
            y_stride,
            uv_stride,
        })
    }

    fn y_bytes(&self) -> usize {
        self.y_width * self.y_height
    }

    fn c_bytes(&self) -> usize {
        self.c_width * self.c_height
    }
}

fn copy_nv12_luma_plane(y_plane: &[u8], y_dst: &mut [u8], layout: &Nv12Layout) -> Result<()> {
    let y_bytes = layout.y_bytes();
    if y_bytes == 0 {
        return Ok(());
    }
    if layout.y_stride == layout.y_width {
        let src = y_plane
            .get(..y_bytes)
            .ok_or_else(|| anyhow!("NV12 Y plane out of bounds"))?;
        y_dst.copy_from_slice(src);
        return Ok(());
    }
    for row in 0..layout.y_height {
        let start = row * layout.y_stride;
        let src = y_plane
            .get(start..start + layout.y_width)
            .ok_or_else(|| anyhow!("NV12 Y row {row} out of bounds"))?;
        let dst_start = row * layout.y_width;
        y_dst[dst_start..dst_start + layout.y_width].copy_from_slice(src);
    }
    Ok(())
}

fn copy_nv12_chroma_plane(
    uv_plane: &[u8],
    u_dst: &mut [u8],
    v_dst: &mut [u8],
    layout: &Nv12Layout,
) -> Result<()> {
    let c_bytes = layout.c_bytes();
    if c_bytes == 0 {
        return Ok(());
    }
    let uv_row_bytes = layout.c_width * 2;
    if layout.uv_stride == uv_row_bytes {
        let src = uv_plane
            .get(..c_bytes * 2)
            .ok_or_else(|| anyhow!("NV12 UV plane out of bounds"))?;
        deinterleave_uv_slice(src, u_dst, v_dst);
        return Ok(());
    }
    for row in 0..layout.c_height {
        let start = row * layout.uv_stride;
        let src = uv_plane
            .get(start..start + uv_row_bytes)
            .ok_or_else(|| anyhow!("NV12 UV row {row} out of bounds"))?;
        let dst_start = row * layout.c_width;
        deinterleave_uv_slice(
            src,
            &mut u_dst[dst_start..dst_start + layout.c_width],
            &mut v_dst[dst_start..dst_start + layout.c_width],
        );
    }
    Ok(())
}

/// Converts a hardware-transferred `NV12` video frame (`Y` + interleaved `UV`) directly into a
/// pooled contiguous `YUV420P` byte buffer without invoking `libswscale`.
pub(crate) fn copy_nv12_to_yuv420p_tightly(frame: &ffmpeg_next::frame::Video) -> Result<Vec<u8>> {
    let layout = Nv12Layout::from_frame(frame)?;
    let y_bytes = layout.y_bytes();
    let c_bytes = layout.c_bytes();
    let mut data = checkout_frame_buffer(y_bytes + 2 * c_bytes);
    let (y_dst, uv_dst) = data.split_at_mut(y_bytes);
    let (u_dst, v_dst) = uv_dst.split_at_mut(c_bytes);
    copy_nv12_luma_plane(frame.data(0), y_dst, &layout)?;
    copy_nv12_chroma_plane(frame.data(1), u_dst, v_dst, &layout)?;
    Ok(data)
}

pub(crate) fn normalize_v4l2_input_format(fourcc: &str) -> String {
    let lower = fourcc.trim_end_matches('\0').to_lowercase();
    match lower.as_str() {
        "yuyv" => "yuyv422".to_string(),
        "mjpg" => "mjpeg".to_string(),
        _ => lower,
    }
}

pub(crate) fn setup_v4l2_ffmpeg_options(
    format: &VideoFormat,
    resolution: (u32, u32),
    framerate: u32,
    include_capture_pixel_and_range_defaults: bool,
) -> (String, ffmpeg_next::Dictionary<'static>) {
    let pixel_format_str = normalize_v4l2_input_format(&format.fourcc);
    let mut ffmpeg_options = ffmpeg_next::Dictionary::new();
    if resolution.0 > 0 && resolution.1 > 0 {
        ffmpeg_options.set("video_size", &format!("{}x{}", resolution.0, resolution.1));
    }
    if framerate > 0 {
        ffmpeg_options.set("framerate", &framerate.to_string());
    }
    if !pixel_format_str.is_empty() && pixel_format_str != "unkn" {
        ffmpeg_options.set("input_format", &pixel_format_str);
    }
    if include_capture_pixel_and_range_defaults && pixel_format_str != "h264" {
        ffmpeg_options.set("fflags", "nobuffer+discardcorrupt");
        ffmpeg_options.set("analyzeduration", "100000");
    } else {
        // Do NOT set `nobuffer` in `fflags` for H.264/webcam streams: if `avformat_find_stream_info`
        // runs, `nobuffer` discards the initial probed packet (which on hardware H.264 V4L2 devices
        // contains the only IDR keyframe + SPS/PPS for an entire GOP).
        ffmpeg_options.set("fflags", "discardcorrupt");
        ffmpeg_options.set("analyzeduration", "0");
    }
    ffmpeg_options.set("probesize", "32");
    if include_capture_pixel_and_range_defaults {
        ffmpeg_options.set("pixel_format", &pixel_format_str);
        ffmpeg_options.set("color_range", "pc");
    }
    (pixel_format_str, ffmpeg_options)
}

fn setup_ffmpeg_options(
    format: &VideoFormat,
    resolution: (u32, u32),
    framerate: u32,
) -> (String, ffmpeg_next::Dictionary<'_>) {
    setup_v4l2_ffmpeg_options(format, resolution, framerate, true)
}

pub(crate) fn should_skip_v4l2_packet(
    packet: &ffmpeg_next::Packet,
    video_stream_index: usize,
) -> bool {
    // When V4L2 dequeues a partial or corrupted mmap buffer (such as the initial partial scanout
    // frame right after `VIDIOC_STREAMON`), FFmpeg's `mmap_read_frame` logs
    // "Dequeued v4l2 buffer contains corrupted data" and zeroes `pkt->size` while leaving
    // `pkt->data` non-null without setting `AV_PKT_FLAG_CORRUPT`. Passing such a 0-byte packet to
    // `avcodec_send_packet` either fails with `EINVAL` (when `data != NULL`) or puts the decoder
    // into EOF draining mode (when `data == NULL`).
    packet.stream() != video_stream_index
        || packet.is_corrupt()
        || packet.size() == 0
        || packet.data().is_none_or(|d| d.is_empty())
}

pub(crate) unsafe fn v4l2_context_needs_stream_info(
    context: *const ffmpeg_next::sys::AVFormatContext,
) -> bool {
    if context.is_null() {
        return true;
    }
    let nb_streams = unsafe { (*context).nb_streams as usize };
    let streams_ptr = unsafe { (*context).streams };
    if nb_streams == 0 || streams_ptr.is_null() {
        return true;
    }
    let streams = unsafe { std::slice::from_raw_parts(streams_ptr, nb_streams) };
    !streams.iter().any(|&st| {
        if st.is_null() {
            return false;
        }
        let codecpar = unsafe { (*st).codecpar };
        if codecpar.is_null() {
            return false;
        }
        let codec_type = unsafe { (*codecpar).codec_type };
        let codec_id = unsafe { (*codecpar).codec_id };
        let width = unsafe { (*codecpar).width };
        let height = unsafe { (*codecpar).height };
        codec_type == ffmpeg_next::sys::AVMediaType::AVMEDIA_TYPE_VIDEO
            && codec_id == ffmpeg_next::sys::AVCodecID::AV_CODEC_ID_H264
            && width > 0
            && height > 0
    })
}

pub(crate) unsafe fn probe_v4l2_stream_info_if_needed(
    context: *mut ffmpeg_next::sys::AVFormatContext,
) -> std::result::Result<bool, ffmpeg_next::Error> {
    if unsafe { v4l2_context_needs_stream_info(context) } {
        let stream_info_result =
            unsafe { ffmpeg_next::sys::avformat_find_stream_info(context, std::ptr::null_mut()) };
        if stream_info_result < 0 {
            return Err(ffmpeg_next::Error::from(stream_info_result));
        }
        Ok(true)
    } else {
        Ok(false)
    }
}

pub(crate) struct NormalizedVideoFrame {
    pub width: u32,
    pub height: u32,
    pub format: ffmpeg_next::format::Pixel,
    pub data: Vec<u8>,
}

pub(crate) struct VideoFrameNormalizer {
    normalized: ffmpeg_next::frame::Video,
    scaler: Option<ffmpeg_next::software::scaling::context::Context>,
    active_scaler_filter: u8,
}

impl VideoFrameNormalizer {
    pub(crate) fn new(initial_scaler_filter: u8) -> Self {
        Self {
            normalized: ffmpeg_next::frame::Video::empty(),
            scaler: None,
            active_scaler_filter: initial_scaler_filter,
        }
    }

    #[cfg(test)]
    pub(crate) fn has_scaler(&self) -> bool {
        self.scaler.is_some()
    }

    fn needs_scaler_reinit(
        &self,
        decoded: &ffmpeg_next::frame::Video,
        output_format: ffmpeg_next::format::Pixel,
        desired_scaler_filter: u8,
    ) -> bool {
        self.active_scaler_filter != desired_scaler_filter
            || self.scaler.as_ref().is_none_or(|s| {
                s.input().format != decoded.format()
                    || s.input().width != decoded.width()
                    || s.input().height != decoded.height()
                    || s.output().format != output_format
                    || s.output().width != decoded.width()
                    || s.output().height != decoded.height()
            })
    }

    fn ensure_scaler(
        &mut self,
        decoded: &ffmpeg_next::frame::Video,
        output_format: ffmpeg_next::format::Pixel,
        desired_scaler_filter: u8,
    ) -> Result<()> {
        if self.needs_scaler_reinit(decoded, output_format, desired_scaler_filter) {
            let new_scaler = ffmpeg_next::software::scaling::context::Context::get(
                decoded.format(),
                decoded.width(),
                decoded.height(),
                output_format,
                decoded.width(),
                decoded.height(),
                crate::video::types::ScalerFilter::from_u8(desired_scaler_filter)
                    .into_ffmpeg_flag(),
            )
            .context("Failed to create software scaler for normalization")?;
            self.scaler = Some(new_scaler);
            self.active_scaler_filter = desired_scaler_filter;
        }
        Ok(())
    }

    fn scale_and_copy(
        &mut self,
        decoded: &ffmpeg_next::frame::Video,
        output_format: ffmpeg_next::format::Pixel,
        desired_scaler_filter: u8,
    ) -> Result<NormalizedVideoFrame> {
        self.ensure_scaler(decoded, output_format, desired_scaler_filter)?;
        self.scaler
            .as_mut()
            .expect("scaler initialized before frame normalization")
            .run(decoded, &mut self.normalized)
            .context("Failed to normalize video frame")?;
        let data = copy_frame_tightly(&self.normalized)?;
        Ok(NormalizedVideoFrame {
            width: self.normalized.width(),
            height: self.normalized.height(),
            format: self.normalized.format(),
            data,
        })
    }

    pub(crate) fn normalize(
        &mut self,
        decoded: &ffmpeg_next::frame::Video,
        desired_scaler_filter: u8,
    ) -> Result<Option<NormalizedVideoFrame>> {
        if decoded.width() == 0
            || decoded.height() == 0
            || decoded.format() == ffmpeg_next::format::Pixel::None
        {
            return Ok(None);
        }

        if decoded.format() == ffmpeg_next::format::Pixel::NV12 {
            return Ok(Some(NormalizedVideoFrame {
                width: decoded.width(),
                height: decoded.height(),
                format: ffmpeg_next::format::Pixel::YUV420P,
                data: copy_nv12_to_yuv420p_tightly(decoded)?,
            }));
        }

        let output_format = renderable_pixel_format(decoded.format());
        if decoded.format() == output_format {
            return Ok(Some(NormalizedVideoFrame {
                width: decoded.width(),
                height: decoded.height(),
                format: decoded.format(),
                data: copy_frame_tightly(decoded)?,
            }));
        }

        self.scale_and_copy(decoded, output_format, desired_scaler_filter)
            .map(Some)
    }
}

pub(crate) fn normalize_decoded_video_frame(
    decoded: &ffmpeg_next::frame::Video,
    normalizer: &mut VideoFrameNormalizer,
    desired_scaler_filter: u8,
) -> Result<Option<NormalizedVideoFrame>> {
    normalizer.normalize(decoded, desired_scaler_filter)
}

unsafe fn alloc_interruptible_input_context(
    interrupt_state: &VideoInterruptState,
) -> Result<*mut ffmpeg_next::sys::AVFormatContext> {
    let context = unsafe { ffmpeg_next::sys::avformat_alloc_context() };
    if context.is_null() {
        return Err(anyhow!("FFmpeg could not allocate an input context"));
    }
    unsafe {
        (*context).interrupt_callback = ffmpeg_next::sys::AVIOInterruptCB {
            callback: Some(video_interrupt_callback),
            opaque: interrupt_state as *const VideoInterruptState as *mut c_void,
        };
    }
    Ok(context)
}

fn open_video_input(
    device: &str,
    options: ffmpeg_next::Dictionary<'_>,
    interrupt_state: &VideoInterruptState,
) -> Result<ffmpeg_next::format::context::Input> {
    use ffmpeg_next::sys::{av_find_input_format, avformat_close_input, avformat_open_input};

    let is_v4l2_device = device.starts_with("/dev/video");
    let device = CString::new(device).context("Video device path contains a NUL byte")?;

    unsafe {
        let mut context = alloc_interruptible_input_context(interrupt_state)?;
        let input_fmt = if is_v4l2_device {
            av_find_input_format(c"v4l2".as_ptr())
        } else {
            std::ptr::null_mut()
        };
        let mut options_ptr = options.disown();
        let open_result =
            avformat_open_input(&mut context, device.as_ptr(), input_fmt, &mut options_ptr);
        drop(ffmpeg_next::Dictionary::own(options_ptr));

        if open_result < 0 {
            avformat_close_input(&mut context);
            return Err(ffmpeg_next::Error::from(open_result))
                .context("FFmpeg could not open the video input");
        }
        if let Err(err) = probe_v4l2_stream_info_if_needed(context) {
            avformat_close_input(&mut context);
            return Err(err).context("FFmpeg could not read video stream information");
        }
        Ok(ffmpeg_next::format::context::Input::wrap(context))
    }
}

enum PacketReadOutcome {
    Packet(ffmpeg_next::Packet),
    Retry,
    Stop,
}

enum SessionStep {
    Continue,
    Stop,
}

struct ActiveCaptureSession {
    // SAFETY: `ictx` MUST be declared before `interrupt_state` so FFmpeg closes the
    // input context (and stops invoking its `AVIOInterruptCB`) before the boxed
    // `VideoInterruptState` is freed.
    ictx: ffmpeg_next::format::context::Input,
    interrupt_state: Box<VideoInterruptState>,
    video_stream_index: usize,
    input_time_base: ffmpeg_next::Rational,
    replay_rate: crate::replay::config::Rate,
    decoder: crate::video::hwdec::VideoDecoderSession,
    normalizer: VideoFrameNormalizer,
    decoded: ffmpeg_next::frame::Video,
}

fn resolve_replay_rate(
    stream: &ffmpeg_next::Stream<'_>,
    fallback_fps: u32,
) -> crate::replay::config::Rate {
    let avg = stream.avg_frame_rate();
    let negotiated = if avg.numerator() > 0 && avg.denominator() > 0 {
        avg
    } else {
        stream.rate()
    };
    if negotiated.numerator() > 0 && negotiated.denominator() > 0 {
        crate::replay::config::Rate {
            num: negotiated.numerator() as u32,
            den: negotiated.denominator() as u32,
        }
        .normalized()
    } else {
        crate::replay::config::Rate::from_fps(fallback_fps)
    }
}

fn compute_capture_timestamp_us(
    decoded: &ffmpeg_next::frame::Video,
    input_time_base: ffmpeg_next::Rational,
) -> i64 {
    let now = crate::replay::now_us();
    decoded
        .timestamp()
        .map(|pts| unsafe {
            ffmpeg_next::sys::av_rescale_q(
                pts,
                input_time_base.into(),
                ffmpeg_next::Rational(1, 1_000_000).into(),
            )
        })
        .filter(|pts| now.abs_diff(*pts) < 10_000_000)
        .unwrap_or(now)
}

struct VideoCaptureLoop {
    frame_sender: crossbeam_channel::Sender<Arc<RawFrame>>,
    status_sender: crossbeam_channel::Sender<VideoThreadEvent>,
    config: VideoThreadConfig,
    started: bool,
    opened_device: bool,
    frame_progress: VideoFrameProgress,
}

impl VideoCaptureLoop {
    fn new(
        frame_sender: crossbeam_channel::Sender<Arc<RawFrame>>,
        status_sender: crossbeam_channel::Sender<VideoThreadEvent>,
        config: VideoThreadConfig,
    ) -> Self {
        Self {
            frame_sender,
            status_sender,
            config,
            started: false,
            opened_device: false,
            frame_progress: VideoFrameProgress::new(),
        }
    }

    fn run(&mut self) -> Result<()> {
        loop {
            let result = self.run_session();
            if self.config.stop_requested.load(Ordering::Relaxed) {
                return Ok(());
            }

            match result {
                Ok(()) => return Ok(()),
                Err(error) if !self.started && !self.opened_device => return Err(error),
                Err(error) if !self.frame_progress.stalled_for(VIDEO_RECOVERY_TIMEOUT) => {
                    tracing::warn!(error = %error, "Video capture stalled; reopening the device");
                    sleep_until_video_reconnect(&self.config.stop_requested);
                }
                Err(error) => {
                    return Err(error).context(format!(
                        "Video capture did not recover for {:?}",
                        VIDEO_RECOVERY_TIMEOUT
                    ));
                }
            }
        }
    }

    fn open_input_with_retries(
        &self,
        interrupt_state: &VideoInterruptState,
    ) -> Result<Option<ffmpeg_next::format::context::Input>> {
        let initial_range = self.config.color_range.load(Ordering::Relaxed);
        let mut open_attempt = 1;
        loop {
            interrupt_state.mark_progress();
            let (_pixel_format, mut ffmpeg_options) = setup_ffmpeg_options(
                &self.config.format,
                self.config.resolution,
                self.config.framerate,
            );
            ffmpeg_options.set("color_range", if initial_range == 1 { "tv" } else { "pc" });
            tracing::info!(
                device = %self.config.device,
                attempt = open_attempt,
                options = ?ffmpeg_options,
                "Starting FFmpeg with options"
            );
            match open_video_input(&self.config.device, ffmpeg_options, interrupt_state) {
                Ok(input) => return Ok(Some(input)),
                Err(_) if self.config.stop_requested.load(Ordering::Relaxed) => return Ok(None),
                Err(error) if open_attempt < VIDEO_OPEN_ATTEMPTS => {
                    tracing::warn!(
                        device = %self.config.device,
                        attempt = open_attempt,
                        error = %error,
                        "Failed to open video device; retrying"
                    );
                    open_attempt += 1;
                    thread::sleep(VIDEO_OPEN_RETRY_DELAY);
                }
                Err(error) => {
                    return Err(error).context("Failed to open input device with ffmpeg");
                }
            }
        }
    }

    fn open_session(&mut self) -> Result<Option<ActiveCaptureSession>> {
        let interrupt_state = Box::new(VideoInterruptState::new(Arc::clone(
            &self.config.stop_requested,
        )));
        let Some(ictx) = self.open_input_with_retries(&interrupt_state)? else {
            return Ok(None);
        };
        self.opened_device = true;

        let input = ictx
            .streams()
            .best(ffmpeg_next::media::Type::Video)
            .context("Could not find best video stream")?;
        let video_stream_index = input.index();
        let input_time_base = input.time_base();
        let replay_rate = resolve_replay_rate(&input, self.config.framerate);
        let decoder = crate::video::hwdec::VideoDecoderSession::open(
            input.parameters(),
            self.config.allow_hwdec,
        )
        .context("Failed to create video decoder")?;
        let initial_scaler = self.config.scaler_filter.load(Ordering::Relaxed);

        Ok(Some(ActiveCaptureSession {
            ictx,
            interrupt_state,
            video_stream_index,
            input_time_base,
            replay_rate,
            decoder,
            normalizer: VideoFrameNormalizer::new(initial_scaler),
            decoded: ffmpeg_next::frame::Video::empty(),
        }))
    }

    fn run_session(&mut self) -> Result<()> {
        let Some(mut session) = self.open_session()? else {
            return Ok(());
        };
        self.frame_progress.mark_session_started();
        while matches!(self.step_session(&mut session)?, SessionStep::Continue) {}
        Ok(())
    }

    fn read_next_packet(&self, session: &mut ActiveCaptureSession) -> Result<PacketReadOutcome> {
        session.interrupt_state.mark_progress();
        let mut packet = ffmpeg_next::Packet::empty();
        match packet.read(&mut session.ictx) {
            Ok(()) => Ok(PacketReadOutcome::Packet(packet)),
            Err(ffmpeg_next::Error::Eof) => Err(anyhow!("Video input reached end of stream")),
            Err(_) if self.config.stop_requested.load(Ordering::Relaxed) => {
                Ok(PacketReadOutcome::Stop)
            }
            Err(ffmpeg_next::Error::Other { errno }) if errno == libc::EAGAIN => {
                self.frame_progress
                    .ensure_session_progress(VIDEO_STALL_TIMEOUT, VIDEO_RECOVERY_TIMEOUT)?;
                thread::sleep(VIDEO_READ_RETRY_DELAY);
                Ok(PacketReadOutcome::Retry)
            }
            Err(error) => Err(error).context("Failed to read a video packet"),
        }
    }

    fn send_packet_or_check_stall(
        &self,
        session: &mut ActiveCaptureSession,
        packet: &ffmpeg_next::Packet,
    ) -> Result<bool> {
        let Err(error) = session.decoder.send_packet(packet) else {
            return Ok(true);
        };
        tracing::warn!(
            error = %error,
            packet_size = packet.size(),
            "Skipping video packet rejected by decoder"
        );
        if self
            .frame_progress
            .session_stalled(VIDEO_STALL_TIMEOUT, VIDEO_RECOVERY_TIMEOUT)
        {
            return Err(error).context("Failed to send packet to decoder");
        }
        Ok(false)
    }

    fn step_session(&mut self, session: &mut ActiveCaptureSession) -> Result<SessionStep> {
        if self.config.stop_requested.load(Ordering::Relaxed) {
            return Ok(SessionStep::Stop);
        }

        let packet = match self.read_next_packet(session)? {
            PacketReadOutcome::Packet(packet) => packet,
            PacketReadOutcome::Retry => return Ok(SessionStep::Continue),
            PacketReadOutcome::Stop => return Ok(SessionStep::Stop),
        };
        if should_skip_v4l2_packet(&packet, session.video_stream_index) {
            self.frame_progress
                .ensure_session_progress(VIDEO_STALL_TIMEOUT, VIDEO_RECOVERY_TIMEOUT)?;
            return Ok(SessionStep::Continue);
        }
        if !self.send_packet_or_check_stall(session, &packet)? {
            return Ok(SessionStep::Continue);
        }

        if matches!(self.drain_decoded_frames(session)?, SessionStep::Stop) {
            return Ok(SessionStep::Stop);
        }

        // Some failed capture devices continue dequeuing corrupt or empty packets. Packet I/O
        // is not useful progress: only a decoded frame proves that the stream is still alive.
        self.frame_progress
            .ensure_session_progress(VIDEO_STALL_TIMEOUT, VIDEO_RECOVERY_TIMEOUT)?;
        Ok(SessionStep::Continue)
    }

    fn emit_frame(&mut self, raw_frame: Arc<RawFrame>) -> SessionStep {
        match self.frame_sender.try_send(raw_frame) {
            Ok(()) => (self.config.request_repaint)(),
            Err(crossbeam_channel::TrySendError::Full(_)) => {
                self.config.queue_drops.fetch_add(1, Ordering::Relaxed);
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => return SessionStep::Stop,
        }
        if !self.started {
            let _ = self.status_sender.send(VideoThreadEvent::Started);
            (self.config.request_repaint)();
            self.started = true;
        }
        SessionStep::Continue
    }

    fn receive_next_decoded(&self, session: &mut ActiveCaptureSession) -> bool {
        match session.decoder.receive_decoded_frame(&mut session.decoded) {
            Ok(true) => true,
            Ok(false) => false,
            Err(error) => {
                tracing::warn!(error = %error, "Error receiving decoded video frame");
                false
            }
        }
    }

    fn drain_decoded_frames(&mut self, session: &mut ActiveCaptureSession) -> Result<SessionStep> {
        while self.receive_next_decoded(session) {
            let desired_scaler = self.config.scaler_filter.load(Ordering::Relaxed);
            let Some(frame) = normalize_decoded_video_frame(
                &session.decoded,
                &mut session.normalizer,
                desired_scaler,
            )?
            else {
                continue;
            };
            let range_val = self.config.color_range.load(Ordering::Relaxed);
            let raw_frame = Arc::new(RawFrame {
                captured_at: compute_capture_timestamp_us(
                    &session.decoded,
                    session.input_time_base,
                ),
                rate: session.replay_rate,
                width: frame.width,
                height: frame.height,
                data: frame.data,
                format: frame.format,
                color_range: crate::video::types::ColorRange::from_u8(range_val),
            });
            self.frame_progress.mark_frame();
            if matches!(self.emit_frame(raw_frame), SessionStep::Stop) {
                return Ok(SessionStep::Stop);
            }
        }
        Ok(SessionStep::Continue)
    }
}

pub fn video_thread_main(
    frame_sender: crossbeam_channel::Sender<Arc<RawFrame>>,
    status_sender: crossbeam_channel::Sender<VideoThreadEvent>,
    config: VideoThreadConfig,
) -> Result<()> {
    ffmpeg_next::init().context("Failed to initialize FFmpeg")?;
    let mut capture_loop = VideoCaptureLoop::new(frame_sender, status_sender, config);
    capture_loop.run()
}

fn sleep_until_video_reconnect(stop_requested: &AtomicBool) {
    let retry_count = (VIDEO_RECONNECT_DELAY.as_millis() / 10).max(1);
    for _ in 0..retry_count {
        if stop_requested.load(Ordering::Relaxed) {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_interrupt_honors_stop_requests_and_stall_timeout() {
        let stop_requested = Arc::new(AtomicBool::new(false));
        let state = VideoInterruptState::new(Arc::clone(&stop_requested));

        assert_eq!(
            unsafe {
                video_interrupt_callback(&state as *const VideoInterruptState as *mut c_void)
            },
            0
        );

        state.last_progress_ns.store(
            monotonic_nanos() - VIDEO_STALL_TIMEOUT.as_nanos() as u64,
            Ordering::Relaxed,
        );
        assert!(state.timed_out());

        state.mark_progress();
        assert!(!state.timed_out());
        stop_requested.store(true, Ordering::Relaxed);
        assert_eq!(
            unsafe {
                video_interrupt_callback(&state as *const VideoInterruptState as *mut c_void)
            },
            1
        );
    }

    #[test]
    fn decoded_frames_are_the_video_watchdog_progress_signal() {
        let past = Instant::now() - VIDEO_STALL_TIMEOUT;
        let mut progress = VideoFrameProgress {
            last_frame_at: past,
            session_started_at: past,
        };
        assert!(progress.stalled_for(VIDEO_STALL_TIMEOUT));
        assert!(progress.session_stalled(VIDEO_STALL_TIMEOUT, VIDEO_RECOVERY_TIMEOUT));

        // Reading another packet must not reset this timestamp. Only successfully decoding a
        // frame does, which prevents corrupt packet traffic from hiding a dead capture stream.
        progress.mark_frame();
        assert!(!progress.stalled_for(VIDEO_STALL_TIMEOUT));
        assert!(!progress.session_stalled(VIDEO_STALL_TIMEOUT, VIDEO_RECOVERY_TIMEOUT));
    }

    #[test]
    fn video_frame_progress_allows_reopened_session_to_wait_within_recovery_budget() {
        let stale_frame = Instant::now() - (VIDEO_STALL_TIMEOUT + Duration::from_millis(250));
        let mut progress = VideoFrameProgress {
            last_frame_at: stale_frame,
            session_started_at: stale_frame,
        };
        assert!(progress.session_stalled(VIDEO_STALL_TIMEOUT, VIDEO_RECOVERY_TIMEOUT));

        progress.mark_session_started();
        assert!(!progress.session_stalled(VIDEO_STALL_TIMEOUT, VIDEO_RECOVERY_TIMEOUT));

        progress.last_frame_at = Instant::now() - VIDEO_RECOVERY_TIMEOUT;
        assert!(progress.session_stalled(VIDEO_STALL_TIMEOUT, VIDEO_RECOVERY_TIMEOUT));
    }

    #[test]
    fn test_setup_ffmpeg_options_mjpg() {
        ffmpeg_next::init().unwrap();
        let format = VideoFormat {
            fourcc: "MJPG\0".to_string(),
            description: "MJPEG".to_string(),
            resolutions: vec![],
        };
        let (pix_fmt, options) = setup_ffmpeg_options(&format, (1920, 1080), 60);
        assert_eq!(pix_fmt, "mjpeg");
        assert_eq!(options.get("video_size"), Some("1920x1080"));
        assert_eq!(options.get("framerate"), Some("60"));
        assert_eq!(options.get("input_format"), Some("mjpeg"));
        assert_eq!(options.get("fflags"), Some("nobuffer+discardcorrupt"));
        assert_eq!(options.get("color_range"), Some("pc"));
    }

    #[test]
    fn test_setup_ffmpeg_options_yuyv() {
        ffmpeg_next::init().unwrap();
        let format = VideoFormat {
            fourcc: "YUYV".to_string(),
            description: "YUYV 4:2:2".to_string(),
            resolutions: vec![],
        };
        let (pix_fmt, options) = setup_ffmpeg_options(&format, (1280, 720), 30);
        assert_eq!(pix_fmt, "yuyv422");
        assert_eq!(options.get("video_size"), Some("1280x720"));
        assert_eq!(options.get("framerate"), Some("30"));
        assert_eq!(options.get("input_format"), Some("yuyv422"));
        assert_eq!(options.get("fflags"), Some("nobuffer+discardcorrupt"));
    }

    #[test]
    fn test_setup_ffmpeg_options_other() {
        ffmpeg_next::init().unwrap();
        let format = VideoFormat {
            fourcc: "nv12".to_string(),
            description: "NV12".to_string(),
            resolutions: vec![],
        };
        let (pix_fmt, options) = setup_ffmpeg_options(&format, (800, 600), 120);
        assert_eq!(pix_fmt, "nv12");
        assert_eq!(options.get("video_size"), Some("800x600"));
        assert_eq!(options.get("framerate"), Some("120"));
        assert_eq!(options.get("input_format"), Some("nv12"));
    }

    #[test]
    fn test_setup_ffmpeg_options_omits_nobuffer_for_h264_capture() {
        ffmpeg_next::init().unwrap();
        let format = VideoFormat {
            fourcc: "H264".to_string(),
            description: "H.264".to_string(),
            resolutions: vec![],
        };
        let (pix_fmt, options) = setup_ffmpeg_options(&format, (1920, 1080), 60);
        assert_eq!(pix_fmt, "h264");
        let fflags = options.get("fflags").unwrap_or("");
        assert!(
            !fflags.contains("nobuffer"),
            "fflags ({fflags}) must not include nobuffer so initial H.264 IDR keyframes are preserved"
        );
        assert_eq!(options.get("analyzeduration"), Some("0"));
    }

    #[test]
    fn test_v4l2_context_needs_stream_info_skips_when_header_populated_codec_and_dimensions() {
        ffmpeg_next::init().unwrap();
        unsafe {
            assert!(v4l2_context_needs_stream_info(std::ptr::null()));

            let ctx = ffmpeg_next::sys::avformat_alloc_context();
            assert!(!ctx.is_null());
            assert!(
                v4l2_context_needs_stream_info(ctx),
                "empty context without streams must require stream info"
            );

            let stream = ffmpeg_next::sys::avformat_new_stream(ctx, std::ptr::null());
            assert!(!stream.is_null());
            (*(*stream).codecpar).codec_type = ffmpeg_next::sys::AVMediaType::AVMEDIA_TYPE_VIDEO;
            (*(*stream).codecpar).codec_id = ffmpeg_next::sys::AVCodecID::AV_CODEC_ID_NONE;
            (*(*stream).codecpar).width = 1920;
            (*(*stream).codecpar).height = 1080;
            assert!(
                v4l2_context_needs_stream_info(ctx),
                "unknown codec_id must still probe stream info"
            );

            // Raw video (e.g. YUYV) must still run avformat_find_stream_info even when
            // v4l2_read_header already populated codecpar->format (e.g. AV_PIX_FMT_YUYV422)
            // so initial partial/corrupted V4L2 buffers are probed and discarded with nobuffer.
            (*(*stream).codecpar).codec_id = ffmpeg_next::sys::AVCodecID::AV_CODEC_ID_RAWVIDEO;
            (*(*stream).codecpar).format =
                ffmpeg_next::sys::AVPixelFormat::AV_PIX_FMT_NONE as libc::c_int;
            assert!(
                v4l2_context_needs_stream_info(ctx),
                "rawvideo with AV_PIX_FMT_NONE must probe stream info"
            );
            (*(*stream).codecpar).format =
                ffmpeg_next::sys::AVPixelFormat::AV_PIX_FMT_YUYV422 as libc::c_int;
            assert!(
                v4l2_context_needs_stream_info(ctx),
                "rawvideo with AV_PIX_FMT_YUYV422 must still probe stream info"
            );

            // Simulate v4l2_read_header on H.264 capture: codec_id and dimensions are known,
            // while pixel format is still AV_PIX_FMT_NONE (-1).
            (*(*stream).codecpar).codec_id = ffmpeg_next::sys::AVCodecID::AV_CODEC_ID_H264;
            (*(*stream).codecpar).format =
                ffmpeg_next::sys::AVPixelFormat::AV_PIX_FMT_NONE as libc::c_int;
            assert!(
                !v4l2_context_needs_stream_info(ctx),
                "known H.264 codec_id + dimensions should skip avformat_find_stream_info"
            );

            ffmpeg_next::sys::avformat_free_context(ctx);
        }
    }

    #[test]
    fn test_should_skip_v4l2_packet_rejects_corrupted_zero_byte_mmap_packets() {
        use ffmpeg_next::packet::{Mut, Ref};
        ffmpeg_next::init().unwrap();

        let empty_pkt = ffmpeg_next::Packet::empty();
        assert!(should_skip_v4l2_packet(&empty_pkt, 0));

        // Simulate FFmpeg's `mmap_read_frame` when `VIDIOC_DQBUF` returns a partial/corrupted
        // initial HDMI capture buffer (`Dequeued v4l2 buffer contains corrupted data`):
        // `pkt->data` is non-null (pointing to the mmap buffer) while `pkt->size` is set to 0.
        let mut zero_sized_mmap_pkt = ffmpeg_next::Packet::new(16);
        zero_sized_mmap_pkt.set_stream(0);
        unsafe {
            (*zero_sized_mmap_pkt.as_mut_ptr()).size = 0;
            assert!(!(*zero_sized_mmap_pkt.as_ptr()).data.is_null());
        }
        assert!(
            should_skip_v4l2_packet(&zero_sized_mmap_pkt, 0),
            "0-byte V4L2 mmap packet with non-null data must be skipped before avcodec_send_packet returns EINVAL"
        );

        let mut valid_pkt = ffmpeg_next::Packet::copy(&[1, 2, 3, 4]);
        valid_pkt.set_stream(0);
        assert!(!should_skip_v4l2_packet(&valid_pkt, 0));
        assert!(should_skip_v4l2_packet(&valid_pkt, 1));
    }

    #[test]
    fn test_lazy_scaler_decodes_first_keyframe_when_initial_decoder_format_is_none() {
        ffmpeg_next::init().unwrap();
        let codec = ffmpeg_next::encoder::find(ffmpeg_next::codec::Id::H264)
            .or_else(|| ffmpeg_next::encoder::find(ffmpeg_next::codec::Id::MPEG4))
            .expect("H264 or MPEG4 encoder must be available");

        let mut enc_ctx = ffmpeg_next::codec::context::Context::new_with_codec(codec)
            .encoder()
            .video()
            .unwrap();
        enc_ctx.set_width(64);
        enc_ctx.set_height(64);
        enc_ctx.set_format(ffmpeg_next::format::Pixel::YUV420P);
        enc_ctx.set_time_base(ffmpeg_next::Rational(1, 30));
        enc_ctx.set_gop(300);
        enc_ctx.set_max_b_frames(0);
        let mut encoder = enc_ctx.open_as(codec).unwrap();

        let mut packets = Vec::new();
        for i in 0..4i64 {
            let mut f = ffmpeg_next::frame::Video::new(ffmpeg_next::format::Pixel::YUV420P, 64, 64);
            f.set_pts(Some(i));
            f.data_mut(0).fill(64 + i as u8 * 20);
            f.data_mut(1).fill(128);
            f.data_mut(2).fill(128);
            encoder.send_frame(&f).unwrap();
            let mut pkt = ffmpeg_next::Packet::empty();
            while encoder.receive_packet(&mut pkt).is_ok() {
                packets.push(pkt.clone());
            }
        }
        encoder.send_eof().unwrap();
        let mut pkt = ffmpeg_next::Packet::empty();
        while encoder.receive_packet(&mut pkt).is_ok() {
            packets.push(pkt.clone());
        }
        assert!(packets.len() >= 2);

        // Simulate V4L2 compressed stream parameters before any probing decode pass:
        // codec_id, width, height are set, but pixel format is AV_PIX_FMT_NONE.
        let mut params = ffmpeg_next::codec::Parameters::new();
        unsafe {
            let raw = params.as_mut_ptr();
            (*raw).codec_type = ffmpeg_next::sys::AVMediaType::AVMEDIA_TYPE_VIDEO;
            (*raw).codec_id = codec.id().into();
            (*raw).width = 64;
            (*raw).height = 64;
            (*raw).format = ffmpeg_next::sys::AVPixelFormat::AV_PIX_FMT_NONE as libc::c_int;
        }

        let mut decoder = ffmpeg_next::codec::context::Context::from_parameters(params)
            .unwrap()
            .decoder()
            .video()
            .unwrap();
        assert_eq!(decoder.format(), ffmpeg_next::format::Pixel::None);

        let mut normalizer = VideoFrameNormalizer::new(0);
        let mut decoded = ffmpeg_next::frame::Video::empty();
        let mut out_frames = 0usize;

        for packet in &packets {
            decoder.send_packet(packet).unwrap();
            while decoder.receive_frame(&mut decoded).is_ok() {
                if let Some(frame) =
                    normalize_decoded_video_frame(&decoded, &mut normalizer, 0).unwrap()
                {
                    assert_eq!((frame.width, frame.height), (64, 64));
                    assert_eq!(frame.format, ffmpeg_next::format::Pixel::YUV420P);
                    assert!(!frame.data.is_empty());
                    out_frames += 1;
                }
            }
        }
        decoder.send_eof().unwrap();
        while decoder.receive_frame(&mut decoded).is_ok() {
            if normalize_decoded_video_frame(&decoded, &mut normalizer, 0)
                .unwrap()
                .is_some()
            {
                out_frames += 1;
            }
        }
        assert_eq!(
            out_frames, 4,
            "all 4 frames including initial IDR keyframe must decode"
        );

        // Also verify lazy scaler initialization when decoded format requires swscale conversion (e.g. YUV444P -> YUV420P).
        let mut yuv444_frame =
            ffmpeg_next::frame::Video::new(ffmpeg_next::format::Pixel::YUV444P, 64, 64);
        yuv444_frame.data_mut(0).fill(100);
        yuv444_frame.data_mut(1).fill(128);
        yuv444_frame.data_mut(2).fill(128);
        let frame = normalize_decoded_video_frame(&yuv444_frame, &mut normalizer, 0)
            .unwrap()
            .expect("YUV444P frame should be scaled to YUV420P");
        assert_eq!((frame.width, frame.height), (64, 64));
        assert_eq!(frame.format, ffmpeg_next::format::Pixel::YUV420P);
        assert_eq!(frame.data.len(), 64 * 64 * 3 / 2);
        assert!(normalizer.has_scaler());
    }

    #[test]
    fn test_nv12_normalization_bypasses_swscale_and_deinterleaves_uv() {
        ffmpeg_next::init().unwrap();
        let mut nv12_frame =
            ffmpeg_next::frame::Video::new(ffmpeg_next::format::Pixel::NV12, 36, 20);
        let y_stride = nv12_frame.stride(0);
        let uv_stride = nv12_frame.stride(1);

        {
            let y_plane = nv12_frame.data_mut(0);
            for row in 0..20usize {
                for col in 0..36usize {
                    y_plane[row * y_stride + col] = ((row * 3 + col) & 0xFF) as u8;
                }
            }
        }
        {
            let uv_plane = nv12_frame.data_mut(1);
            for row in 0..10usize {
                for col in 0..18usize {
                    uv_plane[row * uv_stride + col * 2] = (10 + row * 5 + col) as u8;
                    uv_plane[row * uv_stride + col * 2 + 1] = (200 - row * 3 - col) as u8;
                }
            }
        }

        let mut normalizer = VideoFrameNormalizer::new(0);
        let frame = normalize_decoded_video_frame(&nv12_frame, &mut normalizer, 0)
            .unwrap()
            .expect("NV12 frame must normalize directly to YUV420P");

        assert!(
            !normalizer.has_scaler(),
            "NV12 hardware transfer must bypass SwsContext initialization"
        );
        assert_eq!((frame.width, frame.height), (36, 20));
        assert_eq!(frame.format, ffmpeg_next::format::Pixel::YUV420P);
        assert_eq!(frame.data.len(), 36 * 20 + 2 * (18 * 10));

        let y_out = &frame.data[..36 * 20];
        let u_out = &frame.data[36 * 20..36 * 20 + 18 * 10];
        let v_out = &frame.data[36 * 20 + 18 * 10..];
        for row in 0..20usize {
            for col in 0..36usize {
                assert_eq!(y_out[row * 36 + col], ((row * 3 + col) & 0xFF) as u8);
            }
        }
        for row in 0..10usize {
            for col in 0..18usize {
                assert_eq!(u_out[row * 18 + col], (10 + row * 5 + col) as u8);
                assert_eq!(v_out[row * 18 + col], (200 - row * 3 - col) as u8);
            }
        }
    }
}
