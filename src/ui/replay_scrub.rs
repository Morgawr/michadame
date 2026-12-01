//! Standalone "Replay Buffer Scrub Player" window (opened with F5):
//! previews a snapshot of the replay buffer at the moment F5 was pressed,
//! allows scrubbing and placing Start/End markers, and saves the trimmed clip to disk.

use crate::app::AppState;
use crate::replay::ScrubSnapshot;
use crate::video::player::{PlayerCommand, PlayerEvent, VideoFileConfig, VideoFilePlaybackHandles};
use crate::video::types::{checkout_frame_buffer, ColorRange, RawFrame, ScalerFilter};
use crossbeam_channel::{Receiver, Sender};
use eframe::egui::{self, Color32, RichText};
use ffmpeg_next::format::Pixel;
use ffmpeg_next::software::scaling::context::Context as ScalingContext;
use ffmpeg_next::software::scaling::flag::Flags as ScalingFlags;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};

/// Designed size (points) of the Replay Buffer Scrub Player window.
const SCRUB_WINDOW_SIZE: egui::Vec2 = egui::vec2(960.0, 680.0);

/// Skip step in seconds for the Skip Back / Skip Forward buttons and Left/Right arrow keys.
const SKIP_STEP_SECS: f64 = 5.0;

/// Maximum preview texture dimensions uploaded for the scrub player.
const MAX_PREVIEW_WIDTH: u32 = 1280;
const MAX_PREVIEW_HEIGHT: u32 = 720;

/// Extra trailing buffer bytes reserved so `libswscale` SIMD horizontal filter routines
/// never read or write past allocation bounds on tight scanlines.
const SWS_SIMD_PADDING_BYTES: usize = 64;

/// Configuration bundle required to start preview playback of a replay snapshot.
pub struct ScrubPlaybackConfig {
    pub master_volume: f32,
    pub scaler_filter: Arc<AtomicU8>,
    pub color_range: Arc<AtomicU8>,
}

pub struct ScrubPlayerHandle {
    pub command_sender: Sender<PlayerCommand>,
    pub rgba_rx: Receiver<egui::ColorImage>,
    pub event_rx: Receiver<PlayerEvent>,
    pub position_us: Arc<AtomicI64>,
    pub is_paused_shared: Arc<AtomicBool>,
    pub is_eof_shared: Arc<AtomicBool>,
    pub stop_requested: Arc<AtomicBool>,
    pub player_thread: Option<JoinHandle<()>>,
    pub converter_thread: Option<JoinHandle<()>>,
}

impl Drop for ScrubPlayerHandle {
    fn drop(&mut self) {
        self.stop_requested.store(true, Ordering::Release);
        let _ = self.command_sender.send(PlayerCommand::Stop);
        let player_handle = self.player_thread.take();
        let converter_handle = self.converter_thread.take();
        if player_handle.is_some() || converter_handle.is_some() {
            let _ = std::thread::Builder::new()
                .name("scrub-player-cleanup".into())
                .spawn(move || {
                    if let Some(handle) = player_handle {
                        let _ = handle.join();
                    }
                    if let Some(handle) = converter_handle {
                        let _ = handle.join();
                    }
                });
        }
    }
}

struct RgbaConverterArgs {
    raw_frame_rx: Receiver<Arc<RawFrame>>,
    rgba_tx: Sender<egui::ColorImage>,
    rgba_rx_evict: Receiver<egui::ColorImage>,
    stop_requested: Arc<AtomicBool>,
    scaler_filter: Arc<AtomicU8>,
    request_repaint: Arc<dyn Fn() + Send + Sync>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FrameDimensions {
    width: u32,
    height: u32,
}

struct RawPlaneLayout {
    offsets: [usize; 3],
    strides: [libc::c_int; 4],
    total_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScrubAction {
    None,
    Cancel,
    Save,
}

#[derive(Default)]
struct ScrubPollResult {
    latest_image: Option<egui::ColorImage>,
    failed_error: Option<String>,
    hit_eof: bool,
    raw_pos_secs: f64,
    repaint: bool,
}

#[derive(Clone, Copy)]
struct PlayheadSample {
    raw_pos_secs: f64,
    hit_eof: bool,
}

#[derive(Clone, Copy)]
struct TimelineRange {
    duration: f64,
    eff_start: f64,
    eff_end: f64,
}

#[derive(Clone, Copy)]
struct TimelineBarSpec {
    bar_width: f32,
    range: TimelineRange,
}

#[derive(Clone, Copy)]
struct TimelineDragArea {
    rect: egui::Rect,
    duration: f64,
}

#[derive(Clone, Copy)]
enum MarkerSide {
    Start,
    End,
}

#[derive(Clone, Copy)]
struct MarkerFlagSpec {
    x: f32,
    color: Color32,
    side: MarkerSide,
}

#[derive(Clone, Copy)]
struct ScrubButtonSpec {
    label: &'static str,
    tooltip: &'static str,
    size: [f32; 2],
    font_size: f32,
    strong: bool,
    text_color: Color32,
    fill: Color32,
    border: Color32,
}

#[derive(Default)]
pub struct ReplayScrubState {
    pub window_open: bool,
    pub loading: bool,
    pub snapshot: Option<ScrubSnapshot>,
    pub player: Option<ScrubPlayerHandle>,
    pub current_position_secs: f64,
    pub duration_secs: f64,
    pub is_paused: bool,
    pub is_eof: bool,
    pub is_seeking: bool,
    pub was_playing_before_scrub: bool,
    pub start_marker_secs: Option<f64>,
    pub end_marker_secs: Option<f64>,
    pub last_seek_sent_secs: Option<f64>,
    pub pending_loop_seek_until: Option<std::time::Instant>,
    pub texture: Option<egui::TextureHandle>,
    pub video_size: (u32, u32),
}

impl ReplayScrubState {
    pub fn is_open(&self) -> bool {
        self.window_open
    }

    pub fn open_pending(&mut self) {
        self.player = None;
        self.snapshot = None;
        self.texture = None;
        self.window_open = false;
        self.loading = true;
        self.current_position_secs = 0.0;
        self.duration_secs = 0.0;
        self.is_paused = false;
        self.is_eof = false;
        self.is_seeking = false;
        self.was_playing_before_scrub = false;
        self.start_marker_secs = None;
        self.end_marker_secs = None;
        self.last_seek_sent_secs = None;
        self.pending_loop_seek_until = None;
    }

    pub fn close(&mut self) {
        self.player = None;
        self.snapshot = None;
        self.texture = None;
        self.window_open = false;
        self.loading = false;
        self.is_seeking = false;
        self.was_playing_before_scrub = false;
        self.start_marker_secs = None;
        self.end_marker_secs = None;
        self.last_seek_sent_secs = None;
        self.pending_loop_seek_until = None;
    }

    fn reset_for_snapshot(&mut self, snapshot: &ScrubSnapshot) {
        self.player = None;
        self.texture = None;
        self.duration_secs = snapshot.duration_secs.max(0.1);
        self.current_position_secs = 0.0;
        self.video_size = (snapshot.width.max(1), snapshot.height.max(1));
        self.is_paused = false;
        self.is_eof = false;
        self.is_seeking = false;
        self.was_playing_before_scrub = false;
        self.start_marker_secs = None;
        self.end_marker_secs = None;
        self.last_seek_sent_secs = None;
        self.pending_loop_seek_until = None;
        self.loading = false;
        self.window_open = true;
    }

    pub fn start_with_snapshot(
        &mut self,
        snapshot: ScrubSnapshot,
        playback: ScrubPlaybackConfig,
        ctx: &egui::Context,
    ) {
        self.reset_for_snapshot(&snapshot);
        let preview_path = snapshot.preview_file.path().to_path_buf();
        self.snapshot = Some(snapshot);
        self.player = Some(spawn_scrub_pipeline(preview_path, playback, ctx));
    }

    /// Returns `(effective_start_secs, effective_end_secs)` using `0.0` and `duration_secs`
    /// when no start or end markers have been placed by the user.
    pub fn effective_markers(&self) -> (f64, f64) {
        let dur = self.duration_secs.max(0.0);
        let start = self.start_marker_secs.unwrap_or(0.0).clamp(0.0, dur);
        let end = self.end_marker_secs.unwrap_or(dur).clamp(0.0, dur);
        if start <= end {
            (start, end)
        } else {
            (end, start)
        }
    }

