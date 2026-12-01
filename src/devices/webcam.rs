use crate::video::decoder::monotonic_nanos;
use crate::video::types::{checkout_frame_buffer, recycle_frame_buffer, VideoFormat};
use anyhow::{anyhow, Context, Result};
use std::ffi::{c_void, CString};
use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    Arc,
};
use std::thread;
use std::time::Duration;

const WEBCAM_OPEN_ATTEMPTS: u8 = 10;
const WEBCAM_OPEN_RETRY_DELAY: Duration = Duration::from_millis(150);
const WEBCAM_STALL_TIMEOUT: Duration = Duration::from_secs(2);
pub const DEFAULT_WEBCAM_MAX_WIDTH: u32 = 960;
pub const DEFAULT_WEBCAM_MAX_HEIGHT: u32 = 540;
const MIN_WEBCAM_SCALE_DIM: u32 = 64;

static WEBCAM_TARGET_WIDTH: AtomicU32 = AtomicU32::new(DEFAULT_WEBCAM_MAX_WIDTH);
static WEBCAM_TARGET_HEIGHT: AtomicU32 = AtomicU32::new(DEFAULT_WEBCAM_MAX_HEIGHT);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebcamDimensions {
    pub width: u32,
    pub height: u32,
}

impl WebcamDimensions {
    fn quantize_target(self) -> Self {
        let width = self
            .width
            .div_ceil(32)
            .saturating_mul(32)
            .clamp(MIN_WEBCAM_SCALE_DIM, DEFAULT_WEBCAM_MAX_WIDTH);
        let height = self
            .height
            .div_ceil(32)
            .saturating_mul(32)
            .clamp(MIN_WEBCAM_SCALE_DIM, DEFAULT_WEBCAM_MAX_HEIGHT);
        Self { width, height }
    }
}

pub fn set_webcam_target_dimensions(dims: WebcamDimensions) {
    let quantized = dims.quantize_target();
    WEBCAM_TARGET_WIDTH.store(quantized.width, Ordering::Relaxed);
    WEBCAM_TARGET_HEIGHT.store(quantized.height, Ordering::Relaxed);
}

fn current_webcam_target_dimensions() -> WebcamDimensions {
    WebcamDimensions {
        width: WEBCAM_TARGET_WIDTH.load(Ordering::Relaxed),
        height: WEBCAM_TARGET_HEIGHT.load(Ordering::Relaxed),
    }
}

pub(crate) fn compute_bounded_pip_dimensions(
    src: WebcamDimensions,
    max: WebcamDimensions,
) -> WebcamDimensions {
    if src.width == 0 || src.height == 0 || max.width == 0 || max.height == 0 {
        return src;
    }
    if src.width <= max.width && src.height <= max.height {
        return src;
    }
    let scale = (max.width as f64 / src.width as f64).min(max.height as f64 / src.height as f64);
    let width = (((src.width as f64 * scale).round() as u32) & !1)
        .max(2)
        .min(src.width);
    let height = (((src.height as f64 * scale).round() as u32) & !1)
        .max(2)
        .min(src.height);
    WebcamDimensions { width, height }
}

pub struct WebcamStreamConfig {
    pub device: String,
    pub format: VideoFormat,
    pub resolution: (u32, u32),
    pub framerate: u32,
}

pub struct WebcamFrameChannels {
    pub sender: crossbeam_channel::Sender<Arc<WebcamFrame>>,
    pub drop_rx: crossbeam_channel::Receiver<Arc<WebcamFrame>>,
}

pub struct WebcamStreamParams {
    pub config: WebcamStreamConfig,
    pub channels: WebcamFrameChannels,
    pub request_repaint: Arc<dyn Fn() + Send + Sync>,
    pub prev_thread: Option<thread::JoinHandle<()>>,
}

