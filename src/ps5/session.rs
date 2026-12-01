//! PS5 Remote Play streaming session worker.
//!
//! Bridges `libchiaki` (via `chiaki_bridge.c`) into Michadame's core video/audio/replay
//! pipeline:
//! - Video: Annex-B H.264 / HEVC packets -> FFmpeg `VideoDecoderSession` (VAAPI/NVDEC/DRM
//!   hardware decode with automatic CPU fallback) -> `Arc<RawFrame>` sent to the shared
//!   rendering pipeline so all CRT / Anime4K / FX shaders, OCR, Screenshots, Replay Buffer,
//!   and Twitch streaming work identically to Capture Card / Video / PC-98 / PC-88.
//! - Audio: Opus-decoded stereo 48kHz PCM -> Michadame's shared `rodio` playback stream
//!   (respecting `master_volume`, updating `peak_amplitude` and `audio_latency_ms`) +
//!   `replay_audio` tap (`observe_reactive` + `submit`).
//! - Haptics & DualSense feedback: forwarded to `DualSenseBridgeHandle` (single SDL2 thread).

#[cfg(feature = "ps5-remote-play")]
use std::sync::atomic::Ordering;
use std::sync::{
    atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, AtomicU8},
    Arc,
};
#[cfg(feature = "ps5-remote-play")]
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender};

#[cfg(feature = "ps5-remote-play")]
use std::ffi::{c_char, c_int, c_void, CString};
#[cfg(feature = "ps5-remote-play")]
use std::sync::Mutex;

#[cfg(feature = "ps5-remote-play")]
use rtrb::{Producer, RingBuffer};

use super::controller::DualSenseBridgeHandle;
use super::ffi::RegisteredConsoleData;
use super::psn::StoredPsnToken;
use super::{Ps5Codec, Ps5ConnectionMode};
use crate::video::types::RawFrame;

#[cfg(feature = "ps5-remote-play")]
use super::controller::ControllerCommand;
#[cfg(feature = "ps5-remote-play")]
use super::ffi;
#[cfg(feature = "ps5-remote-play")]
use crate::video::decoder::{
    normalize_decoded_video_frame, NormalizedVideoFrame, VideoFrameNormalizer,
};
#[cfg(feature = "ps5-remote-play")]
use crate::video::hwdec::VideoDecoderSession;
#[cfg(feature = "ps5-remote-play")]
use crate::video::types::ColorRange;

#[derive(Clone, Debug)]
pub enum Ps5Command {
    Stop,
    SetVolume(f32),
    SetLoginPin(String),
    KeyboardSetText(String),
    KeyboardAccept,
    KeyboardReject,
    GoHome,
    GotoBed,
    RequestIdr,
}

#[derive(Clone, Debug)]
pub enum Ps5SessionEvent {
    Status(String),
    Connected,
    NicknameReceived(String),
    ResolutionChanged(u32, u32),
    PsnTokenRefreshed(StoredPsnToken),
    AutoRegistSucceeded(RegisteredConsoleData),
    LoginPinRequested { incorrect: bool },
    KeyboardOpen(String),
    KeyboardTextChange(String),
    KeyboardRemoteClose,
    CantDisplay(bool),
    Failed(String),
    Stopped(String),
}

/// Shared real-time audio telemetry for an active PS5 Remote Play session, surfaced in the
/// Debug overlay (`D`) alongside capture-card audio metrics.
#[derive(Default)]
pub struct Ps5AudioTelemetry {
    pub statistics: Arc<crate::devices::audio::PlaybackStatistics>,
    pub sample_rate: AtomicU32,
    pub channels: AtomicU16,
    /// User-configured base jitter buffer target in milliseconds (live-editable while streaming).
    pub target_buffer_ms: Arc<AtomicU32>,
    /// Current effective target in milliseconds (may auto-expand above base after underruns).
    pub effective_target_ms: Arc<AtomicU32>,
}

impl Ps5AudioTelemetry {
    pub fn reset(&self) {
        use std::sync::atomic::Ordering;
        self.statistics.queued_frames.store(0, Ordering::Relaxed);
        self.statistics.silence_frames.store(0, Ordering::Relaxed);
        self.statistics
            .drift_dropped_frames
            .store(0, Ordering::Relaxed);
        self.sample_rate.store(0, Ordering::Relaxed);
        self.channels.store(0, Ordering::Relaxed);
        self.effective_target_ms.store(0, Ordering::Relaxed);
    }
}

pub struct Ps5SessionParams {
    pub console_name: String,
    pub host: String,
    pub regist_key: Option<[u8; 16]>,
    pub morning: Option<[u8; 16]>,
    pub psn_duid_hex: String,
    pub psn_token: Option<StoredPsnToken>,
    pub psn_account_id: Option<[u8; 8]>,
    pub console_login_pin: Option<String>,
    pub mode: Ps5ConnectionMode,
    pub auto_regist_only: bool,
    pub width: u32,
    pub height: u32,
    pub max_fps: u32,
    pub bitrate_kbps: u32,
    pub codec: Ps5Codec,
    pub enable_keyboard: bool,
    pub enable_dualsense_haptics: bool,
    pub allow_hwdec: bool,
    pub scaler_filter: Arc<AtomicU8>,
    pub color_range: Arc<AtomicU8>,
    pub master_volume: f32,
    pub peak_amplitude: Arc<AtomicU64>,
    pub audio_latency_ms: Arc<AtomicU64>,
    pub audio_telemetry: Arc<Ps5AudioTelemetry>,
    pub queue_drops: Arc<AtomicU64>,
    pub replay_audio: Arc<crate::replay::AudioTap>,
    pub frame_tx: Sender<Arc<RawFrame>>,
    pub command_rx: Receiver<Ps5Command>,
    pub event_tx: Sender<Ps5SessionEvent>,
    pub stop_requested: Arc<AtomicBool>,
    pub request_repaint: Arc<dyn Fn() + Send + Sync>,
    pub controller_handle: Option<DualSenseBridgeHandle>,
}

/// Auto-adaptive network-jitter `LiveSource` defaults for PS5 Remote Play:
/// starts at the user's configured target (default 100 ms, matching chiaki-ng) and auto-expands
/// by +15 ms per mid-stream underrun (up to +60 ms) to absorb Wi-Fi/mesh spikes silently.
#[cfg(any(feature = "ps5-remote-play", test))]
const PS5_AUDIO_ADAPTIVE_STEP_MS: u32 = 15;
#[cfg(any(feature = "ps5-remote-play", test))]
const PS5_AUDIO_MAX_ADAPTIVE_BONUS_MS: u32 = 60;
#[cfg(any(feature = "ps5-remote-play", test))]
const PS5_AUDIO_MIN_MAX_DRIFT_MS: u32 = 300;

#[cfg(feature = "ps5-remote-play")]
const PS5_VIDEO_DECODE_QUEUE_CAPACITY: usize = 8;

#[cfg(any(feature = "ps5-remote-play", test))]
#[inline]
fn pcm_i16_to_f32(sample: i16) -> f32 {
    (sample as f32) / 32768.0
}

#[cfg(any(feature = "ps5-remote-play", test))]
fn downmix_5_1_frame(frame: &[i16]) -> (f32, f32) {
    const INV_SQRT2: f32 = std::f32::consts::FRAC_1_SQRT_2;
    // 5.1: FL, FR, FC, LFE, BL, BR
    let (fl, fr, fc) = (
        pcm_i16_to_f32(frame[0]),
        pcm_i16_to_f32(frame[1]),
        pcm_i16_to_f32(frame[2]),
    );
    let (bl, br) = (pcm_i16_to_f32(frame[4]), pcm_i16_to_f32(frame[5]));
    (
        (fl + INV_SQRT2 * fc + INV_SQRT2 * bl).clamp(-1.0, 1.0),
        (fr + INV_SQRT2 * fc + INV_SQRT2 * br).clamp(-1.0, 1.0),
    )
}

#[cfg(any(feature = "ps5-remote-play", test))]
fn downmix_7_1_frame(frame: &[i16]) -> (f32, f32) {
    const INV_SQRT2: f32 = std::f32::consts::FRAC_1_SQRT_2;
    // 7.1: FL, FR, FC, LFE, BL, BR, SL, SR
    let (fl, fr, fc) = (
        pcm_i16_to_f32(frame[0]),
        pcm_i16_to_f32(frame[1]),
        pcm_i16_to_f32(frame[2]),
    );
    let (bl, br) = (pcm_i16_to_f32(frame[4]), pcm_i16_to_f32(frame[5]));
    let (sl, sr) = (pcm_i16_to_f32(frame[6]), pcm_i16_to_f32(frame[7]));
    (
        (fl + INV_SQRT2 * fc + INV_SQRT2 * bl + INV_SQRT2 * sl).clamp(-1.0, 1.0),
        (fr + INV_SQRT2 * fc + INV_SQRT2 * br + INV_SQRT2 * sr).clamp(-1.0, 1.0),
    )
}