    pub fn place_start_here(&mut self) {
        let pos = self
            .current_position_secs
            .clamp(0.0, self.duration_secs.max(0.0));
        self.start_marker_secs = Some(pos);
        if self.end_marker_secs.is_some_and(|end| end <= pos + 0.05) {
            self.end_marker_secs = None;
        }
    }

    pub fn place_end_here(&mut self) {
        let pos = self
            .current_position_secs
            .clamp(0.0, self.duration_secs.max(0.0));
        self.end_marker_secs = Some(pos);
        if self
            .start_marker_secs
            .is_some_and(|start| start >= pos - 0.05)
        {
            self.start_marker_secs = None;
        }
    }

    pub fn clear_markers(&mut self) {
        self.start_marker_secs = None;
        self.end_marker_secs = None;
    }

    pub fn seek_to(&mut self, target_secs: f64) {
        let clamped = target_secs.clamp(0.0, self.duration_secs.max(0.0));
        self.current_position_secs = clamped;
        if self
            .last_seek_sent_secs
            .is_some_and(|prev| (clamped - prev).abs() < 0.002)
        {
            return;
        }
        self.last_seek_sent_secs = Some(clamped);
        if let Some(ref player) = self.player {
            player
                .position_us
                .store((clamped * 1_000_000.0) as i64, Ordering::Relaxed);
            let _ = player.command_sender.send(PlayerCommand::Seek(clamped));
        }
    }

    pub fn loop_to_start(&mut self) {
        let (eff_start, _) = self.effective_markers();
        let clamped = eff_start.clamp(0.0, self.duration_secs.max(0.0));
        self.current_position_secs = clamped;
        self.last_seek_sent_secs = Some(clamped);
        self.is_eof = false;
        self.is_paused = false;
        self.pending_loop_seek_until =
            Some(std::time::Instant::now() + std::time::Duration::from_millis(250));
        if let Some(ref player) = self.player {
            player
                .position_us
                .store((clamped * 1_000_000.0) as i64, Ordering::Relaxed);
            player.is_eof_shared.store(false, Ordering::Relaxed);
            player.is_paused_shared.store(false, Ordering::Relaxed);
            let _ = player.command_sender.send(PlayerCommand::Seek(clamped));
            let _ = player.command_sender.send(PlayerCommand::Play);
        }
    }

    pub fn toggle_pause(&mut self) {
        if self.is_paused || self.is_eof {
            let (_, eff_end) = self.effective_markers();
            if self.is_eof || self.current_position_secs >= eff_end - 0.02 {
                self.loop_to_start();
                return;
            }
            self.is_paused = false;
            self.is_eof = false;
            if let Some(ref player) = self.player {
                player.is_paused_shared.store(false, Ordering::Relaxed);
                player.is_eof_shared.store(false, Ordering::Relaxed);
                let _ = player.command_sender.send(PlayerCommand::Play);
            }
        } else {
            self.is_paused = true;
            if let Some(ref player) = self.player {
                player.is_paused_shared.store(true, Ordering::Relaxed);
                let _ = player.command_sender.send(PlayerCommand::Pause);
            }
        }
    }
}

struct ScrubSharedAtomics {
    position_us: Arc<AtomicI64>,
    is_paused: Arc<AtomicBool>,
    is_eof: Arc<AtomicBool>,
    stop_requested: Arc<AtomicBool>,
}

impl ScrubSharedAtomics {
    fn new() -> Self {
        Self {
            position_us: Arc::new(AtomicI64::new(0)),
            is_paused: Arc::new(AtomicBool::new(false)),
            is_eof: Arc::new(AtomicBool::new(false)),
            stop_requested: Arc::new(AtomicBool::new(false)),
        }
    }