#[derive(Clone, Debug)]
pub struct WebcamFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Drop for WebcamFrame {
    fn drop(&mut self) {
        recycle_frame_buffer(std::mem::take(&mut self.rgba));
    }
}

pub struct WebcamStreamHandle {
    pub device: String,
    pub format_fourcc: String,
    pub resolution: (u32, u32),
    pub framerate: u32,
    pub stop_requested: Arc<AtomicBool>,
    pub thread_handle: Option<thread::JoinHandle<()>>,
}

impl WebcamStreamHandle {
    pub fn take_stop_handle(&mut self) -> Option<thread::JoinHandle<()>> {
        self.stop_requested.store(true, Ordering::Relaxed);
        self.thread_handle.take()
    }
}

impl Drop for WebcamStreamHandle {
    fn drop(&mut self) {
        self.stop_requested.store(true, Ordering::Relaxed);
        if let Some(handle) = self.thread_handle.take() {
            reap_webcam_thread(handle);
        }
    }
}

fn reap_webcam_thread(handle: thread::JoinHandle<()>) {
    if handle.is_finished() {
        let _ = handle.join();
        return;
    }
    let _ = thread::Builder::new()
        .name("webcam-reaper".to_string())
        .spawn(move || {
            let _ = handle.join();
        });
}

struct WebcamInterruptState {
    stop_requested: Arc<AtomicBool>,
    last_progress_ns: AtomicU64,
}

impl WebcamInterruptState {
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
        monotonic_nanos().saturating_sub(last_ns) >= WEBCAM_STALL_TIMEOUT.as_nanos() as u64
    }
}

unsafe extern "C" fn webcam_interrupt_callback(opaque: *mut c_void) -> libc::c_int {
    let state = unsafe { &*(opaque as *const WebcamInterruptState) };
    (state.stop_requested.load(Ordering::Relaxed) || state.timed_out()) as libc::c_int
}

fn setup_webcam_ffmpeg_options(
    format: &VideoFormat,
    resolution: (u32, u32),
    framerate: u32,
) -> ffmpeg_next::Dictionary<'static> {
    crate::video::decoder::setup_v4l2_ffmpeg_options(format, resolution, framerate, false).1
}

fn alloc_interruptible_context(
    interrupt_state: &mut WebcamInterruptState,
) -> Result<*mut ffmpeg_next::sys::AVFormatContext> {
    use ffmpeg_next::sys::{avformat_alloc_context, AVIOInterruptCB};

    unsafe {
        let context = avformat_alloc_context();
        if context.is_null() {
            return Err(anyhow!(
                "FFmpeg could not allocate input context for webcam"
            ));
        }
        (*context).interrupt_callback = AVIOInterruptCB {
            callback: Some(webcam_interrupt_callback),
            opaque: interrupt_state as *mut WebcamInterruptState as *mut c_void,
        };
        Ok(context)
    }
}

fn open_webcam_input(
    device: &str,
    options: ffmpeg_next::Dictionary<'_>,
    interrupt_state: &mut WebcamInterruptState,
) -> Result<ffmpeg_next::format::context::Input> {
    use ffmpeg_next::sys::{av_find_input_format, avformat_close_input, avformat_open_input};

    let device_c = CString::new(device).context("Webcam device path contains a NUL byte")?;
    unsafe {
        let mut context = alloc_interruptible_context(interrupt_state)?;
        let input_fmt = av_find_input_format(c"v4l2".as_ptr());
        let mut options_ptr = options.disown();
        let open_result =
            avformat_open_input(&mut context, device_c.as_ptr(), input_fmt, &mut options_ptr);
        drop(ffmpeg_next::Dictionary::own(options_ptr));

        if open_result < 0 {
            avformat_close_input(&mut context);
            return Err(ffmpeg_next::Error::from(open_result))
                .context("FFmpeg could not open webcam input");
        }

        // `v4l2_read_header` already populates `codec_type`, `codec_id`, `width`, and `height`
        // during `avformat_open_input`. Skipping `avformat_find_stream_info` when `codec_id`
        // and dimensions are known avoids redundant probing decode passes and prevents consuming
        // or delaying the initial H.264 IDR keyframe.
        if let Err(err) = crate::video::decoder::probe_v4l2_stream_info_if_needed(context) {
            avformat_close_input(&mut context);
            return Err(err).context("FFmpeg could not read webcam stream info");
        }

        Ok(ffmpeg_next::format::context::Input::wrap(context))
    }
}