#[cfg(any(feature = "ps5-remote-play", test))]
fn downmix_generic_frame(frame: &[i16]) -> (f32, f32) {
    let (sum_l, cnt_l, sum_r, cnt_r) =
        frame
            .iter()
            .enumerate()
            .fold((0.0f32, 0usize, 0.0f32, 0usize), |acc, (idx, &s)| {
                let sample = pcm_i16_to_f32(s);
                if idx % 2 == 0 {
                    (acc.0 + sample, acc.1 + 1, acc.2, acc.3)
                } else {
                    (acc.0, acc.1, acc.2 + sample, acc.3 + 1)
                }
            });
    (
        (sum_l / (cnt_l.max(1) as f32)).clamp(-1.0, 1.0),
        (sum_r / (cnt_r.max(1) as f32)).clamp(-1.0, 1.0),
    )
}

#[cfg(any(feature = "ps5-remote-play", test))]
fn downmix_multichannel_frame(frame: &[i16]) -> (f32, f32) {
    match frame.len() {
        6 => downmix_5_1_frame(frame),
        8 => downmix_7_1_frame(frame),
        _ => downmix_generic_frame(frame),
    }
}

#[cfg(any(feature = "ps5-remote-play", test))]
fn convert_passthrough_pcm(raw: &[i16], out: &mut Vec<f32>) -> f32 {
    out.reserve(raw.len());
    raw.iter().fold(0.0f32, |max_abs, &s| {
        let f = pcm_i16_to_f32(s);
        out.push(f);
        max_abs.max(f.abs())
    })
}

/// Converts interleaved signed 16-bit PCM from `libchiaki`'s Opus decoder into normalized `f32`
/// samples ready for stereo/mono playback and replay capture.
///
/// - 1-channel mono and 2-channel stereo pass through 1:1.
/// - Multi-channel streams (5.1 / 7.1) are downmixed to stereo with ITU center/surround weights
///   so center dialogue is preserved and stereo outputs never truncate channels.
///
/// Returns `(output_channels, max_abs_sample)`.
#[cfg(any(feature = "ps5-remote-play", test))]
fn convert_ps5_pcm_i16_to_f32(
    raw: &[i16],
    input_channels: usize,
    out: &mut Vec<f32>,
) -> (u16, f32) {
    out.clear();
    let in_ch = input_channels.max(1);
    let frames = raw.len() / in_ch;
    if frames == 0 {
        return (if in_ch == 1 { 1 } else { 2 }, 0.0);
    }

    let aligned = &raw[..frames * in_ch];
    if in_ch <= 2 {
        return (in_ch as u16, convert_passthrough_pcm(aligned, out));
    }

    out.reserve(frames * 2);
    let max_abs = aligned.chunks_exact(in_ch).fold(0.0f32, |peak, frame| {
        let (l, r) = downmix_multichannel_frame(frame);
        out.push(l);
        out.push(r);
        peak.max(l.abs()).max(r.abs())
    });
    (2, max_abs)
}

#[cfg(feature = "ps5-remote-play")]
struct Ps5AudioPlayback {
    _guard: crate::devices::audio::SharedPlaybackGuard,
    _handle: rodio::OutputStreamHandle,
    statistics: Arc<crate::devices::audio::PlaybackStatistics>,
    stop: Arc<AtomicBool>,
}

#[cfg(feature = "ps5-remote-play")]
impl Drop for Ps5AudioPlayback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let silence = self.statistics.silence_frames.load(Ordering::Relaxed);
        let dropped = self.statistics.drift_dropped_frames.load(Ordering::Relaxed);
        if silence > 0 || dropped > 0 {
            tracing::debug!(
                silence_frames = silence,
                drift_dropped_frames = dropped,
                "PS5 Remote Play audio playback stopped"
            );
        }
    }
}

#[cfg(feature = "ps5-remote-play")]
struct VideoDecodeContext {
    codec_id: ffmpeg_next::codec::Id,
    allow_hwdec: bool,
    max_fps: u32,
    decoder: Option<VideoDecoderSession>,
    decoded: ffmpeg_next::frame::Video,
    normalizer: VideoFrameNormalizer,
    last_resolution: (u32, u32),
    scaler_filter: Arc<AtomicU8>,
    color_range: Arc<AtomicU8>,
    queue_drops: Arc<AtomicU64>,
    frame_tx: Sender<Arc<RawFrame>>,
    event_tx: Sender<Ps5SessionEvent>,
    request_repaint: Arc<dyn Fn() + Send + Sync>,
    ffmpeg_inited: bool,
    init_failed: bool,
}

#[cfg(feature = "ps5-remote-play")]
struct VideoDecodeInit {
    codec: Ps5Codec,
    allow_hwdec: bool,
    max_fps: u32,
    scaler_filter: Arc<AtomicU8>,
    color_range: Arc<AtomicU8>,
    queue_drops: Arc<AtomicU64>,
    frame_tx: Sender<Arc<RawFrame>>,
    event_tx: Sender<Ps5SessionEvent>,
    request_repaint: Arc<dyn Fn() + Send + Sync>,
}

#[cfg(feature = "ps5-remote-play")]
impl VideoDecodeInit {
    fn from_params(params: &Ps5SessionParams) -> Self {
        Self {
            codec: params.codec,
            allow_hwdec: params.allow_hwdec,
            max_fps: params.max_fps,
            scaler_filter: Arc::clone(&params.scaler_filter),
            color_range: Arc::clone(&params.color_range),
            queue_drops: Arc::clone(&params.queue_drops),
            frame_tx: params.frame_tx.clone(),
            event_tx: params.event_tx.clone(),
            request_repaint: Arc::clone(&params.request_repaint),
        }
    }
}

#[cfg(feature = "ps5-remote-play")]
impl VideoDecodeContext {
    fn from_init(init: VideoDecodeInit) -> Self {
        let codec_id = match init.codec {
            Ps5Codec::H264 => ffmpeg_next::codec::Id::H264,
            Ps5Codec::H265 => ffmpeg_next::codec::Id::HEVC,
        };
        Self {
            codec_id,
            allow_hwdec: init.allow_hwdec,
            max_fps: init.max_fps,
            decoder: None,
            decoded: ffmpeg_next::frame::Video::empty(),
            normalizer: VideoFrameNormalizer::new(0),
            last_resolution: (0, 0),
            scaler_filter: init.scaler_filter,
            color_range: init.color_range,
            queue_drops: init.queue_drops,
            frame_tx: init.frame_tx,
            event_tx: init.event_tx,
            request_repaint: init.request_repaint,
            ffmpeg_inited: false,
            init_failed: false,
        }
    }

    fn ensure_decoder_ready(&mut self) -> bool {
        if !self.ffmpeg_inited {
            if let Err(err) = ffmpeg_next::init() {
                tracing::error!("PS5 video decoder FFmpeg init failed: {err}");
                self.init_failed = true;
                return false;
            }
            self.ffmpeg_inited = true;
        }
        if self.decoder.is_some() {
            return true;
        }
        match VideoDecoderSession::open_raw_codec_low_latency(self.codec_id, self.allow_hwdec) {
            Ok(session) => {
                tracing::info!(
                    codec = ?self.codec_id,
                    hw = session.is_hardware(),
                    backend = ?session.hw_backend_name(),
                    "PS5 Remote Play FFmpeg decoder initialized"
                );
                self.decoder = Some(session);
                true
            }
            Err(err) => {
                tracing::error!(
                    codec = ?self.codec_id,
                    error = %err,
                    "Failed to open FFmpeg video decoder for PS5 stream"
                );
                self.init_failed = true;
                false
            }
        }
    }