    fn playback_handles(
        &self,
        frame_sender: Sender<Arc<RawFrame>>,
        status_sender: Sender<PlayerEvent>,
        command_receiver: Receiver<PlayerCommand>,
    ) -> VideoFilePlaybackHandles {
        VideoFilePlaybackHandles {
            frame_sender,
            status_sender,
            command_receiver,
            position_us: Arc::clone(&self.position_us),
            is_paused_shared: Arc::clone(&self.is_paused),
            is_eof_shared: Arc::clone(&self.is_eof),
        }
    }
    fn into_handle(
        self,
        cmd_tx: Sender<PlayerCommand>,
        rgba_rx: Receiver<egui::ColorImage>,
        event_rx: Receiver<PlayerEvent>,
        threads: ScrubPipelineThreads,
    ) -> ScrubPlayerHandle {
        ScrubPlayerHandle {
            command_sender: cmd_tx,
            rgba_rx,
            event_rx,
            position_us: self.position_us,
            is_paused_shared: self.is_paused,
            is_eof_shared: self.is_eof,
            stop_requested: self.stop_requested,
            player_thread: threads.player,
            converter_thread: threads.converter,
        }
    }
}

struct ScrubPipelineThreads {
    player: Option<JoinHandle<()>>,
    converter: Option<JoinHandle<()>>,
}

struct ScrubChannels {
    raw_frame_tx: Sender<Arc<RawFrame>>,
    raw_frame_rx: Receiver<Arc<RawFrame>>,
    rgba_tx: Sender<egui::ColorImage>,
    rgba_rx: Receiver<egui::ColorImage>,
    event_tx: Sender<PlayerEvent>,
    event_rx: Receiver<PlayerEvent>,
    cmd_tx: Sender<PlayerCommand>,
    cmd_rx: Receiver<PlayerCommand>,
}

impl ScrubChannels {
    fn new() -> Self {
        let (raw_frame_tx, raw_frame_rx) = crossbeam_channel::bounded::<Arc<RawFrame>>(16);
        let (rgba_tx, rgba_rx) = crossbeam_channel::bounded::<egui::ColorImage>(2);
        let (event_tx, event_rx) = crossbeam_channel::unbounded::<PlayerEvent>();
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<PlayerCommand>();
        Self {
            raw_frame_tx,
            raw_frame_rx,
            rgba_tx,
            rgba_rx,
            event_tx,
            event_rx,
            cmd_tx,
            cmd_rx,
        }
    }
}

fn spawn_scrub_pipeline(
    preview_path: std::path::PathBuf,
    playback: ScrubPlaybackConfig,
    ctx: &egui::Context,
) -> ScrubPlayerHandle {
    let ch = ScrubChannels::new();
    let atomics = ScrubSharedAtomics::new();
    let request_repaint = make_root_repaint_callback(ctx);

    let converter = spawn_rgba_converter_thread(RgbaConverterArgs {
        raw_frame_rx: ch.raw_frame_rx,
        rgba_tx: ch.rgba_tx,
        rgba_rx_evict: ch.rgba_rx.clone(),
        stop_requested: Arc::clone(&atomics.stop_requested),
        scaler_filter: Arc::clone(&playback.scaler_filter),
        request_repaint: Arc::clone(&request_repaint),
    });
    let handles = atomics.playback_handles(ch.raw_frame_tx, ch.event_tx, ch.cmd_rx);
    let video_config = build_scrub_video_config(
        preview_path,
        playback,
        Arc::clone(&atomics.stop_requested),
        Arc::clone(&request_repaint),
    );
    let threads = ScrubPipelineThreads {
        player: spawn_scrub_player_thread(handles, video_config, request_repaint),
        converter,
    };
    atomics.into_handle(ch.cmd_tx, ch.rgba_rx, ch.event_rx, threads)
}

fn make_root_repaint_callback(ctx: &egui::Context) -> Arc<dyn Fn() + Send + Sync> {
    let repaint_ctx = ctx.clone();
    Arc::new(move || {
        // Wake the root viewport so `AppState::update` runs `draw_replay_scrub_window`
        // and repaints the immediate scrub viewport. Never call `request_repaint_of`
        // with an unscaled `ViewportId::from_hash_of("replay_scrub_window")` here:
        // `egui::Context::request_repaint_of` inserts a default `ViewportState` entry
        // with `parent = ROOT` into `ctx.viewports`, which survives the immediate
        // viewport's `end_frame` pass and causes `eframe` to spawn and immediately drop
        // a phantom OS window (and Wayland clipboard device) on every decoded frame.
        repaint_ctx.request_repaint_of(egui::ViewportId::ROOT);
    })
}

fn build_scrub_video_config(
    file_path: std::path::PathBuf,
    playback: ScrubPlaybackConfig,
    stop_requested: Arc<AtomicBool>,
    request_repaint: Arc<dyn Fn() + Send + Sync>,
) -> VideoFileConfig {
    // Use an isolated, disabled AudioTap so the scrub player's audio plays only to the
    // local speakers and never leaks into the background replay buffer or Twitch broadcast.
    VideoFileConfig {
        file_path,
        scaler_filter: playback.scaler_filter,
        color_range: playback.color_range,
        stop_requested,
        request_repaint,
        peak_amplitude: Arc::new(AtomicU64::new(0)),
        audio_latency_ms: Arc::new(AtomicU64::new(0)),
        replay_audio: Arc::new(crate::replay::AudioTap::default()),
        master_volume: playback.master_volume.clamp(0.0, 1.0),
    }
}

fn spawn_rgba_converter_thread(args: RgbaConverterArgs) -> Option<JoinHandle<()>> {
    thread::Builder::new()
        .name("replay-scrub-rgba".into())
        .spawn(move || run_rgba_converter_loop(args))
        .ok()
}

fn run_rgba_converter_loop(args: RgbaConverterArgs) {
    let mut converter = ScrubFrameConverter::default();
    while let Ok(mut frame) = args.raw_frame_rx.recv() {
        if args.stop_requested.load(Ordering::Acquire) {
            break;
        }
        // Coalesce burst decode/seek backlog so only the freshest frame is scaled.
        while let Ok(newer) = args.raw_frame_rx.try_recv() {
            frame = newer;
        }
        if args.stop_requested.load(Ordering::Acquire) {
            break;
        }
        let filter = ScalerFilter::from_u8(args.scaler_filter.load(Ordering::Relaxed));
        if let Some(color_image) = raw_frame_to_color_image(&frame, &mut converter, filter) {
            publish_converted_frame(&args, color_image);
        }
    }
}

fn publish_converted_frame(args: &RgbaConverterArgs, color_image: egui::ColorImage) {
    if args.rgba_tx.is_full() {
        let _ = args.rgba_rx_evict.try_recv();
    }
    if args.rgba_tx.try_send(color_image).is_ok() {
        (args.request_repaint)();
    }
}

fn spawn_scrub_player_thread(
    handles: VideoFilePlaybackHandles,
    config: VideoFileConfig,
    notify_event: Arc<dyn Fn() + Send + Sync>,
) -> Option<JoinHandle<()>> {
    let event_tx = handles.status_sender.clone();
    thread::Builder::new()
        .name("replay-scrub-player".into())
        .spawn(move || {
            let result = crate::video::player::video_file_thread_main(handles, config);
            let event = match result {
                Ok(()) => PlayerEvent::Stopped,
                Err(e) => PlayerEvent::Failed(format!("{e:#}")),
            };
            let _ = event_tx.send(event);
            notify_event();
        })
        .ok()
}

pub fn format_time_tenths(seconds: f64) -> String {
    if !seconds.is_finite() || seconds <= 0.0 {
        return "00:00.0".to_string();
    }
    let total_tenths = (seconds * 10.0).round() as u64;
    let tenths = total_tenths % 10;
    let total_secs = total_tenths / 10;
    let minutes = total_secs / 60;
    let secs = total_secs % 60;
    format!("{:02}:{:02}.{}", minutes, secs, tenths)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ScrubScalerKey {
    src_format: Pixel,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    color_range: ColorRange,
    flags_bits: libc::c_int,
}

/// Persistent YUV/NV12/RGBA -> preview RGBA converter that caches `swscale::Context`
/// across frames and writes directly into pooled `RawFrame` byte buffers.
#[derive(Default)]
pub struct ScrubFrameConverter {
    scaler: Option<ScalingContext>,
    key: Option<ScrubScalerKey>,
    scratch_src: Vec<u8>,
    #[cfg(test)]
    reinit_count: usize,
}

#[inline]
fn preview_scaled_dimensions(src: FrameDimensions) -> FrameDimensions {
    if src.width > MAX_PREVIEW_WIDTH || src.height > MAX_PREVIEW_HEIGHT {
        let scale = (MAX_PREVIEW_WIDTH as f32 / src.width as f32)
            .min(MAX_PREVIEW_HEIGHT as f32 / src.height as f32);
        let width = ((src.width as f32 * scale).round() as u32).max(2) & !1;
        let height = ((src.height as f32 * scale).round() as u32).max(2) & !1;
        FrameDimensions { width, height }
    } else {
        src
    }
}

fn packed_plane_layout(dims: FrameDimensions, bytes_per_pixel: usize) -> Option<RawPlaneLayout> {
    let row0 = (dims.width as usize).checked_mul(bytes_per_pixel)?;
    let total_bytes = row0.checked_mul(dims.height as usize)?;
    Some(RawPlaneLayout {
        offsets: [0, 0, 0],
        strides: [row0 as libc::c_int, 0, 0, 0],
        total_bytes,
    })
}

fn nv12_plane_layout(dims: FrameDimensions) -> Option<RawPlaneLayout> {
    let (w, h) = (dims.width as usize, dims.height as usize);
    let y_bytes = w.checked_mul(h)?;
    let uv_row = w.div_ceil(2).checked_mul(2)?;
    let uv_bytes = uv_row.checked_mul(h.div_ceil(2))?;
    let total_bytes = y_bytes.checked_add(uv_bytes)?;
    Some(RawPlaneLayout {
        offsets: [0, y_bytes, 0],
        strides: [w as libc::c_int, uv_row as libc::c_int, 0, 0],
        total_bytes,
    })
}

fn planar_yuv_layout(dims: FrameDimensions, vertical_subsampling: bool) -> Option<RawPlaneLayout> {
    let (w, h) = (dims.width as usize, dims.height as usize);
    let y_bytes = w.checked_mul(h)?;
    let cw = w.div_ceil(2);
    let ch = if vertical_subsampling {
        h.div_ceil(2)
    } else {
        h
    };
    let c_bytes = cw.checked_mul(ch)?;
    let u_end = y_bytes.checked_add(c_bytes)?;
    let total_bytes = u_end.checked_add(c_bytes)?;
    Some(RawPlaneLayout {
        offsets: [0, y_bytes, u_end],
        strides: [w as libc::c_int, cw as libc::c_int, cw as libc::c_int, 0],
        total_bytes,
    })
}

/// Computes tight plane offsets, strides, and total byte size for supported `RawFrame` formats.
fn raw_frame_plane_layout(format: Pixel, dims: FrameDimensions) -> Option<RawPlaneLayout> {
    match format {
        Pixel::RGBA => packed_plane_layout(dims, 4),
        Pixel::YUYV422 => packed_plane_layout(dims, 2),
        Pixel::NV12 => nv12_plane_layout(dims),
        Pixel::YUV420P | Pixel::YUVJ420P => planar_yuv_layout(dims, true),
        Pixel::YUV422P | Pixel::YUVJ422P => planar_yuv_layout(dims, false),
        _ => None,
    }
}

fn copy_passthrough_rgba(frame: &RawFrame, dst: FrameDimensions) -> Option<RawFrame> {
    let needed = (dst.width as usize)
        .checked_mul(dst.height as usize)?
        .checked_mul(4)?;
    if frame.data.len() < needed {
        return None;
    }
    let mut out = checkout_frame_buffer(needed);
    out.copy_from_slice(&frame.data[..needed]);
    Some(RawFrame {
        captured_at: frame.captured_at,
        rate: frame.rate,
        width: dst.width,
        height: dst.height,
        data: out,
        format: Pixel::RGBA,
        color_range: ColorRange::Full,
    })
}

fn normalize_sws_source(format: Pixel, color_range: ColorRange) -> (Pixel, ColorRange) {
    match format {
        Pixel::YUVJ420P => (Pixel::YUV420P, ColorRange::Full),
        Pixel::YUVJ422P => (Pixel::YUV422P, ColorRange::Full),
        other => (other, color_range),
    }
}

fn build_src_plane_ptrs(base_src_ptr: *const u8, layout: &RawPlaneLayout) -> [*const u8; 4] {
    let mut src_ptrs = [std::ptr::null::<u8>(); 4];
    for (idx, &stride) in layout.strides[..3].iter().enumerate() {
        if stride > 0 {
            src_ptrs[idx] = unsafe { base_src_ptr.add(layout.offsets[idx]) };
        }
    }
    src_ptrs
}

fn build_scaler_key(frame: &RawFrame, dst: FrameDimensions, flags: ScalingFlags) -> ScrubScalerKey {
    let (src_format, color_range) = normalize_sws_source(frame.format, frame.color_range);
    ScrubScalerKey {
        src_format,
        src_w: frame.width,
        src_h: frame.height,
        dst_w: dst.width,
        dst_h: dst.height,
        color_range,
        flags_bits: flags.bits(),
    }
}

fn configure_sws_colorspace(scaler: &mut ScalingContext, key: ScrubScalerKey) {
    if key.src_format == Pixel::RGBA {
        return;
    }
    let cs = if key.src_w >= 1280 || key.src_h >= 720 {
        ffmpeg_next::sys::SWS_CS_ITU709
    } else {
        ffmpeg_next::sys::SWS_CS_ITU601
    };
    let src_range = match key.color_range {
        ColorRange::Full => 1,
        ColorRange::Limited => 0,
    };
    unsafe {
        let coeff = ffmpeg_next::sys::sws_getCoefficients(cs);
        let _ = ffmpeg_next::sys::sws_setColorspaceDetails(
            scaler.as_mut_ptr(),
            coeff,
            src_range,
            coeff,
            1,
            0,
            1 << 16,
            1 << 16,
        );
    }
}

impl ScrubFrameConverter {
    #[cfg(test)]
    pub fn reinit_count(&self) -> usize {
        self.reinit_count
    }

    fn ensure_scaler(&mut self, key: ScrubScalerKey, flags: ScalingFlags) -> Option<()> {
        if self.key == Some(key) && self.scaler.is_some() {
            return Some(());
        }
        let mut new_scaler = ScalingContext::get(
            key.src_format,
            key.src_w,
            key.src_h,
            Pixel::RGBA,
            key.dst_w,
            key.dst_h,
            flags,
        )
        .ok()?;
        configure_sws_colorspace(&mut new_scaler, key);
        self.scaler = Some(new_scaler);
        self.key = Some(key);
        #[cfg(test)]
        {
            self.reinit_count += 1;
        }
        Some(())
    }

    fn prepare_padded_src_ptr(
        &mut self,
        frame: &RawFrame,
        total_src_bytes: usize,
    ) -> Option<*const u8> {
        let min_padded_src = total_src_bytes.checked_add(SWS_SIMD_PADDING_BYTES)?;
        if frame.data.capacity() >= min_padded_src {
            return Some(frame.data.as_ptr());
        }
        if self.scratch_src.len() < min_padded_src {
            self.scratch_src.resize(min_padded_src, 0);
        }
        self.scratch_src[..total_src_bytes].copy_from_slice(&frame.data[..total_src_bytes]);
        Some(self.scratch_src.as_ptr())
    }

    fn scale_to_rgba_buffer(
        &mut self,
        frame: &RawFrame,
        layout: &RawPlaneLayout,
        dst: FrameDimensions,
    ) -> Option<Vec<u8>> {
        let base_src_ptr = self.prepare_padded_src_ptr(frame, layout.total_bytes)?;
        let src_ptrs = build_src_plane_ptrs(base_src_ptr, layout);
        let dst_row_bytes = (dst.width as usize).checked_mul(4)?;
        let dst_bytes = dst_row_bytes.checked_mul(dst.height as usize)?;
        let mut rgba = checkout_frame_buffer(dst_bytes.checked_add(SWS_SIMD_PADDING_BYTES)?);
        let dst_ptrs = [
            rgba.as_mut_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        ];
        let dst_strides = [dst_row_bytes as libc::c_int, 0, 0, 0];
        let scaler = self.scaler.as_mut()?;
        let scaled_rows = unsafe {
            ffmpeg_next::sys::sws_scale(
                scaler.as_mut_ptr(),
                src_ptrs.as_ptr(),
                layout.strides.as_ptr(),
                0,
                frame.height as libc::c_int,
                dst_ptrs.as_ptr(),
                dst_strides.as_ptr(),
            )
        };
        if scaled_rows <= 0 {
            return None;
        }
        rgba.truncate(dst_bytes);
        Some(rgba)
    }

    /// Converts `frame` into a pooled `Pixel::RGBA` `RawFrame` (scaled to at most `1280x720`),
    /// reusing the cached `swscale::Context` whenever format, dimensions, range, and filter match.
    pub fn convert_to_rgba_frame(
        &mut self,
        frame: &RawFrame,
        scaler_filter: ScalerFilter,
    ) -> Option<RawFrame> {
        if frame.width == 0 || frame.height == 0 {
            return None;
        }
        let src = FrameDimensions {
            width: frame.width,
            height: frame.height,
        };
        let dst = preview_scaled_dimensions(src);
        if frame.format == Pixel::RGBA && src == dst {
            return copy_passthrough_rgba(frame, dst);
        }
        let layout = raw_frame_plane_layout(frame.format, src)?;
        if frame.data.len() < layout.total_bytes {
            return None;
        }
        let flags = scaler_filter.into_ffmpeg_flag();
        let key = build_scaler_key(frame, dst, flags);
        self.ensure_scaler(key, flags)?;
        let rgba = self.scale_to_rgba_buffer(frame, &layout, dst)?;

        Some(RawFrame {
            captured_at: frame.captured_at,
            rate: frame.rate,
            width: dst.width,
            height: dst.height,
            data: rgba,
            format: Pixel::RGBA,
            color_range: ColorRange::Full,
        })
    }

    /// Converts `frame` into an `egui::ColorImage` ready for GPU texture upload,
    /// reusing the cached `swscale::Context` and recycling intermediate pooled buffers.
    pub fn convert_to_color_image(
        &mut self,
        frame: &RawFrame,
        scaler_filter: ScalerFilter,
    ) -> Option<egui::ColorImage> {
        if frame.width == 0 || frame.height == 0 {
            return None;
        }
        if frame.format == Pixel::RGBA
            && frame.width <= MAX_PREVIEW_WIDTH
            && frame.height <= MAX_PREVIEW_HEIGHT
        {
            let needed = (frame.width as usize)
                .checked_mul(frame.height as usize)?
                .checked_mul(4)?;
            if frame.data.len() < needed {
                return None;
            }
            return Some(egui::ColorImage::from_rgba_unmultiplied(
                [frame.width as usize, frame.height as usize],
                &frame.data[..needed],
            ));
        }

        let rgba_frame = self.convert_to_rgba_frame(frame, scaler_filter)?;
        Some(egui::ColorImage::from_rgba_unmultiplied(
            [rgba_frame.width as usize, rgba_frame.height as usize],
            &rgba_frame.data,
        ))
    }
}

pub(crate) fn raw_frame_to_color_image(
    frame: &RawFrame,
    converter: &mut ScrubFrameConverter,
    scaler_filter: ScalerFilter,
) -> Option<egui::ColorImage> {
    converter.convert_to_color_image(frame, scaler_filter)
}

pub fn draw_replay_scrub_window(state: &mut AppState, ctx: &egui::Context) -> bool {
    if state.steam_deck.is_some() {
        close_for_steam_deck(state);
        return false;
    }
    let mut repaint = process_scrub_open_and_snapshot(state, ctx);
    if state.replay_scrub.loading && !state.replay_scrub.is_open() {
        ctx.request_repaint_after(std::time::Duration::from_millis(16));
        return repaint;
    }
    if !state.replay_scrub.is_open() || !state.ui.scale.settled_once {
        return repaint;
    }

    let polled = poll_scrub_player(&mut state.replay_scrub);
    repaint |= polled.repaint;
    repaint |= sync_scrub_playhead(
        &mut state.replay_scrub,
        PlayheadSample {
            raw_pos_secs: polled.raw_pos_secs,
            hit_eof: polled.hit_eof,
        },
    );
    if let Some(err) = polled.failed_error {
        state.replay_scrub.close();
        state.sync_local_audio_volume();
        state.error(format!("Replay scrub preview error: {err}"));
        return true;
    }
    if let Some(image) = polled.latest_image {
        upload_scrub_texture(&mut state.replay_scrub, ctx, image);
        repaint = true;
    }
    let action = show_scrub_viewport(state, ctx);
    repaint |= apply_scrub_action(state, action);
    request_active_scrub_repaint(&state.replay_scrub, ctx);
    repaint
}

fn close_for_steam_deck(state: &mut AppState) {
    state.replay.scrub_open_requested = false;
    if state.replay_scrub.is_open() || state.replay_scrub.loading {
        state.replay_scrub.close();
        state.sync_local_audio_volume();
    }
}

fn process_scrub_open_and_snapshot(state: &mut AppState, ctx: &egui::Context) -> bool {
    let mut repaint = false;
    if state.replay.scrub_open_requested {
        state.replay.scrub_open_requested = false;
        if !state.replay_scrub.is_open()
            && !state.replay_scrub.loading
            && state.replay.request_scrub_preview()
        {
            state.replay_scrub.open_pending();
            repaint = true;
        }
    }
    let Some(snapshot_res) = state.replay.take_scrub_snapshot() else {
        return repaint;
    };
    match snapshot_res {
        Ok(snapshot) if snapshot.duration_secs >= crate::replay::MIN_SCRUB_DURATION_SECS => {
            if state.replay_scrub.loading || state.replay_scrub.is_open() {
                let playback = ScrubPlaybackConfig {
                    master_volume: state.hardware.master_volume,
                    scaler_filter: state.scaler_filter.clone(),
                    color_range: state.color_range.clone(),
                };
                state
                    .replay_scrub
                    .start_with_snapshot(snapshot, playback, ctx);
                state.sync_local_audio_volume();
                repaint = true;
            }
        }
        _ => {
            // Fewer than 5 seconds or snapshot unavailable: silently ignore without opening view or notifying user
            state.replay_scrub.close();
            state.sync_local_audio_volume();
        }
    }
    repaint
}

fn poll_scrub_player(scrub: &mut ReplayScrubState) -> ScrubPollResult {
    let mut result = ScrubPollResult {
        raw_pos_secs: scrub.current_position_secs,
        ..Default::default()
    };
    let Some(player) = scrub.player.as_ref() else {
        return result;
    };
    while let Ok(image) = player.rgba_rx.try_recv() {
        result.latest_image = Some(image);
    }
    let events: Vec<PlayerEvent> = std::iter::from_fn(|| player.event_rx.try_recv().ok()).collect();
    let pos_us = player.position_us.load(Ordering::Relaxed);
    let paused = player.is_paused_shared.load(Ordering::Relaxed);
    let eof = player.is_eof_shared.load(Ordering::Relaxed);

    events
        .into_iter()
        .for_each(|event| handle_player_event(scrub, event, &mut result));
    result.raw_pos_secs = (pos_us as f64 / 1_000_000.0).clamp(0.0, scrub.duration_secs.max(0.0));
    scrub.is_paused = paused;
    scrub.is_eof = eof;
    result
}

fn handle_player_event(
    scrub: &mut ReplayScrubState,
    event: PlayerEvent,
    result: &mut ScrubPollResult,
) {
    match event {
        PlayerEvent::Started {
            width,
            height,
            duration_secs,
            ..
        } => {
            if width > 0 && height > 0 {
                scrub.video_size = (width, height);
            }
            if duration_secs > 0.0 {
                scrub.duration_secs = duration_secs;
            }
            result.repaint = true;
        }
        PlayerEvent::Eof => {
            result.hit_eof = true;
            result.repaint = true;
        }
        PlayerEvent::Failed(err) => result.failed_error = Some(err),
        PlayerEvent::Stopped => {}
    }
}

fn sync_scrub_playhead(scrub: &mut ReplayScrubState, sample: PlayheadSample) -> bool {
    if scrub.is_seeking {
        return false;
    }
    if sample.hit_eof {
        scrub.loop_to_start();
        return true;
    }
    let (eff_start, eff_end) = scrub.effective_markers();
    let waiting_for_loop_seek = scrub
        .pending_loop_seek_until
        .is_some_and(|until| std::time::Instant::now() < until);
    if waiting_for_loop_seek {
        if sample.raw_pos_secs < eff_end - 0.05 {
            scrub.pending_loop_seek_until = None;
            scrub.current_position_secs = sample.raw_pos_secs;
        }
        return false;
    }
    scrub.pending_loop_seek_until = None;
    if scrub.is_paused {
        return false;
    }
    scrub.current_position_secs = sample.raw_pos_secs;
    if eff_end > eff_start + 0.05 && scrub.current_position_secs >= eff_end {
        scrub.loop_to_start();
        return true;
    }
    false
}

fn upload_scrub_texture(
    scrub: &mut ReplayScrubState,
    ctx: &egui::Context,
    color_image: egui::ColorImage,
) {
    match &mut scrub.texture {
        Some(tex) => tex.set(color_image, egui::TextureOptions::LINEAR),
        None => {
            scrub.texture = Some(ctx.load_texture(
                "replay_scrub_preview",
                color_image,
                egui::TextureOptions::LINEAR,
            ));
        }
    }
}

fn show_scrub_viewport(state: &mut AppState, ctx: &egui::Context) -> ScrubAction {
    let size = crate::ui::scaling::fit_window(
        SCRUB_WINDOW_SIZE,
        crate::ui::scaling::monitor_size(ctx, &state.ui.scale),
    )
    .size;
    let mut action = ScrubAction::None;
    ctx.show_viewport_immediate(
        crate::ui::scaling::viewport_id("replay_scrub_window", ctx, size),
        egui::ViewportBuilder::default()
            .with_title("Michadame Replay Scrub Player")
            .with_inner_size(size)
            .with_min_inner_size(egui::vec2(680.0, 480.0).min(size)),
        |ctx, _class| {
            state.ui.any_pointer_down |= ctx.input(|i| i.pointer.any_down());
            action = draw_scrub_viewport_contents(&mut state.replay_scrub, ctx);
            if ctx.input(|i| i.viewport().close_requested()) && action == ScrubAction::None {
                action = ScrubAction::Cancel;
            }
        },
    );
    action
}

fn apply_scrub_action(state: &mut AppState, action: ScrubAction) -> bool {
    match action {
        ScrubAction::None => false,
        ScrubAction::Cancel => {
            state.replay_scrub.close();
            state.sync_local_audio_volume();
            true
        }
        ScrubAction::Save => {
            save_scrub_clip(state);
            true
        }
    }
}

fn save_scrub_clip(state: &mut AppState) {
    let (start_secs, end_secs) = state.replay_scrub.effective_markers();
    let snapshot_opt = state.replay_scrub.snapshot.take();
    state.replay_scrub.close();
    state.sync_local_audio_volume();
    let Some(snapshot) = snapshot_opt else {
        return;
    };
    if let Err(e) = state.replay.save_trimmed(snapshot, start_secs, end_secs) {
        state.error(format!("Replay save failed: {e}"));
    }
}

fn request_active_scrub_repaint(scrub: &ReplayScrubState, ctx: &egui::Context) {
    if scrub.is_open() && (scrub.loading || !scrub.is_paused || scrub.is_seeking) {
        ctx.request_repaint_after(std::time::Duration::from_millis(16));
    }
}

fn draw_scrub_viewport_contents(scrub: &mut ReplayScrubState, ctx: &egui::Context) -> ScrubAction {
    if handle_scrub_shortcuts(scrub, ctx) == ScrubAction::Cancel {
        return ScrubAction::Cancel;
    }
    draw_scrub_header_panel(scrub, ctx);
    let action = draw_scrub_controls_panel(scrub, ctx);
    draw_scrub_video_panel(scrub, ctx);
    action
}

fn handle_scrub_shortcuts(scrub: &mut ReplayScrubState, ctx: &egui::Context) -> ScrubAction {
    if ctx.wants_keyboard_input() {
        return ScrubAction::None;
    }
    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        return ScrubAction::Cancel;
    }
    if scrub.loading {
        return ScrubAction::None;
    }
    if ctx.input(|i| i.key_pressed(egui::Key::Space) || i.key_pressed(egui::Key::P)) {
        scrub.toggle_pause();
    }
    if ctx.input(|i| i.key_pressed(egui::Key::ArrowLeft)) {
        scrub.seek_to(scrub.current_position_secs - SKIP_STEP_SECS);
    }
    if ctx.input(|i| i.key_pressed(egui::Key::ArrowRight)) {
        scrub.seek_to(scrub.current_position_secs + SKIP_STEP_SECS);
    }
    ScrubAction::None
}

fn draw_scrub_header_panel(scrub: &ReplayScrubState, ctx: &egui::Context) {
    egui::TopBottomPanel::top("replay_scrub_header")
        .frame(
            egui::Frame::none()
                .fill(Color32::from_rgb(20, 20, 22))
                .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(52, 52, 56)))
                .inner_margin(egui::Margin::symmetric(14.0, 10.0)),
        )
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("◆ Replay Buffer Scrub Player")
                        .monospace()
                        .size(14.0)
                        .strong()
                        .color(Color32::from_rgb(235, 235, 240)),
                );
                if !scrub.loading && scrub.duration_secs > 0.0 {
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new(format!(
                            "({} · {}×{})",
                            format_time_tenths(scrub.duration_secs),
                            scrub.video_size.0,
                            scrub.video_size.1
                        ))
                        .monospace()
                        .size(11.5)
                        .color(Color32::from_rgb(150, 150, 160)),
                    );
                }
            });
        });
}