pub(crate) fn send_latest_webcam_frame(
    frame_sender: &crossbeam_channel::Sender<Arc<WebcamFrame>>,
    frame_drop_rx: &crossbeam_channel::Receiver<Arc<WebcamFrame>>,
    mut frame: Arc<WebcamFrame>,
) -> bool {
    loop {
        match frame_sender.try_send(frame) {
            Ok(()) => return true,
            Err(crossbeam_channel::TrySendError::Full(returned)) => {
                frame = returned;
                let _ = frame_drop_rx.try_recv();
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => return false,
        }
    }
}

struct WebcamWorkerContext {
    config: WebcamStreamConfig,
    channels: WebcamFrameChannels,
    request_repaint: Arc<dyn Fn() + Send + Sync>,
    stop_requested: Arc<AtomicBool>,
}

fn spawn_webcam_worker_thread(
    worker_ctx: WebcamWorkerContext,
    prev_thread: Option<thread::JoinHandle<()>>,
) -> Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("webcam-capture".to_string())
        .spawn(move || {
            if let Some(prev) = prev_thread {
                let _ = prev.join();
            }
            if worker_ctx.stop_requested.load(Ordering::Relaxed) {
                return;
            }
            if let Err(e) = run_webcam_worker(&worker_ctx) {
                tracing::error!(
                    "Webcam capture worker for {} exited with error: {:#}",
                    worker_ctx.config.device,
                    e
                );
            }
        })
        .context("Failed to spawn webcam capture thread")
}

pub fn start_webcam_stream(params: WebcamStreamParams) -> Result<WebcamStreamHandle> {
    let stop_requested = Arc::new(AtomicBool::new(false));
    let device = params.config.device.clone();
    let format_fourcc = params.config.format.fourcc.clone();
    let resolution = params.config.resolution;
    let framerate = params.config.framerate;

    let worker_ctx = WebcamWorkerContext {
        config: params.config,
        channels: params.channels,
        request_repaint: params.request_repaint,
        stop_requested: Arc::clone(&stop_requested),
    };
    let thread_handle = spawn_webcam_worker_thread(worker_ctx, params.prev_thread)?;

    Ok(WebcamStreamHandle {
        device,
        format_fourcc,
        resolution,
        framerate,
        stop_requested,
        thread_handle: Some(thread_handle),
    })
}

fn open_webcam_with_retries(
    config: &WebcamStreamConfig,
    stop_requested: &AtomicBool,
    interrupt_state: &mut WebcamInterruptState,
) -> Result<Option<ffmpeg_next::format::context::Input>> {
    let mut open_attempt = 1;
    loop {
        if stop_requested.load(Ordering::Relaxed) {
            return Ok(None);
        }
        interrupt_state.mark_progress();
        let options =
            setup_webcam_ffmpeg_options(&config.format, config.resolution, config.framerate);

        match open_webcam_input(&config.device, options, interrupt_state) {
            Ok(input) => return Ok(Some(input)),
            Err(_) if stop_requested.load(Ordering::Relaxed) => return Ok(None),
            Err(e) if open_attempt < WEBCAM_OPEN_ATTEMPTS => {
                tracing::warn!(
                    "Webcam open attempt {} failed: {}; retrying...",
                    open_attempt,
                    e
                );
                open_attempt += 1;
                thread::sleep(WEBCAM_OPEN_RETRY_DELAY);
            }
            Err(e) => return Err(e).context("Failed to open webcam after retries"),
        }
    }
}

