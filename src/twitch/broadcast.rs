//! Twitch live broadcast client: real-time video/audio encoding and RTMP(S) streaming.

use crate::config::models::StreamingVideoEncoder;
use crate::replay::{
    AudioBlock, AudioClock, AudioRoute, MixSource, TimelineMixer, VideoFrame, AUDIO_BLOCKS,
    AUDIO_SAMPLES,
};
use anyhow::{bail, ensure, Context, Result};
use crossbeam_channel::{bounded, Receiver, Sender};
use ff::{codec, encoder, format, frame, sys as ffi, Packet, Rational};
use ffmpeg_next as ff;
use std::ffi::CString;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn check(code: i32) -> Result<()> {
    if code < 0 {
        bail!("{}", ff::Error::from(code));
    }
    Ok(())
}

struct BufferRef(*mut ffi::AVBufferRef);
impl Drop for BufferRef {
    fn drop(&mut self) {
        unsafe {
            ffi::av_buffer_unref(&mut self.0);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoDimensions {
    pub width: u32,
    pub height: u32,
}

/// Clamps rendering dimensions to a max 1080p broadcast canvas (1920x1080 max),
/// preserving aspect ratio and ensuring dimensions are even numbers.
pub fn clamp_broadcast_resolution(src: VideoDimensions) -> VideoDimensions {
    let max_w = 1920.0f32;
    let max_h = 1080.0f32;
    let w = src.width.max(2) as f32;
    let h = src.height.max(2) as f32;
    let scale = (max_w / w).min(max_h / h).min(1.0);
    let width = ((w * scale).round() as u32).max(2) & !1;
    let height = ((h * scale).round() as u32).max(2) & !1;
    VideoDimensions { width, height }
}

#[derive(Clone, Debug)]
pub struct BroadcastConfig {
    pub video_bitrate_kbps: u32,
    pub audio_bitrate_kbps: u32,
    pub video_encoder: StreamingVideoEncoder,
    pub encoder_preset: String,
    pub ingest_server: String,
    pub stream_key: String,
    pub render_device: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum BroadcastStatus {
    Offline,
    Connecting,
    Live { started_at: Instant },
    Error(String),
}

#[derive(Default)]
pub struct BroadcastMetrics {
    pub current_fps: AtomicU32, // scaled x10 (e.g. 600 = 60.0 fps)
    pub current_bitrate_kbps: AtomicU32,
    pub video_dropped: Arc<AtomicU64>,
    pub audio_dropped: Arc<AtomicU64>,
    pub frames_sent: AtomicU64,
    pub bytes_sent: AtomicU64,
}

struct RgbaConverter(*mut ffi::SwsContext);

impl RgbaConverter {
    fn new(
        src: VideoDimensions,
        dst: VideoDimensions,
        dst_format: ffi::AVPixelFormat,
    ) -> Result<Self> {
        unsafe {
            let context = Self(ffi::sws_alloc_context());
            ensure!(!context.0.is_null(), "Cannot allocate broadcast converter");
            (*context.0).src_w = src.width as i32;
            (*context.0).src_h = src.height as i32;
            (*context.0).dst_w = dst.width as i32;
            (*context.0).dst_h = dst.height as i32;
            (*context.0).src_format = ffi::AVPixelFormat::AV_PIX_FMT_RGBA as i32;
            (*context.0).dst_format = dst_format as i32;
            (*context.0).flags = ff::software::scaling::flag::Flags::BILINEAR.bits() as u32;
            let threads =
                (std::thread::available_parallelism().map_or(1, |n| n.get()) / 2).clamp(1, 4);
            (*context.0).threads = threads as i32;
            check(ffi::sws_init_context(
                context.0,
                ptr::null_mut(),
                ptr::null_mut(),
            ))?;
            let coeff = ffi::sws_getCoefficients(ffi::SWS_CS_ITU709);
            check(ffi::sws_setColorspaceDetails(
                context.0,
                coeff,
                1,
                coeff,
                0,
                0,
                1 << 16,
                1 << 16,
            ))?;
            Ok(context)
        }
    }
}

impl Drop for RgbaConverter {
    fn drop(&mut self) {
        unsafe {
            ffi::sws_freeContext(self.0);
        }
    }
}

struct SoftwareVideoEncoder {
    encoder: encoder::Video,
    scaler: RgbaConverter,
    yuv_frame: frame::Video,
    src: VideoDimensions,
    dst: VideoDimensions,
}

impl SoftwareVideoEncoder {
    fn encode(&mut self, rgba: &[u8], src_dims: VideoDimensions, pts: i64) -> Result<Vec<Packet>> {
        if self.src != src_dims {
            self.scaler =
                RgbaConverter::new(src_dims, self.dst, ffi::AVPixelFormat::AV_PIX_FMT_YUV420P)?;
            self.src = src_dims;
        }
        unsafe {
            check(ffi::av_frame_make_writable(self.yuv_frame.as_mut_ptr()))?;
            convert_rgba_to_frame(self.scaler.0, &mut self.yuv_frame, rgba, src_dims)?;
        }
        self.yuv_frame.set_pts(Some(pts));
        self.encoder.send_frame(&self.yuv_frame)?;
        drain_video_packets(&mut self.encoder)
    }
}

struct HardwareVideoEncoder {
    encoder: encoder::Video,
    frames: BufferRef,
    _device: BufferRef,
    sw: frame::Video,
    scaler: RgbaConverter,
    src: VideoDimensions,
    dst: VideoDimensions,
}

impl HardwareVideoEncoder {
    fn encode(&mut self, rgba: &[u8], src_dims: VideoDimensions, pts: i64) -> Result<Vec<Packet>> {
        if self.src != src_dims {
            self.scaler =
                RgbaConverter::new(src_dims, self.dst, ffi::AVPixelFormat::AV_PIX_FMT_NV12)?;
            self.src = src_dims;
        }
        let mut hardware = frame::Video::empty();
        unsafe {
            check(ffi::av_frame_make_writable(self.sw.as_mut_ptr()))?;
            convert_rgba_to_frame(self.scaler.0, &mut self.sw, rgba, src_dims)?;
            check(ffi::av_hwframe_get_buffer(
                self.frames.0,
                hardware.as_mut_ptr(),
                0,
            ))?;
            check(ffi::av_hwframe_transfer_data(
                hardware.as_mut_ptr(),
                self.sw.as_ptr(),
                0,
            ))?;
        }
        hardware.set_pts(Some(pts));
        self.encoder.send_frame(&hardware)?;
        drain_video_packets(&mut self.encoder)
    }
}

enum LiveVideoEncoder {
    Software(SoftwareVideoEncoder),
    Hardware(HardwareVideoEncoder),
}

fn configure_base_video_encoder(
    codec: ff::Codec,
    dst: VideoDimensions,
    pixel_format: format::Pixel,
) -> Result<encoder::video::Video> {
    let mut enc = codec::context::Context::new_with_codec(codec)
        .encoder()
        .video()?;
    enc.set_width(dst.width);
    enc.set_height(dst.height);
    enc.set_format(pixel_format);
    enc.set_time_base((1, 1000));
    enc.set_frame_rate(Some(Rational(60, 1)));
    enc.set_gop(120); // 2s GOP at 60 fps
    enc.set_max_b_frames(0);
    enc.set_flags(codec::Flags::GLOBAL_HEADER);
    Ok(enc)
}

fn open_software_video_encoder(
    config: &BroadcastConfig,
    src: VideoDimensions,
    dst: VideoDimensions,
) -> Result<LiveVideoEncoder> {
    let codec =
        encoder::find_by_name("libx264").context("libx264 encoder is unavailable in FFmpeg")?;
    let enc = configure_base_video_encoder(codec, dst, format::Pixel::YUV420P)?;

    let mut options = ff::Dictionary::new();
    options.set("preset", &config.encoder_preset);
    options.set("tune", "zerolatency");
    options.set("profile", "high");
    let bps = (config.video_bitrate_kbps as u64 * 1000).to_string();
    options.set("b", &bps);
    options.set("maxrate", &bps);
    options.set("bufsize", &bps);
    options.set("g", "120");
    options.set("keyint_min", "60");

    let opened = enc
        .open_with(options)
        .context("Failed to open libx264 encoder")?;
    let scaler = RgbaConverter::new(src, dst, ffi::AVPixelFormat::AV_PIX_FMT_YUV420P)?;
    let yuv_frame = frame::Video::new(format::Pixel::YUV420P, dst.width, dst.height);
    Ok(LiveVideoEncoder::Software(SoftwareVideoEncoder {
        encoder: opened,
        scaler,
        yuv_frame,
        src,
        dst,
    }))
}

unsafe fn apply_vaapi_color_metadata(enc: &mut encoder::video::Video) {
    let raw = enc.as_mut_ptr();
    (*raw).color_range = ffi::AVColorRange::AVCOL_RANGE_MPEG;
    (*raw).colorspace = ffi::AVColorSpace::AVCOL_SPC_BT709;
    (*raw).color_primaries = ffi::AVColorPrimaries::AVCOL_PRI_BT709;
    (*raw).color_trc = ffi::AVColorTransferCharacteristic::AVCOL_TRC_IEC61966_2_1;
}

fn init_vaapi_hw_context(
    enc: &mut encoder::video::Video,
    render_device: &str,
    dst: VideoDimensions,
) -> Result<(BufferRef, BufferRef)> {
    let mut device = BufferRef(ptr::null_mut());
    let dev_name = CString::new(render_device)?;
    unsafe {
        check(ffi::av_hwdevice_ctx_create(
            &mut device.0,
            ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
            dev_name.as_ptr(),
            ptr::null_mut(),
            0,
        ))
        .context("Cannot initialize VAAPI hardware device for broadcast")?;
        let frames = BufferRef(ffi::av_hwframe_ctx_alloc(device.0));
        ensure!(
            !frames.0.is_null(),
            "Cannot allocate broadcast VAAPI frame pool"
        );
        let pool = (*frames.0).data as *mut ffi::AVHWFramesContext;
        (*pool).format = ffi::AVPixelFormat::AV_PIX_FMT_VAAPI;
        (*pool).sw_format = ffi::AVPixelFormat::AV_PIX_FMT_NV12;
        (*pool).width = dst.width as i32;
        (*pool).height = dst.height as i32;
        (*pool).initial_pool_size = 4;
        check(ffi::av_hwframe_ctx_init(frames.0))?;
        (*enc.as_mut_ptr()).hw_frames_ctx = ffi::av_buffer_ref(frames.0);
        ensure!(
            !(*enc.as_ptr()).hw_frames_ctx.is_null(),
            "Cannot retain VAAPI pool"
        );
        apply_vaapi_color_metadata(enc);
        Ok((device, frames))
    }
}

fn open_hardware_video_encoder(
    config: &BroadcastConfig,
    src: VideoDimensions,
    dst: VideoDimensions,
) -> Result<LiveVideoEncoder> {
    let codec = encoder::find_by_name("h264_vaapi")
        .context("h264_vaapi encoder is unavailable in FFmpeg")?;
    let mut enc = configure_base_video_encoder(codec, dst, format::Pixel::VAAPI)?;
    let (device, frames) = init_vaapi_hw_context(&mut enc, &config.render_device, dst)?;

    let mut options = ff::Dictionary::new();
    options.set("async_depth", "1");
    options.set("rc_mode", "CBR");
    let bps = (config.video_bitrate_kbps as u64 * 1000).to_string();
    options.set("b", &bps);
    options.set("maxrate", &bps);
    options.set("bufsize", &bps);

    let opened = enc
        .open_with(options)
        .context("Hardware VAAPI encoder rejected settings")?;
    let scaler = RgbaConverter::new(src, dst, ffi::AVPixelFormat::AV_PIX_FMT_NV12)?;
    let sw = frame::Video::new(format::Pixel::NV12, dst.width, dst.height);
    Ok(LiveVideoEncoder::Hardware(HardwareVideoEncoder {
        encoder: opened,
        frames,
        _device: device,
        sw,
        scaler,
        src,
        dst,
    }))
}

fn drain_video_packets(encoder: &mut encoder::Video) -> Result<Vec<Packet>> {
    let mut packets = Vec::new();
    loop {
        let mut packet = Packet::empty();
        match encoder.receive_packet(&mut packet) {
            Ok(()) => packets.push(packet),
            Err(ff::Error::Other { errno }) if errno == libc::EAGAIN => break,
            Err(ff::Error::Eof) => break,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(packets)
}

impl LiveVideoEncoder {
    fn new(config: &BroadcastConfig, src: VideoDimensions, dst: VideoDimensions) -> Result<Self> {
        ff::init()?;
        match config.video_encoder {
            StreamingVideoEncoder::SoftwareX264 => open_software_video_encoder(config, src, dst),
            StreamingVideoEncoder::HardwareVaapi => open_hardware_video_encoder(config, src, dst),
        }
    }

    fn parameters(&self) -> codec::Parameters {
        match self {
            Self::Software(sw) => codec::Parameters::from(&sw.encoder),
            Self::Hardware(hw) => codec::Parameters::from(&hw.encoder),
        }
    }

    fn encode(&mut self, rgba: &[u8], src_dims: VideoDimensions, pts: i64) -> Result<Vec<Packet>> {
        match self {
            Self::Software(sw) => sw.encode(rgba, src_dims, pts),
            Self::Hardware(hw) => hw.encode(rgba, src_dims, pts),
        }
    }

    fn flush(&mut self) -> Result<Vec<Packet>> {
        let encoder = match self {
            Self::Software(sw) => &mut sw.encoder,
            Self::Hardware(hw) => &mut hw.encoder,
        };
        match encoder.send_eof() {
            Ok(()) | Err(ff::Error::Eof) => {}
            Err(ff::Error::Other { errno }) if errno == libc::EINVAL => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        }
        drain_video_packets(encoder)
    }
}

unsafe fn convert_rgba_to_frame(
    sws: *mut ffi::SwsContext,
    dst: &mut frame::Video,
    rgba: &[u8],
    dims: VideoDimensions,
) -> Result<()> {
    let (width, height) = (dims.width, dims.height);
    ensure!(
        width > 0 && height > 0 && rgba.len() == width as usize * height as usize * 4,
        "Invalid RGBA surface"
    );
    unsafe extern "C" fn borrowed_buffer(_: *mut libc::c_void, _: *mut u8) {}
    let mut input = frame::Video::empty();
    input.set_format(format::Pixel::RGBA);
    input.set_width(width);
    input.set_height(height);
    let source = input.as_mut_ptr();
    (*source).buf[0] = ffi::av_buffer_create(
        rgba.as_ptr().cast_mut(),
        rgba.len(),
        Some(borrowed_buffer),
        ptr::null_mut(),
        ffi::AV_BUFFER_FLAG_READONLY,
    );
    ensure!(!(*source).buf[0].is_null(), "Cannot reference RGBA buffer");
    (*source).data[0] = rgba
        .as_ptr()
        .add((height as usize - 1) * width as usize * 4)
        .cast_mut();
    (*source).linesize[0] = -(width as i32 * 4);

    let mut output = frame::Video::empty();
    check(ffi::av_frame_ref(output.as_mut_ptr(), dst.as_ptr()))?;
    output.set_width(dst.width());
    output.set_height(dst.height());
    let result = ffi::sws_scale_frame(sws, output.as_mut_ptr(), source);
    ffi::sws_frame_end(sws);
    check(result).context("SWS RGB scaling failed")
}

struct LiveAudioEncoder {
    encoder: encoder::Audio,
    frame: frame::Audio,
}

impl LiveAudioEncoder {
    fn new(bitrate_kbps: u32) -> Result<Self> {
        let codec = encoder::find_by_name("aac").context("FFmpeg aac encoder is unavailable")?;
        let mut enc = codec::context::Context::new_with_codec(codec)
            .encoder()
            .audio()?;
        enc.set_rate(48000);
        enc.set_channel_layout(ff::ChannelLayout::STEREO);
        enc.set_format(format::Sample::F32(format::sample::Type::Planar));
        enc.set_time_base((1, 48000));
        enc.set_bit_rate(bitrate_kbps as usize * 1000);
        enc.set_flags(codec::Flags::GLOBAL_HEADER);
        let opened = enc.open()?;
        let mut frame = frame::Audio::new(
            format::Sample::F32(format::sample::Type::Planar),
            1024,
            ff::ChannelLayout::STEREO,
        );
        frame.set_rate(48000);
        Ok(Self {
            encoder: opened,
            frame,
        })
    }

    fn parameters(&self) -> codec::Parameters {
        codec::Parameters::from(&self.encoder)
    }

    fn encode(&mut self, samples: &[[f32; 2]], pts: i64) -> Result<Vec<Packet>> {
        ensure!(samples.len() == 1024, "Expected 1024 audio samples");
        unsafe {
            check(ffi::av_frame_make_writable(self.frame.as_mut_ptr()))?;
        }
        self.frame.set_rate(48000);
        self.frame.set_pts(Some(pts));
        for channel in 0..2 {
            for (out, input) in self
                .frame
                .plane_mut::<f32>(channel)
                .iter_mut()
                .zip(samples.iter())
            {
                *out = input[channel];
            }
        }
        self.encoder.send_frame(&self.frame)?;
        let mut packets = Vec::new();
        loop {
            let mut packet = Packet::empty();
            match self.encoder.receive_packet(&mut packet) {
                Ok(()) => packets.push(packet),
                Err(ff::Error::Other { errno }) if errno == libc::EAGAIN => break,
                Err(ff::Error::Eof) => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(packets)
    }

    fn flush(&mut self) -> Result<Vec<Packet>> {
        match self.encoder.send_eof() {
            Ok(()) | Err(ff::Error::Eof) => {}
            Err(ff::Error::Other { errno }) if errno == libc::EINVAL => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        }
        let mut packets = Vec::new();
        loop {
            let mut packet = Packet::empty();
            match self.encoder.receive_packet(&mut packet) {
                Ok(()) => packets.push(packet),
                Err(ff::Error::Other { errno }) if errno == libc::EAGAIN => break,
                Err(ff::Error::Eof) => break,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(packets)
    }
}

const DEFAULT_RTMP_IO_TIMEOUT: Duration = Duration::from_secs(10);
const RTMP_STOP_GRACE_TIMEOUT: Duration = Duration::from_millis(500);
const RTMP_PACKET_QUEUE_CAPACITY: usize = 180;

struct RtmpInterruptState {
    stop_requested: Arc<AtomicBool>,
    connected: AtomicBool,
    origin: Instant,
    /// Monotonic deadline in nanoseconds since `origin` (`0` = no active per-op deadline).
    deadline_ns: AtomicU64,
    /// Grace deadline latched once `stop_requested` fires on an established connection so
    /// `write_trailer()` finishes cleanly on healthy sockets while aborting wedged writes.
    stop_deadline_ns: AtomicU64,
}

impl RtmpInterruptState {
    fn new(stop_requested: Arc<AtomicBool>) -> Self {
        Self {
            stop_requested,
            connected: AtomicBool::new(false),
            origin: Instant::now(),
            deadline_ns: AtomicU64::new(0),
            stop_deadline_ns: AtomicU64::new(0),
        }
    }

    fn mark_connected(&self) {
        self.connected.store(true, Ordering::Release);
    }

    fn set_deadline(&self, timeout: Duration) {
        let now_ns = self.origin.elapsed().as_nanos() as u64;
        let add_ns = timeout.as_nanos().min(u64::MAX as u128 / 2) as u64;
        let target = now_ns.saturating_add(add_ns).max(1);
        self.deadline_ns.store(target, Ordering::Release);
    }

    fn clear_deadline(&self) {
        self.deadline_ns.store(0, Ordering::Release);
    }

    fn stop_grace_expired(&self, now_ns: u64) -> bool {
        if !self.connected.load(Ordering::Acquire) {
            return true;
        }
        let mut stop_dl = self.stop_deadline_ns.load(Ordering::Acquire);
        if stop_dl == 0 {
            let grace_ns = RTMP_STOP_GRACE_TIMEOUT.as_nanos() as u64;
            let candidate = now_ns.saturating_add(grace_ns).max(1);
            stop_dl = match self.stop_deadline_ns.compare_exchange(
                0,
                candidate,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => candidate,
                Err(existing) => existing,
            };
        }
        now_ns >= stop_dl
    }

    fn should_interrupt(&self) -> bool {
        let now_ns = self.origin.elapsed().as_nanos() as u64;
        if self.stop_requested.load(Ordering::Acquire) && self.stop_grace_expired(now_ns) {
            return true;
        }
        let deadline = self.deadline_ns.load(Ordering::Acquire);
        deadline != 0 && now_ns >= deadline
    }
}

unsafe extern "C" fn rtmp_interrupt_callback(opaque: *mut libc::c_void) -> libc::c_int {
    if opaque.is_null() {
        return 0;
    }
    let state = &*(opaque as *const RtmpInterruptState);
    i32::from(state.should_interrupt())
}

unsafe fn open_rtmp_avio(
    ctx: *mut ffi::AVFormatContext,
    c_url: &CString,
    interrupt_state: &RtmpInterruptState,
    io_timeout: Duration,
) -> Result<()> {
    let mut raw_opts: *mut ffi::AVDictionary = ptr::null_mut();
    let timeout_us = CString::new(io_timeout.as_micros().max(50_000).to_string()).unwrap();
    let k_rw_timeout = CString::new("rw_timeout").unwrap();
    let k_tcp_nodelay = CString::new("tcp_nodelay").unwrap();
    let v_one = CString::new("1").unwrap();
    ffi::av_dict_set(&mut raw_opts, k_rw_timeout.as_ptr(), timeout_us.as_ptr(), 0);
    ffi::av_dict_set(&mut raw_opts, k_tcp_nodelay.as_ptr(), v_one.as_ptr(), 0);

    interrupt_state.set_deadline(io_timeout);
    let open_res = ffi::avio_open2(
        &mut (*ctx).pb,
        c_url.as_ptr(),
        ffi::AVIO_FLAG_WRITE,
        &(*ctx).interrupt_callback,
        &mut raw_opts,
    );
    interrupt_state.clear_deadline();
    ffi::av_dict_free(&mut raw_opts);
    check(open_res).context("Failed to connect to RTMP ingest server")
}

fn open_rtmp_flv_output(
    url: &str,
    interrupt_state: &RtmpInterruptState,
    io_timeout: Duration,
) -> Result<format::context::Output> {
    ff::init()?;
    let c_url = CString::new(url).context("RTMP URL contains interior NUL byte")?;
    let c_format = CString::new("flv").unwrap();

    unsafe {
        let mut ctx: *mut ffi::AVFormatContext = ptr::null_mut();
        check(ffi::avformat_alloc_output_context2(
            &mut ctx,
            ptr::null_mut(),
            c_format.as_ptr(),
            c_url.as_ptr(),
        ))
        .context("Failed to allocate RTMP FLV output context")?;
        ensure!(
            !ctx.is_null(),
            "avformat_alloc_output_context2 returned null"
        );

        (*ctx).interrupt_callback = ffi::AVIOInterruptCB {
            callback: Some(rtmp_interrupt_callback),
            opaque: (interrupt_state as *const RtmpInterruptState)
                .cast_mut()
                .cast::<libc::c_void>(),
        };

        if ((*(*ctx).oformat).flags & ffi::AVFMT_NOFILE) == 0 {
            if let Err(e) = open_rtmp_avio(ctx, &c_url, interrupt_state, io_timeout) {
                ffi::avformat_free_context(ctx);
                return Err(e);
            }
        }
        Ok(format::context::Output::wrap(ctx))
    }
}

fn write_packet_with_deadline(
    pkt: &mut Packet,
    output: &mut format::context::Output,
    interrupt_state: &RtmpInterruptState,
    io_timeout: Duration,
) -> Result<()> {
    interrupt_state.set_deadline(io_timeout);
    let res = pkt.write_interleaved(output);
    interrupt_state.clear_deadline();
    res.context("Failed to write packet to RTMP ingest")
}

pub struct BroadcastHandle {
    pub status: Arc<Mutex<BroadcastStatus>>,
    pub metrics: Arc<BroadcastMetrics>,
    pub stop: Arc<AtomicBool>,
    pub video_tx: Sender<VideoFrame>,
    pub video_free_rx: Receiver<Vec<u8>>,
    pub video_free_tx: Sender<Vec<u8>>,
    audio_tap: Arc<crate::replay::AudioTap>,
    done_rx: Option<Receiver<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

type StopJoinPair = Mutex<Option<(Option<Receiver<()>>, std::thread::JoinHandle<()>)>>;

fn drain_stop_pair(pair: &StopJoinPair) {
    let Ok(mut guard) = pair.lock() else {
        return;
    };
    let Some((done_rx, thread)) = guard.take() else {
        return;
    };
    if let Some(rx) = done_rx {
        let _ = rx.recv_timeout(Duration::from_secs(3));
    }
    let _ = thread.join();
}

impl BroadcastHandle {
    pub fn is_live(&self) -> bool {
        matches!(*self.status.lock().unwrap(), BroadcastStatus::Live { .. })
    }

    pub fn status(&self) -> BroadcastStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.audio_tap.unregister_broadcast_routes();
        {
            let mut st = self.status.lock().unwrap();
            if !matches!(*st, BroadcastStatus::Error(_)) {
                *st = BroadcastStatus::Offline;
            }
        }
        let done_rx = self.done_rx.take();
        let Some(t) = self.thread.take() else {
            return;
        };
        let pair = Arc::new(Mutex::new(Some((done_rx, t))));
        let pair_bg = Arc::clone(&pair);
        let spawned = std::thread::Builder::new()
            .name("twitch-broadcast-stop".into())
            .spawn(move || drain_stop_pair(&pair_bg));
        if spawned.is_err() {
            drain_stop_pair(&pair);
        }
    }

    #[cfg(test)]
    pub(crate) fn stop_and_wait(&mut self, timeout: Duration) -> bool {
        self.stop.store(true, Ordering::Release);
        self.audio_tap.unregister_broadcast_routes();
        {
            let mut st = self.status.lock().unwrap();
            if !matches!(*st, BroadcastStatus::Error(_)) {
                *st = BroadcastStatus::Offline;
            }
        }
        let completed = self
            .done_rx
            .take()
            .is_none_or(|rx| rx.recv_timeout(timeout).is_ok());
        if let Some(t) = self.thread.take() {
            if completed {
                let _ = t.join();
            } else {
                let _ = std::thread::Builder::new()
                    .name("twitch-broadcast-stop".into())
                    .spawn(move || {
                        let _ = t.join();
                    });
            }
        }
        completed
    }

    #[cfg(test)]
    pub fn mock_live(audio_tap: Arc<crate::replay::AudioTap>) -> Self {
        let (video_tx, _video_rx) = crossbeam_channel::unbounded();
        let (video_free_tx, video_free_rx) = crossbeam_channel::unbounded();
        Self {
            status: Arc::new(Mutex::new(BroadcastStatus::Live {
                started_at: Instant::now(),
            })),
            metrics: Arc::new(BroadcastMetrics::default()),
            stop: Arc::new(AtomicBool::new(false)),
            video_tx,
            video_free_rx,
            video_free_tx,
            audio_tap,
            done_rx: None,
            thread: None,
        }
    }
}

impl Drop for BroadcastHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Spawns the background Twitch broadcast worker thread.
pub fn start_broadcast(
    config: BroadcastConfig,
    audio_tap: Arc<crate::replay::AudioTap>,
) -> Result<BroadcastHandle> {
    start_broadcast_with_timeout(config, audio_tap, DEFAULT_RTMP_IO_TIMEOUT)
}

fn allocate_video_buffers() -> (Sender<Vec<u8>>, Receiver<Vec<u8>>) {
    const MAX_BROADCAST_FRAME_BYTES: usize = 1920 * 1080 * 4;
    let (vfree_tx, vfree_rx) = bounded::<Vec<u8>>(4);
    for _ in 0..4 {
        let mut buf = vec![0u8; MAX_BROADCAST_FRAME_BYTES];
        for page in buf.chunks_mut(4096) {
            page[0] = 0;
        }
        let _ = vfree_tx.send(buf);
    }
    (vfree_tx, vfree_rx)
}

struct AudioQueuePair {
    ready_tx: Sender<AudioBlock>,
    ready_rx: Receiver<AudioBlock>,
    free_tx: Sender<AudioBlock>,
    free_rx: Receiver<AudioBlock>,
}

fn allocate_audio_queue_pair() -> AudioQueuePair {
    let (ready_tx, ready_rx) = bounded::<AudioBlock>(AUDIO_BLOCKS);
    let (free_tx, free_rx) = bounded::<AudioBlock>(AUDIO_BLOCKS);
    for _ in 0..AUDIO_BLOCKS {
        let _ = free_tx.send(AudioBlock {
            samples: Box::new([0.; AUDIO_SAMPLES]),
            len: 0,
            rate: 48000,
            channels: 2,
            at: 0,
            continuous: false,
        });
    }
    AudioQueuePair {
        ready_tx,
        ready_rx,
        free_tx,
        free_rx,
    }
}

fn make_audio_route(
    ready: Sender<AudioBlock>,
    free: Receiver<AudioBlock>,
    stop: Arc<AtomicBool>,
    dropped: Arc<AtomicU64>,
) -> AudioRoute {
    AudioRoute {
        ready,
        free,
        stop,
        dropped,
        partial: None,
        next_continuous: false,
        format: None,
    }
}

fn finalize_broadcast_status(
    result: Result<()>,
    stop: &AtomicBool,
    status: &Mutex<BroadcastStatus>,
    audio_tap: &crate::replay::AudioTap,
) {
    let stopped_by_user = stop.load(Ordering::Acquire);
    if !stopped_by_user {
        audio_tap.unregister_broadcast_routes();
    }
    match result {
        Err(e) if !stopped_by_user => {
            tracing::error!("Twitch broadcast stopped with error: {e:#}");
            *status.lock().unwrap() = BroadcastStatus::Error(format!("{e:#}"));
        }
        _ => {
            let mut st = status.lock().unwrap();
            if !matches!(*st, BroadcastStatus::Error(_)) {
                *st = BroadcastStatus::Offline;
            }
        }
    }
}

struct BroadcastAudioChannels {
    game_rx: Receiver<AudioBlock>,
    game_free_tx: Sender<AudioBlock>,
    mic_rx: Receiver<AudioBlock>,
    mic_free_tx: Sender<AudioBlock>,
}

fn setup_broadcast_audio_routes(
    audio_tap: &crate::replay::AudioTap,
    stop: &Arc<AtomicBool>,
    audio_dropped: &Arc<AtomicU64>,
) -> BroadcastAudioChannels {
    let game = allocate_audio_queue_pair();
    let mic = allocate_audio_queue_pair();
    audio_tap.register_broadcast_routes(
        make_audio_route(
            game.ready_tx,
            game.free_rx,
            stop.clone(),
            audio_dropped.clone(),
        ),
        make_audio_route(
            mic.ready_tx,
            mic.free_rx,
            stop.clone(),
            audio_dropped.clone(),
        ),
    );
    BroadcastAudioChannels {
        game_rx: game.ready_rx,
        game_free_tx: game.free_tx,
        mic_rx: mic.ready_rx,
        mic_free_tx: mic.free_tx,
    }
}

fn start_broadcast_with_timeout(
    config: BroadcastConfig,
    audio_tap: Arc<crate::replay::AudioTap>,
    io_timeout: Duration,
) -> Result<BroadcastHandle> {
    ensure!(
        !config.stream_key.trim().is_empty(),
        "Twitch stream key is required"
    );
    let status = Arc::new(Mutex::new(BroadcastStatus::Connecting));
    let metrics = Arc::new(BroadcastMetrics::default());
    let stop = Arc::new(AtomicBool::new(false));
    let (done_tx, done_rx) = bounded::<()>(1);
    let (video_tx, video_rx) = bounded::<VideoFrame>(3);
    let (video_free_tx, video_free_rx) = allocate_video_buffers();
    let audio = setup_broadcast_audio_routes(&audio_tap, &stop, &metrics.audio_dropped);
    let input = BroadcastLoopInput {
        config,
        video_rx,
        audio,
        status: status.clone(),
        metrics: metrics.clone(),
        stop: stop.clone(),
        audio_tap: audio_tap.clone(),
        io_timeout,
    };
    let thread = spawn_broadcast_worker(input, done_tx)?;
    Ok(BroadcastHandle {
        status,
        metrics,
        stop,
        video_tx,
        video_free_rx,
        video_free_tx,
        audio_tap,
        done_rx: Some(done_rx),
        thread: Some(thread),
    })
}

fn spawn_broadcast_worker(
    input: BroadcastLoopInput,
    done_tx: Sender<()>,
) -> Result<std::thread::JoinHandle<()>> {
    let status = input.status.clone();
    let stop = input.stop.clone();
    let audio_tap = input.audio_tap.clone();
    let handle = std::thread::Builder::new()
        .name("twitch-broadcast".into())
        .spawn(move || {
            let result = run_broadcast_loop(input);
            finalize_broadcast_status(result, &stop, &status, &audio_tap);
            let _ = done_tx.send(());
        })?;
    Ok(handle)
}

#[derive(Clone, Copy)]
enum RtmpMediaKind {
    Video { fallback_pts: i64 },
    Audio,
}

struct QueuedRtmpPacket {
    kind: RtmpMediaKind,
    in_time_base: Rational,
    packet: Packet,
}

struct RtmpWriterConfig {
    url: String,
    video_params: codec::Parameters,
    audio_params: codec::Parameters,
    pkt_rx: Receiver<QueuedRtmpPacket>,
    status: Arc<Mutex<BroadcastStatus>>,
    metrics: Arc<BroadcastMetrics>,
    stop: Arc<AtomicBool>,
    io_timeout: Duration,
}

struct RtmpMuxState {
    video_out_tb: Rational,
    audio_out_tb: Rational,
    last_video_mux_dts: i64,
    last_audio_mux_dts: i64,
    last_stat_time: Instant,
    video_packets_this_sec: u32,
    bytes_this_sec: u64,
}

impl RtmpMuxState {
    fn new(output: &format::context::Output) -> Self {
        let video_out_tb = output
            .stream(0)
            .map(|s| s.time_base())
            .unwrap_or(Rational(1, 1000));
        let audio_out_tb = output
            .stream(1)
            .map(|s| s.time_base())
            .unwrap_or(Rational(1, 1000));
        Self {
            video_out_tb,
            audio_out_tb,
            last_video_mux_dts: -1,
            last_audio_mux_dts: -1,
            last_stat_time: Instant::now(),
            video_packets_this_sec: 0,
            bytes_this_sec: 0,
        }
    }

    fn prepare_packet(&mut self, item: &mut QueuedRtmpPacket) {
        match item.kind {
            RtmpMediaKind::Video { fallback_pts } => {
                if item.in_time_base != self.video_out_tb {
                    item.packet.rescale_ts(item.in_time_base, self.video_out_tb);
                }
                let dts = item
                    .packet
                    .dts()
                    .unwrap_or(fallback_pts)
                    .max(self.last_video_mux_dts + 1);
                let pts = item.packet.pts().unwrap_or(fallback_pts).max(dts);
                self.last_video_mux_dts = dts;
                item.packet.set_stream(0);
                item.packet.set_position(-1);
                item.packet.set_pts(Some(pts));
                item.packet.set_dts(Some(dts));
            }
            RtmpMediaKind::Audio => {
                if item.in_time_base != self.audio_out_tb {
                    item.packet.rescale_ts(item.in_time_base, self.audio_out_tb);
                }
                let dts = item
                    .packet
                    .dts()
                    .unwrap_or(0)
                    .max(0)
                    .max(self.last_audio_mux_dts + 1);
                let pts = item.packet.pts().unwrap_or(dts).max(dts);
                self.last_audio_mux_dts = dts;
                item.packet.set_stream(1);
                item.packet.set_position(-1);
                item.packet.set_pts(Some(pts));
                item.packet.set_dts(Some(dts));
            }
        }
    }

    fn record_sent(&mut self, kind: RtmpMediaKind, pkt_bytes: u64, metrics: &BroadcastMetrics) {
        self.bytes_this_sec += pkt_bytes;
        if matches!(kind, RtmpMediaKind::Video { .. }) {
            self.video_packets_this_sec += 1;
            metrics.frames_sent.fetch_add(1, Ordering::Relaxed);
        }
        if self.last_stat_time.elapsed() >= Duration::from_secs(1) {
            let elapsed = self.last_stat_time.elapsed().as_secs_f32();
            let fps = ((self.video_packets_this_sec as f32 / elapsed) * 10.0).round() as u32;
            let kbps = ((self.bytes_this_sec as f32 * 8.0 / 1000.0) / elapsed).round() as u32;
            metrics.current_fps.store(fps, Ordering::Relaxed);
            metrics.current_bitrate_kbps.store(kbps, Ordering::Relaxed);
            metrics
                .bytes_sent
                .fetch_add(self.bytes_this_sec, Ordering::Relaxed);
            self.video_packets_this_sec = 0;
            self.bytes_this_sec = 0;
            self.last_stat_time = Instant::now();
        }
    }
}

fn enqueue_rtmp_packet(
    pkt_tx: &Sender<QueuedRtmpPacket>,
    item: QueuedRtmpPacket,
    stop: &AtomicBool,
    writer_failed: &AtomicBool,
) -> bool {
    let mut pending = item;
    while !stop.load(Ordering::Acquire) && !writer_failed.load(Ordering::Acquire) {
        match pkt_tx.send_timeout(pending, Duration::from_millis(20)) {
            Ok(()) => return true,
            Err(crossbeam_channel::SendTimeoutError::Timeout(returned)) => {
                pending = returned;
            }
            Err(crossbeam_channel::SendTimeoutError::Disconnected(_)) => return false,
        }
    }
    false
}

fn setup_rtmp_output(
    cfg: &RtmpWriterConfig,
    interrupt_state: &RtmpInterruptState,
) -> Result<format::context::Output> {
    let mut output = open_rtmp_flv_output(&cfg.url, interrupt_state, cfg.io_timeout)?;
    {
        let mut v_stream = output.add_stream(encoder::find(cfg.video_params.id()))?;
        v_stream.set_parameters(cfg.video_params.clone());
        v_stream.set_time_base((1, 1000)); // FLV standard 1ms timebase

        let mut a_stream = output.add_stream(encoder::find(cfg.audio_params.id()))?;
        a_stream.set_parameters(cfg.audio_params.clone());
        a_stream.set_time_base((1, 1000));
    }
    let mut muxer_opts = ff::Dictionary::new();
    muxer_opts.set("flvflags", "no_duration_filesize");
    interrupt_state.set_deadline(cfg.io_timeout);
    let header_res = output.write_header_with(muxer_opts);
    interrupt_state.clear_deadline();
    header_res.context("Failed to connect or send stream header to Twitch ingest")?;
    Ok(output)
}

fn run_rtmp_writer(cfg: RtmpWriterConfig) -> Result<()> {
    // `interrupt_state` is declared before `output` so it strictly outlives `output`
    // (including `avio_closep` inside `Drop for Output`).
    let interrupt_state = Box::new(RtmpInterruptState::new(cfg.stop.clone()));
    let mut output = setup_rtmp_output(&cfg, &interrupt_state)?;

    interrupt_state.mark_connected();
    if !cfg.stop.load(Ordering::Acquire) {
        *cfg.status.lock().unwrap() = BroadcastStatus::Live {
            started_at: Instant::now(),
        };
    }

    let mut mux = RtmpMuxState::new(&output);
    while let Ok(mut item) = cfg.pkt_rx.recv() {
        mux.prepare_packet(&mut item);
        let pkt_bytes = item.packet.size() as u64;
        write_packet_with_deadline(
            &mut item.packet,
            &mut output,
            &interrupt_state,
            cfg.io_timeout,
        )?;
        mux.record_sent(item.kind, pkt_bytes, &cfg.metrics);
    }

    if mux.bytes_this_sec > 0 {
        cfg.metrics
            .bytes_sent
            .fetch_add(mux.bytes_this_sec, Ordering::Relaxed);
    }

    interrupt_state.set_deadline(RTMP_STOP_GRACE_TIMEOUT);
    let _ = output.write_trailer();
    interrupt_state.clear_deadline();
    drop(output);
    drop(interrupt_state);
    Ok(())
}

struct BroadcastLoopInput {
    config: BroadcastConfig,
    video_rx: Receiver<VideoFrame>,
    audio: BroadcastAudioChannels,
    status: Arc<Mutex<BroadcastStatus>>,
    metrics: Arc<BroadcastMetrics>,
    stop: Arc<AtomicBool>,
    audio_tap: Arc<crate::replay::AudioTap>,
    io_timeout: Duration,
}

fn wait_for_first_frame(video_rx: &Receiver<VideoFrame>, stop: &AtomicBool) -> Option<VideoFrame> {
    while !stop.load(Ordering::Acquire) {
        if let Ok(frame) = video_rx.recv_timeout(Duration::from_millis(50)) {
            return Some(frame);
        }
    }
    None
}

fn format_rtmp_url(config: &BroadcastConfig) -> String {
    let base = config.ingest_server.trim();
    if base.ends_with('/') {
        format!("{}{}", base, config.stream_key.trim())
    } else {
        format!("{}/{}", base, config.stream_key.trim())
    }
}

struct WriterHandle {
    pkt_tx: Sender<QueuedRtmpPacket>,
    writer_failed: Arc<AtomicBool>,
    writer_error: Arc<Mutex<Option<anyhow::Error>>>,
    thread: std::thread::JoinHandle<()>,
}

fn spawn_rtmp_writer_thread(
    input: &BroadcastLoopInput,
    video_params: codec::Parameters,
    audio_params: codec::Parameters,
) -> Result<WriterHandle> {
    let (pkt_tx, pkt_rx) = bounded::<QueuedRtmpPacket>(RTMP_PACKET_QUEUE_CAPACITY);
    let writer_failed = Arc::new(AtomicBool::new(false));
    let writer_error: Arc<Mutex<Option<anyhow::Error>>> = Arc::new(Mutex::new(None));
    let writer_failed_flag = writer_failed.clone();
    let writer_error_slot = writer_error.clone();
    let cfg = RtmpWriterConfig {
        url: format_rtmp_url(&input.config),
        video_params,
        audio_params,
        pkt_rx,
        status: input.status.clone(),
        metrics: input.metrics.clone(),
        stop: input.stop.clone(),
        io_timeout: input.io_timeout,
    };

    let thread = std::thread::Builder::new()
        .name("twitch-rtmp-writer".into())
        .spawn(move || {
            if let Err(err) = run_rtmp_writer(cfg) {
                *writer_error_slot.lock().unwrap() = Some(err);
                writer_failed_flag.store(true, Ordering::Release);
            }
        })
        .context("Failed to spawn twitch-rtmp-writer thread")?;

    Ok(WriterHandle {
        pkt_tx,
        writer_failed,
        writer_error,
        thread,
    })
}

struct BroadcastPipeline {
    video_encoder: LiveVideoEncoder,
    audio_encoder: LiveAudioEncoder,
    pkt_tx: Sender<QueuedRtmpPacket>,
    writer_failed: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    audio_clock: AudioClock,
    mic_clock: AudioClock,
    mixer: TimelineMixer,
    audio_scratch: Vec<[f32; 2]>,
    start_epoch: i64,
    last_audio_sample_pts: Option<i64>,
    last_video_pts: i64,
}

struct BroadcastEncoders {
    video: LiveVideoEncoder,
    audio: LiveAudioEncoder,
}

impl BroadcastPipeline {
    fn new(
        encoders: BroadcastEncoders,
        writer: &WriterHandle,
        input: &BroadcastLoopInput,
        start_epoch: i64,
    ) -> Self {
        Self {
            video_encoder: encoders.video,
            audio_encoder: encoders.audio,
            pkt_tx: writer.pkt_tx.clone(),
            writer_failed: writer.writer_failed.clone(),
            stop: input.stop.clone(),
            audio_clock: AudioClock::new(),
            mic_clock: AudioClock::new(),
            mixer: TimelineMixer::new(),
            audio_scratch: Vec::with_capacity(1024),
            start_epoch,
            last_audio_sample_pts: None,
            last_video_pts: 0,
        }
    }

    fn enqueue_video_packets(&self, pkts: Vec<Packet>, fallback_pts: i64) -> bool {
        for packet in pkts {
            let item = QueuedRtmpPacket {
                kind: RtmpMediaKind::Video { fallback_pts },
                in_time_base: Rational(1, 1000),
                packet,
            };
            if !enqueue_rtmp_packet(&self.pkt_tx, item, &self.stop, &self.writer_failed) {
                return false;
            }
        }
        true
    }

    fn enqueue_audio_packets(&self, pkts: Vec<Packet>) -> bool {
        for packet in pkts {
            let item = QueuedRtmpPacket {
                kind: RtmpMediaKind::Audio,
                in_time_base: Rational(1, 48000),
                packet,
            };
            if !enqueue_rtmp_packet(&self.pkt_tx, item, &self.stop, &self.writer_failed) {
                return false;
            }
        }
        true
    }

    fn drain_audio_and_encode(&mut self, input: &BroadcastLoopInput) -> Result<bool> {
        while let Ok(block) = input.audio.game_rx.try_recv() {
            let _ = self.audio_clock.append_recovering(&block, self.start_epoch);
            let _ = input.audio.game_free_tx.send(block);
        }
        let vol = input.audio_tap.game_volume();
        while let Some(idx) = self.audio_clock.take_into(&mut self.audio_scratch) {
            self.mixer
                .push(MixSource::Game, idx, &self.audio_scratch, vol);
        }

        while let Ok(block) = input.audio.mic_rx.try_recv() {
            let _ = self.mic_clock.append_recovering(&block, self.start_epoch);
            let _ = input.audio.mic_free_tx.send(block);
        }
        while let Some(idx) = self.mic_clock.take_into(&mut self.audio_scratch) {
            self.mixer
                .push(MixSource::Mic, idx, &self.audio_scratch, 1.0);
        }

        while let Some(sample_idx) = self.mixer.take_into(&mut self.audio_scratch) {
            let sample_pts = match self.last_audio_sample_pts {
                Some(prev) => sample_idx.max(prev + 1024),
                None => sample_idx.max(0),
            };
            self.last_audio_sample_pts = Some(sample_pts);
            let pkts = self.audio_encoder.encode(&self.audio_scratch, sample_pts)?;
            if !self.enqueue_audio_packets(pkts) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn step_video(&mut self, video_rx: &Receiver<VideoFrame>) -> Result<bool> {
        let frame = match video_rx.recv_timeout(Duration::from_millis(5)) {
            Ok(frame) => frame,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => return Ok(true),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return Ok(false),
        };
        let frame_ms = ((frame.at - self.start_epoch) as f64 / 1000.0).round() as i64;
        let pts = frame_ms.max(self.last_video_pts + 1);
        self.last_video_pts = pts;
        let dims = VideoDimensions {
            width: frame.width,
            height: frame.height,
        };
        let encode_res = self.video_encoder.encode(&frame.rgba, dims, pts);
        drop(frame);
        Ok(self.enqueue_video_packets(encode_res?, pts))
    }

    fn run_encode_loop(&mut self, input: &BroadcastLoopInput) -> Result<()> {
        while !input.stop.load(Ordering::Acquire) && !self.writer_failed.load(Ordering::Acquire) {
            if !self.drain_audio_and_encode(input)? {
                break;
            }
            if !self.step_video(&input.video_rx)? {
                break;
            }
        }
        Ok(())
    }

    fn flush_to_writer(&mut self) {
        if self.writer_failed.load(Ordering::Acquire) {
            return;
        }
        if let Ok(pkts) = self.video_encoder.flush() {
            for packet in pkts {
                let _ = self.pkt_tx.try_send(QueuedRtmpPacket {
                    kind: RtmpMediaKind::Video {
                        fallback_pts: self.last_video_pts + 1,
                    },
                    in_time_base: Rational(1, 1000),
                    packet,
                });
            }
        }
        if let Ok(pkts) = self.audio_encoder.flush() {
            for packet in pkts {
                let _ = self.pkt_tx.try_send(QueuedRtmpPacket {
                    kind: RtmpMediaKind::Audio,
                    in_time_base: Rational(1, 48000),
                    packet,
                });
            }
        }
    }
}

fn open_broadcast_encoders(
    config: &BroadcastConfig,
    src_dims: VideoDimensions,
) -> Result<BroadcastEncoders> {
    let dst_dims = clamp_broadcast_resolution(src_dims);
    let video = LiveVideoEncoder::new(config, src_dims, dst_dims)?;
    let audio = LiveAudioEncoder::new(config.audio_bitrate_kbps)?;
    Ok(BroadcastEncoders { video, audio })
}

fn run_broadcast_loop(input: BroadcastLoopInput) -> Result<()> {
    let Some(first_frame) = wait_for_first_frame(&input.video_rx, &input.stop) else {
        return Ok(());
    };
    let src_dims = VideoDimensions {
        width: first_frame.width,
        height: first_frame.height,
    };
    let mut encoders = open_broadcast_encoders(&input.config, src_dims)?;
    let writer = spawn_rtmp_writer_thread(
        &input,
        encoders.video.parameters(),
        encoders.audio.parameters(),
    )?;

    let start_epoch = first_frame.at;
    let first_encode_res = encoders.video.encode(&first_frame.rgba, src_dims, 0);
    drop(first_frame);

    let mut pipeline = BroadcastPipeline::new(encoders, &writer, &input, start_epoch);
    let loop_result = first_encode_res.and_then(|pkts| {
        pipeline.enqueue_video_packets(pkts, 0);
        pipeline.run_encode_loop(&input)
    });
    if loop_result.is_ok() {
        pipeline.flush_to_writer();
    }
    drop(pipeline);
    drop(writer.pkt_tx);
    let _ = writer.thread.join();

    loop_result?;
    if let Some(err) = writer.writer_error.lock().unwrap().take() {
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dims(width: u32, height: u32) -> VideoDimensions {
        VideoDimensions { width, height }
    }

    #[test]
    fn test_clamp_broadcast_resolution_4k() {
        // 4K 16:9 downscales to 1080p
        assert_eq!(
            clamp_broadcast_resolution(dims(3840, 2160)),
            dims(1920, 1080)
        );
    }

    #[test]
    fn test_clamp_broadcast_resolution_1080p() {
        // 1080p is unchanged
        assert_eq!(
            clamp_broadcast_resolution(dims(1920, 1080)),
            dims(1920, 1080)
        );
    }

    #[test]
    fn test_clamp_broadcast_resolution_720p() {
        // Native 720p is kept at 720p (not upscaled)
        assert_eq!(clamp_broadcast_resolution(dims(1280, 720)), dims(1280, 720));
    }

    #[test]
    fn test_clamp_broadcast_resolution_odd_dimensions() {
        // Odd numbers are truncated to even numbers for YUV420P compatibility
        let out = clamp_broadcast_resolution(dims(1919, 1079));
        assert_eq!(out.width % 2, 0);
        assert_eq!(out.height % 2, 0);
        assert!(out.width <= 1920 && out.height <= 1080);
    }

    #[test]
    fn test_clamp_broadcast_resolution_ultrawide() {
        // 3440x1440 (21:9) downscaled fits within 1920x1080 with even dimensions
        let out = clamp_broadcast_resolution(dims(3440, 1440));
        assert_eq!(out.width, 1920);
        assert_eq!(out.height % 2, 0);
        assert!(out.height <= 1080);
    }

    #[test]
    fn test_clamp_broadcast_resolution_vertical() {
        // Vertical 9:16 fits within max 1080 height
        let out = clamp_broadcast_resolution(dims(1080, 1920));
        assert_eq!(out.height, 1080);
        assert_eq!(out.width % 2, 0);
        assert!(out.width <= 1920);
    }

    #[test]
    fn test_broadcast_default_settings() {
        let config = crate::config::models::TwitchConfig::default();
        assert_eq!(config.video_bitrate_kbps, 6000);
        assert_eq!(config.audio_bitrate_kbps, 160);
        assert_eq!(config.video_encoder, StreamingVideoEncoder::SoftwareX264);
        assert_eq!(config.encoder_preset, "veryfast");
        assert_eq!(
            config.audio_encoder,
            crate::config::models::StreamingAudioEncoder::Aac
        );
        assert_eq!(config.ingest_server, "rtmps://live.twitch.tv:443/app/");
        assert!(config.stream_key.is_empty());
    }

    #[test]
    fn test_broadcast_audio_tap_volume_control() {
        let tap = crate::replay::AudioTap::default();
        assert_eq!(tap.game_volume(), 1.0);

        tap.set_game_volume(0.75);
        assert_eq!(tap.game_volume(), 0.75);

        tap.set_game_volume(0.0);
        assert_eq!(tap.game_volume(), 0.0);

        tap.set_game_volume(0.5);
        assert_eq!(tap.game_volume(), 0.5);
    }

    #[test]
    fn test_broadcast_mixer_respects_master_game_volume() {
        let n = crate::replay::config::AUDIO_FRAME_SIZE;

        let mut mixer = TimelineMixer::new();
        // Game audio fed with volume = 0.75 (raw amplitude 0.4 -> 0.3)
        let game_samples = vec![[0.4, 0.4]; n];
        mixer.push(MixSource::Game, 0, &game_samples, 0.75);

        // Mic audio fed with volume = 1.0 (raw amplitude 0.2 -> 0.2)
        let mic_samples = vec![[0.2, 0.2]; n];
        mixer.push(MixSource::Mic, 0, &mic_samples, 1.0);

        let (_, mixed) = mixer.take().expect("Should produce mixed frame");
        // Expected: 0.4 * 0.75 + 0.2 * 1.0 = 0.3 + 0.2 = 0.5
        assert_eq!(mixed.len(), n);
        assert!((mixed[0][0] - 0.5).abs() < 1e-6);
        assert!((mixed[0][1] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn test_broadcast_mixer_muted_game_volume_leaves_only_mic() {
        let n = crate::replay::config::AUDIO_FRAME_SIZE;

        let mut mixer = TimelineMixer::new();
        // Game audio muted (volume = 0.0)
        let game_samples = vec![[0.8, 0.8]; n];
        mixer.push(MixSource::Game, 0, &game_samples, 0.0);

        // Mic audio at 0.35
        let mic_samples = vec![[0.35, 0.35]; n];
        mixer.push(MixSource::Mic, 0, &mic_samples, 1.0);

        let (_, mixed) = mixer.take().expect("Should produce mixed frame");
        // Expected: 0.8 * 0.0 + 0.35 = 0.35
        assert_eq!(mixed.len(), n);
        assert!((mixed[0][0] - 0.35).abs() < 1e-6);
        assert!((mixed[0][1] - 0.35).abs() < 1e-6);
    }

    #[test]
    fn test_stalled_rtmp_handshake_interrupted_promptly_by_stop_f21() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock rtmp server");
        let addr = listener.local_addr().unwrap();
        let (accepted_tx, accepted_rx) = crossbeam_channel::bounded::<()>(1);
        let (release_server_tx, release_server_rx) = crossbeam_channel::bounded::<()>(1);

        let server_thread = std::thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                let _ = accepted_tx.send(());
                // Hold the TCP connection open without completing the RTMP handshake
                let _ = release_server_rx.recv_timeout(Duration::from_secs(5));
            }
        });

        let config = BroadcastConfig {
            video_bitrate_kbps: 1000,
            audio_bitrate_kbps: 128,
            video_encoder: StreamingVideoEncoder::SoftwareX264,
            encoder_preset: "ultrafast".to_string(),
            ingest_server: format!("rtmp://{addr}/app"),
            stream_key: "live_test_key".to_string(),
            render_device: String::new(),
        };
        let tap = Arc::new(crate::replay::AudioTap::default());
        let mut handle = start_broadcast(config, tap).expect("start broadcast");

        // Send first video frame so worker enters `open_rtmp_flv_output` (`avio_open2`)
        let mut rgba = handle.video_free_rx.recv().expect("get free frame buffer");
        rgba.resize(64 * 64 * 4, 0);
        let shared = crate::replay::SharedFrameBytes::from_broadcast_pool(
            rgba,
            handle.video_free_tx.clone(),
        );
        handle
            .video_tx
            .send(VideoFrame {
                rgba: shared,
                width: 64,
                height: 64,
                at: 0,
                generation: 0,
            })
            .expect("send first video frame");

        accepted_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("RTMP server accepted connection and stalled handshake");

        // Stop the broadcast while `avio_open2` is blocked on the stalled RTMP handshake
        let stop_start = Instant::now();
        assert!(
            handle.stop_and_wait(Duration::from_secs(1)),
            "Broadcast worker failed to interrupt stalled RTMP handshake within 1s"
        );
        let stop_elapsed = stop_start.elapsed();

        assert!(
            stop_elapsed < Duration::from_secs(1),
            "BroadcastHandle::stop() should interrupt stalled RTMP handshake promptly, took {:?}",
            stop_elapsed
        );
        assert_eq!(handle.status(), BroadcastStatus::Offline);

        let _ = release_server_tx.send(());
        let _ = server_thread.join();
    }

    #[test]
    fn test_stalled_rtmp_handshake_times_out_via_deadline_without_stop_f21() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock rtmp server");
        let addr = listener.local_addr().unwrap();
        let (release_server_tx, release_server_rx) = crossbeam_channel::bounded::<()>(1);

        let server_thread = std::thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                // Hold the TCP connection open without completing the RTMP handshake
                let _ = release_server_rx.recv_timeout(Duration::from_secs(5));
            }
        });

        let config = BroadcastConfig {
            video_bitrate_kbps: 1000,
            audio_bitrate_kbps: 128,
            video_encoder: StreamingVideoEncoder::SoftwareX264,
            encoder_preset: "ultrafast".to_string(),
            ingest_server: format!("rtmp://{addr}/app"),
            stream_key: "live_test_key".to_string(),
            render_device: String::new(),
        };
        let tap = Arc::new(crate::replay::AudioTap::default());
        let mut handle = start_broadcast_with_timeout(config, tap, Duration::from_millis(200))
            .expect("start broadcast with 200ms io_timeout");

        let mut rgba = handle.video_free_rx.recv().expect("get free frame buffer");
        rgba.resize(64 * 64 * 4, 0);
        let shared = crate::replay::SharedFrameBytes::from_broadcast_pool(
            rgba,
            handle.video_free_tx.clone(),
        );
        handle
            .video_tx
            .send(VideoFrame {
                rgba: shared,
                width: 64,
                height: 64,
                at: 0,
                generation: 0,
            })
            .expect("send first video frame");

        let wait_start = Instant::now();
        let mut timed_out_with_error = false;
        while wait_start.elapsed() < Duration::from_secs(3) {
            if matches!(handle.status(), BroadcastStatus::Error(_)) {
                timed_out_with_error = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        assert!(
            timed_out_with_error,
            "stalled RTMP handshake must fail with BroadcastStatus::Error within per-operation deadline, got {:?}",
            handle.status()
        );

        handle.stop();
        let _ = release_server_tx.send(());
        let _ = server_thread.join();
    }

    #[test]
    fn test_broadcast_stop_returns_immediately_without_blocking_ui_thread() {
        let tap = Arc::new(crate::replay::AudioTap::default());
        let (video_tx, _video_rx) = crossbeam_channel::bounded(3);
        let (video_free_tx, video_free_rx) = crossbeam_channel::bounded(4);
        let (done_tx, done_rx) = crossbeam_channel::bounded::<()>(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded::<()>(1);

        let worker_thread = std::thread::spawn(move || {
            let _ = release_rx.recv_timeout(Duration::from_millis(500));
            let _ = done_tx.send(());
        });

        let mut handle = BroadcastHandle {
            status: Arc::new(Mutex::new(BroadcastStatus::Live {
                started_at: Instant::now(),
            })),
            metrics: Arc::new(BroadcastMetrics::default()),
            stop: Arc::new(AtomicBool::new(false)),
            video_tx,
            video_free_rx,
            video_free_tx,
            audio_tap: tap,
            done_rx: Some(done_rx),
            thread: Some(worker_thread),
        };

        let start = Instant::now();
        handle.stop();
        let elapsed = start.elapsed();

        assert!(
            elapsed < Duration::from_millis(50),
            "BroadcastHandle::stop() must not block the UI thread on done_rx, took {:?}",
            elapsed
        );
        assert!(handle.stop.load(Ordering::Acquire));
        assert_eq!(handle.status(), BroadcastStatus::Offline);

        let _ = release_tx.send(());
    }

    #[test]
    fn test_dedicated_rtmp_writer_thread_muxes_av_and_writes_clean_flv_trailer() {
        ff::init().unwrap();
        let temp_dir = tempfile::tempdir().unwrap();
        let flv_name = "rtmp_writer_test.flv";
        let flv_path = temp_dir.path().join(flv_name);

        let config = BroadcastConfig {
            video_bitrate_kbps: 800,
            audio_bitrate_kbps: 128,
            video_encoder: StreamingVideoEncoder::SoftwareX264,
            encoder_preset: "ultrafast".to_string(),
            ingest_server: temp_dir.path().to_str().unwrap().to_string(),
            stream_key: flv_name.to_string(),
            render_device: String::new(),
        };
        let tap = Arc::new(crate::replay::AudioTap::default());
        let mut handle = start_broadcast(config, tap.clone()).expect("start broadcast to flv");

        let epoch = 1_000_000i64;
        for i in 0..8i64 {
            let at = epoch + i * 16_667;
            let mut rgba = handle
                .video_free_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("checkout broadcast frame buffer");
            rgba.resize(64 * 64 * 4, (i as u8).wrapping_mul(25));
            let shared = crate::replay::SharedFrameBytes::from_broadcast_pool(
                rgba,
                handle.video_free_tx.clone(),
            );
            handle
                .video_tx
                .send(VideoFrame {
                    rgba: shared,
                    width: 64,
                    height: 64,
                    at,
                    generation: 0,
                })
                .expect("send video frame");

            // Submit 20ms of stereo 48kHz audio per video tick
            let pcm = vec![0.25f32; 960 * 2];
            tap.submit(
                &pcm,
                crate::replay::AudioFormat {
                    rate: 48000,
                    channels: 2,
                },
                at,
            );
            std::thread::sleep(Duration::from_millis(8));
        }

        let wait_live = Instant::now();
        while wait_live.elapsed() < Duration::from_secs(2) {
            if handle.metrics.frames_sent.load(Ordering::Relaxed) >= 4 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        assert!(
            handle.stop_and_wait(Duration::from_secs(3)),
            "Broadcast pipeline should flush encoders and join twitch-rtmp-writer cleanly"
        );
        assert!(handle.metrics.bytes_sent.load(Ordering::Relaxed) > 0);
        assert!(handle.metrics.frames_sent.load(Ordering::Relaxed) >= 4);

        let mut ictx = format::input(&flv_path).expect("open muxed FLV file");
        let v_idx = ictx
            .streams()
            .best(ff::media::Type::Video)
            .expect("FLV has video stream")
            .index();
        let a_idx = ictx
            .streams()
            .best(ff::media::Type::Audio)
            .expect("FLV has audio stream")
            .index();

        let mut video_pkts = 0usize;
        let mut audio_pkts = 0usize;
        let mut prev_v_dts = -1i64;
        for (stream, pkt) in ictx.packets() {
            if stream.index() == v_idx {
                let dts = pkt.dts().unwrap_or(0);
                assert!(dts > prev_v_dts, "Video DTS must be strictly monotonic");
                prev_v_dts = dts;
                video_pkts += 1;
            } else if stream.index() == a_idx {
                audio_pkts += 1;
            }
        }
        assert!(
            video_pkts >= 4,
            "Expected >= 4 video packets, got {video_pkts}"
        );
        assert!(
            audio_pkts >= 2,
            "Expected >= 2 audio packets, got {audio_pkts}"
        );
    }
}