fn draw_scrub_controls_panel(scrub: &mut ReplayScrubState, ctx: &egui::Context) -> ScrubAction {
    let mut action = ScrubAction::None;
    egui::TopBottomPanel::bottom("replay_scrub_controls")
        .frame(
            egui::Frame::none()
                .fill(Color32::from_rgb(22, 22, 24))
                .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(52, 52, 56)))
                .inner_margin(egui::Margin::symmetric(14.0, 12.0)),
        )
        .show(ctx, |ui| {
            ui.set_enabled(!scrub.loading);
            let (eff_start, eff_end) = scrub.effective_markers();
            let range = TimelineRange {
                duration: scrub.duration_secs.max(0.1),
                eff_start,
                eff_end,
            };
            draw_scrub_timeline_row(ui, scrub, range);
            ui.add_space(6.0);
            draw_marker_readout_row(ui, scrub, range);
            ui.add_space(8.0);
            action = draw_scrub_buttons_row(ui, scrub);
        });
    action
}

fn draw_scrub_timeline_row(ui: &mut egui::Ui, scrub: &mut ReplayScrubState, range: TimelineRange) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format_time_tenths(scrub.current_position_secs))
                .monospace()
                .size(12.0)
                .strong()
                .color(Color32::WHITE),
        );
        let spec = TimelineBarSpec {
            bar_width: (ui.available_width() - 68.0).max(120.0),
            range,
        };
        draw_timeline_marker_bar(ui, scrub, spec);
        ui.label(
            RichText::new(format_time_tenths(range.duration))
                .monospace()
                .size(12.0)
                .color(Color32::from_rgb(165, 165, 175)),
        );
    });
}