fn create_webcam_decoder(
    ictx: &ffmpeg_next::format::context::Input,
) -> Result<(usize, ffmpeg_next::decoder::Video)> {
    let input_stream = ictx
        .streams()
        .best(ffmpeg_next::media::Type::Video)
        .context("Could not find video stream in webcam")?;
    let video_stream_index = input_stream.index();

    let mut codec_ctx =
        ffmpeg_next::codec::context::Context::from_parameters(input_stream.parameters())
            .context("Failed to create webcam codec context")?;
    codec_ctx.set_threading(ffmpeg_next::codec::threading::Config {
        kind: ffmpeg_next::codec::threading::Type::Slice,
        count: 1,
    });
    unsafe {
        (*codec_ctx.as_mut_ptr()).flags |= ffmpeg_next::sys::AV_CODEC_FLAG_LOW_DELAY as libc::c_int;
    }
    let decoder = codec_ctx
        .decoder()
        .video()
        .context("Failed to create webcam video decoder")?;
    Ok((video_stream_index, decoder))
}

enum PacketReadOutcome {
    Packet(ffmpeg_next::Packet),
    Retry,
    Stop,
}

fn read_next_webcam_packet(
    ictx: &mut ffmpeg_next::format::context::Input,
    stop_requested: &AtomicBool,
) -> PacketReadOutcome {
    let mut packet = ffmpeg_next::Packet::empty();
    match packet.read(ictx) {
        Ok(()) => PacketReadOutcome::Packet(packet),
        Err(ffmpeg_next::Error::Eof) => PacketReadOutcome::Stop,
        Err(_) if stop_requested.load(Ordering::Relaxed) => PacketReadOutcome::Stop,
        Err(ffmpeg_next::Error::Other { errno }) if errno == libc::EAGAIN => {
            thread::sleep(Duration::from_millis(2));
            PacketReadOutcome::Retry
        }
        Err(e) => {
            tracing::warn!("Webcam packet read error: {}", e);
            PacketReadOutcome::Stop
        }
    }
}

fn copy_rgba_plane_tight(rgba_frame: &ffmpeg_next::frame::Video) -> Option<Vec<u8>> {
    let width = rgba_frame.width() as usize;
    let height = rgba_frame.height() as usize;
    let stride = rgba_frame.stride(0);
    let row_bytes = width * 4;
    let total_bytes = row_bytes * height;
    let plane_data = rgba_frame.data(0);

    let mut tight_rgba = checkout_frame_buffer(total_bytes);
    if stride == row_bytes {
        tight_rgba.copy_from_slice(plane_data.get(..total_bytes)?);
        return Some(tight_rgba);
    }
    for y in 0..height {
        let start = y * stride;
        let row = plane_data.get(start..start + row_bytes)?;
        let dst_start = y * row_bytes;
        tight_rgba[dst_start..dst_start + row_bytes].copy_from_slice(row);
    }
    Some(tight_rgba)
}

struct WebcamFramePipeline {
    scaler: Option<ffmpeg_next::software::scaling::context::Context>,
    decoded_frame: ffmpeg_next::frame::Video,
    rgba_frame: ffmpeg_next::frame::Video,
}

impl WebcamFramePipeline {
    fn new() -> Self {
        Self {
            scaler: None,
            decoded_frame: ffmpeg_next::frame::Video::empty(),
            rgba_frame: ffmpeg_next::frame::Video::empty(),
        }
    }