    fn emit_normalized_frame(
        &mut self,
        frame: NormalizedVideoFrame,
        replay_rate: crate::replay::config::Rate,
    ) -> bool {
        if (frame.width, frame.height) != self.last_resolution {
            self.last_resolution = (frame.width, frame.height);
            let _ = self.event_tx.send(Ps5SessionEvent::ResolutionChanged(
                frame.width,
                frame.height,
            ));
        }

        let range_val = self.color_range.load(Ordering::Relaxed);
        let raw_frame = Arc::new(RawFrame {
            captured_at: crate::replay::now_us(),
            rate: replay_rate,
            width: frame.width,
            height: frame.height,
            data: frame.data,
            format: frame.format,
            color_range: ColorRange::from_u8(range_val),
        });

        match self.frame_tx.try_send(raw_frame) {
            Ok(()) => {
                (self.request_repaint)();
                true
            }
            Err(crossbeam_channel::TrySendError::Full(_)) => {
                self.queue_drops.fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => false,
        }
    }

    fn receive_next_frame(&mut self) -> bool {
        let Some(decoder) = self.decoder.as_mut() else {
            return false;
        };
        match decoder.receive_decoded_frame(&mut self.decoded) {
            Ok(true) => true,
            Ok(false) => false,
            Err(err) => {
                tracing::debug!(error = %err, "PS5 video receive_decoded_frame error");
                false
            }
        }
    }

    fn drain_decoded_frames(&mut self) {
        let replay_rate = crate::replay::config::Rate::from_fps(self.max_fps.max(1));
        while self.receive_next_frame() {
            let desired_scaler = self.scaler_filter.load(Ordering::Relaxed);
            let normalized = match normalize_decoded_video_frame(
                &self.decoded,
                &mut self.normalizer,
                desired_scaler,
            ) {
                Ok(Some(frame)) => frame,
                Ok(None) => continue,
                Err(err) => {
                    tracing::warn!(error = %err, "PS5 frame normalization failed");
                    continue;
                }
            };
            if !self.emit_normalized_frame(normalized, replay_rate) {
                return;
            }
        }
    }

    fn decode_sample(&mut self, data: &[u8]) -> bool {
        if data.is_empty() || self.init_failed || !self.ensure_decoder_ready() {
            return true;
        }
        let Some(decoder) = self.decoder.as_mut() else {
            return true;
        };
        let pkt = ffmpeg_next::Packet::copy(data);
        if let Err(err) = decoder.send_packet(&pkt) {
            tracing::debug!(
                error = %err,
                bytes = data.len(),
                "PS5 video decoder rejected packet; requesting IDR"
            );
            return false;
        }
        self.drain_decoded_frames();
        true
    }
}

#[cfg(feature = "ps5-remote-play")]
struct AudioOutputDeps {
    volume_bits: Arc<AtomicU32>,
    peak_amplitude: Arc<AtomicU64>,
    audio_latency_ms: Arc<AtomicU64>,
    audio_telemetry: Arc<Ps5AudioTelemetry>,
    replay_audio: Arc<crate::replay::AudioTap>,
}

#[cfg(feature = "ps5-remote-play")]
#[derive(Clone, Copy, Debug)]
struct RawAudioSettings {
    channels: u32,
    sample_rate: u32,
}

#[cfg(feature = "ps5-remote-play")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AudioStreamFormat {
    input_channels: u16,
    output_channels: u16,
    sample_rate: u32,
}

#[cfg(feature = "ps5-remote-play")]
impl AudioStreamFormat {
    fn from_raw(raw: RawAudioSettings) -> Self {
        let input_channels = raw.channels.clamp(1, 8) as u16;
        let output_channels = if input_channels == 1 { 1 } else { 2 };
        let sample_rate = raw.sample_rate.clamp(8_000, 192_000);
        Self {
            input_channels,
            output_channels,
            sample_rate,
        }
    }
}

#[cfg(feature = "ps5-remote-play")]
struct AudioOutputContext {
    format: AudioStreamFormat,
    deps: AudioOutputDeps,
    playback: Option<Ps5AudioPlayback>,
    playback_init_attempted: bool,
    producer: Option<Producer<f32>>,
    scratch_f32: Vec<f32>,
}

#[cfg(feature = "ps5-remote-play")]
fn write_f32_to_ring(producer: &mut Producer<f32>, samples: &[f32], out_ch: usize) {
    let free = producer.slots();
    let writable = ((free / out_ch) * out_ch).min(samples.len());
    if writable < out_ch {
        return;
    }
    let Ok(mut wchunk) = producer.write_chunk(writable) else {
        return;
    };
    let (first, second) = wchunk.as_mut_slices();
    let f_len = first.len();
    let s_len = second.len();
    first.copy_from_slice(&samples[..f_len]);
    if s_len > 0 {
        second.copy_from_slice(&samples[f_len..f_len + s_len]);
    }
    wchunk.commit_all();
}

#[cfg(feature = "ps5-remote-play")]
impl AudioOutputContext {
    fn new(deps: AudioOutputDeps) -> Self {
        Self {
            format: AudioStreamFormat {
                input_channels: 2,
                output_channels: 2,
                sample_rate: 48_000,
            },
            deps,
            playback: None,
            playback_init_attempted: false,
            producer: None,
            scratch_f32: Vec::with_capacity(2048),
        }
    }

    fn resolve_target_buffer_ms(&self) -> u32 {
        let stored = self
            .deps
            .audio_telemetry
            .target_buffer_ms
            .load(Ordering::Relaxed);
        if stored == 0 {
            super::PS5_DEFAULT_AUDIO_BUFFER_MS
        } else {
            stored.clamp(
                super::PS5_MIN_AUDIO_BUFFER_MS,
                super::PS5_MAX_AUDIO_BUFFER_MS,
            )
        }
    }

    fn build_live_source(
        &self,
        consumer: rtrb::Consumer<f32>,
        target_ms: u32,
        stop: Arc<AtomicBool>,
    ) -> crate::devices::audio::LiveSource {
        crate::devices::audio::LiveSource::new_network_stream(
            consumer,
            crate::devices::audio::NetworkStreamTuning {
                format: crate::devices::audio::PcmFormat {
                    sample_rate: self.format.sample_rate,
                    channels: self.format.output_channels,
                },
                target_ms,
                adaptive_step_ms: PS5_AUDIO_ADAPTIVE_STEP_MS,
                max_adaptive_bonus_ms: PS5_AUDIO_MAX_ADAPTIVE_BONUS_MS,
                min_max_drift_ms: PS5_AUDIO_MIN_MAX_DRIFT_MS,
                live_target_ms: Some(Arc::clone(&self.deps.audio_telemetry.target_buffer_ms)),
                effective_target_ms: Some(Arc::clone(
                    &self.deps.audio_telemetry.effective_target_ms,
                )),
            },
            crate::devices::audio::LiveSourceControls {
                statistics: Arc::clone(&self.deps.audio_telemetry.statistics),
                audio_latency_ms: Arc::clone(&self.deps.audio_latency_ms),
                capture_delay_ms: Arc::new(AtomicU64::new(10)),
                stop_playback: stop,
                volume_bits: Arc::clone(&self.deps.volume_bits),
            },
        )
    }

    fn reset_telemetry_for_format(&self) -> u32 {
        let telemetry = &self.deps.audio_telemetry;
        telemetry.reset();
        telemetry
            .sample_rate
            .store(self.format.sample_rate, Ordering::Relaxed);
        telemetry
            .channels
            .store(self.format.output_channels, Ordering::Relaxed);
        let target_ms = self.resolve_target_buffer_ms();
        telemetry
            .target_buffer_ms
            .store(target_ms, Ordering::Relaxed);
        target_ms
    }

    fn start_playback_stream(&mut self) {
        let (stream_guard, stream_handle) = match crate::devices::audio::initialize_rodio_playback()
        {
            Ok(pair) => pair,
            Err(err) => {
                tracing::warn!("Failed to open audio output for PS5 Remote Play: {err}");
                return;
            }
        };
        let fmt = self.format;
        let stop = Arc::new(AtomicBool::new(false));
        let ring_frames = (fmt.sample_rate.max(48_000) as usize * 2).max(24_000);
        let (producer, consumer) =
            RingBuffer::<f32>::new(ring_frames * fmt.output_channels as usize);
        let target_ms = self.reset_telemetry_for_format();
        let source = self.build_live_source(consumer, target_ms, Arc::clone(&stop));
        if let Err(err) = stream_handle.play_raw(source) {
            tracing::warn!("Failed to start PS5 raw rodio playback: {err}");
            return;
        }
        self.playback = Some(Ps5AudioPlayback {
            _guard: stream_guard,
            _handle: stream_handle,
            statistics: Arc::clone(&self.deps.audio_telemetry.statistics),
            stop,
        });
        self.producer = Some(producer);
        tracing::info!(
            input_channels = fmt.input_channels,
            output_channels = fmt.output_channels,
            sample_rate = fmt.sample_rate,
            target_ms,
            "PS5 Remote Play audio output started (auto-adaptive network LiveSource)"
        );
    }