fn mono_11(text: impl Into<String>, color: Color32) -> RichText {
    RichText::new(text.into())
        .monospace()
        .size(11.0)
        .color(color)
}

fn draw_marker_readout_row(ui: &mut egui::Ui, scrub: &ReplayScrubState, range: TimelineRange) {
    let start_label = scrub.start_marker_secs.map_or_else(
        || "Start: 00:00.0".to_string(),
        |s| format!("Start: {}", format_time_tenths(s)),
    );
    let end_label = scrub.end_marker_secs.map_or_else(
        || format!("End: {}", format_time_tenths(range.duration)),
        |e| format!("End: {}", format_time_tenths(e)),
    );
    let muted = Color32::from_rgb(145, 145, 155);
    let start_col = if scrub.start_marker_secs.is_some() {
        Color32::from_rgb(90, 230, 145)
    } else {
        muted
    };
    let end_col = if scrub.end_marker_secs.is_some() {
        Color32::from_rgb(255, 185, 80)
    } else {
        muted
    };
    let clip_duration = (range.eff_end - range.eff_start).max(0.0);
    let dot_col = Color32::from_rgb(100, 100, 110);

    ui.horizontal(|ui| {
        ui.label(mono_11(start_label, start_col));
        ui.label(mono_11("·", dot_col));
        ui.label(mono_11(end_label, end_col));
        ui.label(mono_11("·", dot_col));
        ui.label(
            mono_11(
                format!("Selected Clip: {:.1}s", clip_duration),
                Color32::from_rgb(130, 195, 255),
            )
            .strong(),
        );
    });
}