    fn publish_decoded_frame(&mut self, ctx: &WebcamWorkerContext) -> bool {
        let src = WebcamDimensions {
            width: self.decoded_frame.width(),
            height: self.decoded_frame.height(),
        };
        if src.width == 0
            || src.height == 0
            || self.decoded_frame.format() == ffmpeg_next::format::Pixel::None
        {
            return true;
        }
        let target = compute_bounded_pip_dimensions(src, current_webcam_target_dimensions());
        if !scale_webcam_frame_to_rgba(
            &self.decoded_frame,
            target,
            &mut self.scaler,
            &mut self.rgba_frame,
        ) {
            return true;
        }
        let Some(rgba) = copy_rgba_plane_tight(&self.rgba_frame) else {
            return true;
        };
        let frame = Arc::new(WebcamFrame {
            width: self.rgba_frame.width(),
            height: self.rgba_frame.height(),
            rgba,
        });
        // Drain stale queued frame if full so UI always displays the newest frame
        if !send_latest_webcam_frame(&ctx.channels.sender, &ctx.channels.drop_rx, frame) {
            return false;
        }
        (ctx.request_repaint)();
        true
    }

    fn decode_and_publish(
        &mut self,
        decoder: &mut ffmpeg_next::decoder::Video,
        packet: &ffmpeg_next::Packet,
        ctx: &WebcamWorkerContext,
    ) -> bool {
        if decoder.send_packet(packet).is_err() {
            return true;
        }
        while decoder.receive_frame(&mut self.decoded_frame).is_ok() {
            if ctx.stop_requested.load(Ordering::Relaxed) || !self.publish_decoded_frame(ctx) {
                return false;
            }
        }
        true
    }
}

fn run_webcam_worker(ctx: &WebcamWorkerContext) -> Result<()> {
    ffmpeg_next::init().context("Failed to initialize FFmpeg")?;
    let mut interrupt_state = Box::new(WebcamInterruptState::new(Arc::clone(&ctx.stop_requested)));
    let Some(mut ictx) =
        open_webcam_with_retries(&ctx.config, &ctx.stop_requested, &mut interrupt_state)?
    else {
        return Ok(());
    };
    let (video_stream_index, mut decoder) = create_webcam_decoder(&ictx)?;
    let mut pipeline = WebcamFramePipeline::new();

    while !ctx.stop_requested.load(Ordering::Relaxed) {
        interrupt_state.mark_progress();
        let packet = match read_next_webcam_packet(&mut ictx, &ctx.stop_requested) {
            PacketReadOutcome::Packet(packet) => packet,
            PacketReadOutcome::Retry => continue,
            PacketReadOutcome::Stop => break,
        };
        if crate::video::decoder::should_skip_v4l2_packet(&packet, video_stream_index) {
            continue;
        }
        if !pipeline.decode_and_publish(&mut decoder, &packet, ctx) {
            break;
        }
    }
    Ok(())
}

fn ensure_webcam_scaler(
    decoded_frame: &ffmpeg_next::frame::Video,
    target: WebcamDimensions,
    scaler: &mut Option<ffmpeg_next::software::scaling::context::Context>,
    rgba_frame: &mut ffmpeg_next::frame::Video,
) -> bool {
    let needs_reinit = scaler.as_ref().is_none_or(|s| {
        decoded_frame.width() != s.input().width
            || decoded_frame.height() != s.input().height
            || decoded_frame.format() != s.input().format
            || target.width != s.output().width
            || target.height != s.output().height
    });
    if !needs_reinit {
        return true;
    }
    match ffmpeg_next::software::scaling::context::Context::get(
        decoded_frame.format(),
        decoded_frame.width(),
        decoded_frame.height(),
        ffmpeg_next::format::Pixel::RGBA,
        target.width,
        target.height,
        ffmpeg_next::software::scaling::flag::Flags::FAST_BILINEAR,
    ) {
        Ok(new_scaler) => {
            *scaler = Some(new_scaler);
            // Reset `rgba_frame` so `ffmpeg_next::software::scaling::Context::run` allocates
            // a fresh buffer matching `target` instead of failing with `OutputChanged`.
            *rgba_frame = ffmpeg_next::frame::Video::empty();
            true
        }
        Err(e) => {
            tracing::warn!("Failed to create scaler for webcam RGBA conversion: {}", e);
            false
        }
    }
}