    fn configure(&mut self, fmt: AudioStreamFormat) {
        if self.playback.is_some() && self.format == fmt {
            return;
        }
        self.format = fmt;
        self.playback = None;
        self.playback_init_attempted = true;
        self.producer = None;
        self.start_playback_stream();
    }

    fn push_pcm_i16(&mut self, samples_per_channel: usize, raw: &[i16]) {
        if samples_per_channel == 0 || raw.is_empty() {
            return;
        }
        if self.playback.is_none() && !self.playback_init_attempted {
            self.configure(self.format);
        }

        let in_ch = self.format.input_channels as usize;
        let total_in_samples = samples_per_channel.saturating_mul(in_ch).min(raw.len());
        let aligned_in = (total_in_samples / in_ch) * in_ch;
        if aligned_in == 0 {
            return;
        }

        let (out_ch, max_abs) =
            convert_ps5_pcm_i16_to_f32(&raw[..aligned_in], in_ch, &mut self.scratch_f32);
        let slice_f32 = self.scratch_f32.as_slice();
        if let Some(ref mut prod) = self.producer {
            write_f32_to_ring(prod, slice_f32, out_ch as usize);
        }

        let peak_bits = (max_abs * 1000.0) as u64;
        self.deps
            .peak_amplitude
            .fetch_max(peak_bits, Ordering::Relaxed);
        let audio_fmt = crate::replay::AudioFormat {
            rate: self.format.sample_rate,
            channels: out_ch,
        };
        self.deps
            .replay_audio
            .observe_reactive(slice_f32, audio_fmt);
        if self.deps.replay_audio.is_enabled() {
            self.deps
                .replay_audio
                .submit(slice_f32, audio_fmt, crate::replay::now_us());
        }
    }
}

#[cfg(feature = "ps5-remote-play")]
struct QuitState {
    is_error: bool,
    message: String,
}

#[cfg(feature = "ps5-remote-play")]
struct SessionCallbackState {
    video_pkt_tx: Option<Sender<Vec<u8>>>,
    video_idr_needed: Arc<AtomicBool>,
    queue_drops: Arc<AtomicU64>,
    audio: Mutex<AudioOutputContext>,
    event_tx: Sender<Ps5SessionEvent>,
    request_repaint: Arc<dyn Fn() + Send + Sync>,
    controller_handle: Option<DualSenseBridgeHandle>,
    enable_dualsense_haptics: bool,
    connected_flag: AtomicBool,
    quit_flag: AtomicBool,
    quit_info: Mutex<Option<QuitState>>,
}

#[cfg(feature = "ps5-remote-play")]
impl SessionCallbackState {
    fn emit_event(&self, ev: Ps5SessionEvent) {
        let _ = self.event_tx.send(ev);
        (self.request_repaint)();
    }

    fn send_controller_effect(&self, cmd: ControllerCommand, require_haptics: bool) {
        if require_haptics && !self.enable_dualsense_haptics {
            return;
        }
        if let Some(ref handle) = self.controller_handle {
            handle.send_effect(cmd);
        }
    }

    fn handle_video_packet(&self, data: &[u8]) -> bool {
        let idr_needed = self.video_idr_needed.swap(false, Ordering::AcqRel);
        let Some(ref tx) = self.video_pkt_tx else {
            return true;
        };
        match tx.try_send(data.to_vec()) {
            Ok(()) => !idr_needed,
            Err(crossbeam_channel::TrySendError::Full(_)) => {
                self.queue_drops.fetch_add(1, Ordering::Relaxed);
                false
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => true,
        }
    }

    fn handle_quit_event(&self, ev: &ffi::RawPs5Event) {
        let msg = unsafe { ffi::c_ptr_to_string(ev.text) };
        if let Ok(mut guard) = self.quit_info.lock() {
            *guard = Some(QuitState {
                is_error: ev.quit_is_error,
                message: msg,
            });
        }
        self.quit_flag.store(true, Ordering::Release);
        (self.request_repaint)();
    }

    fn handle_lifecycle_event(&self, ev: &ffi::RawPs5Event) -> bool {
        match ev.r#type {
            ffi::EV_CONNECTED => {
                self.connected_flag.store(true, Ordering::Release);
                self.emit_event(Ps5SessionEvent::Connected);
            }
            ffi::EV_QUIT => self.handle_quit_event(ev),
            ffi::EV_LOGIN_PIN_REQUEST => {
                self.emit_event(Ps5SessionEvent::LoginPinRequested { incorrect: ev.flag });
            }
            ffi::EV_REGIST => {
                let data = RegisteredConsoleData::from(&ev.regist);
                self.emit_event(Ps5SessionEvent::AutoRegistSucceeded(data));
            }
            ffi::EV_NICKNAME => {
                let nick = unsafe { ffi::c_ptr_to_string(ev.text) };
                if !nick.is_empty() {
                    self.emit_event(Ps5SessionEvent::NicknameReceived(nick));
                }
            }
            ffi::EV_KEYBOARD_OPEN => {
                let initial = unsafe { ffi::c_ptr_to_string(ev.text) };
                self.emit_event(Ps5SessionEvent::KeyboardOpen(initial));
            }
            ffi::EV_KEYBOARD_TEXT_CHANGE => {
                let updated = unsafe { ffi::c_ptr_to_string(ev.text) };
                self.emit_event(Ps5SessionEvent::KeyboardTextChange(updated));
            }
            ffi::EV_KEYBOARD_REMOTE_CLOSE => self.emit_event(Ps5SessionEvent::KeyboardRemoteClose),
            ffi::EV_CANT_DISPLAY => self.emit_event(Ps5SessionEvent::CantDisplay(ev.flag)),
            _ => return false,
        }
        true
    }

    fn handle_raw_event(&self, ev: &ffi::RawPs5Event) {
        if self.handle_lifecycle_event(ev) {
            return;
        }
        if let Some((cmd, require_haptics)) = controller_effect_from_event(ev) {
            self.send_controller_effect(cmd, require_haptics);
        }
    }
}

#[cfg(feature = "ps5-remote-play")]
fn controller_effect_from_event(ev: &ffi::RawPs5Event) -> Option<(ControllerCommand, bool)> {
    let entry = match ev.r#type {
        ffi::EV_RUMBLE => (
            ControllerCommand::SetRumble {
                left: ev.rumble_left,
                right: ev.rumble_right,
            },
            true,
        ),
        ffi::EV_TRIGGER_EFFECTS => (
            ControllerCommand::SetTriggerEffects {
                type_left: ev.trigger_type_left,
                left: ev.trigger_left,
                type_right: ev.trigger_type_right,
                right: ev.trigger_right,
            },
            true,
        ),
        ffi::EV_LED_COLOR => (
            ControllerCommand::SetLed {
                r: ev.led_color[0],
                g: ev.led_color[1],
                b: ev.led_color[2],
            },
            false,
        ),
        ffi::EV_PLAYER_INDEX => (ControllerCommand::SetPlayerIndex(ev.player_index), false),
        ffi::EV_HAPTIC_INTENSITY => (ControllerCommand::SetHapticIntensity(ev.intensity), false),
        ffi::EV_TRIGGER_INTENSITY => (ControllerCommand::SetTriggerIntensity(ev.intensity), false),
        ffi::EV_MOTION_RESET => (ControllerCommand::ResetMotion, false),
        _ => return None,
    };
    Some(entry)
}

#[cfg(feature = "ps5-remote-play")]
unsafe extern "C" fn bridge_video_cb(
    buf: *const u8,
    buf_size: usize,
    _frames_lost: i32,
    _frame_recovered: bool,
    user: *mut c_void,
) -> bool {
    if buf.is_null() || buf_size == 0 || user.is_null() {
        return true;
    }
    let state = &*(user as *const SessionCallbackState);
    let data = std::slice::from_raw_parts(buf, buf_size);
    state.handle_video_packet(data)
}

#[cfg(feature = "ps5-remote-play")]
unsafe extern "C" fn bridge_audio_settings_cb(channels: u32, rate: u32, user: *mut c_void) {
    if user.is_null() {
        return;
    }
    let state = &*(user as *const SessionCallbackState);
    let fmt = AudioStreamFormat::from_raw(RawAudioSettings {
        channels,
        sample_rate: rate,
    });
    if let Ok(mut ctx) = state.audio.lock() {
        ctx.configure(fmt);
    }
}