fn add_styled_scrub_button(ui: &mut egui::Ui, spec: ScrubButtonSpec) -> bool {
    let mut text = RichText::new(spec.label)
        .monospace()
        .size(spec.font_size)
        .color(spec.text_color);
    if spec.strong {
        text = text.strong();
    }
    let btn = egui::Button::new(text)
        .fill(spec.fill)
        .stroke(egui::Stroke::new(1.0_f32, spec.border))
        .rounding(egui::Rounding::ZERO);
    ui.add_sized(spec.size, btn)
        .on_hover_text(spec.tooltip)
        .clicked()
}

const START_MARKER_BTN: ScrubButtonSpec = ScrubButtonSpec {
    label: "Start Marker",
    tooltip: "Set the clip Start marker at the current cursor position",
    size: [116.0, 28.0],
    font_size: 11.5,
    strong: true,
    text_color: Color32::from_rgb(175, 250, 200),
    fill: Color32::from_rgb(24, 66, 40),
    border: Color32::from_rgb(65, 165, 100),
};

const END_MARKER_BTN: ScrubButtonSpec = ScrubButtonSpec {
    label: "End Marker",
    tooltip: "Set the clip End marker at the current cursor position",
    size: [116.0, 28.0],
    font_size: 11.5,
    strong: true,
    text_color: Color32::from_rgb(255, 220, 160),
    fill: Color32::from_rgb(78, 52, 20),
    border: Color32::from_rgb(185, 125, 45),
};

const RESET_MARKERS_BTN: ScrubButtonSpec = ScrubButtonSpec {
    label: "Reset",
    tooltip: "Clear Start and End markers (select entire replay buffer)",
    size: [58.0, 28.0],
    font_size: 11.0,
    strong: false,
    text_color: Color32::from_rgb(200, 200, 205),
    fill: Color32::from_rgb(44, 44, 48),
    border: Color32::from_rgb(76, 76, 84),
};

const SAVE_CLIP_BTN: ScrubButtonSpec = ScrubButtonSpec {
    label: "💾 Save",
    tooltip:
        "Cut the replay buffer from Start to End marker and save to the Michadame replay folder",
    size: [100.0, 28.0],
    font_size: 12.5,
    strong: true,
    text_color: Color32::from_rgb(220, 255, 225),
    fill: Color32::from_rgb(28, 92, 46),
    border: Color32::from_rgb(65, 180, 95),
};

const CANCEL_CLIP_BTN: ScrubButtonSpec = ScrubButtonSpec {
    label: "Cancel",
    tooltip: "Discard snapshot, close scrub player, and return to application (Esc)",
    size: [88.0, 28.0],
    font_size: 12.0,
    strong: true,
    text_color: Color32::from_rgb(255, 205, 205),
    fill: Color32::from_rgb(82, 26, 26),
    border: Color32::from_rgb(145, 55, 55),
};

fn draw_scrub_buttons_row(ui: &mut egui::Ui, scrub: &mut ReplayScrubState) -> ScrubAction {
    let mut action = ScrubAction::None;
    ui.horizontal(|ui| {
        let play_spec = ScrubButtonSpec {
            label: if scrub.is_paused || scrub.is_eof {
                "▶ Play"
            } else {
                "⏸ Pause"
            },
            tooltip: "Play or pause preview (Space / P)",
            size: [86.0, 28.0],
            font_size: 12.0,
            strong: true,
            text_color: Color32::WHITE,
            fill: Color32::from_rgb(38, 78, 122),
            border: Color32::from_rgb(80, 140, 205),
        };
        if add_styled_scrub_button(ui, play_spec) {
            scrub.toggle_pause();
        }
        ui.add_space(12.0);
        draw_marker_action_buttons(ui, scrub);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            action = draw_save_cancel_buttons(ui);
        });
    });
    action
}

fn draw_marker_action_buttons(ui: &mut egui::Ui, scrub: &mut ReplayScrubState) {
    if add_styled_scrub_button(ui, START_MARKER_BTN) {
        scrub.place_start_here();
    }
    if add_styled_scrub_button(ui, END_MARKER_BTN) {
        scrub.place_end_here();
    }
    if (scrub.start_marker_secs.is_some() || scrub.end_marker_secs.is_some())
        && add_styled_scrub_button(ui, RESET_MARKERS_BTN)
    {
        scrub.clear_markers();
    }
}

fn draw_save_cancel_buttons(ui: &mut egui::Ui) -> ScrubAction {
    let mut action = ScrubAction::None;
    if add_styled_scrub_button(ui, SAVE_CLIP_BTN) {
        action = ScrubAction::Save;
    }
    ui.add_space(6.0);
    if add_styled_scrub_button(ui, CANCEL_CLIP_BTN) {
        action = ScrubAction::Cancel;
    }
    action
}

fn draw_scrub_video_panel(scrub: &mut ReplayScrubState, ctx: &egui::Context) {
    egui::CentralPanel::default()
        .frame(
            egui::Frame::none()
                .fill(Color32::from_rgb(12, 12, 14))
                .inner_margin(egui::Margin::symmetric(12.0, 10.0)),
        )
        .show(ctx, |ui| {
            if scrub.loading {
                draw_scrub_loading_overlay(ui);
            } else {
                draw_scrub_video_frame(ui, scrub);
            }
        });
}