fn scale_webcam_frame_to_rgba(
    decoded_frame: &ffmpeg_next::frame::Video,
    target: WebcamDimensions,
    scaler: &mut Option<ffmpeg_next::software::scaling::context::Context>,
    rgba_frame: &mut ffmpeg_next::frame::Video,
) -> bool {
    if !ensure_webcam_scaler(decoded_frame, target, scaler, rgba_frame) {
        return false;
    }
    if rgba_frame.width() != 0
        && (rgba_frame.width() != target.width
            || rgba_frame.height() != target.height
            || rgba_frame.format() != ffmpeg_next::format::Pixel::RGBA)
    {
        *rgba_frame = ffmpeg_next::frame::Video::empty();
    }
    let Some(ref mut active_scaler) = scaler else {
        return false;
    };
    match active_scaler.run(decoded_frame, rgba_frame) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("Webcam sws_scale RGBA conversion failed: {}", e);
            *rgba_frame = ffmpeg_next::frame::Video::empty();
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_setup_webcam_ffmpeg_options_preserves_initial_keyframe_buffer() {
        let fmt = VideoFormat {
            fourcc: "H264".to_string(),
            description: "H.264".to_string(),
            resolutions: Vec::new(),
        };
        let opts = setup_webcam_ffmpeg_options(&fmt, (1920, 1080), 30);
        assert_eq!(opts.get("input_format"), Some("h264"));
        assert_eq!(opts.get("video_size"), Some("1920x1080"));
        assert_eq!(opts.get("framerate"), Some("30"));
        // Must NOT contain `nobuffer` so `avformat_find_stream_info` (if invoked)
        // retains the initial IDR keyframe in `packet_buffer`.
        let fflags = opts.get("fflags").unwrap_or("");
        assert!(!fflags.contains("nobuffer"));
    }

    #[test]
    fn test_setup_webcam_ffmpeg_options_maps_mjpg_and_yuyv() {
        let mjpg = VideoFormat {
            fourcc: "MJPG".to_string(),
            description: "Motion-JPEG".to_string(),
            resolutions: Vec::new(),
        };
        let opts = setup_webcam_ffmpeg_options(&mjpg, (1280, 720), 60);
        assert_eq!(opts.get("input_format"), Some("mjpeg"));

        let yuyv = VideoFormat {
            fourcc: "YUYV".to_string(),
            description: "YUYV 4:2:2".to_string(),
            resolutions: Vec::new(),
        };
        let opts_yuyv = setup_webcam_ffmpeg_options(&yuyv, (640, 480), 30);
        assert_eq!(opts_yuyv.get("input_format"), Some("yuyv422"));
    }

    #[test]
    fn test_take_stop_handle_signals_stop_and_extracts_join_handle() {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);
        let join = thread::spawn(move || {
            while !stop_clone.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(5));
            }
        });
        let mut handle = WebcamStreamHandle {
            device: "/dev/video2".to_string(),
            format_fourcc: "H264".to_string(),
            resolution: (1920, 1080),
            framerate: 30,
            stop_requested: Arc::clone(&stop),
            thread_handle: Some(join),
        };

        let extracted = handle.take_stop_handle();
        assert!(stop.load(Ordering::Relaxed));
        assert!(extracted.is_some());
        assert!(handle.thread_handle.is_none());
        extracted.unwrap().join().unwrap();
    }

    #[test]
    fn test_webcam_interrupt_honors_stop_and_timeout() {
        let stop = Arc::new(AtomicBool::new(false));
        let state = WebcamInterruptState::new(Arc::clone(&stop));
        assert_eq!(
            unsafe {
                webcam_interrupt_callback(&state as *const WebcamInterruptState as *mut c_void)
            },
            0
        );

        state.last_progress_ns.store(
            monotonic_nanos() - WEBCAM_STALL_TIMEOUT.as_nanos() as u64,
            Ordering::Relaxed,
        );
        assert!(state.timed_out());

        state.mark_progress();
        assert!(!state.timed_out());
        stop.store(true, Ordering::Relaxed);
        assert_eq!(
            unsafe {
                webcam_interrupt_callback(&state as *const WebcamInterruptState as *mut c_void)
            },
            1
        );
    }

    #[test]
    fn test_compute_bounded_pip_dimensions_caps_4k_without_upscaling_small_inputs() {
        assert_eq!(
            compute_bounded_pip_dimensions(
                WebcamDimensions {
                    width: 640,
                    height: 480,
                },
                WebcamDimensions {
                    width: 960,
                    height: 540,
                },
            ),
            WebcamDimensions {
                width: 640,
                height: 480,
            }
        );
        assert_eq!(
            compute_bounded_pip_dimensions(
                WebcamDimensions {
                    width: 3840,
                    height: 2160,
                },
                WebcamDimensions {
                    width: 960,
                    height: 540,
                },
            ),
            WebcamDimensions {
                width: 960,
                height: 540,
            }
        );
        let dims = compute_bounded_pip_dimensions(
            WebcamDimensions {
                width: 1920,
                height: 1080,
            },
            WebcamDimensions {
                width: 320,
                height: 180,
            },
        );
        assert_eq!(
            dims,
            WebcamDimensions {
                width: 320,
                height: 180,
            }
        );
        assert_eq!(dims.width % 2, 0);
        assert_eq!(dims.height % 2, 0);
    }

    #[test]
    fn test_send_latest_webcam_frame_evicts_stale_frame_and_keeps_newest() {
        let (tx, rx) = crossbeam_channel::bounded(1);
        for seq in 1..=3u8 {
            let mut buf = checkout_frame_buffer(96 * 1024);
            buf[0] = seq;
            let frame = Arc::new(WebcamFrame {
                width: 160,
                height: 150,
                rgba: buf,
            });
            assert!(send_latest_webcam_frame(&tx, &rx, frame));
        }

        let latest = rx.try_recv().expect("latest frame must be present");
        assert_eq!(latest.rgba[0], 3, "channel must retain the newest frame");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn test_dynamic_target_dimension_change_reinitializes_rgba_frame_without_freezing() {
        let _ = ffmpeg_next::init();
        let mut src =
            ffmpeg_next::frame::Video::new(ffmpeg_next::format::Pixel::YUV420P, 1280, 720);
        src.data_mut(0).fill(128);
        src.data_mut(1).fill(128);
        src.data_mut(2).fill(128);

        let mut scaler = None;
        let mut rgba_frame = ffmpeg_next::frame::Video::empty();

        // Initial PiP target dimensions (e.g. cutout = 0)
        assert!(scale_webcam_frame_to_rgba(
            &src,
            WebcamDimensions {
                width: 480,
                height: 270,
            },
            &mut scaler,
            &mut rgba_frame,
        ));
        assert_eq!((rgba_frame.width(), rgba_frame.height()), (480, 270));

        // User increases Cut Out (which increases desired_tex_w / desired_tex_h -> new dst_w/dst_h)
        assert!(
            scale_webcam_frame_to_rgba(
                &src,
                WebcamDimensions {
                    width: 640,
                    height: 360,
                },
                &mut scaler,
                &mut rgba_frame,
            ),
            "changing target dimensions when applying Cut Out must not fail with OutputChanged"
        );
        assert_eq!((rgba_frame.width(), rgba_frame.height()), (640, 360));

        // User shrinks overlay -> smaller dst_w/dst_h
        assert!(scale_webcam_frame_to_rgba(
            &src,
            WebcamDimensions {
                width: 320,
                height: 180,
            },
            &mut scaler,
            &mut rgba_frame,
        ));
        assert_eq!((rgba_frame.width(), rgba_frame.height()), (320, 180));
    }
}