#[cfg(feature = "ps5-remote-play")]
unsafe extern "C" fn bridge_audio_frame_cb(
    buf: *const i16,
    samples_per_channel: usize,
    user: *mut c_void,
) {
    if buf.is_null() || samples_per_channel == 0 || user.is_null() {
        return;
    }
    let state = &*(user as *const SessionCallbackState);
    if let Ok(mut ctx) = state.audio.lock() {
        let total = samples_per_channel.saturating_mul(ctx.format.input_channels as usize);
        let slice = std::slice::from_raw_parts(buf, total);
        ctx.push_pcm_i16(samples_per_channel, slice);
    }
}

#[cfg(feature = "ps5-remote-play")]
unsafe extern "C" fn bridge_haptics_frame_cb(buf: *const u8, buf_size: usize, user: *mut c_void) {
    if buf.is_null() || buf_size == 0 || user.is_null() {
        return;
    }
    let state = &*(user as *const SessionCallbackState);
    let slice = std::slice::from_raw_parts(buf, buf_size);
    state.send_controller_effect(ControllerCommand::PushHaptics(slice.to_vec()), true);
}

#[cfg(feature = "ps5-remote-play")]
unsafe extern "C" fn bridge_event_cb(ev: *const ffi::RawPs5Event, user: *mut c_void) {
    if ev.is_null() || user.is_null() {
        return;
    }
    let ev = &*ev;
    let state = &*(user as *const SessionCallbackState);
    state.handle_raw_event(ev);
}

#[cfg(any(feature = "ps5-remote-play", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChiakiLogSeverity {
    Error,
    Warn,
    Info,
    Debug,
}

/// Maps `libchiaki`'s `ChiakiLogLevel` bitmask (`lib/include/chiaki/log.h`):
/// `ERROR = 1 << 0 (1)`, `WARNING = 1 << 1 (2)`, `INFO = 1 << 2 (4)`,
/// `VERBOSE = 1 << 3 (8)`, `DEBUG = 1 << 4 (16)`.
#[cfg(any(feature = "ps5-remote-play", test))]
fn classify_chiaki_log_level(level: i32) -> ChiakiLogSeverity {
    const CHIAKI_LOG_ERROR: i32 = 1 << 0;
    const CHIAKI_LOG_WARNING: i32 = 1 << 1;
    const CHIAKI_LOG_INFO: i32 = 1 << 2;

    if (level & CHIAKI_LOG_ERROR) != 0 {
        ChiakiLogSeverity::Error
    } else if (level & CHIAKI_LOG_WARNING) != 0 {
        ChiakiLogSeverity::Warn
    } else if (level & CHIAKI_LOG_INFO) != 0 {
        ChiakiLogSeverity::Info
    } else {
        ChiakiLogSeverity::Debug
    }
}

#[cfg(feature = "ps5-remote-play")]
unsafe extern "C" fn bridge_log_cb(level: c_int, msg: *const c_char, _user: *mut c_void) {
    let text = ffi::c_ptr_to_string(msg);
    if text.is_empty() {
        return;
    }
    match classify_chiaki_log_level(level) {
        ChiakiLogSeverity::Error => tracing::error!(target: "libchiaki", "{text}"),
        ChiakiLogSeverity::Warn => tracing::warn!(target: "libchiaki", "{text}"),
        ChiakiLogSeverity::Info => tracing::info!(target: "libchiaki", "{text}"),
        ChiakiLogSeverity::Debug => tracing::debug!(target: "libchiaki", "{text}"),
    }
}

#[cfg(feature = "ps5-remote-play")]
enum AttemptOutcome {
    Stopped(String),
    FallbackToPsn(String),
    Failed(String),
}

#[cfg(feature = "ps5-remote-play")]
enum ConnectionRoute {
    LocalLan { allow_psn_fallback: bool },
    PsnRemote { access_token: String },
}

#[cfg(feature = "ps5-remote-play")]
impl ConnectionRoute {
    fn is_psn(&self) -> bool {
        matches!(self, Self::PsnRemote { .. })
    }

    fn allows_psn_fallback(&self) -> bool {
        matches!(
            self,
            Self::LocalLan {
                allow_psn_fallback: true
            }
        )
    }

    fn psn_access_token(&self) -> Option<&str> {
        match self {
            Self::PsnRemote { access_token } => Some(access_token.as_str()),
            Self::LocalLan { .. } => None,
        }
    }
}

#[cfg(feature = "ps5-remote-play")]
struct PreparedSessionStrings {
    c_host: CString,
    c_psn_tok: Option<CString>,
    c_psn_duid: Option<CString>,
}

#[cfg(feature = "ps5-remote-play")]
struct TeardownSummary {
    user_stopped: bool,
    was_connected: bool,
    quit_info: Option<QuitState>,
    auto_regist_only: bool,
}

#[cfg(feature = "ps5-remote-play")]
fn send_session_event(params: &Ps5SessionParams, event: Ps5SessionEvent) {
    let _ = params.event_tx.send(event);
    (params.request_repaint)();
}

#[cfg(feature = "ps5-remote-play")]
fn spawn_video_decode_thread(
    params: &Ps5SessionParams,
    video_idr_needed: &Arc<AtomicBool>,
) -> (Option<Sender<Vec<u8>>>, Option<std::thread::JoinHandle<()>>) {
    if params.auto_regist_only {
        return (None, None);
    }
    let (tx, rx) = crossbeam_channel::bounded::<Vec<u8>>(PS5_VIDEO_DECODE_QUEUE_CAPACITY);
    let idr_flag = Arc::clone(video_idr_needed);
    let init = VideoDecodeInit::from_params(params);
    let handle = std::thread::Builder::new()
        .name("ps5-video-decode".to_string())
        .spawn(move || {
            let mut decode_ctx = VideoDecodeContext::from_init(init);
            while let Ok(pkt) = rx.recv() {
                if !decode_ctx.decode_sample(&pkt) {
                    idr_flag.store(true, Ordering::Release);
                }
            }
        })
        .ok();
    (Some(tx), handle)
}

#[cfg(feature = "ps5-remote-play")]
fn build_callback_state(
    params: &Ps5SessionParams,
    video_pkt_tx: Option<Sender<Vec<u8>>>,
    video_idr_needed: Arc<AtomicBool>,
    volume_bits: &Arc<AtomicU32>,
) -> *mut SessionCallbackState {
    let audio_deps = AudioOutputDeps {
        volume_bits: Arc::clone(volume_bits),
        peak_amplitude: Arc::clone(&params.peak_amplitude),
        audio_latency_ms: Arc::clone(&params.audio_latency_ms),
        audio_telemetry: Arc::clone(&params.audio_telemetry),
        replay_audio: Arc::clone(&params.replay_audio),
    };
    let controller_handle = if params.auto_regist_only {
        None
    } else {
        params.controller_handle.clone()
    };
    Box::into_raw(Box::new(SessionCallbackState {
        video_pkt_tx,
        video_idr_needed,
        queue_drops: Arc::clone(&params.queue_drops),
        audio: Mutex::new(AudioOutputContext::new(audio_deps)),
        event_tx: params.event_tx.clone(),
        request_repaint: Arc::clone(&params.request_repaint),
        controller_handle,
        enable_dualsense_haptics: params.enable_dualsense_haptics,
        connected_flag: AtomicBool::new(false),
        quit_flag: AtomicBool::new(false),
        quit_info: Mutex::new(None),
    }))
}

#[cfg(feature = "ps5-remote-play")]
fn prepare_session_strings(
    params: &Ps5SessionParams,
    route: &ConnectionRoute,
) -> PreparedSessionStrings {
    let c_host = CString::new(params.host.trim()).unwrap_or_else(|_| CString::new("").unwrap());
    let c_psn_tok = route.psn_access_token().and_then(|s| CString::new(s).ok());
    let duid = params.psn_duid_hex.trim();
    let c_psn_duid = if route.is_psn() && !duid.is_empty() {
        CString::new(duid).ok()
    } else {
        None
    };
    PreparedSessionStrings {
        c_host,
        c_psn_tok,
        c_psn_duid,
    }
}

#[cfg(feature = "ps5-remote-play")]
fn opt_cstring_ptr(opt: Option<&CString>) -> *const c_char {
    opt.map_or(std::ptr::null(), |s| s.as_ptr())
}

#[cfg(feature = "ps5-remote-play")]
struct RawSessionPtrs {
    host: *const c_char,
    psn_oauth_token: *const c_char,
    psn_duid_hex: *const c_char,
}