fn draw_scrub_loading_overlay(ui: &mut egui::Ui) {
    ui.centered_and_justified(|ui| {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(
                RichText::new("Preparing replay buffer snapshot preview…")
                    .monospace()
                    .size(13.0)
                    .color(Color32::from_rgb(190, 190, 200)),
            );
        });
    });
}

fn draw_scrub_video_frame(ui: &mut egui::Ui, scrub: &mut ReplayScrubState) {
    let avail = ui.available_size();
    let (vw, vh) = (
        scrub.video_size.0.max(1) as f32,
        scrub.video_size.1.max(1) as f32,
    );
    let scale = (avail.x / vw).min(avail.y / vh).max(0.01);
    let draw_size = egui::vec2(vw * scale, vh * scale);
    let (outer_rect, resp) = ui.allocate_exact_size(avail, egui::Sense::click());
    if resp.clicked() {
        scrub.toggle_pause();
    }

    let video_rect = egui::Rect::from_center_size(outer_rect.center(), draw_size);
    let painter = ui.painter();
    painter.rect_filled(video_rect, 0.0, Color32::BLACK);
    if let Some(ref tex) = scrub.texture {
        painter.image(
            tex.id(),
            video_rect,
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            Color32::WHITE,
        );
    } else {
        painter.text(
            video_rect.center(),
            egui::Align2::CENTER_CENTER,
            "Loading video frame…",
            egui::FontId::monospace(12.0),
            Color32::from_rgb(140, 140, 150),
        );
    }
    painter.rect_stroke(
        video_rect,
        0.0,
        egui::Stroke::new(1.0_f32, Color32::from_rgb(55, 55, 62)),
    );
}

fn draw_timeline_marker_bar(
    ui: &mut egui::Ui,
    scrub: &mut ReplayScrubState,
    spec: TimelineBarSpec,
) {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(spec.bar_width, 22.0),
        egui::Sense::click_and_drag(),
    );
    let area = TimelineDragArea {
        rect,
        duration: spec.range.duration,
    };
    handle_timeline_drag_input(ui, scrub, area, &response);
    paint_timeline_bar(ui.painter(), scrub, rect, spec.range);
}

fn handle_timeline_drag_input(
    ui: &egui::Ui,
    scrub: &mut ReplayScrubState,
    area: TimelineDragArea,
    response: &egui::Response,
) {
    if response.drag_started() {
        scrub.is_seeking = true;
        scrub.was_playing_before_scrub = !scrub.is_paused && !scrub.is_eof;
        if let Some(ref player) = scrub.player {
            let _ = player.command_sender.send(PlayerCommand::Pause);
        }
    }
    if (response.clicked() || response.dragged()) && area.rect.width() > 1.0 {
        if let Some(pos) = response.interact_pointer_pos() {
            let frac = ((pos.x - area.rect.left()) / area.rect.width()).clamp(0.0, 1.0) as f64;
            scrub.seek_to(frac * area.duration);
            ui.ctx().request_repaint();
        }
    }
    if response.drag_stopped() {
        scrub.is_seeking = false;
        resume_after_timeline_drag(scrub);
        ui.ctx().request_repaint();
    }
}

fn resume_after_timeline_drag(scrub: &mut ReplayScrubState) {
    if !scrub.was_playing_before_scrub {
        return;
    }
    let (_, eff_end) = scrub.effective_markers();
    if scrub.current_position_secs >= eff_end - 0.02 {
        scrub.loop_to_start();
    } else if let Some(ref player) = scrub.player {
        player.is_paused_shared.store(false, Ordering::Relaxed);
        let _ = player.command_sender.send(PlayerCommand::Play);
    }
}

fn timeline_x_for_sec(rect: egui::Rect, sec: f64, range: TimelineRange) -> f32 {
    let frac = (sec / range.duration).clamp(0.0, 1.0) as f32;
    rect.left() + frac * rect.width()
}

fn paint_timeline_bar(
    painter: &egui::Painter,
    scrub: &ReplayScrubState,
    rect: egui::Rect,
    range: TimelineRange,
) {
    let start_x = timeline_x_for_sec(rect, range.eff_start, range);
    let end_x = timeline_x_for_sec(rect, range.eff_end, range);
    paint_timeline_track(painter, rect, start_x..=end_x);
    paint_timeline_markers(painter, scrub, rect, start_x..=end_x);

    let cur_x = timeline_x_for_sec(rect, scrub.current_position_secs, range);
    painter.vline(
        cur_x,
        rect.top()..=rect.bottom(),
        egui::Stroke::new(2.0_f32, Color32::WHITE),
    );
}

fn paint_timeline_track(
    painter: &egui::Painter,
    rect: egui::Rect,
    selection_x: std::ops::RangeInclusive<f32>,
) {
    let track_rect = egui::Rect::from_min_max(
        egui::pos2(rect.left(), rect.top() + 6.0),
        egui::pos2(rect.right(), rect.bottom() - 2.0),
    );
    painter.rect_filled(track_rect, 2.0, Color32::from_rgb(35, 35, 40));
    painter.rect_stroke(
        track_rect,
        2.0,
        egui::Stroke::new(1.0_f32, Color32::from_rgb(60, 60, 68)),
    );
    let (start_x, end_x) = (*selection_x.start(), *selection_x.end());
    if end_x > start_x {
        let sel_rect = egui::Rect::from_min_max(
            egui::pos2(start_x, track_rect.top()),
            egui::pos2(end_x, track_rect.bottom()),
        );
        painter.rect_filled(
            sel_rect,
            0.0,
            Color32::from_rgba_unmultiplied(45, 135, 200, 110),
        );
    }
}

fn paint_timeline_markers(
    painter: &egui::Painter,
    scrub: &ReplayScrubState,
    rect: egui::Rect,
    selection_x: std::ops::RangeInclusive<f32>,
) {
    let start_color = if scrub.start_marker_secs.is_some() {
        Color32::from_rgb(75, 235, 135)
    } else {
        Color32::from_rgb(80, 130, 100)
    };
    let end_color = if scrub.end_marker_secs.is_some() {
        Color32::from_rgb(255, 175, 65)
    } else {
        Color32::from_rgb(145, 115, 75)
    };
    paint_marker_flag(
        painter,
        rect,
        MarkerFlagSpec {
            x: *selection_x.start(),
            color: start_color,
            side: MarkerSide::Start,
        },
    );
    paint_marker_flag(
        painter,
        rect,
        MarkerFlagSpec {
            x: *selection_x.end(),
            color: end_color,
            side: MarkerSide::End,
        },
    );
}