#[cfg(feature = "ps5-remote-play")]
impl PreparedSessionStrings {
    fn raw_ptrs(&self, use_psn: bool) -> RawSessionPtrs {
        if use_psn {
            RawSessionPtrs {
                host: std::ptr::null(),
                psn_oauth_token: opt_cstring_ptr(self.c_psn_tok.as_ref()),
                psn_duid_hex: opt_cstring_ptr(self.c_psn_duid.as_ref()),
            }
        } else {
            RawSessionPtrs {
                host: self.c_host.as_ptr(),
                psn_oauth_token: std::ptr::null(),
                psn_duid_hex: std::ptr::null(),
            }
        }
    }
}

#[cfg(feature = "ps5-remote-play")]
fn build_raw_session_config(
    params: &Ps5SessionParams,
    route: &ConnectionRoute,
    strings: &PreparedSessionStrings,
    cb_state_ptr: *mut SessionCallbackState,
) -> ffi::RawSessionConfig {
    let media = !params.auto_regist_only;
    let ptrs = strings.raw_ptrs(route.is_psn());
    let codec = match params.codec {
        Ps5Codec::H264 => 0,
        Ps5Codec::H265 => 1,
    };
    ffi::RawSessionConfig {
        host: ptrs.host,
        regist_key: params.regist_key.unwrap_or([0u8; 16]),
        morning: params.morning.unwrap_or([0u8; 16]),
        psn_oauth_token: ptrs.psn_oauth_token,
        psn_duid_hex: ptrs.psn_duid_hex,
        psn_account_id: params.psn_account_id.unwrap_or([0u8; 8]),
        auto_regist: params.auto_regist_only,
        width: params.width,
        height: params.height,
        max_fps: params.max_fps,
        bitrate_kbps: params.bitrate_kbps,
        codec,
        enable_keyboard: params.enable_keyboard,
        enable_dualsense: media,
        video_cb: media.then_some(bridge_video_cb),
        audio_settings_cb: media.then_some(bridge_audio_settings_cb),
        audio_frame_cb: media.then_some(bridge_audio_frame_cb),
        haptics_frame_cb: media.then_some(bridge_haptics_frame_cb),
        event_cb: Some(bridge_event_cb),
        log_cb: Some(bridge_log_cb),
        user: cb_state_ptr.cast::<c_void>(),
    }
}

#[cfg(feature = "ps5-remote-play")]
fn attach_controller_if_needed(params: &Ps5SessionParams, session: *mut ffi::MichadamePs5Session) {
    if params.auto_regist_only {
        return;
    }
    if let Some(ref handle) = params.controller_handle {
        handle.attach_session(session as usize, params.enable_dualsense_haptics);
    }
}

#[cfg(feature = "ps5-remote-play")]
fn detach_controller_if_needed(params: &Ps5SessionParams) {
    if params.auto_regist_only {
        return;
    }
    if let Some(ref handle) = params.controller_handle {
        handle.detach_session();
    }
}

#[cfg(feature = "ps5-remote-play")]
fn err_buf_or_fallback(err_buf: &[c_char], fallback: String) -> String {
    let msg = ffi::c_char_buf_to_string(err_buf);
    if msg.is_empty() {
        fallback
    } else {
        msg
    }
}

#[cfg(feature = "ps5-remote-play")]
fn create_chiaki_session(
    raw_cfg: &ffi::RawSessionConfig,
) -> Result<*mut ffi::MichadamePs5Session, String> {
    let mut err_buf = [0 as c_char; 256];
    let session =
        unsafe { ffi::michadame_ps5_session_create(raw_cfg, err_buf.as_mut_ptr(), err_buf.len()) };
    if session.is_null() {
        Err(err_buf_or_fallback(
            &err_buf,
            "Failed to initialize PS5 Remote Play session".to_string(),
        ))
    } else {
        Ok(session)
    }
}

#[cfg(feature = "ps5-remote-play")]
fn start_psn_chiaki_session(
    session: *mut ffi::MichadamePs5Session,
    params: &Ps5SessionParams,
    strings: &PreparedSessionStrings,
    err_buf: &mut [c_char],
) -> c_int {
    send_session_event(
        params,
        Ps5SessionEvent::Status(format!(
            "Connecting to {} via PSN Remote Play...",
            params.console_name
        )),
    );
    let duid_ptr = opt_cstring_ptr(strings.c_psn_duid.as_ref());
    unsafe {
        ffi::michadame_ps5_session_connect_psn_and_start(
            session,
            duid_ptr,
            err_buf.as_mut_ptr(),
            err_buf.len(),
        )
    }
}

#[cfg(feature = "ps5-remote-play")]
fn start_local_chiaki_session(
    session: *mut ffi::MichadamePs5Session,
    params: &Ps5SessionParams,
    err_buf: &mut [c_char],
) -> c_int {
    send_session_event(
        params,
        Ps5SessionEvent::Status(format!(
            "Connecting to {} ({}) on local network...",
            params.console_name, params.host
        )),
    );
    unsafe { ffi::michadame_ps5_session_start_local(session, err_buf.as_mut_ptr(), err_buf.len()) }
}

#[cfg(feature = "ps5-remote-play")]
fn start_chiaki_session(
    session: *mut ffi::MichadamePs5Session,
    params: &Ps5SessionParams,
    route: &ConnectionRoute,
    strings: &PreparedSessionStrings,
) -> Result<(), String> {
    let mut err_buf = [0 as c_char; 256];
    let rc = if route.is_psn() {
        start_psn_chiaki_session(session, params, strings, &mut err_buf)
    } else {
        start_local_chiaki_session(session, params, &mut err_buf)
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(err_buf_or_fallback(
            &err_buf,
            format!("Failed to start PS5 session (code {rc})"),
        ))
    }
}

#[cfg(feature = "ps5-remote-play")]
fn dispatch_session_command(
    session: *mut ffi::MichadamePs5Session,
    cmd: Ps5Command,
    volume_bits: &Arc<AtomicU32>,
) -> bool {
    match cmd {
        Ps5Command::Stop => return true,
        Ps5Command::SetVolume(vol) => {
            volume_bits.store(vol.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
        }
        Ps5Command::SetLoginPin(pin) => {
            if let Ok(c_pin) = CString::new(pin.trim()) {
                unsafe { ffi::michadame_ps5_session_set_login_pin(session, c_pin.as_ptr()) };
            }
        }
        Ps5Command::KeyboardSetText(text) => {
            if let Ok(c_text) = CString::new(text) {
                unsafe { ffi::michadame_ps5_session_keyboard_set_text(session, c_text.as_ptr()) };
            }
        }
        Ps5Command::KeyboardAccept => unsafe {
            ffi::michadame_ps5_session_keyboard_accept(session);
        },
        Ps5Command::KeyboardReject => unsafe {
            ffi::michadame_ps5_session_keyboard_reject(session);
        },
        Ps5Command::GoHome => unsafe {
            ffi::michadame_ps5_session_go_home(session);
        },
        Ps5Command::GotoBed => unsafe {
            ffi::michadame_ps5_session_goto_bed(session);
        },
        Ps5Command::RequestIdr => unsafe {
            ffi::michadame_ps5_session_request_idr(session);
        },
    }
    false
}

#[cfg(feature = "ps5-remote-play")]
fn run_session_command_loop(
    session: *mut ffi::MichadamePs5Session,
    params: &Ps5SessionParams,
    cb_state_ptr: *const SessionCallbackState,
    volume_bits: &Arc<AtomicU32>,
) -> bool {
    let mut user_stopped = false;
    while !params.stop_requested.load(Ordering::Acquire) {
        let quit_now = unsafe { (&*cb_state_ptr).quit_flag.load(Ordering::Acquire) };
        if quit_now {
            break;
        }
        match params.command_rx.recv_timeout(Duration::from_millis(25)) {
            Ok(cmd) => {
                if dispatch_session_command(session, cmd, volume_bits) {
                    user_stopped = true;
                    break;
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                user_stopped = true;
                break;
            }
        }
    }
    user_stopped || params.stop_requested.load(Ordering::Acquire)
}

#[cfg(feature = "ps5-remote-play")]
fn teardown_session(
    session: *mut ffi::MichadamePs5Session,
    params: &Ps5SessionParams,
    cb_state_ptr: *mut SessionCallbackState,
    video_thread: Option<std::thread::JoinHandle<()>>,
) -> (bool, Option<QuitState>) {
    // Strict teardown ordering:
    // 1. Detach DualSense monitor synchronously so it never touches `session` again.
    // 2. Stop & destroy libchiaki session (joins all libchiaki worker threads).
    // 3. Reclaim and inspect boxed callback state safely.
    detach_controller_if_needed(params);
    unsafe {
        ffi::michadame_ps5_session_stop(session);
        ffi::michadame_ps5_session_destroy(session);
    }
    let cb_state = unsafe { Box::from_raw(cb_state_ptr) };
    let was_connected = cb_state.connected_flag.load(Ordering::Acquire);
    let quit_info = cb_state.quit_info.lock().ok().and_then(|mut g| g.take());
    drop(cb_state);
    if let Some(handle) = video_thread {
        let _ = handle.join();
    }
    (was_connected, quit_info)
}

#[cfg(feature = "ps5-remote-play")]
fn failure_or_fallback(
    msg: String,
    route: &ConnectionRoute,
    stop_requested: &AtomicBool,
) -> AttemptOutcome {
    if route.allows_psn_fallback() && !stop_requested.load(Ordering::Acquire) {
        AttemptOutcome::FallbackToPsn(msg)
    } else {
        AttemptOutcome::Failed(msg)
    }
}

#[cfg(feature = "ps5-remote-play")]
fn resolve_attempt_outcome(summary: TeardownSummary, route: &ConnectionRoute) -> AttemptOutcome {
    if summary.user_stopped {
        return AttemptOutcome::Stopped("PS5 Remote Play disconnected.".to_string());
    }
    let Some(q) = summary.quit_info else {
        return AttemptOutcome::Stopped("PS5 Remote Play disconnected.".to_string());
    };
    let treat_as_error = q.is_error || (!summary.was_connected && !summary.auto_regist_only);
    if !treat_as_error {
        return AttemptOutcome::Stopped(if q.message.is_empty() {
            "PS5 Remote Play ended.".to_string()
        } else {
            q.message
        });
    }
    if route.allows_psn_fallback() && !summary.was_connected {
        return AttemptOutcome::FallbackToPsn(q.message);
    }
    AttemptOutcome::Failed(if q.message.is_empty() {
        "PS5 Remote Play connection terminated with an error.".to_string()
    } else {
        q.message
    })
}

#[cfg(feature = "ps5-remote-play")]
fn cleanup_uncreated_attempt(
    cb_state_ptr: *mut SessionCallbackState,
    video_thread: Option<std::thread::JoinHandle<()>>,
) {
    unsafe { drop(Box::from_raw(cb_state_ptr)) };
    if let Some(handle) = video_thread {
        let _ = handle.join();
    }
}

#[cfg(feature = "ps5-remote-play")]
fn run_single_attempt(
    params: &Ps5SessionParams,
    route: &ConnectionRoute,
    volume_bits: &Arc<AtomicU32>,
) -> AttemptOutcome {
    let video_idr_needed = Arc::new(AtomicBool::new(false));
    let (video_pkt_tx, video_thread) = spawn_video_decode_thread(params, &video_idr_needed);
    let cb_state_ptr = build_callback_state(params, video_pkt_tx, video_idr_needed, volume_bits);
    let strings = prepare_session_strings(params, route);
    let raw_cfg = build_raw_session_config(params, route, &strings, cb_state_ptr);

    let session = match create_chiaki_session(&raw_cfg) {
        Ok(s) => s,
        Err(msg) => {
            cleanup_uncreated_attempt(cb_state_ptr, video_thread);
            return failure_or_fallback(msg, route, &params.stop_requested);
        }
    };

    attach_controller_if_needed(params, session);
    if let Err(msg) = start_chiaki_session(session, params, route, &strings) {
        teardown_session(session, params, cb_state_ptr, video_thread);
        return failure_or_fallback(msg, route, &params.stop_requested);
    }

    let user_stopped = run_session_command_loop(session, params, cb_state_ptr, volume_bits);
    let (was_connected, quit_info) = teardown_session(session, params, cb_state_ptr, video_thread);
    let summary = TeardownSummary {
        user_stopped,
        was_connected,
        quit_info,
        auto_regist_only: params.auto_regist_only,
    };
    resolve_attempt_outcome(summary, route)
}

#[cfg(feature = "ps5-remote-play")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionPlan {
    LocalOnly,
    LocalWithPsnFallback,
    PsnOnly,
    MissingLocalCreds,
}

#[cfg(feature = "ps5-remote-play")]
fn plan_session_route(params: &Ps5SessionParams) -> SessionPlan {
    if params.auto_regist_only {
        return SessionPlan::PsnOnly;
    }
    let has_local_creds =
        !params.host.trim().is_empty() && params.regist_key.is_some() && params.morning.is_some();
    let has_psn_target = !params.psn_duid_hex.trim().is_empty()
        && params.psn_token.is_some()
        && params.psn_account_id.is_some();

    match params.mode {
        Ps5ConnectionMode::LocalLan if has_local_creds => SessionPlan::LocalOnly,
        Ps5ConnectionMode::LocalLan => SessionPlan::MissingLocalCreds,
        Ps5ConnectionMode::PsnRemote => SessionPlan::PsnOnly,
        Ps5ConnectionMode::Auto if has_local_creds && has_psn_target => {
            SessionPlan::LocalWithPsnFallback
        }
        Ps5ConnectionMode::Auto if has_local_creds => SessionPlan::LocalOnly,
        Ps5ConnectionMode::Auto if has_psn_target => SessionPlan::PsnOnly,
        Ps5ConnectionMode::Auto => SessionPlan::MissingLocalCreds,
    }
}

#[cfg(feature = "ps5-remote-play")]
fn run_local_session_attempt(
    params: &Ps5SessionParams,
    volume_bits: &Arc<AtomicU32>,
    allow_psn_fallback: bool,
) -> bool {
    let route = ConnectionRoute::LocalLan { allow_psn_fallback };
    match run_single_attempt(params, &route, volume_bits) {
        AttemptOutcome::Stopped(msg) => {
            send_session_event(params, Ps5SessionEvent::Stopped(msg));
            false
        }
        AttemptOutcome::Failed(err) => {
            send_session_event(params, Ps5SessionEvent::Failed(err));
            false
        }
        AttemptOutcome::FallbackToPsn(local_err) => {
            tracing::info!(
                error = %local_err,
                "Local LAN PS5 connection failed; falling back to PSN Remote Play"
            );
            send_session_event(
                params,
                Ps5SessionEvent::Status(
                    "Local LAN unreachable — trying PSN Remote Play...".to_string(),
                ),
            );
            true
        }
    }
}

#[cfg(feature = "ps5-remote-play")]
fn validate_psn_token_prereqs(
    params: &Ps5SessionParams,
) -> Result<&StoredPsnToken, Box<Ps5SessionEvent>> {
    if params.stop_requested.load(Ordering::Acquire) {
        return Err(Box::new(Ps5SessionEvent::Stopped(
            "PS5 Remote Play cancelled.".to_string(),
        )));
    }
    let Some(ref stored_token) = params.psn_token else {
        return Err(Box::new(Ps5SessionEvent::Failed(
            "PSN sign-in is required for remote connection or PSN auto-registration.".to_string(),
        )));
    };
    if params.psn_duid_hex.trim().is_empty() {
        return Err(Box::new(Ps5SessionEvent::Failed(
            "Selected PS5 does not have a PSN Device ID. Refresh PSN consoles in the PS5 tab."
                .to_string(),
        )));
    }
    if params.psn_account_id.is_none() {
        return Err(Box::new(Ps5SessionEvent::Failed(
            "PSN Account-ID is missing. Sign in to PSN in the PS5 tab.".to_string(),
        )));
    }
    Ok(stored_token)
}

#[cfg(feature = "ps5-remote-play")]
fn resolve_fresh_psn_access_token(
    params: &Ps5SessionParams,
) -> Result<String, Box<Ps5SessionEvent>> {
    let stored_token = validate_psn_token_prereqs(params)?;
    send_session_event(
        params,
        Ps5SessionEvent::Status("Verifying PSN authentication token...".to_string()),
    );
    let fresh = super::psn::ensure_fresh_psn_token(stored_token).map_err(|err| {
        Box::new(Ps5SessionEvent::Failed(format!(
            "PSN authentication refresh failed: {err}"
        )))
    })?;
    if fresh.access_token != stored_token.access_token {
        let _ = params
            .event_tx
            .send(Ps5SessionEvent::PsnTokenRefreshed(fresh.clone()));
    }
    Ok(fresh.access_token)
}

#[cfg(feature = "ps5-remote-play")]
fn run_psn_session_attempt(params: &Ps5SessionParams, volume_bits: &Arc<AtomicU32>) {
    let access_token = match resolve_fresh_psn_access_token(params) {
        Ok(tok) => tok,
        Err(ev) => {
            send_session_event(params, *ev);
            return;
        }
    };
    let route = ConnectionRoute::PsnRemote { access_token };
    let event = match run_single_attempt(params, &route, volume_bits) {
        AttemptOutcome::Stopped(msg) => Ps5SessionEvent::Stopped(msg),
        AttemptOutcome::Failed(err) | AttemptOutcome::FallbackToPsn(err) => {
            Ps5SessionEvent::Failed(err)
        }
    };
    send_session_event(params, event);
}

/// Runs the PS5 Remote Play session worker on a background thread.
#[cfg(feature = "ps5-remote-play")]
pub fn run_ps5_session_worker(params: Ps5SessionParams) {
    if let Err(err) = ffi::init_lib() {
        send_session_event(
            &params,
            Ps5SessionEvent::Failed(format!("PS5 Remote Play backend init failed: {err}")),
        );
        return;
    }

    let volume_bits = Arc::new(AtomicU32::new(
        params.master_volume.clamp(0.0, 1.0).to_bits(),
    ));

    match plan_session_route(&params) {
        SessionPlan::MissingLocalCreds => {
            send_session_event(
                &params,
                Ps5SessionEvent::Failed(
                    "Selected PS5 console is not registered for local LAN streaming yet. Register it via PIN or sign in to PSN first."
                        .to_string(),
                ),
            );
        }
        SessionPlan::LocalOnly => {
            let _ = run_local_session_attempt(&params, &volume_bits, false);
        }
        SessionPlan::LocalWithPsnFallback => {
            if run_local_session_attempt(&params, &volume_bits, true) {
                run_psn_session_attempt(&params, &volume_bits);
            }
        }
        SessionPlan::PsnOnly => run_psn_session_attempt(&params, &volume_bits),
    }
}

#[cfg(not(feature = "ps5-remote-play"))]
pub fn run_ps5_session_worker(params: Ps5SessionParams) {
    let _ = params.event_tx.send(Ps5SessionEvent::Failed(
        "PS5 Remote Play was disabled at compile time (built with --no-default-features)."
            .to_string(),
    ));
    (params.request_repaint)();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chiaki_log_level_bitmask_maps_error_warning_info_verbose_debug() {
        assert_eq!(classify_chiaki_log_level(1 << 0), ChiakiLogSeverity::Error);
        assert_eq!(classify_chiaki_log_level(1 << 1), ChiakiLogSeverity::Warn);
        assert_eq!(classify_chiaki_log_level(1 << 2), ChiakiLogSeverity::Info);
        assert_eq!(classify_chiaki_log_level(1 << 3), ChiakiLogSeverity::Debug);
        assert_eq!(classify_chiaki_log_level(1 << 4), ChiakiLogSeverity::Debug);
    }

    #[test]
    fn ps5_pcm_conversion_passes_stereo_and_downmixes_5_1_cleanly() {
        let mut out = Vec::new();
        let stereo = [16384i16, -16384, 0, 32767];
        let (ch, peak) = convert_ps5_pcm_i16_to_f32(&stereo, 2, &mut out);
        assert_eq!(ch, 2);
        assert_eq!(out.len(), 4);
        assert!((out[0] - 0.5).abs() < 1e-4);
        assert!((out[1] + 0.5).abs() < 1e-4);
        assert!(peak > 0.99);

        // 5.1 frame with center-channel-only dialogue should appear equally on L and R
        let surround_5_1 = [0i16, 0, 16384, 0, 0, 0];
        let (ch51, peak51) = convert_ps5_pcm_i16_to_f32(&surround_5_1, 6, &mut out);
        assert_eq!(ch51, 2);
        assert_eq!(out.len(), 2);
        let expected = 0.5 * std::f32::consts::FRAC_1_SQRT_2;
        assert!((out[0] - expected).abs() < 1e-4);
        assert!((out[1] - expected).abs() < 1e-4);
        assert!((peak51 - expected).abs() < 1e-4);
    }

    #[test]
    fn ps5_audio_live_source_streams_10ms_packets_through_25ms_cpal_bursts_without_underruns() {
        use rtrb::RingBuffer;
        use std::sync::atomic::{AtomicU32, Ordering};

        let sample_rate = 48_000u32;
        let channels = 2u16;
        let ring_frames = (sample_rate as usize * 2).max(24_000);
        let (mut prod, cons) = RingBuffer::<f32>::new(ring_frames * channels as usize);
        let stats = Arc::new(crate::devices::audio::PlaybackStatistics::default());
        let latency_ms = Arc::new(AtomicU64::new(0));
        let capture_delay = Arc::new(AtomicU64::new(10));
        let stop = Arc::new(AtomicBool::new(false));
        let volume = Arc::new(AtomicU32::new(1.0f32.to_bits()));

        let mut source = crate::devices::audio::LiveSource::new_network_stream(
            cons,
            crate::devices::audio::NetworkStreamTuning {
                format: crate::devices::audio::PcmFormat {
                    sample_rate,
                    channels,
                },
                target_ms: crate::ps5::PS5_DEFAULT_AUDIO_BUFFER_MS,
                adaptive_step_ms: PS5_AUDIO_ADAPTIVE_STEP_MS,
                max_adaptive_bonus_ms: PS5_AUDIO_MAX_ADAPTIVE_BONUS_MS,
                min_max_drift_ms: PS5_AUDIO_MIN_MAX_DRIFT_MS,
                live_target_ms: None,
                effective_target_ms: None,
            },
            crate::devices::audio::LiveSourceControls {
                statistics: Arc::clone(&stats),
                audio_latency_ms: Arc::clone(&latency_ms),
                capture_delay_ms: capture_delay,
                stop_playback: stop,
                volume_bits: volume,
            },
        );

        // Simulate 2 seconds of 440 Hz sine wave arriving in 10 ms (480-frame) PS5 Opus packets
        // with a 75 ms mid-stream Wi-Fi/mesh stall followed by burst catch-up while Linux CPAL
        // pulls 25 ms (1200-frame) bursts.
        let mut prod_frame: u64 = 0;
        let mut started = false;
        let mut prev_l: Option<f32> = None;
        let mut max_step = 0.0f32;
        let freq = 440.0f64;

        let push_packets = |prod: &mut rtrb::Producer<f32>, prod_frame: &mut u64, count: usize| {
            for _ in 0..count {
                for _ in 0..480 {
                    let s = ((2.0 * std::f64::consts::PI * freq * *prod_frame as f64)
                        / sample_rate as f64)
                        .sin() as f32
                        * 0.5;
                    prod.push(s).unwrap();
                    prod.push(s).unwrap();
                    *prod_frame += 1;
                }
            }
        };

        // Prime initial 110 ms (11 packets of 10 ms)
        push_packets(&mut prod, &mut prod_frame, 11);

        // Run 80 CPAL 25 ms bursts (2.0 seconds total), including a simulated 75 ms Wi-Fi stall
        // (bursts 30-32 deliver 0 packets) followed by a 100 ms catch-up burst on burst 33.
        for burst in 0..80 {
            let mut burst_samples = Vec::with_capacity(1200 * 2);
            for _ in 0..(1200 * 2) {
                burst_samples.push(source.next().unwrap());
            }
            for frame in 0..1200 {
                let l = burst_samples[frame * 2];
                if !started && l.abs() > 1e-4 {
                    started = true;
                }
                if started {
                    if let Some(p) = prev_l {
                        max_step = max_step.max((l - p).abs());
                    }
                    prev_l = Some(l);
                }
            }

            let packets_this_burst = match burst {
                30..=32 => 0, // 75 ms Wi-Fi/mesh stall
                33 => 10,     // catch-up burst (75 ms stalled + 25 ms current)
                b if b % 2 == 0 => 3,
                _ => 2,
            };
            push_packets(&mut prod, &mut prod_frame, packets_this_burst);
        }

        assert!(started, "Expected continuous audio output after prebuffer");
        assert_eq!(
            stats.silence_frames.load(Ordering::Relaxed),
            0,
            "Expected zero audio underruns across 2 seconds + 50 ms UDP jitter stall"
        );
        assert_eq!(
            stats.drift_dropped_frames.load(Ordering::Relaxed),
            0,
            "Expected zero hard sample drops across catch-up burst"
        );
        // For 440 Hz @ 48 kHz with amplitude 0.5, max true derivative per sample is ~0.029.
        // Any click/discontinuity would jump >> 0.1.
        assert!(
            max_step < 0.06,
            "Detected waveform discontinuity / crackle: max_step={max_step:.4}"
        );
    }
}