fn paint_marker_flag(painter: &egui::Painter, rect: egui::Rect, flag: MarkerFlagSpec) {
    painter.vline(
        flag.x,
        rect.top()..=rect.bottom(),
        egui::Stroke::new(2.0_f32, flag.color),
    );
    let tri = match flag.side {
        MarkerSide::Start => vec![
            egui::pos2(flag.x, rect.top()),
            egui::pos2((flag.x + 8.0).min(rect.right()), rect.top()),
            egui::pos2(flag.x, rect.top() + 8.0),
        ],
        MarkerSide::End => vec![
            egui::pos2(flag.x, rect.top()),
            egui::pos2(flag.x, rect.top() + 8.0),
            egui::pos2((flag.x - 8.0).max(rect.left()), rect.top()),
        ],
    };
    painter.add(egui::Shape::convex_polygon(
        tri,
        flag.color,
        egui::Stroke::NONE,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_and_custom_markers_compute_expected_range() {
        let mut scrub = ReplayScrubState {
            duration_secs: 60.0,
            ..Default::default()
        };
        // No markers placed -> defaults to full buffer [0.0, 60.0]
        assert_eq!(scrub.effective_markers(), (0.0, 60.0));

        // Place start at 12.5s
        scrub.current_position_secs = 12.5;
        scrub.place_start_here();
        assert_eq!(scrub.effective_markers(), (12.5, 60.0));

        // Place end at 42.0s
        scrub.current_position_secs = 42.0;
        scrub.place_end_here();
        assert_eq!(scrub.effective_markers(), (12.5, 42.0));

        // Placing start after end clears the old end marker so range remains valid
        scrub.current_position_secs = 50.0;
        scrub.place_start_here();
        assert_eq!(scrub.start_marker_secs, Some(50.0));
        assert_eq!(scrub.end_marker_secs, None);
        assert_eq!(scrub.effective_markers(), (50.0, 60.0));

        scrub.clear_markers();
        assert_eq!(scrub.effective_markers(), (0.0, 60.0));
    }

    #[test]
    fn format_time_tenths_formats_mm_ss_tenths() {
        assert_eq!(format_time_tenths(0.0), "00:00.0");
        assert_eq!(format_time_tenths(5.4), "00:05.4");
        assert_eq!(format_time_tenths(65.8), "01:05.8");
    }

    #[test]
    fn loop_to_start_and_toggle_pause_at_end_marker_restart_from_start_marker() {
        let mut scrub = ReplayScrubState {
            duration_secs: 30.0,
            current_position_secs: 8.0,
            ..Default::default()
        };
        scrub.place_start_here();
        scrub.current_position_secs = 20.0;
        scrub.place_end_here();
        assert_eq!(scrub.effective_markers(), (8.0, 20.0));

        // Reached end marker while playing -> loop_to_start jumps back to 8.0s and keeps playing
        scrub.loop_to_start();
        assert_eq!(scrub.current_position_secs, 8.0);
        assert!(!scrub.is_paused);
        assert!(!scrub.is_eof);

        // Paused at end marker -> toggle_pause restarts from start marker (8.0s)
        scrub.current_position_secs = 20.0;
        scrub.is_paused = true;
        scrub.toggle_pause();
        assert_eq!(scrub.current_position_secs, 8.0);
        assert!(!scrub.is_paused);
    }

    #[test]
    fn steam_deck_mode_and_short_buffer_do_not_open_scrub_window() {
        let ctx = egui::Context::default();
        let mut state = AppState::default();

        // 1. Short buffer (< 5s): pressing F5 or requesting scrub preview silently does nothing
        state.replay.scrub_open_requested = true;
        assert!(!draw_replay_scrub_window(&mut state, &ctx));
        assert!(!state.replay_scrub.is_open());
        assert!(!state.replay_scrub.loading);

        // 2. Steam Deck mode: always disabled even if scrub_open_requested or window_open was set
        state.steam_deck = Some(crate::steam_deck::SteamDeckState::default());
        state.replay.scrub_open_requested = true;
        state.replay_scrub.window_open = true;
        assert!(!draw_replay_scrub_window(&mut state, &ctx));
        assert!(!state.replay.scrub_open_requested);
        assert!(!state.replay_scrub.is_open());
    }

    #[test]
    fn scrub_repaint_callback_never_spawns_phantom_unscaled_viewport() {
        let immediate_viewports = Arc::new(std::sync::Mutex::new(Vec::<egui::ViewportId>::new()));
        let immediate_viewports_clone = Arc::clone(&immediate_viewports);

        egui::Context::set_immediate_viewport_renderer(move |ctx, viewport| {
            let mut input = egui::RawInput {
                viewport_id: viewport.ids.this,
                ..Default::default()
            };
            input.viewports.entry(viewport.ids.this).or_default();
            let output = ctx.run(input, |ui_ctx| {
                (viewport.viewport_ui_cb)(ui_ctx);
            });
            *immediate_viewports_clone.lock().unwrap() =
                output.viewport_output.keys().copied().collect();
        });

        let ctx = egui::Context::default();
        let mut state = AppState::default();

        let snapshot = ScrubSnapshot {
            packets: Vec::new(),
            video: ffmpeg_next::codec::Parameters::new(),
            audio: ffmpeg_next::codec::Parameters::new(),
            directory: String::new(),
            preview_file: Arc::new(tempfile::NamedTempFile::new().unwrap()),
            duration_secs: 10.0,
            width: 1280,
            height: 720,
        };

        state.replay_scrub.start_with_snapshot(
            snapshot,
            ScrubPlaybackConfig {
                master_volume: 0.0,
                scaler_filter: Arc::new(AtomicU8::new(0)),
                color_range: Arc::new(AtomicU8::new(0)),
            },
            &ctx,
        );

        // Wait briefly for the player thread to emit its event and invoke `request_repaint`.
        if let Some(handle) = state
            .replay_scrub
            .player
            .as_mut()
            .and_then(|p| p.player_thread.take())
        {
            let _ = handle.join();
        }

        let mut root_input = egui::RawInput::default();
        root_input
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default();
        let root_output = ctx.run(root_input, |ui_ctx| {
            let _ = draw_replay_scrub_window(&mut state, ui_ctx);
        });

        let expected_scrub_id =
            crate::ui::scaling::viewport_id("replay_scrub_window", &ctx, SCRUB_WINDOW_SIZE);
        let unscaled_phantom_id = egui::ViewportId::from_hash_of("replay_scrub_window");
        assert_ne!(expected_scrub_id, unscaled_phantom_id);

        let seen_in_immediate = immediate_viewports.lock().unwrap().clone();
        assert!(
            !seen_in_immediate.contains(&unscaled_phantom_id),
            "phantom unscaled viewport leaked into immediate viewport_output: {seen_in_immediate:?}"
        );
        assert!(
            !root_output
                .viewport_output
                .contains_key(&unscaled_phantom_id),
            "phantom unscaled viewport leaked into root viewport_output"
        );

        state.replay_scrub.close();
    }

    #[test]
    fn scrub_frame_converter_caches_swscale_context_and_supports_yuv_and_nv12() {
        let mut converter = ScrubFrameConverter::default();
        let rate = crate::replay::config::Rate::from_fps(60);

        // 1. Repeated 640x360 YUV420P frames reuse the exact same swscale::Context (reinit_count == 1)
        let w = 640u32;
        let h = 360u32;
        let y_len = (w * h) as usize;
        let c_len = ((w / 2) * (h / 2)) as usize;
        let mut yuv_bytes = vec![128u8; y_len + 2 * c_len];
        yuv_bytes[..y_len].fill(180);

        let yuv_frame = RawFrame {
            captured_at: 0,
            rate,
            width: w,
            height: h,
            data: yuv_bytes,
            format: Pixel::YUV420P,
            color_range: ColorRange::Limited,
        };

        for _ in 0..8 {
            let img =
                raw_frame_to_color_image(&yuv_frame, &mut converter, ScalerFilter::FastBilinear)
                    .expect("YUV420P conversion should succeed");
            assert_eq!(img.size, [640, 360]);
        }
        assert_eq!(converter.reinit_count(), 1);

        // 2. Changing ColorRange or ScalerFilter reinitializes once and caches again
        let mut yuv_full = RawFrame {
            captured_at: 16_667,
            rate,
            width: w,
            height: h,
            data: yuv_frame.data.clone(),
            format: Pixel::YUV420P,
            color_range: ColorRange::Full,
        };
        let rgba_raw = converter
            .convert_to_rgba_frame(&yuv_full, ScalerFilter::Bilinear)
            .expect("pooled RGBA RawFrame conversion should succeed");
        assert_eq!(rgba_raw.format, Pixel::RGBA);
        assert_eq!((rgba_raw.width, rgba_raw.height), (640, 360));
        assert_eq!(rgba_raw.data.len(), 640 * 360 * 4);
        assert_eq!(converter.reinit_count(), 2);

        yuv_full.captured_at = 33_333;
        let _ = converter
            .convert_to_rgba_frame(&yuv_full, ScalerFilter::Bilinear)
            .unwrap();
        assert_eq!(converter.reinit_count(), 2);

        // 3. 1920x1080 NV12 downscales to 1280x720 and reuses context across frames
        let hd_w = 1920u32;
        let hd_h = 1080u32;
        let nv12_len = (hd_w * hd_h + hd_w * (hd_h / 2)) as usize;
        let mut nv12_data = checkout_frame_buffer(nv12_len + SWS_SIMD_PADDING_BYTES);
        nv12_data.truncate(nv12_len);
        nv12_data[..(hd_w * hd_h) as usize].fill(200);
        nv12_data[(hd_w * hd_h) as usize..].fill(128);
        let nv12_frame = RawFrame {
            captured_at: 50_000,
            rate,
            width: hd_w,
            height: hd_h,
            data: nv12_data,
            format: Pixel::NV12,
            color_range: ColorRange::Limited,
        };

        let hd_img_1 =
            raw_frame_to_color_image(&nv12_frame, &mut converter, ScalerFilter::FastBilinear)
                .expect("NV12 conversion should succeed");
        let hd_img_2 =
            raw_frame_to_color_image(&nv12_frame, &mut converter, ScalerFilter::FastBilinear)
                .expect("second NV12 conversion should reuse cached context");
        assert_eq!(hd_img_1.size, [1280, 720]);
        assert_eq!(hd_img_2.size, [1280, 720]);
        assert_eq!(converter.reinit_count(), 3);
    }
}
