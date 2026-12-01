use alsa::device_name::HintIter;
use anyhow::{anyhow, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait};
use rodio::{OutputStream, Source};
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const AUDIO_UNDERRUN_SILENCE: Duration = Duration::from_millis(1);
const AUDIO_DECLICK_DURATION: Duration = Duration::from_millis(5);
const DC_BLOCKER_CUTOFF_HZ: f64 = 5.0;
const RESAMPLE_FP_ONE: u64 = 1u64 << 32;
const MAX_ADAPTIVE_RATE_TRIM: f64 = 0.005;
const PREFERRED_OUTPUT_SAMPLE_RATE: cpal::SampleRate = cpal::SampleRate(48_000);
const ALSA_CAPTURE_POLL_TIMEOUT_MS: u32 = 10;
const ALSA_RECONNECT_DELAY: Duration = Duration::from_millis(50);
const ALSA_STALL_TIMEOUT: Duration = Duration::from_secs(2);
const ALSA_RECOVERY_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Default)]
pub struct PlaybackStatistics {
    pub queued_frames: AtomicU64,
    pub silence_frames: AtomicU64,
    pub drift_dropped_frames: AtomicU64,
}

pub struct AudioStreamHandle {
    pub statistics: Arc<PlaybackStatistics>,
    pub sample_rate: u32,
    pub channels: u16,
    alsa_capture_thread: Option<thread::JoinHandle<()>>,
    capture_failure_receiver: crossbeam_channel::Receiver<String>,
    stop_capture: Arc<AtomicBool>,
    stop_playback: Arc<AtomicBool>,
    volume_bits: Arc<AtomicU32>,
    _output_stream_guard: SharedPlaybackGuard,
    _output_stream_handle: rodio::OutputStreamHandle,
}

impl Drop for AudioStreamHandle {
    fn drop(&mut self) {
        self.stop_capture.store(true, Ordering::Relaxed);
        self.stop_playback.store(true, Ordering::Relaxed);
        if let Some(handle) = self.alsa_capture_thread.take() {
            reap_alsa_capture_thread(handle);
        }
    }
}

impl AudioStreamHandle {
    pub fn take_capture_failure(&self) -> Option<String> {
        self.capture_failure_receiver.try_recv().ok()
    }

    pub fn set_volume(&self, volume: f32) {
        let sanitized = if volume.is_finite() {
            volume.max(0.0)
        } else {
            1.0
        };
        self.volume_bits
            .store(sanitized.to_bits(), Ordering::Relaxed);
    }
}

fn reap_alsa_capture_thread(handle: thread::JoinHandle<()>) {
    if handle.is_finished() {
        if let Err(error) = handle.join() {
            tracing::warn!("ALSA capture thread join failed: {:?}", error);
        }
        return;
    }

    // ALSA and USB driver calls are outside Rust's control and can occasionally fail to return.
    // Never make the GUI or process shutdown wait on such a call.
    if let Err(error) = thread::Builder::new()
        .name("alsa-capture-reaper".to_string())
        .spawn(move || {
            if let Err(error) = handle.join() {
                tracing::warn!("ALSA capture thread join failed: {:?}", error);
            }
        })
    {
        tracing::warn!("Could not start ALSA capture reaper: {}", error);
    }
}

struct AudioCaptureProgress {
    last_sample_at: Instant,
    session_started_at: Instant,
}

struct AlsaCapture {
    thread: thread::JoinHandle<()>,
    failure_receiver: crossbeam_channel::Receiver<String>,
    consumer: Consumer<f32>,
    channels: u16,
    sample_rate: u32,
}

impl AudioCaptureProgress {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            last_sample_at: now,
            session_started_at: now,
        }
    }

    fn mark_session_started(&mut self) {
        self.session_started_at = Instant::now();
    }

    fn mark_samples(&mut self) {
        self.last_sample_at = Instant::now();
    }

    /// Returns `true` when the current capture session has gone `session_timeout` without
    /// receiving samples (measuring from the start of the session after a reopen so the first
    /// `EAGAIN` doesn't immediately abort) or when total stall time hits `total_timeout`.
    fn session_stalled(&self, session_timeout: Duration, total_timeout: Duration) -> bool {
        self.last_sample_at.max(self.session_started_at).elapsed() >= session_timeout
            || self.last_sample_at.elapsed() >= total_timeout
    }

    fn stalled_for(&self, timeout: Duration) -> bool {
        self.last_sample_at.elapsed() >= timeout
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcmFormat {
    pub sample_rate: u32,
    pub channels: u16,
}

impl PcmFormat {
    fn ms_to_frames(self, ms: u32) -> usize {
        ((self.sample_rate.max(1) as u64 * ms as u64) / 1000).max(1) as usize
    }

    #[cfg(any(feature = "ps5-remote-play", test))]
    fn optional_ms_to_frames(self, ms: u32) -> usize {
        if ms == 0 {
            0
        } else {
            self.ms_to_frames(ms)
        }
    }
}

/// First-order high-precision IIR high-pass filter (~5 Hz cutoff) removing steady DC bias from
/// capture hardware so silence never carries a non-zero offset that could click across transitions.
struct DcBlocker {
    pole: f64,
    prev_x: Vec<f64>,
    prev_y: Vec<f64>,
    initialized: bool,
}

impl DcBlocker {
    fn new(format: PcmFormat) -> Self {
        let ch = (format.channels as usize).max(1);
        let sr = format.sample_rate.max(1) as f64;
        let pole = (-2.0 * std::f64::consts::PI * DC_BLOCKER_CUTOFF_HZ / sr).exp();
        Self {
            pole,
            prev_x: vec![0.0; ch],
            prev_y: vec![0.0; ch],
            initialized: false,
        }
    }

    fn reset(&mut self) {
        self.prev_x.fill(0.0);
        self.prev_y.fill(0.0);
        self.initialized = false;
    }

    fn process_interleaved(&mut self, samples: &mut [f32]) {
        let channels = self.prev_x.len();
        let frames = samples.len() / channels;
        if frames == 0 {
            return;
        }

        let mut start_frame = 0;
        if !self.initialized {
            for ch in 0..channels {
                let s = samples[ch];
                self.prev_x[ch] = if s.is_finite() { s as f64 } else { 0.0 };
                self.prev_y[ch] = 0.0;
                samples[ch] = 0.0;
            }
            self.initialized = true;
            start_frame = 1;
        }

        let pole = self.pole;
        for frame in start_frame..frames {
            let base = frame * channels;
            for ch in 0..channels {
                let raw = samples[base + ch];
                let x = if raw.is_finite() { raw as f64 } else { 0.0 };
                let y = x - self.prev_x[ch] + pole * self.prev_y[ch];
                self.prev_x[ch] = x;
                self.prev_y[ch] = y;
                samples[base + ch] = y as f32;
            }
        }
    }
}

pub(crate) struct LiveSourceControls {
    pub statistics: Arc<PlaybackStatistics>,
    pub audio_latency_ms: Arc<AtomicU64>,
    pub capture_delay_ms: Arc<AtomicU64>,
    pub stop_playback: Arc<AtomicBool>,
    pub volume_bits: Arc<AtomicU32>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct LiveSourceConfig {
    pub format: PcmFormat,
    pub buffer_size: u32,
}

#[cfg(any(feature = "ps5-remote-play", test))]
pub(crate) struct NetworkStreamTuning {
    pub format: PcmFormat,
    pub target_ms: u32,
    pub adaptive_step_ms: u32,
    pub max_adaptive_bonus_ms: u32,
    pub min_max_drift_ms: u32,
    pub live_target_ms: Option<Arc<AtomicU32>>,
    pub effective_target_ms: Option<Arc<AtomicU32>>,
}

struct NetworkTargetState {
    base_target_ms: u32,
    adaptive_target_step_frames: usize,
    adaptive_target_bonus_frames: usize,
    max_adaptive_bonus_frames: usize,
    live_target_ms: Option<Arc<AtomicU32>>,
    effective_target_ms: Option<Arc<AtomicU32>>,
}

struct LiveSourceThresholds {
    prebuffer_frames: usize,
    rebuffer_frames: usize,
    target_frames: usize,
    network: NetworkTargetState,
    max_drift_frames: usize,
}

struct RefillPlan {
    step_fp: u64,
    prime_frames: usize,
    out_frames: usize,
    total_read_frames: usize,
}

struct VolumeSmoother {
    current_volume: f32,
    slew_alpha: f32,
}

impl VolumeSmoother {
    fn new(volume_bits: &AtomicU32, sample_rate: u32) -> Self {
        Self {
            current_volume: f32::from_bits(volume_bits.load(Ordering::Relaxed)),
            // ~4 ms exponential smoothing time constant for zipper-free volume changes
            slew_alpha: (1.0 / (0.004 * sample_rate.max(1) as f32)).clamp(0.0005, 1.0),
        }
    }

    fn step(&mut self, volume_bits: &AtomicU32) {
        let target_vol = f32::from_bits(volume_bits.load(Ordering::Relaxed));
        let diff = target_vol - self.current_volume;
        if diff.abs() <= 1e-6 {
            self.current_volume = target_vol;
        } else {
            self.current_volume += diff * self.slew_alpha;
        }
    }
}

struct ResamplerScratchSpec {
    out_chunk_frames: usize,
    channels: usize,
    target_frames: usize,
}

struct ResamplerScratch {
    staging_buf: Vec<f32>,
    resample_hist: Vec<f32>,
    ema_queued_frames: f64,
    integral_trim: f64,
    resample_pos_fp: u64,
    resample_primed: bool,
}

impl ResamplerScratch {
    fn new(spec: ResamplerScratchSpec) -> Self {
        Self {
            staging_buf: vec![0.0; (spec.out_chunk_frames + 16) * spec.channels],
            resample_hist: vec![0.0; 4 * spec.channels],
            ema_queued_frames: spec.target_frames as f64,
            integral_trim: 0.0,
            resample_pos_fp: 0,
            resample_primed: false,
        }
    }
}

struct LatencyMetrics {
    audio_latency_ms: Arc<AtomicU64>,
    capture_delay_ms: Arc<AtomicU64>,
}

pub(crate) struct LiveSource {
    statistics: Arc<PlaybackStatistics>,
    consumer: Consumer<f32>,
    channels: u16,
    sample_rate: u32,
    latency: LatencyMetrics,
    stop_playback: Arc<AtomicBool>,
    volume_bits: Arc<AtomicU32>,
    volume: VolumeSmoother,
    local_buf: Vec<f32>,
    local_idx: usize,
    valid_len: usize,
    buffering: bool,
    has_started_playback: bool,
    prebuffer_frames: usize,
    rebuffer_frames: usize,
    target_frames: usize,
    network: NetworkTargetState,
    max_drift_frames: usize,
    adaptive_resampling: bool,
    resample_step: f64,
    scratch: ResamplerScratch,
    last_output_frame: Vec<f32>,
    declick_next_audio: bool,
}

impl Iterator for LiveSource {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        let channels = self.channels as usize;
        let channel = self.local_idx % channels;

        if channel == 0 && self.stop_playback.load(Ordering::Relaxed) {
            return None;
        }

        if self.local_idx >= self.valid_len {
            self.refill_local_buf();
        }

        if channel == 0 {
            self.volume.step(&self.volume_bits);
        }

        let raw_sample = self.local_buf[self.local_idx];
        self.last_output_frame[channel] = raw_sample;
        self.local_idx += 1;
        Some(raw_sample * self.volume.current_volume)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        if self.stop_playback.load(Ordering::Relaxed) {
            (0, Some(0))
        } else {
            (usize::MAX, None)
        }
    }
}

fn compute_capture_thresholds(
    config: LiveSourceConfig,
    ring_capacity_frames: usize,
) -> LiveSourceThresholds {
    let sr = config.format.sample_rate.max(1) as usize;
    let capture_period_frames = (config.buffer_size as usize).max(1);
    // CPAL's Linux ALSA backend uses a 25 ms output period by default (`sr / 40`), pulling an
    // entire 25 ms burst synchronously in one callback. Prebuffering `P + C + margin` ensures
    // the trough at the end of any output callback stays strictly positive across all beat
    // phases between capture periods and playback callbacks.
    let output_burst_frames = (sr / 40).max(1);
    let jitter_margin_frames = (sr * 15 / 1000).max(1);
    let max_safe_prebuffer = (ring_capacity_frames / 2).max(1);
    let prebuffer_frames = (capture_period_frames + output_burst_frames + jitter_margin_frames)
        .min(max_safe_prebuffer);
    let target_frames = (jitter_margin_frames + (capture_period_frames + output_burst_frames) / 2)
        .min(prebuffer_frames)
        .max(1);
    let desired_max_drift =
        (sr * 150 / 1000).max(prebuffer_frames + capture_period_frames * 2 + output_burst_frames);
    let max_drift_frames = desired_max_drift
        .min(ring_capacity_frames.saturating_sub(capture_period_frames))
        .max(prebuffer_frames + 1);

    LiveSourceThresholds {
        prebuffer_frames,
        rebuffer_frames: prebuffer_frames,
        target_frames,
        network: NetworkTargetState {
            base_target_ms: 0,
            adaptive_target_step_frames: 0,
            adaptive_target_bonus_frames: 0,
            max_adaptive_bonus_frames: 0,
            live_target_ms: None,
            effective_target_ms: None,
        },
        max_drift_frames,
    }
}

#[cfg(any(feature = "ps5-remote-play", test))]
fn compute_network_thresholds(
    tuning: NetworkStreamTuning,
    ring_capacity_frames: usize,
) -> LiveSourceThresholds {
    let fmt = tuning.format;
    let base_target_ms = tuning.target_ms.clamp(40, 250);
    let max_safe_prebuffer = (ring_capacity_frames / 2).max(1);
    let prebuffer_frames = fmt.ms_to_frames(base_target_ms).min(max_safe_prebuffer);
    let rebuffer_ms = (base_target_ms / 2).clamp(40, 65).min(base_target_ms);
    let rebuffer_frames = fmt.ms_to_frames(rebuffer_ms).min(prebuffer_frames).max(1);
    let adaptive_target_step_frames = fmt.optional_ms_to_frames(tuning.adaptive_step_ms);
    let max_adaptive_bonus_frames = fmt.optional_ms_to_frames(tuning.max_adaptive_bonus_ms);
    let desired_drift_ms = tuning
        .min_max_drift_ms
        .max(base_target_ms + tuning.max_adaptive_bonus_ms + 140);
    let max_drift_frames = fmt
        .ms_to_frames(desired_drift_ms)
        .min(ring_capacity_frames.saturating_sub(fmt.ms_to_frames(20)))
        .max(prebuffer_frames + max_adaptive_bonus_frames + 1);

    if let Some(ref eff) = tuning.effective_target_ms {
        eff.store(base_target_ms, Ordering::Relaxed);
    }
    LiveSourceThresholds {
        prebuffer_frames,
        rebuffer_frames,
        target_frames: prebuffer_frames,
        network: NetworkTargetState {
            base_target_ms,
            adaptive_target_step_frames,
            adaptive_target_bonus_frames: 0,
            max_adaptive_bonus_frames,
            live_target_ms: tuning.live_target_ms,
            effective_target_ms: tuning.effective_target_ms,
        },
        max_drift_frames,
    }
}

fn compute_out_chunk_frames(sample_rate: u32) -> usize {
    let sr = sample_rate.max(1) as usize;
    let declick_frames =
        ((sr as f64 * AUDIO_DECLICK_DURATION.as_secs_f64()).round() as usize).max(1);
    (sr / 200).max(declick_frames).max(256)
}

struct LiveSourceInitParts {
    channels: u16,
    sample_rate: u32,
    volume: VolumeSmoother,
    local_buf: Vec<f32>,
    adaptive_resampling: bool,
    scratch: ResamplerScratch,
    last_output_frame: Vec<f32>,
}

impl LiveSourceInitParts {
    fn new(
        consumer: &Consumer<f32>,
        format: PcmFormat,
        thresholds: &LiveSourceThresholds,
        volume_bits: &AtomicU32,
    ) -> Self {
        let channels = format.channels.max(1);
        let ch = channels as usize;
        let sample_rate = format.sample_rate.max(1);
        let ring_capacity_frames = (consumer.buffer().capacity() / ch).max(1);
        let out_chunk_frames = compute_out_chunk_frames(sample_rate);
        let adaptive_resampling = thresholds.prebuffer_frames >= 8 && ring_capacity_frames >= 16;
        let scratch = ResamplerScratch::new(ResamplerScratchSpec {
            out_chunk_frames,
            channels: ch,
            target_frames: thresholds.target_frames,
        });
        Self {
            channels,
            sample_rate,
            volume: VolumeSmoother::new(volume_bits, sample_rate),
            local_buf: vec![0.0; out_chunk_frames * ch],
            adaptive_resampling,
            scratch,
            last_output_frame: vec![0.0; ch],
        }
    }
}

impl LiveSource {
    fn from_parts(
        consumer: Consumer<f32>,
        format: PcmFormat,
        thresholds: LiveSourceThresholds,
        controls: LiveSourceControls,
    ) -> Self {
        let init = LiveSourceInitParts::new(&consumer, format, &thresholds, &controls.volume_bits);
        Self {
            statistics: controls.statistics,
            consumer,
            channels: init.channels,
            sample_rate: init.sample_rate,
            latency: LatencyMetrics {
                audio_latency_ms: controls.audio_latency_ms,
                capture_delay_ms: controls.capture_delay_ms,
            },
            stop_playback: controls.stop_playback,
            volume_bits: controls.volume_bits,
            volume: init.volume,
            local_buf: init.local_buf,
            local_idx: 0,
            valid_len: 0,
            buffering: true,
            has_started_playback: false,
            prebuffer_frames: thresholds.prebuffer_frames,
            rebuffer_frames: thresholds.rebuffer_frames,
            target_frames: thresholds.target_frames,
            network: thresholds.network,
            max_drift_frames: thresholds.max_drift_frames,
            adaptive_resampling: init.adaptive_resampling,
            resample_step: 1.0,
            scratch: init.scratch,
            last_output_frame: init.last_output_frame,
            declick_next_audio: true,
        }
    }

    pub(crate) fn new(
        consumer: Consumer<f32>,
        config: LiveSourceConfig,
        controls: LiveSourceControls,
    ) -> Self {
        let ch = config.format.channels.max(1) as usize;
        let ring_capacity_frames = (consumer.buffer().capacity() / ch).max(1);
        let thresholds = compute_capture_thresholds(config, ring_capacity_frames);
        Self::from_parts(consumer, config.format, thresholds, controls)
    }

    /// Creates a `LiveSource` tuned for jittery UDP network streams (such as PS5 Remote Play):
    /// - Steady-state cushion (`target_ms`, optionally live-updatable via `live_target_ms`) to
    ///   absorb PipeWire/CPAL bursts plus Wi-Fi/mesh jitter without starving.
    /// - Auto-adaptive jitter expansion: each mid-stream underrun expands `target_frames` by
    ///   `adaptive_step_ms` (up to `+max_adaptive_bonus_ms`) so repeated mesh/Wi-Fi spikes are
    ///   absorbed silently after the first hit.
    /// - Shorter mid-stream underrun recovery (`rebuffer_frames`) that resumes smoothly and lets
    ///   the PI resampler rebuild the full cushion inaudibly instead of holding long silence.
    /// - Wide drift ceiling (`max_drift_ms`) so temporary catch-up bursts drain via adaptive
    ///   resampling instead of hard-dropping audio frames.
    #[cfg(any(feature = "ps5-remote-play", test))]
    pub(crate) fn new_network_stream(
        consumer: Consumer<f32>,
        tuning: NetworkStreamTuning,
        controls: LiveSourceControls,
    ) -> Self {
        let format = tuning.format;
        let ch = format.channels.max(1) as usize;
        let ring_capacity_frames = (consumer.buffer().capacity() / ch).max(1);
        let thresholds = compute_network_thresholds(tuning, ring_capacity_frames);
        Self::from_parts(consumer, format, thresholds, controls)
    }

    fn sync_network_target_from_atomic(&mut self) {
        let Some(ref live) = self.network.live_target_ms else {
            return;
        };
        let requested = live.load(Ordering::Relaxed);
        if requested == 0 {
            return;
        }
        let clamped_ms = requested.clamp(40, 250);
        if clamped_ms == self.network.base_target_ms {
            return;
        }
        self.network.base_target_ms = clamped_ms;
        self.network.adaptive_target_bonus_frames = 0;
        self.recompute_network_thresholds();
    }

    fn recompute_network_thresholds(&mut self) {
        let ch = self.channels as usize;
        let fmt = PcmFormat {
            sample_rate: self.sample_rate.max(1),
            channels: self.channels,
        };
        let ring_capacity_frames = (self.consumer.buffer().capacity() / ch).max(1);

        let max_safe_target = ring_capacity_frames.saturating_mul(2) / 5;
        let base_frames = fmt
            .ms_to_frames(self.network.base_target_ms)
            .min(max_safe_target.max(1));
        let effective_frames = (base_frames + self.network.adaptive_target_bonus_frames)
            .min(max_safe_target.max(base_frames));
        self.prebuffer_frames = effective_frames;
        self.target_frames = effective_frames;
        let effective_ms =
            ((effective_frames as u64 * 1000) / fmt.sample_rate as u64).max(1) as u32;
        let rebuffer_ms = (effective_ms / 2).clamp(40, 65).min(effective_ms);
        self.rebuffer_frames = fmt.ms_to_frames(rebuffer_ms).min(effective_frames).max(1);
        let desired_drift_frames = effective_frames
            + fmt
                .ms_to_frames(160)
                .max(self.network.max_adaptive_bonus_frames);
        self.max_drift_frames = desired_drift_frames
            .max(fmt.ms_to_frames(300))
            .min(ring_capacity_frames.saturating_sub(fmt.ms_to_frames(20)))
            .max(effective_frames + 1);
        if let Some(ref eff) = self.network.effective_target_ms {
            eff.store(effective_ms, Ordering::Relaxed);
        }
    }

    fn current_step_fp(&self) -> u64 {
        if !self.adaptive_resampling {
            return RESAMPLE_FP_ONE;
        }
        ((self.resample_step * (RESAMPLE_FP_ONE as f64)).round() as u64).max(1)
    }

    fn update_adaptive_rate(&mut self, mid_queued_frames: f64, out_frames: usize) {
        let sr = self.sample_rate as f64;
        let dt = out_frames as f64 / sr;
        let alpha = dt / (0.5 + dt);
        self.scratch.ema_queued_frames +=
            alpha * (mid_queued_frames - self.scratch.ema_queued_frames);

        let err_sec = (self.scratch.ema_queued_frames - self.target_frames as f64) / sr;
        // Overdamped PI loop (`zeta > 1.2`) tracking hardware crystal skew with zero overshoot
        // or audible pitch modulation.
        const KP: f64 = 0.12;
        const KI: f64 = 0.0025;

        self.scratch.integral_trim = (self.scratch.integral_trim + KI * err_sec * dt)
            .clamp(-MAX_ADAPTIVE_RATE_TRIM, MAX_ADAPTIVE_RATE_TRIM);
        let trim = (KP * err_sec + self.scratch.integral_trim)
            .clamp(-MAX_ADAPTIVE_RATE_TRIM, MAX_ADAPTIVE_RATE_TRIM);
        self.resample_step = 1.0 + trim;
    }

    fn publish_refill_telemetry(&self, queued_frames: usize) {
        // Publish once per refill, never per sample; no locks or allocations.
        self.statistics
            .queued_frames
            .store(queued_frames as u64, Ordering::Relaxed);
        let ring_buffer_ms = (queued_frames as f64 / self.sample_rate as f64 * 1000.0) as u64;
        let capture_ms = self.latency.capture_delay_ms.load(Ordering::Relaxed);
        // Heuristic for playback latency: Rodio/CPAL usually buffers 2-3 periods (~20ms baseline).
        let playback_ms = 20;
        self.latency
            .audio_latency_ms
            .store(capture_ms + ring_buffer_ms + playback_ms, Ordering::Relaxed);
    }

    fn drop_excess_drift_frames(&mut self, queued_frames: &mut usize) -> bool {
        if *queued_frames <= self.max_drift_frames {
            return false;
        }
        let channels = self.channels as usize;
        let keep_frames = self.prebuffer_frames.min(*queued_frames);
        let drop_frames = queued_frames.saturating_sub(keep_frames);
        if drop_frames == 0 {
            return false;
        }
        let Ok(chunk) = self.consumer.read_chunk(drop_frames * channels) else {
            return false;
        };
        chunk.commit_all();
        self.statistics
            .drift_dropped_frames
            .fetch_add(drop_frames as u64, Ordering::Relaxed);
        *queued_frames -= drop_frames;
        self.scratch.resample_primed = false;
        self.scratch.resample_pos_fp = 0;
        self.scratch.ema_queued_frames = self.target_frames as f64;
        true
    }

    fn ensure_buffering_ready(&mut self, queued_frames: usize) -> bool {
        if !self.buffering {
            return true;
        }
        let required_frames = if self.has_started_playback {
            self.rebuffer_frames
        } else {
            self.prebuffer_frames
        };
        if queued_frames < required_frames {
            self.emit_silence_or_fade_out(self.has_started_playback);
            return false;
        }
        self.buffering = false;
        self.scratch.ema_queued_frames = if self.rebuffer_frames < self.target_frames {
            queued_frames as f64
        } else {
            self.target_frames as f64
        };
        true
    }

    fn compute_refill_plan(&self, queued_frames: usize) -> Option<RefillPlan> {
        let channels = self.channels as usize;
        let out_chunk_frames = (self.local_buf.len() / channels).max(1);
        let step_fp = self.current_step_fp();
        let prime_frames = if self.adaptive_resampling && !self.scratch.resample_primed {
            3
        } else {
            0
        };
        if queued_frames < prime_frames {
            return None;
        }
        let max_staging_frames = self.scratch.staging_buf.len() / channels;
        let avail_after_prime =
            (queued_frames - prime_frames).min(max_staging_frames.saturating_sub(prime_frames));
        let out_frames = if self.adaptive_resampling {
            let numer = ((avail_after_prime as u64 + 1) << 32)
                .saturating_sub(1)
                .saturating_sub(self.scratch.resample_pos_fp);
            ((numer / step_fp) as usize).min(out_chunk_frames)
        } else {
            avail_after_prime.min(out_chunk_frames)
        };
        if out_frames == 0 {
            return None;
        }
        let shift_frames = if self.adaptive_resampling {
            ((self.scratch.resample_pos_fp + out_frames as u64 * step_fp) >> 32) as usize
        } else {
            out_frames
        };
        Some(RefillPlan {
            step_fp,
            prime_frames,
            out_frames,
            total_read_frames: prime_frames + shift_frames,
        })
    }

    fn read_ring_into_target_buf(&mut self, total_read_samples: usize) -> bool {
        if total_read_samples == 0 {
            return true;
        }
        let Ok(chunk) = self.consumer.read_chunk(total_read_samples) else {
            return false;
        };
        let (s1, s2) = chunk.as_slices();
        let l1 = s1.len();
        let dst = if self.adaptive_resampling {
            &mut self.scratch.staging_buf
        } else {
            &mut self.local_buf
        };
        dst[..l1].copy_from_slice(s1);
        if !s2.is_empty() {
            dst[l1..total_read_samples].copy_from_slice(s2);
        }
        chunk.commit_all();
        true
    }

    fn prime_resample_history(&mut self) {
        let channels = self.channels as usize;
        let (f0, rest) = self.scratch.staging_buf.split_at(channels);
        let (f1, rest2) = rest.split_at(channels);
        let f2 = &rest2[..channels];
        self.scratch.resample_hist[0..channels].copy_from_slice(f0);
        self.scratch.resample_hist[channels..2 * channels].copy_from_slice(f0);
        self.scratch.resample_hist[2 * channels..3 * channels].copy_from_slice(f1);
        self.scratch.resample_hist[3 * channels..4 * channels].copy_from_slice(f2);
        self.scratch.resample_pos_fp = 0;
        self.scratch.resample_primed = true;
    }

    fn write_interpolated_frame(&mut self, out_frame: usize, frac: f32) {
        let channels = self.channels as usize;
        let out_base = out_frame * channels;
        if frac == 0.0 {
            self.local_buf[out_base..out_base + channels]
                .copy_from_slice(&self.scratch.resample_hist[channels..2 * channels]);
            return;
        }
        for ch in 0..channels {
            let ym1 = self.scratch.resample_hist[ch];
            let y0 = self.scratch.resample_hist[channels + ch];
            let y1 = self.scratch.resample_hist[2 * channels + ch];
            let y2 = self.scratch.resample_hist[3 * channels + ch];
            let a0 = -0.5 * ym1 + 1.5 * y0 - 1.5 * y1 + 0.5 * y2;
            let a1 = ym1 - 2.5 * y0 + 2.0 * y1 - 0.5 * y2;
            let a2 = -0.5 * ym1 + 0.5 * y1;
            self.local_buf[out_base + ch] = ((a0 * frac + a1) * frac + a2) * frac + y0;
        }
    }

    fn resample_staging_to_local(&mut self, plan: &RefillPlan, queued_frames: usize) {
        let channels = self.channels as usize;
        let mut staging_frame_idx = 0;
        if plan.prime_frames > 0 {
            self.prime_resample_history();
            staging_frame_idx = 3;
        }
        for out_f in 0..plan.out_frames {
            let frac = (self.scratch.resample_pos_fp as u32) as f32 * (1.0 / 4_294_967_296.0);
            self.write_interpolated_frame(out_f, frac);

            self.scratch.resample_pos_fp += plan.step_fp;
            let shifts = (self.scratch.resample_pos_fp >> 32) as usize;
            self.scratch.resample_pos_fp &= 0xFFFF_FFFF;
            for _ in 0..shifts {
                self.scratch
                    .resample_hist
                    .copy_within(channels..4 * channels, 0);
                let src_base = staging_frame_idx * channels;
                self.scratch.resample_hist[3 * channels..4 * channels]
                    .copy_from_slice(&self.scratch.staging_buf[src_base..src_base + channels]);
                staging_frame_idx += 1;
            }
        }
        debug_assert_eq!(staging_frame_idx, plan.total_read_frames);

        let mid_queued = queued_frames as f64 - 0.5 * plan.total_read_frames as f64;
        self.update_adaptive_rate(mid_queued, plan.out_frames);
    }

    fn refill_local_buf(&mut self) {
        // This runs directly in CPAL's real-time output callback. It must never block or allocate.
        self.sync_network_target_from_atomic();
        let channels = self.channels as usize;
        let mut queued_frames = self.consumer.slots() / channels;
        self.publish_refill_telemetry(queued_frames);

        let skipped_audio = self.drop_excess_drift_frames(&mut queued_frames);
        if !self.ensure_buffering_ready(queued_frames) {
            return;
        }
        let Some(plan) = self.compute_refill_plan(queued_frames) else {
            self.enter_underrun();
            return;
        };
        if !self.read_ring_into_target_buf(plan.total_read_frames * channels) {
            self.enter_underrun();
            return;
        }
        if self.adaptive_resampling {
            self.resample_staging_to_local(&plan, queued_frames);
        }

        self.has_started_playback = true;
        self.valid_len = plan.out_frames * channels;
        self.local_idx = 0;
        if self.declick_next_audio || skipped_audio {
            self.declick_audio_start();
            self.declick_next_audio = false;
        }
    }

    fn enter_underrun(&mut self) {
        self.buffering = true;
        self.scratch.resample_primed = false;
        self.scratch.resample_pos_fp = 0;
        self.declick_next_audio = true;
        if self.has_started_playback
            && self.network.adaptive_target_step_frames > 0
            && self.network.adaptive_target_bonus_frames < self.network.max_adaptive_bonus_frames
        {
            self.network.adaptive_target_bonus_frames = (self.network.adaptive_target_bonus_frames
                + self.network.adaptive_target_step_frames)
                .min(self.network.max_adaptive_bonus_frames);
            self.recompute_network_thresholds();
        }
        self.emit_silence_or_fade_out(true);
    }

    fn emit_silence_or_fade_out(&mut self, count_as_underrun: bool) {
        let channels = self.channels as usize;
        let max_frames = (self.local_buf.len() / channels).max(1);
        let needs_fade = self.last_output_frame.iter().any(|&s| s.abs() > 1e-6);

        let frames = if needs_fade {
            self.declick_frame_count().min(max_frames)
        } else {
            let poll_frames =
                (self.sample_rate as f64 * AUDIO_UNDERRUN_SILENCE.as_secs_f64()).round() as usize;
            poll_frames.max(1).min(max_frames)
        };

        if count_as_underrun {
            self.statistics
                .silence_frames
                .fetch_add(frames as u64, Ordering::Relaxed);
        }

        self.valid_len = frames * channels;
        self.local_idx = 0;
        if needs_fade {
            self.fade_to_silence();
        } else {
            self.local_buf[..self.valid_len].fill(0.0);
        }
        self.declick_next_audio = true;
    }

    fn declick_frame_count(&self) -> usize {
        ((self.sample_rate as f64 * AUDIO_DECLICK_DURATION.as_secs_f64()).round() as usize).max(1)
    }

    /// Smooth a discontinuity with a C1 raised-cosine (half-Hann) crossfade operating purely in
    /// the preallocated local buffer.
    fn declick_audio_start(&mut self) {
        let channels = self.channels as usize;
        let available_frames = self.valid_len / channels;
        let fade_frames = self.declick_frame_count().min(available_frames);

        for frame in 0..fade_frames {
            let u = (frame + 1) as f32 / fade_frames as f32;
            let new_audio_weight = 0.5 * (1.0 - (std::f32::consts::PI * u).cos());
            let previous_audio_weight = 1.0 - new_audio_weight;
            for channel in 0..channels {
                let index = frame * channels + channel;
                self.local_buf[index] = self.last_output_frame[channel] * previous_audio_weight
                    + self.local_buf[index] * new_audio_weight;
            }
        }
    }

    fn fade_to_silence(&mut self) {
        let channels = self.channels as usize;
        let available_frames = self.valid_len / channels;
        let fade_frames = self.declick_frame_count().min(available_frames);

        for frame in 0..fade_frames {
            let u = (frame + 1) as f32 / fade_frames as f32;
            let weight = 0.5 * (1.0 + (std::f32::consts::PI * u).cos());
            for channel in 0..channels {
                self.local_buf[frame * channels + channel] =
                    self.last_output_frame[channel] * weight;
            }
        }

        self.local_buf[fade_frames * channels..self.valid_len].fill(0.0);
    }
}

impl Source for LiveSource {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

#[inline(always)]
fn i16_to_f32(s: i16) -> f32 {
    s as f32 / 32768.0
}

/// Converts a linear peak amplitude (`>= 0.0`) to dBFS, flooring silence at `-100.0`.
#[inline]
pub fn linear_peak_to_dbfs(peak: f32) -> f32 {
    if peak.is_finite() && peak > 1e-5 {
        20.0 * peak.log10()
    } else {
        -100.0
    }
}

/// Normalizes a dBFS reading onto `[0.0, 1.0]` over the `-60..0 dBFS` VU meter span.
#[inline]
pub fn dbfs_to_vu_level(db: f32) -> f32 {
    if db.is_finite() && db > -80.0 {
        ((db + 60.0) / 60.0).clamp(0.0, 1.0)
    } else {
        0.0
    }
}

const SKIPPED_ALSA_EXACT_NAMES: &[&str] = &[
    "null",
    "jack",
    "oss",
    "samplerate",
    "speexrate",
    "lavrate",
    "speex",
    "upmix",
    "vdownmix",
    "dmix",
    "dsnoop",
];

const SKIPPED_ALSA_PREFIXES: &[&str] = &[
    "jack:",
    "surround",
    "iec958",
    "spdif",
    "hdmi",
    "usbstream",
    "sysdefault",
];

#[derive(Clone, Debug)]
pub struct AudioDeviceHint {
    pub name: String,
    pub desc: String,
    pub direction: Option<alsa::Direction>,
}

pub fn is_usable_input_device(hint: &AudioDeviceHint) -> bool {
    // If ALSA explicitly flagged it as Playback (output), skip it
    if hint.direction == Some(alsa::Direction::Playback) {
        return false;
    }
    let name_lower = hint.name.to_lowercase();
    let desc_lower = hint.desc.to_lowercase();

    if SKIPPED_ALSA_EXACT_NAMES.contains(&name_lower.as_str())
        || name_lower.contains("oss")
        || SKIPPED_ALSA_PREFIXES
            .iter()
            .any(|prefix| name_lower.starts_with(prefix))
    {
        return false;
    }
    // If description explicitly indicates an output-only profile and not input, skip
    !(desc_lower.contains("output") && !desc_lower.contains("input"))
}

fn extract_alsa_card_key(name: &str) -> Option<String> {
    let card_part = name.split(':').nth(1)?;
    let mut parts = card_part.split(',');
    let card = parts.next().unwrap_or("");
    if !card.starts_with("CARD=") {
        return None;
    }
    let dev = parts.find(|p| p.starts_with("DEV=")).unwrap_or("DEV=0");
    Some(format!("{card}:{dev}"))
}

fn format_audio_display_name(desc: &str) -> String {
    let Some((first, second)) = desc.split_once('\n') else {
        return desc.replace('\n', " - ");
    };
    if second.trim() == "Default Audio Device" {
        first.trim().to_string()
    } else {
        format!("{} - {}", first.trim(), second.trim())
    }
}

pub fn filter_usable_audio_hints<I, F>(hints: I, mut can_open_capture: F) -> Vec<(String, String)>
where
    I: IntoIterator<Item = AudioDeviceHint>,
    F: FnMut(&str) -> bool,
{
    let mut sources = Vec::new();
    let mut seen_card_keys = std::collections::HashSet::new();
    let mut seen_names = std::collections::HashSet::new();

    for hint in hints {
        if !is_usable_input_device(&hint)
            || seen_names.contains(&hint.name)
            || !can_open_capture(&hint.name)
        {
            continue;
        }
        // Deduplicate multiple PCM interfaces for the same physical card/device (preferring default:CARD=...)
        if let Some(card_key) = extract_alsa_card_key(&hint.name) {
            if !seen_card_keys.insert(card_key) {
                continue;
            }
        }
        seen_names.insert(hint.name.clone());
        sources.push((format_audio_display_name(&hint.desc), hint.name));
    }

    sources.sort_by(|(a, _), (b, _)| a.cmp(b));
    sources
}

fn install_silent_alsa_error_handler() {
    static INIT_ALSA_ERROR_HANDLER: std::sync::Once = std::sync::Once::new();
    INIT_ALSA_ERROR_HANDLER.call_once(|| unsafe {
        use libc::{c_char, c_int};
        type SndLibErrorHandler =
            unsafe extern "C" fn(*const c_char, c_int, *const c_char, c_int, *const c_char, ...);
        extern "C" {
            fn michadame_alsa_silent_error_handler(
                file: *const c_char,
                line: c_int,
                function: *const c_char,
                err: c_int,
                fmt: *const c_char,
                ...
            );
            fn snd_lib_error_set_handler(handler: SndLibErrorHandler) -> c_int;
        }
        snd_lib_error_set_handler(michadame_alsa_silent_error_handler);
    });
}

fn can_open_alsa_capture(name: &str) -> bool {
    match alsa::pcm::PCM::new(name, alsa::Direction::Capture, true) {
        Ok(_) => true,
        Err(e) if e.to_string().contains("busy") => true,
        _ => false,
    }
}

pub fn find_audio_devices() -> Result<Vec<(String, String)>> {
    install_silent_alsa_error_handler();

    let raw_hints: Vec<AudioDeviceHint> = HintIter::new_str(None, "pcm")
        .into_iter()
        .flatten()
        .filter_map(|hint| {
            Some(AudioDeviceHint {
                name: hint.name?,
                desc: hint.desc?,
                direction: hint.direction,
            })
        })
        .collect();

    Ok(filter_usable_audio_hints(raw_hints, can_open_alsa_capture))
}

#[derive(Clone, Debug)]
pub struct AudioCaptureFormat {
    pub buffer_size: u32,
    pub sample_rate: u32,
    pub sample_format: String,
}

pub struct AudioStreamParams {
    pub source_name: String,
    pub format: AudioCaptureFormat,
    pub peak_amplitude_shared: Arc<AtomicU64>,
    pub audio_latency_ms: Arc<AtomicU64>,
    pub request_repaint: Arc<dyn Fn() + Send + Sync>,
    pub replay: Arc<crate::replay::AudioTap>,
}

struct StreamStopFlags {
    capture: Arc<AtomicBool>,
    playback: Arc<AtomicBool>,
}

impl StreamStopFlags {
    fn new() -> Self {
        Self {
            capture: Arc::new(AtomicBool::new(false)),
            playback: Arc::new(AtomicBool::new(false)),
        }
    }

    fn abort(&self, alsa_thread: &mut Option<thread::JoinHandle<()>>) {
        self.capture.store(true, Ordering::Relaxed);
        self.playback.store(true, Ordering::Relaxed);
        if let Some(handle) = alsa_thread.take() {
            reap_alsa_capture_thread(handle);
        }
    }
}

struct PlaybackLaunchConfig {
    buffer_size: u32,
    audio_latency_ms: Arc<AtomicU64>,
    capture_delay_ms: Arc<AtomicU64>,
    stop_flags: StreamStopFlags,
}

fn open_rodio_or_abort(
    stop_flags: &StreamStopFlags,
    alsa_thread: &mut Option<thread::JoinHandle<()>>,
) -> Result<(SharedPlaybackGuard, rodio::OutputStreamHandle)> {
    // Playback via Rodio's lock-free DynamicMixer (`play_raw`) rather than `Sink` so `LiveSource`
    // avoids `SourcesQueueOutput`'s 512-sample artificial frame truncation and 5ms mutex polling.
    initialize_rodio_playback().inspect_err(|_| stop_flags.abort(alsa_thread))
}

fn build_capture_live_source(
    consumer: Consumer<f32>,
    format: PcmFormat,
    launch: &PlaybackLaunchConfig,
    controls: LiveSourceControls,
) -> LiveSource {
    LiveSource::new(
        consumer,
        LiveSourceConfig {
            format,
            buffer_size: launch.buffer_size,
        },
        controls,
    )
}

fn build_playback_controls(
    statistics: &Arc<PlaybackStatistics>,
    volume_bits: &Arc<AtomicU32>,
    launch: &PlaybackLaunchConfig,
) -> LiveSourceControls {
    LiveSourceControls {
        statistics: Arc::clone(statistics),
        audio_latency_ms: Arc::clone(&launch.audio_latency_ms),
        capture_delay_ms: Arc::clone(&launch.capture_delay_ms),
        stop_playback: Arc::clone(&launch.stop_flags.playback),
        volume_bits: Arc::clone(volume_bits),
    }
}

fn play_source_or_abort(
    stream_handle: &rodio::OutputStreamHandle,
    live_source: LiveSource,
    stop_flags: &StreamStopFlags,
    alsa_thread: &mut Option<thread::JoinHandle<()>>,
) -> Result<()> {
    stream_handle
        .play_raw(live_source)
        .context("Failed to start live audio playback")
        .inspect_err(|_| stop_flags.abort(alsa_thread))
}

fn attach_playback_to_capture(
    capture: AlsaCapture,
    launch: PlaybackLaunchConfig,
) -> Result<AudioStreamHandle> {
    let mut alsa_thread = Some(capture.thread);
    let (output_stream_guard, stream_handle) =
        open_rodio_or_abort(&launch.stop_flags, &mut alsa_thread)?;

    let statistics = Arc::new(PlaybackStatistics::default());
    let volume_bits = Arc::new(AtomicU32::new(1.0f32.to_bits()));
    let format = PcmFormat {
        sample_rate: capture.sample_rate,
        channels: capture.channels,
    };
    let controls = build_playback_controls(&statistics, &volume_bits, &launch);
    let live_source = build_capture_live_source(capture.consumer, format, &launch, controls);
    play_source_or_abort(
        &stream_handle,
        live_source,
        &launch.stop_flags,
        &mut alsa_thread,
    )?;

    Ok(AudioStreamHandle {
        statistics,
        sample_rate: capture.sample_rate,
        channels: capture.channels,
        alsa_capture_thread: alsa_thread,
        capture_failure_receiver: capture.failure_receiver,
        stop_capture: launch.stop_flags.capture,
        stop_playback: launch.stop_flags.playback,
        volume_bits,
        _output_stream_guard: output_stream_guard,
        _output_stream_handle: stream_handle,
    })
}

pub fn start_audio_stream(params: AudioStreamParams) -> Result<AudioStreamHandle> {
    let capture_delay_ms = Arc::new(AtomicU64::new(0));
    let stop_flags = StreamStopFlags::new();
    let buffer_size = params.format.buffer_size;

    let capture = start_alsa_capture(AlsaCaptureParams {
        source_name: params.source_name,
        format: params.format,
        peak_amplitude_shared: params.peak_amplitude_shared,
        capture_delay_ms: Arc::clone(&capture_delay_ms),
        stop_capture: Arc::clone(&stop_flags.capture),
        request_repaint: params.request_repaint,
        replay: params.replay,
    })?;

    attach_playback_to_capture(
        capture,
        PlaybackLaunchConfig {
            buffer_size,
            audio_latency_ms: params.audio_latency_ms,
            capture_delay_ms,
            stop_flags,
        },
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AlsaSampleFormat {
    S32LE,
    F32LE,
    S16LE,
}

impl AlsaSampleFormat {
    fn parse(s: &str) -> Self {
        match s {
            "S32LE" => Self::S32LE,
            "F32LE" => Self::F32LE,
            _ => Self::S16LE,
        }
    }

    fn to_alsa(self) -> alsa::pcm::Format {
        match self {
            Self::S32LE => alsa::pcm::Format::S32LE,
            Self::F32LE => alsa::pcm::Format::FloatLE,
            Self::S16LE => alsa::pcm::Format::S16LE,
        }
    }
}

struct AlsaCaptureParams {
    source_name: String,
    format: AudioCaptureFormat,
    peak_amplitude_shared: Arc<AtomicU64>,
    capture_delay_ms: Arc<AtomicU64>,
    stop_capture: Arc<AtomicBool>,
    request_repaint: Arc<dyn Fn() + Send + Sync>,
    replay: Arc<crate::replay::AudioTap>,
}

struct AlsaCaptureContext {
    source_name: String,
    buffer_size: u32,
    pcm_format: PcmFormat,
    sample_format: AlsaSampleFormat,
    producer: Producer<f32>,
    peak_amplitude_shared: Arc<AtomicU64>,
    capture_delay_ms: Arc<AtomicU64>,
    stop_capture: Arc<AtomicBool>,
    samples_captured: Arc<AtomicU64>,
    capture_progress: AudioCaptureProgress,
    replay: Arc<crate::replay::AudioTap>,
}

fn probe_alsa_device_format(
    source_name: &str,
    requested: &AudioCaptureFormat,
) -> Result<(PcmFormat, AlsaSampleFormat)> {
    use alsa::pcm::{HwParams, PCM};
    use alsa::Direction;

    let sample_format = AlsaSampleFormat::parse(&requested.sample_format);
    let pcm_probe = PCM::new(source_name, Direction::Capture, true)
        .map_err(|e| anyhow!("Failed to probe ALSA device {}: {}", source_name, e))?;
    let hwp_probe = HwParams::any(&pcm_probe)?;
    hwp_probe
        .set_format(sample_format.to_alsa())
        .with_context(|| {
            format!(
                "ALSA device does not support sample format {}",
                requested.sample_format
            )
        })?;
    let sample_rate = hwp_probe.set_rate_near(requested.sample_rate, alsa::ValueOr::Nearest)?;
    let channels = (hwp_probe.set_channels_near(2)? as u16).max(1);
    Ok((
        PcmFormat {
            sample_rate,
            channels,
        },
        sample_format,
    ))
}

fn run_alsa_capture_supervisor(
    mut ctx: AlsaCaptureContext,
    failure_sender: crossbeam_channel::Sender<String>,
    request_repaint: Arc<dyn Fn() + Send + Sync>,
) {
    while !ctx.stop_capture.load(Ordering::Relaxed) {
        let result = run_alsa_capture_session(&mut ctx);
        if ctx.stop_capture.load(Ordering::Relaxed) {
            break;
        }
        if let Err(error) = result {
            tracing::warn!("ALSA capture stopped ({}); reopening the device", error);
            if ctx.capture_progress.stalled_for(ALSA_RECOVERY_TIMEOUT) {
                let message = format!(
                    "ALSA capture produced no samples for {:?}",
                    ALSA_RECOVERY_TIMEOUT
                );
                tracing::error!("{}; stopping the stream", message);
                let _ = failure_sender.try_send(message);
                request_repaint();
                break;
            }
        }
        sleep_until_reconnect(&ctx.stop_capture);
    }
    tracing::debug!("ALSA capture thread stopped.");
}

fn start_alsa_capture(params: AlsaCaptureParams) -> Result<AlsaCapture> {
    let (pcm_format, sample_format) =
        probe_alsa_device_format(&params.source_name, &params.format)?;
    // Size the SPSC bridge using the actual negotiated rate and channel count (~2s / >= 12 periods).
    let ring_frames = (pcm_format.sample_rate.max(48_000) as usize * 2)
        .max(params.format.buffer_size as usize * 12);
    let (producer, consumer) = RingBuffer::<f32>::new(ring_frames * pcm_format.channels as usize);
    let (capture_failure_sender, capture_failure_receiver) = crossbeam_channel::bounded(1);

    let ctx = AlsaCaptureContext {
        source_name: params.source_name,
        buffer_size: params.format.buffer_size,
        pcm_format,
        sample_format,
        producer,
        peak_amplitude_shared: params.peak_amplitude_shared,
        capture_delay_ms: params.capture_delay_ms,
        stop_capture: params.stop_capture,
        samples_captured: Arc::new(AtomicU64::new(0)),
        capture_progress: AudioCaptureProgress::new(),
        replay: params.replay,
    };
    let request_repaint = params.request_repaint;
    let handle = thread::spawn(move || {
        run_alsa_capture_supervisor(ctx, capture_failure_sender, request_repaint);
    });

    Ok(AlsaCapture {
        thread: handle,
        failure_receiver: capture_failure_receiver,
        consumer,
        channels: pcm_format.channels,
        sample_rate: pcm_format.sample_rate,
    })
}

struct OpenedAlsaSession {
    pcm: alsa::pcm::PCM,
    actual_rate: u32,
    read_frames: usize,
}

fn configure_alsa_hw_params(
    pcm: &alsa::pcm::PCM,
    ctx: &AlsaCaptureContext,
) -> Result<(u32, usize)> {
    use alsa::pcm::{Access, HwParams};

    let hwp = HwParams::any(pcm)?;
    hwp.set_access(Access::RWInterleaved)?;
    hwp.set_format(ctx.sample_format.to_alsa())?;
    let actual_rate = hwp.set_rate_near(ctx.pcm_format.sample_rate, alsa::ValueOr::Nearest)?;
    let expected_channels = ctx.pcm_format.channels;
    let actual_channels = hwp.set_channels_near(expected_channels as u32)? as u16;
    if actual_channels != expected_channels {
        anyhow::bail!(
            "ALSA device {} negotiated {actual_channels} channels (expected {expected_channels})",
            ctx.source_name
        );
    }
    let actual_period = hwp
        .set_period_size_near(ctx.buffer_size as alsa::pcm::Frames, alsa::ValueOr::Nearest)
        .unwrap_or(ctx.buffer_size as alsa::pcm::Frames)
        .max(1);
    // Request at least 4 periods (~200 ms floor) of kernel ring-buffer capacity so USB/OS
    // scheduling jitter cannot cause silent ALSA capture overruns (EPIPE). Wakeup cadence is
    // still driven by `actual_period`, so extra kernel capacity adds zero capture latency.
    let target_alsa_buffer =
        (actual_period.saturating_mul(4)).max((actual_rate / 5) as alsa::pcm::Frames);
    let _ = hwp.set_buffer_size_near(target_alsa_buffer);
    pcm.hw_params(&hwp)?;

    let read_frames = (actual_period as usize)
        .max(ctx.buffer_size as usize)
        .max(1);
    Ok((actual_rate, read_frames))
}

fn open_alsa_capture_pcm(ctx: &AlsaCaptureContext) -> Result<OpenedAlsaSession> {
    let pcm = alsa::pcm::PCM::new(&ctx.source_name, alsa::Direction::Capture, true)
        .with_context(|| format!("Failed to open ALSA device {}", ctx.source_name))?;
    let (actual_rate, read_frames) = configure_alsa_hw_params(&pcm, ctx)?;
    Ok(OpenedAlsaSession {
        pcm,
        actual_rate,
        read_frames,
    })
}

fn run_alsa_capture_session(ctx: &mut AlsaCaptureContext) -> Result<()> {
    let session = open_alsa_capture_pcm(ctx)?;
    match ctx.sample_format {
        AlsaSampleFormat::S32LE => {
            let io = session.pcm.io_i32()?;
            run_alsa_capture_loop(ctx, &session, io, |sample| {
                (sample as f64 / 2_147_483_648.0) as f32
            })
        }
        AlsaSampleFormat::F32LE => {
            let io = session.pcm.io_f32()?;
            run_alsa_capture_loop(ctx, &session, io, |sample| sample)
        }
        AlsaSampleFormat::S16LE => {
            let io = session.pcm.io_i16()?;
            run_alsa_capture_loop(ctx, &session, io, i16_to_f32)
        }
    }
}

struct AlsaProcessingState {
    dsp: crate::devices::dsp_filter::LiveAudioDsp,
    dc_blocker: DcBlocker,
    rate: u32,
}

impl AlsaProcessingState {
    fn new(ctx: &AlsaCaptureContext, rate: u32) -> Self {
        let initial_filter = ctx
            .replay
            .filter
            .read()
            .map(|c| c.clone())
            .unwrap_or_default();
        Self {
            dsp: crate::devices::dsp_filter::LiveAudioDsp::new(&initial_filter, rate),
            dc_blocker: DcBlocker::new(PcmFormat {
                sample_rate: rate,
                channels: ctx.pcm_format.channels,
            }),
            rate,
        }
    }

    fn reset(&mut self, replay: &crate::replay::AudioTap) {
        replay.mark_discontinuity();
        self.dsp.reset();
        self.dc_blocker.reset();
    }

    fn wait_for_samples(&mut self, pcm: &alsa::pcm::PCM, ctx: &AlsaCaptureContext) -> Result<()> {
        if ctx
            .capture_progress
            .session_stalled(ALSA_STALL_TIMEOUT, ALSA_RECOVERY_TIMEOUT)
        {
            return Err(anyhow!(
                "ALSA capture produced no samples for {:?}",
                ALSA_STALL_TIMEOUT
            ));
        }
        if let Err(wait_error) = pcm.wait(Some(ALSA_CAPTURE_POLL_TIMEOUT_MS)) {
            self.reset(&ctx.replay);
            recover_alsa_capture(pcm, wait_error)?;
        }
        Ok(())
    }

    fn process_and_submit(
        &mut self,
        ctx: &mut AlsaCaptureContext,
        pcm: &alsa::pcm::PCM,
        samples: &mut [f32],
        frames: usize,
    ) {
        let channels = ctx.pcm_format.channels;
        self.dc_blocker.process_interleaved(samples);
        if let Ok(filter_config) = ctx.replay.filter.try_read() {
            self.dsp.reconfigure(&filter_config, self.rate);
        }
        if self.dsp.enabled {
            self.dsp.process_interleaved(samples, channels as usize);
        }
        push_to_ring(ctx, samples);
        // Playback receives samples first; disabled replay performs no extra ALSA query.
        let audio_fmt = crate::replay::AudioFormat {
            rate: self.rate,
            channels,
        };
        ctx.replay.observe_reactive(samples, audio_fmt);
        if ctx.replay.is_enabled() {
            let delay = pcm.delay().unwrap_or(0).max(0);
            let at =
                crate::replay::now_us() - (delay + frames as i64) * 1_000_000 / self.rate as i64;
            ctx.replay.submit(samples, audio_fmt, at);
        }
    }
}

fn update_capture_delay_metric(pcm: &alsa::pcm::PCM, rate: u32, capture_delay_ms: &AtomicU64) {
    if let Ok(delay_frames) = pcm.delay() {
        let delay_ms = (delay_frames.max(0) as f64 / rate as f64 * 1000.0) as u64;
        capture_delay_ms.store(delay_ms, Ordering::Relaxed);
    }
}

fn convert_samples<S: Copy, F: Fn(S) -> f32>(input: &[S], output: &mut [f32], convert: &F) {
    for (out, &inp) in output.iter_mut().zip(input.iter()) {
        *out = convert(inp);
    }
}

fn run_alsa_capture_loop<S, F>(
    ctx: &mut AlsaCaptureContext,
    session: &OpenedAlsaSession,
    io: alsa::pcm::IO<'_, S>,
    convert: F,
) -> Result<()>
where
    S: Copy + Default,
    F: Fn(S) -> f32,
{
    ctx.replay.mark_discontinuity();
    ctx.capture_progress.mark_session_started();
    let mut state = AlsaProcessingState::new(ctx, session.actual_rate);
    let channels = ctx.pcm_format.channels as usize;
    let buffer_samples = session.read_frames * channels;
    let mut input_buf = vec![S::default(); buffer_samples];
    let mut converted_buf = vec![0.0f32; buffer_samples];

    while !ctx.stop_capture.load(Ordering::Relaxed) {
        update_capture_delay_metric(&session.pcm, session.actual_rate, &ctx.capture_delay_ms);
        match io.readi(&mut input_buf) {
            Ok(0) => state.wait_for_samples(&session.pcm, ctx)?,
            Ok(frames) => {
                ctx.capture_progress.mark_samples();
                let count = frames * channels;
                convert_samples(&input_buf[..count], &mut converted_buf[..count], &convert);
                state.process_and_submit(ctx, &session.pcm, &mut converted_buf[..count], frames);
            }
            Err(err) if err.errno() == alsa::nix::errno::Errno::EAGAIN => {
                state.wait_for_samples(&session.pcm, ctx)?;
            }
            Err(err) => {
                state.reset(&ctx.replay);
                recover_alsa_capture(&session.pcm, err)?;
            }
        }
    }
    Ok(())
}

fn recover_alsa_capture(pcm: &alsa::pcm::PCM, error: alsa::Error) -> Result<()> {
    if error.errno() == alsa::nix::errno::Errno::EAGAIN {
        return Ok(());
    }

    pcm.try_recover(error, true)
        .with_context(|| format!("Could not recover from ALSA capture error: {error}"))
}

fn sleep_until_reconnect(stop_capture: &AtomicBool) {
    let retry_count = (ALSA_RECONNECT_DELAY.as_millis() / 10).max(1);
    for _ in 0..retry_count {
        if stop_capture.load(Ordering::Relaxed) {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn write_aligned_samples(producer: &mut Producer<f32>, samples: &[f32], safe_to_push: usize) {
    if safe_to_push == 0 {
        return;
    }
    let Ok(mut chunk) = producer.write_chunk(safe_to_push) else {
        return;
    };
    let (slice1, slice2) = chunk.as_mut_slices();
    let split_idx = slice1.len();
    slice1.copy_from_slice(&samples[..split_idx]);
    if !slice2.is_empty() {
        slice2.copy_from_slice(&samples[split_idx..safe_to_push]);
    }
    chunk.commit_all();
}

fn push_to_ring(ctx: &mut AlsaCaptureContext, samples: &[f32]) {
    let channels = ctx.pcm_format.channels as usize;
    let free = ctx.producer.slots();
    let safe_free = (free / channels) * channels;
    let to_push = std::cmp::min(safe_free, samples.len());
    let safe_to_push = (to_push / channels) * channels;
    write_aligned_samples(&mut ctx.producer, samples, safe_to_push);

    let local_max = samples.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
    let peak_bits = (local_max * 1000.0) as u64;
    ctx.peak_amplitude_shared
        .fetch_max(peak_bits, Ordering::Relaxed);
    let _ = ctx
        .samples_captured
        .fetch_add(samples.len() as u64, Ordering::Relaxed);
}

const SHARED_PLAYBACK_IDLE_TIMEOUT: Duration = Duration::from_millis(250);

struct PlaybackCoordinatorState<H> {
    active_count: usize,
    handle: Option<H>,
    opening: bool,
    generation: u64,
    last_open_error: Option<String>,
}

struct PlaybackCoordinator<H> {
    mutex: std::sync::Mutex<PlaybackCoordinatorState<H>>,
    cv: std::sync::Condvar,
    idle_timeout: Duration,
}

/// RAII guard keeping the shared process-wide Rodio output stream alive.
///
/// While at least one `SharedPlaybackGuard` exists, all audio subsystems share
/// the same underlying `rodio::OutputStreamHandle` (and its internal software mixer)
/// so only a single application output stream appears in the desktop audio mixer.
/// When all guards are dropped, the output stream closes after a brief grace period.
pub struct SharedPlaybackGuard<H: Clone + Send + 'static = rodio::OutputStreamHandle> {
    coord: Arc<PlaybackCoordinator<H>>,
}

impl<H: Clone + Send + 'static> Drop for SharedPlaybackGuard<H> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.coord.mutex.lock() {
            state.active_count = state.active_count.saturating_sub(1);
            if state.active_count == 0 {
                self.coord.cv.notify_all();
            }
        }
    }
}

impl<H: Clone + Send + 'static> PlaybackCoordinator<H> {
    fn make_guard(self: &Arc<Self>, handle: H) -> (SharedPlaybackGuard<H>, H) {
        (
            SharedPlaybackGuard {
                coord: Arc::clone(self),
            },
            handle,
        )
    }

    fn release_failed_acquire(&self, state: &mut PlaybackCoordinatorState<H>) -> anyhow::Error {
        state.active_count = state.active_count.saturating_sub(1);
        if state.active_count == 0 {
            self.cv.notify_all();
        }
        let err_msg = state
            .last_open_error
            .clone()
            .unwrap_or_else(|| "Failed to open audio output stream".to_string());
        anyhow!(err_msg)
    }

    fn acquire(self: &Arc<Self>) -> Result<(SharedPlaybackGuard<H>, H)> {
        let mut state = self.mutex.lock().unwrap();
        if let Some(handle) = state.handle.clone() {
            state.active_count += 1;
            return Ok(self.make_guard(handle));
        }

        state.active_count += 1;
        let wait_gen = state.generation;
        state.opening = true;
        self.cv.notify_all();

        while state.handle.is_none() && state.generation == wait_gen {
            state = self.cv.wait(state).unwrap();
        }

        if let Some(handle) = state.handle.clone() {
            Ok(self.make_guard(handle))
        } else {
            Err(self.release_failed_acquire(&mut state))
        }
    }
}

fn perform_coordinator_open<'a, S, H, F>(
    coord: &'a PlaybackCoordinator<H>,
    mut state: std::sync::MutexGuard<'a, PlaybackCoordinatorState<H>>,
    current_stream: &mut Option<S>,
    open_fn: &mut F,
) -> std::sync::MutexGuard<'a, PlaybackCoordinatorState<H>>
where
    F: FnMut() -> Result<(S, H)>,
{
    state.opening = false;
    drop(state);

    let result = open_fn();
    state = coord.mutex.lock().unwrap();
    state.generation = state.generation.wrapping_add(1);

    match result {
        Ok((stream, handle)) if state.active_count > 0 => {
            *current_stream = Some(stream);
            state.handle = Some(handle);
            state.last_open_error = None;
        }
        Ok((stream, _)) => {
            state.handle = None;
            state.last_open_error = None;
            drop(state);
            drop(stream);
            state = coord.mutex.lock().unwrap();
        }
        Err(e) => {
            state.handle = None;
            state.last_open_error = Some(format!("{e:#}"));
        }
    }
    coord.cv.notify_all();
    state
}

fn wait_idle_or_close<'a, S, H>(
    coord: &'a PlaybackCoordinator<H>,
    state: std::sync::MutexGuard<'a, PlaybackCoordinatorState<H>>,
    current_stream: &mut Option<S>,
) -> std::sync::MutexGuard<'a, PlaybackCoordinatorState<H>> {
    let (mut state, timeout_res) = coord.cv.wait_timeout(state, coord.idle_timeout).unwrap();
    if state.active_count == 0 && timeout_res.timed_out() {
        state.handle = None;
        let stream_to_drop = current_stream.take();
        drop(state);
        drop(stream_to_drop);
        tracing::debug!("Closed idle shared Rodio output stream");
        state = coord.mutex.lock().unwrap();
    }
    state
}

fn run_playback_coordinator_loop<S, H, F>(owner_coord: Arc<PlaybackCoordinator<H>>, mut open_fn: F)
where
    H: Clone + Send + 'static,
    F: FnMut() -> Result<(S, H)> + Send + 'static,
{
    let mut current_stream: Option<S> = None;
    let mut state = owner_coord.mutex.lock().unwrap();

    loop {
        if state.opening && current_stream.is_none() {
            state =
                perform_coordinator_open(&owner_coord, state, &mut current_stream, &mut open_fn);
            continue;
        }
        if state.active_count == 0 && current_stream.is_some() {
            state = wait_idle_or_close(&owner_coord, state, &mut current_stream);
            continue;
        }
        let should_exit = state.active_count == 0
            && !state.opening
            && current_stream.is_none()
            && Arc::strong_count(&owner_coord) == 1;
        if should_exit {
            break;
        }
        state = owner_coord.cv.wait(state).unwrap();
    }
}

fn spawn_playback_coordinator<S, H, F>(
    idle_timeout: Duration,
    open_fn: F,
) -> Arc<PlaybackCoordinator<H>>
where
    H: Clone + Send + 'static,
    F: FnMut() -> Result<(S, H)> + Send + 'static,
{
    let coord = Arc::new(PlaybackCoordinator {
        mutex: std::sync::Mutex::new(PlaybackCoordinatorState {
            active_count: 0,
            handle: None,
            opening: false,
            generation: 0,
            last_open_error: None,
        }),
        cv: std::sync::Condvar::new(),
        idle_timeout,
    });

    let owner_coord = Arc::clone(&coord);
    let _ = thread::Builder::new()
        .name("michadame-audio-output".to_string())
        .spawn(move || run_playback_coordinator_loop(owner_coord, open_fn));

    coord
}

fn select_preferred_48khz_config(
    configs: impl IntoIterator<Item = cpal::SupportedStreamConfigRange>,
) -> Option<cpal::SupportedStreamConfig> {
    configs
        .into_iter()
        .filter(|range| {
            range.min_sample_rate() <= PREFERRED_OUTPUT_SAMPLE_RATE
                && PREFERRED_OUTPUT_SAMPLE_RATE <= range.max_sample_rate()
        })
        .max_by(|a, b| a.cmp_default_heuristics(b))
        .and_then(|best| best.try_with_sample_rate(PREFERRED_OUTPUT_SAMPLE_RATE))
}

fn prioritized_output_device_rank(name: &str) -> Option<u8> {
    let n = name.trim().to_lowercase();
    if n == "pipewire" {
        Some(4)
    } else if n == "pulse" {
        Some(3)
    } else if n.contains("pipewire") {
        Some(2)
    } else if n.contains("pulse") {
        Some(1)
    } else {
        None
    }
}

fn open_device_preferring_48khz(
    device: &cpal::Device,
) -> Result<(OutputStream, rodio::OutputStreamHandle)> {
    // CPAL's Linux ALSA backend hardcodes 44,100 Hz in `default_output_config()` whenever
    // 44.1 kHz lies in [min_rate, max_rate], forcing 48 kHz capture audio through Rodio's linear
    // resampler. Explicitly request 48,000 Hz stereo F32 when supported, falling back cleanly.
    let config_48k = device
        .supported_output_configs()
        .ok()
        .and_then(select_preferred_48khz_config);
    if let Some(config) = config_48k {
        if let Ok(stream) = OutputStream::try_from_device_config(device, config) {
            return Ok(stream);
        }
    }

    OutputStream::try_from_device(device).context("Failed to open output stream on device")
}

fn collect_prioritized_output_devices(host: &cpal::Host) -> Vec<(u8, String, cpal::Device)> {
    let mut prioritized: Vec<_> = host
        .output_devices()
        .into_iter()
        .flatten()
        .filter_map(|device| {
            let name = device.name().ok()?;
            let rank = prioritized_output_device_rank(&name)?;
            Some((rank, name, device))
        })
        .collect();
    prioritized.sort_by(|(rank_a, name_a, _), (rank_b, name_b, _)| {
        rank_b.cmp(rank_a).then_with(|| name_a.cmp(name_b))
    });
    prioritized
}

fn try_open_prioritized_devices(
    prioritized: Vec<(u8, String, cpal::Device)>,
) -> Option<(OutputStream, rodio::OutputStreamHandle)> {
    for (_, name, device) in prioritized {
        match open_device_preferring_48khz(&device) {
            Ok(stream) => {
                tracing::info!("Opened prioritized output device: {}", name);
                return Some(stream);
            }
            Err(err) => {
                tracing::debug!(
                    "Could not open prioritized output device {}: {:#}",
                    name,
                    err
                );
            }
        }
    }
    None
}

fn open_hardware_output_stream() -> Result<(OutputStream, rodio::OutputStreamHandle)> {
    // On Linux, the "default" host is ALSA, but for output we want to hit the sound server
    // (PipeWire / PulseAudio) at 48 kHz rather than opening raw hardware at 44.1 kHz.
    let host = cpal::default_host();
    if let Some(stream) = try_open_prioritized_devices(collect_prioritized_output_devices(&host)) {
        return Ok(stream);
    }
    if let Some(default_device) = host.default_output_device() {
        if let Ok(stream) = open_device_preferring_48khz(&default_device) {
            tracing::info!("Opened default output device at preferred rate");
            return Ok(stream);
        }
    }
    tracing::info!("Using system default output stream fallback");
    OutputStream::try_default().context("Failed to open default output stream")
}

pub(crate) fn initialize_rodio_playback() -> Result<(SharedPlaybackGuard, rodio::OutputStreamHandle)>
{
    if cfg!(test) {
        return Err(anyhow!(
            "Hardware audio playback is disabled during unit tests"
        ));
    }

    static SHARED_PLAYBACK: std::sync::OnceLock<
        Arc<PlaybackCoordinator<rodio::OutputStreamHandle>>,
    > = std::sync::OnceLock::new();

    let coord = SHARED_PLAYBACK.get_or_init(|| {
        spawn_playback_coordinator(SHARED_PLAYBACK_IDLE_TIMEOUT, open_hardware_output_stream)
    });

    coord.acquire()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_live_source(
        consumer: Consumer<f32>,
        channels: u16,
        sample_rate: u32,
        buffer_size: u32,
    ) -> LiveSource {
        LiveSource::new(
            consumer,
            LiveSourceConfig {
                format: PcmFormat {
                    sample_rate,
                    channels,
                },
                buffer_size,
            },
            LiveSourceControls {
                statistics: Arc::new(PlaybackStatistics::default()),
                audio_latency_ms: Arc::new(AtomicU64::new(0)),
                capture_delay_ms: Arc::new(AtomicU64::new(0)),
                stop_playback: Arc::new(AtomicBool::new(false)),
                volume_bits: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            },
        )
    }

    fn push_frames(producer: &mut Producer<f32>, frames: usize, left: f32, right: f32) {
        for _ in 0..frames {
            producer.push(left).unwrap();
            producer.push(right).unwrap();
        }
    }

    #[test]
    fn audio_capture_progress_expires_and_recovers_on_real_samples() {
        let expired = Instant::now() - ALSA_RECOVERY_TIMEOUT;
        let mut progress = AudioCaptureProgress {
            last_sample_at: expired,
            session_started_at: expired,
        };
        assert!(progress.stalled_for(ALSA_RECOVERY_TIMEOUT));

        progress.mark_samples();
        assert!(!progress.stalled_for(ALSA_RECOVERY_TIMEOUT));
    }

    #[test]
    fn audio_capture_progress_allows_reopened_session_to_wait_within_recovery_budget() {
        let stalled_at = Instant::now() - ALSA_STALL_TIMEOUT;
        let mut progress = AudioCaptureProgress {
            last_sample_at: stalled_at,
            session_started_at: stalled_at,
        };
        assert!(progress.session_stalled(ALSA_STALL_TIMEOUT, ALSA_RECOVERY_TIMEOUT));
        assert!(!progress.stalled_for(ALSA_RECOVERY_TIMEOUT));

        // Reopening the ALSA device starts a new session wait window while preserving the
        // overall recovery deadline from `last_sample_at`.
        progress.mark_session_started();
        assert!(!progress.session_stalled(ALSA_STALL_TIMEOUT, ALSA_RECOVERY_TIMEOUT));
        assert!(!progress.stalled_for(ALSA_RECOVERY_TIMEOUT));

        // Once the total recovery timeout elapses without any samples, the session stops
        // immediately instead of overshooting by another full session stall window.
        progress.last_sample_at = Instant::now() - ALSA_RECOVERY_TIMEOUT;
        assert!(progress.session_stalled(ALSA_STALL_TIMEOUT, ALSA_RECOVERY_TIMEOUT));
        assert!(progress.stalled_for(ALSA_RECOVERY_TIMEOUT));

        // Receiving real samples clears both session and total stall conditions.
        progress.mark_samples();
        assert!(!progress.session_stalled(ALSA_STALL_TIMEOUT, ALSA_RECOVERY_TIMEOUT));
        assert!(!progress.stalled_for(ALSA_RECOVERY_TIMEOUT));
    }

    #[test]
    fn reaping_a_stuck_audio_worker_does_not_block_the_caller() {
        let handle = thread::spawn(|| thread::sleep(Duration::from_secs(1)));
        let started = Instant::now();

        reap_alsa_capture_thread(handle);

        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn startup_prebuffers_cushion_and_survives_21ms_capture_vs_25ms_playback_bursts() {
        // Real-world capture card cadence: 48 kHz stereo, 1024-frame (21.33 ms) capture periods
        // feeding CPAL's 1200-frame (25.0 ms) synchronous output callbacks.
        let sample_rate = 48_000u32;
        let buffer_size = 1024u32;
        let (mut producer, consumer) = RingBuffer::<f32>::new(48_000 * 2 * 2);
        let mut source = make_test_live_source(consumer, 2, sample_rate, buffer_size);

        let capture_period = buffer_size as usize; // 1024 frames (21.333 ms)
        let playback_burst = 1200usize; // 25.000 ms
        let mut next_capture_frame_due = capture_period;
        let mut total_output_frames = 0usize;

        // Simulate 10 full seconds (480,000 stereo frames) of asynchronous bursty streaming.
        let total_callbacks = (sample_rate as usize * 10) / playback_burst;
        for _ in 0..total_callbacks {
            while next_capture_frame_due <= total_output_frames {
                for i in 0..capture_period {
                    let phase =
                        2.0 * std::f32::consts::PI * 440.0 * (i as f32) / sample_rate as f32;
                    let s = 0.25 * phase.sin();
                    producer.push(s).unwrap();
                    producer.push(-s).unwrap();
                }
                next_capture_frame_due += capture_period;
            }

            for _ in 0..(playback_burst * 2) {
                assert!(source.next().is_some());
            }
            total_output_frames += playback_burst;
        }

        assert!(source.has_started_playback);
        assert_eq!(
            source.statistics.silence_frames.load(Ordering::Relaxed),
            0,
            "steady-state capture/playback bursts must never underrun once prebuffered"
        );
        assert_eq!(
            source
                .statistics
                .drift_dropped_frames
                .load(Ordering::Relaxed),
            0,
            "matched clocks must never drop frames"
        );
    }

    #[test]
    fn adaptive_resampler_tracks_positive_and_negative_clock_skew_without_underruns_or_drops() {
        // Verify both -1000 ppm (capture slower than playback, which previously caused ~1 Hz
        // underrun ticks) and +1000 ppm (capture faster than playback, which previously caused
        // periodic hard frame drops) over 60 simulated seconds each.
        for skew_ppm in [-1000.0f64, 1000.0f64] {
            let sample_rate = 48_000u32;
            let buffer_size = 1024u32;
            let (mut producer, consumer) = RingBuffer::<f32>::new(48_000 * 2 * 2);
            let mut source = make_test_live_source(consumer, 2, sample_rate, buffer_size);

            let capture_period = buffer_size as usize;
            let playback_burst = 1200usize;
            let capture_rate = sample_rate as f64 * (1.0 + skew_ppm * 1e-6);

            let mut captured_frames_total = 0usize;
            let total_callbacks = (sample_rate as usize * 60) / playback_burst; // 60 seconds

            for cb in 0..total_callbacks {
                let elapsed_sec = (cb * playback_burst) as f64 / sample_rate as f64;
                let produced_by_now = (elapsed_sec * capture_rate) as usize;
                while captured_frames_total + capture_period <= produced_by_now {
                    push_frames(&mut producer, capture_period, 0.1, -0.1);
                    captured_frames_total += capture_period;
                }

                for _ in 0..(playback_burst * 2) {
                    let s = source.next().unwrap();
                    assert!(s.is_finite());
                }
            }

            assert!(source.has_started_playback);
            assert_eq!(
                source.statistics.silence_frames.load(Ordering::Relaxed),
                0,
                "skew {skew_ppm} ppm caused underruns"
            );
            assert_eq!(
                source
                    .statistics
                    .drift_dropped_frames
                    .load(Ordering::Relaxed),
                0,
                "skew {skew_ppm} ppm caused hard frame drops"
            );
        }
    }

    #[test]
    fn dc_offset_silence_produces_zero_impulse_across_capture_and_playback() {
        // Typical USB HDMI capture card DC bias during silent game screen (~+64 LSB in S16LE).
        let dc_bias = 64.0f32 / 32768.0;
        let mut dc_blocker = DcBlocker::new(PcmFormat {
            sample_rate: 48_000,
            channels: 2,
        });
        let (mut producer, consumer) = RingBuffer::<f32>::new(48_000 * 2 * 2);
        let mut source = make_test_live_source(consumer, 2, 48_000, 1024);

        let mut period_buf = vec![dc_bias; 1024 * 2];
        let mut max_abs_output = 0.0f32;

        // Run through startup, steady state, an intentional 100ms capture stall (underrun), and
        // recovery; output must remain completely silent (0.0) with zero "tic" impulse.
        for step in 0..120 {
            if !(50..55).contains(&step) {
                period_buf.fill(dc_bias);
                dc_blocker.process_interleaved(&mut period_buf);
                for &sample in &period_buf {
                    producer.push(sample).unwrap();
                }
            }
            for _ in 0..(1200 * 2) {
                let out = source.next().unwrap();
                max_abs_output = max_abs_output.max(out.abs());
            }
        }

        assert_eq!(
            max_abs_output, 0.0,
            "constant DC bias during silence must never produce a click or impulse"
        );
    }

    #[test]
    fn underrun_fades_smoothly_and_rebuilds_prebuffer_before_resuming() {
        let (mut producer, consumer) = RingBuffer::<f32>::new(16_384);
        let mut source = make_test_live_source(consumer, 2, 48_000, 1024);
        let prebuffer = source.prebuffer_frames;

        // Startup prebuffer holds non-blocking 1ms silence chunks until `prebuffer_frames` arrive.
        assert_eq!(source.next(), Some(0.0));
        assert_eq!(source.valid_len, 96, "startup poll chunk should cover 1 ms");
        assert_eq!(
            source.statistics.silence_frames.load(Ordering::Relaxed),
            0,
            "initial startup prebuffering should not report mid-stream underruns"
        );
        for _ in 1..source.valid_len {
            assert_eq!(source.next(), Some(0.0));
        }

        // Fill prebuffer and drain all queued audio until genuine starvation occurs.
        push_frames(&mut producer, prebuffer, 0.8, -0.8);
        let mut last_left = 0.0f32;
        while source.consumer.slots() > 0 || source.local_idx < source.valid_len {
            last_left = source.next().unwrap();
            let _right = source.next().unwrap();
        }
        assert!((last_left - 0.8).abs() < 1e-4);

        // Starvation enters a smooth 5ms (240-frame) C1 raised-cosine fade-out rather than
        // snapping or V-notching over 1ms.
        let fade_first_left = source.next().unwrap();
        let fade_first_right = source.next().unwrap();
        assert!(fade_first_left > 0.79 && fade_first_left < 0.8);
        assert!(fade_first_right < -0.79 && fade_first_right > -0.8);
        let fade_frames = source.declick_frame_count();
        assert_eq!(fade_frames, 240);
        for _ in 1..fade_frames {
            source.next();
            source.next();
        }
        assert!(source.last_output_frame[0].abs() < 1e-6);
        assert_eq!(
            source.statistics.silence_frames.load(Ordering::Relaxed),
            fade_frames as u64
        );

        // Partial refill below `prebuffer_frames` stays in 1ms silence hold instead of prematurely
        // draining and re-underrunning on the next callback.
        push_frames(&mut producer, prebuffer / 2, 0.5, -0.5);
        assert_eq!(source.next(), Some(0.0));
        for _ in 1..96 {
            assert_eq!(source.next(), Some(0.0));
        }
        assert_eq!(source.consumer.slots(), (prebuffer / 2) * 2);

        // Completing the prebuffer cushion resumes playback with a smooth raised-cosine fade-in.
        push_frames(&mut producer, prebuffer, 0.5, -0.5);
        let resume_first_left = source.next().unwrap();
        let resume_first_right = source.next().unwrap();
        assert!(resume_first_left > 0.0 && resume_first_left < 0.01);
        assert!(resume_first_right < 0.0 && resume_first_right > -0.01);
    }

    #[test]
    fn network_stream_recovers_at_shorter_rebuffer_and_ramps_back_to_target() {
        let (mut producer, consumer) = RingBuffer::<f32>::new(48_000 * 2);
        let live_target = Arc::new(AtomicU32::new(100));
        let eff_target = Arc::new(AtomicU32::new(0));
        let mut source = LiveSource::new_network_stream(
            consumer,
            NetworkStreamTuning {
                format: PcmFormat {
                    sample_rate: 48_000,
                    channels: 2,
                },
                target_ms: 100,
                adaptive_step_ms: 15,
                max_adaptive_bonus_ms: 60,
                min_max_drift_ms: 300,
                live_target_ms: Some(Arc::clone(&live_target)),
                effective_target_ms: Some(Arc::clone(&eff_target)),
            },
            LiveSourceControls {
                statistics: Arc::new(PlaybackStatistics::default()),
                audio_latency_ms: Arc::new(AtomicU64::new(0)),
                capture_delay_ms: Arc::new(AtomicU64::new(10)),
                stop_playback: Arc::new(AtomicBool::new(false)),
                volume_bits: Arc::new(AtomicU32::new(1.0f32.to_bits())),
            },
        );

        assert_eq!(source.prebuffer_frames, 4_800);
        assert_eq!(source.rebuffer_frames, 2_400);
        assert_eq!(source.target_frames, 4_800);
        assert_eq!(eff_target.load(Ordering::Relaxed), 100);

        // Initial startup waits for the full 100 ms prebuffer.
        push_frames(&mut producer, 2_400, 0.5, -0.5);
        assert_eq!(source.next(), Some(0.0));
        for _ in 1..source.valid_len {
            assert_eq!(source.next(), Some(0.0));
        }

        // Reaching 100 ms starts playback.
        push_frames(&mut producer, 2_400, 0.5, -0.5);
        let mut started = false;
        while source.consumer.slots() > 0 || source.local_idx < source.valid_len {
            let l = source.next().unwrap();
            let _r = source.next().unwrap();
            if l.abs() > 0.1 {
                started = true;
            }
        }
        assert!(started);

        // Force underrun fade-out to silence: mid-stream underrun auto-expands target by +15 ms!
        let fade_frames = source.declick_frame_count();
        for _ in 0..fade_frames {
            source.next();
            source.next();
        }
        assert!(source.buffering);
        assert_eq!(eff_target.load(Ordering::Relaxed), 115);
        assert_eq!(source.target_frames, 5_520);

        // Mid-stream recovery resumes at rebuffer_frames (~57 ms, well below 115 ms target)
        // and slows the adaptive resampler to rebuild the 115 ms cushion.
        let rebuffer = source.rebuffer_frames;
        assert!(rebuffer < source.target_frames);
        push_frames(&mut producer, rebuffer, 0.6, -0.6);
        let resumed_l = source.next().unwrap();
        let _resumed_r = source.next().unwrap();
        assert!(!source.buffering);
        assert!(resumed_l > 0.0);
        assert!(
            source.resample_step < 1.0,
            "PI resampler should gently slow playback to rebuild cushion after resume, got {}",
            source.resample_step
        );

        // Adjusting the live slider resets the auto-bonus and updates target immediately.
        live_target.store(80, Ordering::Relaxed);
        source.sync_network_target_from_atomic();
        assert_eq!(eff_target.load(Ordering::Relaxed), 80);
        assert_eq!(source.target_frames, 3_840);
    }

    #[test]
    fn emergency_clock_drift_skip_is_declicked_and_restores_cushion() {
        let (mut producer, consumer) = RingBuffer::<f32>::new(48_000 * 2);
        let mut source = make_test_live_source(consumer, 2, 48_000, 1024);
        source.buffering = false;
        source.has_started_playback = true;
        source.declick_next_audio = false;
        source.last_output_frame = vec![1.0, -1.0];

        let excessive_frames = source.max_drift_frames + 2_000;
        push_frames(&mut producer, excessive_frames, 0.25, -0.25);

        let first_left = source.next().unwrap();
        let first_right = source.next().unwrap();

        assert!(first_left < 1.0 && first_left > 0.25);
        assert!(first_right > -1.0 && first_right < -0.25);
        assert_eq!(
            source.statistics.queued_frames.load(Ordering::Relaxed),
            excessive_frames as u64
        );
        assert_eq!(
            source
                .statistics
                .drift_dropped_frames
                .load(Ordering::Relaxed),
            (excessive_frames - source.prebuffer_frames) as u64
        );
        assert_eq!(source.statistics.silence_frames.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn live_source_stops_on_frame_boundary_and_reports_unbounded_size_hint() {
        let (mut producer, consumer) = RingBuffer::<f32>::new(16_384);
        let mut source = make_test_live_source(consumer, 2, 48_000, 256);
        let stop_flag = Arc::clone(&source.stop_playback);
        let vol_bits = Arc::clone(&source.volume_bits);

        assert_eq!(source.size_hint(), (usize::MAX, None));

        push_frames(&mut producer, source.prebuffer_frames + 64, 0.5, -0.5);
        vol_bits.store(0.5f32.to_bits(), Ordering::Relaxed);

        let left = source.next().unwrap();
        // Setting stop mid-frame must still yield the right channel before terminating cleanly.
        stop_flag.store(true, Ordering::Relaxed);
        let right = source.next();
        assert!(
            right.is_some(),
            "must complete stereo frame before stopping"
        );
        assert!(left.is_finite());
        assert_eq!(source.next(), None);
        assert_eq!(source.size_hint(), (0, Some(0)));
    }

    #[test]
    fn preferred_output_config_selects_48khz_stereo_f32_over_44_1khz_default() {
        let ranges = vec![
            cpal::SupportedStreamConfigRange::new(
                2,
                cpal::SampleRate(44_100),
                cpal::SampleRate(192_000),
                cpal::SupportedBufferSize::Unknown,
                cpal::SampleFormat::I16,
            ),
            cpal::SupportedStreamConfigRange::new(
                2,
                cpal::SampleRate(8_000),
                cpal::SampleRate(192_000),
                cpal::SupportedBufferSize::Unknown,
                cpal::SampleFormat::F32,
            ),
        ];

        let chosen = select_preferred_48khz_config(ranges).expect("48 kHz config should be chosen");
        assert_eq!(chosen.channels(), 2);
        assert_eq!(chosen.sample_rate(), cpal::SampleRate(48_000));
        assert_eq!(chosen.sample_format(), cpal::SampleFormat::F32);

        assert_eq!(prioritized_output_device_rank("pipewire"), Some(4));
        assert_eq!(prioritized_output_device_rank("pulse"), Some(3));
        assert!(prioritized_output_device_rank("hw:CARD=PCH,DEV=0").is_none());
    }

    fn test_hint(name: &str, desc: &str, direction: Option<alsa::Direction>) -> AudioDeviceHint {
        AudioDeviceHint {
            name: name.to_string(),
            desc: desc.to_string(),
            direction,
        }
    }

    #[test]
    fn test_is_usable_input_device_filtering() {
        use alsa::Direction;

        // Valid input devices
        assert!(is_usable_input_device(&test_hint(
            "pulse",
            "PulseAudio Sound Server",
            None
        )));
        assert!(is_usable_input_device(&test_hint(
            "pipewire",
            "PipeWire Sound Server",
            None
        )));
        assert!(is_usable_input_device(&test_hint(
            "default",
            "Default Audio Device",
            None
        )));
        assert!(is_usable_input_device(&test_hint(
            "default:CARD=PCH",
            "HDA Intel PCH, ALC1220 Analog\nDefault Audio Device",
            None
        )));
        assert!(is_usable_input_device(&test_hint(
            "default:CARD=U25773",
            "UGREEN 25773, USB Audio\nDefault Audio Device",
            Some(Direction::Capture)
        )));
        assert!(is_usable_input_device(&test_hint(
            "front:CARD=PCH,DEV=0",
            "HDA Intel PCH, ALC1220 Analog\nFront output / input",
            None
        )));

        // Output-only direction
        assert!(!is_usable_input_device(&test_hint(
            "anything",
            "Any device",
            Some(Direction::Playback)
        )));

        // Output descriptions
        assert!(!is_usable_input_device(&test_hint(
            "hdmi:CARD=HDMI,DEV=0",
            "HDA ATI HDMI, LG ULTRAFINE\nHDMI Audio Output",
            None
        )));
        assert!(!is_usable_input_device(&test_hint(
            "iec958:CARD=PCH,DEV=0",
            "HDA Intel PCH\nIEC958 (S/PDIF) Digital Audio Output",
            None
        )));
        assert!(!is_usable_input_device(&test_hint(
            "surround51:CARD=PCH,DEV=0",
            "5.1 Surround output to Front, Center, Rear and Subwoofer speakers",
            None
        )));
        assert!(!is_usable_input_device(&test_hint(
            "usbstream:CARD=PCH",
            "USB Stream Output",
            None
        )));

        // ALSA plugins & internal endpoints
        assert!(!is_usable_input_device(&test_hint(
            "null",
            "Discard all samples",
            None
        )));
        assert!(!is_usable_input_device(&test_hint(
            "samplerate",
            "Rate Converter Plugin",
            None
        )));
        assert!(!is_usable_input_device(&test_hint(
            "speexrate",
            "Rate Converter Plugin",
            None
        )));
        assert!(!is_usable_input_device(&test_hint(
            "lavrate",
            "Rate Converter Plugin",
            None
        )));
        assert!(!is_usable_input_device(&test_hint(
            "upmix",
            "Plugin for channel upmix",
            None
        )));
        assert!(!is_usable_input_device(&test_hint(
            "vdownmix",
            "Plugin for channel downmix",
            None
        )));
        assert!(!is_usable_input_device(&test_hint(
            "jack",
            "JACK Audio Connection Kit",
            None
        )));
        assert!(!is_usable_input_device(&test_hint(
            "oss",
            "Open Sound System",
            None
        )));

        // Duplicates
        assert!(!is_usable_input_device(&test_hint(
            "sysdefault:CARD=PCH",
            "Default Audio Device",
            None
        )));
    }

    #[test]
    fn test_find_audio_devices_only_returns_usable_inputs() {
        use alsa::Direction;
        let synthetic_hints = vec![
            test_hint("pulse", "PulseAudio Sound Server", None),
            test_hint("pipewire", "PipeWire Sound Server", None),
            test_hint(
                "default:CARD=PCH",
                "HDA Intel PCH, ALC1220 Analog\nDefault Audio Device",
                Some(Direction::Capture),
            ),
            test_hint(
                "front:CARD=PCH,DEV=0",
                "HDA Intel PCH, ALC1220 Analog\nFront output / input",
                None,
            ),
            test_hint(
                "sysdefault:CARD=PCH",
                "HDA Intel PCH\nDefault Audio Device",
                None,
            ),
            test_hint(
                "surround51:CARD=PCH,DEV=0",
                "5.1 Surround output to Front, Center, Rear and Subwoofer speakers",
                None,
            ),
            test_hint(
                "iec958:CARD=PCH,DEV=0",
                "HDA Intel PCH\nIEC958 (S/PDIF) Digital Audio Output",
                None,
            ),
            test_hint(
                "hdmi:CARD=HDMI,DEV=0",
                "HDA ATI HDMI\nHDMI Audio Output",
                None,
            ),
            test_hint("usbstream:CARD=PCH", "USB Stream Output", None),
            test_hint("null", "Discard all samples", None),
            test_hint("samplerate", "Rate Converter Plugin", None),
        ];

        let devices = filter_usable_audio_hints(synthetic_hints, |_| true);
        assert_eq!(devices.len(), 3);

        for (desc, name) in &devices {
            let n = name.to_lowercase();
            let d = desc.to_lowercase();

            assert!(
                !n.starts_with("surround"),
                "Surround output device listed: {}",
                name
            );
            assert!(
                !n.starts_with("iec958"),
                "IEC958 output device listed: {}",
                name
            );
            assert!(
                !n.starts_with("hdmi"),
                "HDMI output device listed: {}",
                name
            );
            assert!(
                !n.starts_with("usbstream"),
                "USBStream output device listed: {}",
                name
            );
            assert!(
                !n.starts_with("sysdefault"),
                "Duplicate sysdefault listed: {}",
                name
            );
            assert!(
                n != "null"
                    && n != "samplerate"
                    && n != "speexrate"
                    && n != "upmix"
                    && n != "vdownmix",
                "Plugin listed: {}",
                name
            );
            assert!(
                !d.contains("output to")
                    && !d.contains("digital audio output")
                    && !d.contains("hdmi audio output"),
                "Output-only description listed: {}",
                desc
            );
        }
    }

    #[test]
    fn shared_playback_coordinator_shares_single_stream_and_closes_when_idle() {
        let open_count = Arc::new(AtomicU64::new(0));
        let drop_count = Arc::new(AtomicU64::new(0));

        struct MockStream {
            drop_count: Arc<AtomicU64>,
        }
        impl Drop for MockStream {
            fn drop(&mut self) {
                self.drop_count.fetch_add(1, Ordering::SeqCst);
            }
        }

        let open_count_clone = Arc::clone(&open_count);
        let drop_count_clone = Arc::clone(&drop_count);
        let coord = spawn_playback_coordinator(Duration::from_millis(30), move || {
            let id = open_count_clone.fetch_add(1, Ordering::SeqCst) + 1;
            Ok((
                MockStream {
                    drop_count: Arc::clone(&drop_count_clone),
                },
                id,
            ))
        });

        // No stream is opened until the first caller acquires a guard
        assert_eq!(open_count.load(Ordering::SeqCst), 0);
        assert_eq!(drop_count.load(Ordering::SeqCst), 0);

        // First caller opens stream #1
        let (guard1, handle1) = coord.acquire().unwrap();
        assert_eq!(handle1, 1);
        assert_eq!(open_count.load(Ordering::SeqCst), 1);

        // Concurrent callers share stream #1 without opening a second stream
        let (guard2, handle2) = coord.acquire().unwrap();
        let (guard3, handle3) = coord.acquire().unwrap();
        assert_eq!(handle2, 1);
        assert_eq!(handle3, 1);
        assert_eq!(open_count.load(Ordering::SeqCst), 1);
        assert_eq!(drop_count.load(Ordering::SeqCst), 0);

        // Dropping two of the three guards leaves stream #1 open
        drop(guard2);
        drop(guard3);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(drop_count.load(Ordering::SeqCst), 0);

        // Dropping the last guard and re-acquiring within the idle grace window reuses stream #1
        drop(guard1);
        let (guard_reused, handle_reused) = coord.acquire().unwrap();
        assert_eq!(handle_reused, 1);
        assert_eq!(open_count.load(Ordering::SeqCst), 1);
        assert_eq!(drop_count.load(Ordering::SeqCst), 0);

        // Dropping the last guard and waiting past the idle timeout closes stream #1
        drop(guard_reused);
        let deadline = Instant::now() + Duration::from_millis(500);
        while drop_count.load(Ordering::SeqCst) < 1 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(drop_count.load(Ordering::SeqCst), 1);

        // Acquiring again after idle close opens stream #2
        let (guard_new, handle_new) = coord.acquire().unwrap();
        assert_eq!(handle_new, 2);
        assert_eq!(open_count.load(Ordering::SeqCst), 2);
        drop(guard_new);
    }

    #[test]
    fn shared_playback_coordinator_propagates_open_failure_and_recovers() {
        let attempts = Arc::new(AtomicU64::new(0));
        let attempts_clone = Arc::clone(&attempts);

        let coord = spawn_playback_coordinator(Duration::from_millis(20), move || {
            let n = attempts_clone.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 1 {
                Err(anyhow!("Simulated ALSA device busy"))
            } else {
                Ok(((), n))
            }
        });

        let err = coord.acquire().err().expect("First attempt should fail");
        assert!(err.to_string().contains("Simulated ALSA device busy"));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        // Subsequent acquisition succeeds cleanly
        let (_guard, handle) = coord.acquire().unwrap();
        assert_eq!(handle, 2);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn dbfs_and_vu_helpers_align_across_scale() {
        assert_eq!(linear_peak_to_dbfs(0.0), -100.0);
        assert_eq!(linear_peak_to_dbfs(f32::NAN), -100.0);
        assert!((linear_peak_to_dbfs(1.0) - 0.0).abs() < 1e-5);
        assert!((linear_peak_to_dbfs(0.5) - (-6.0206)).abs() < 1e-3);
        assert!((linear_peak_to_dbfs(0.1) - (-20.0)).abs() < 1e-4);

        assert_eq!(dbfs_to_vu_level(-100.0), 0.0);
        assert_eq!(dbfs_to_vu_level(-60.0), 0.0);
        assert!((dbfs_to_vu_level(-20.0) - (40.0 / 60.0)).abs() < 1e-6);
        assert!((dbfs_to_vu_level(-9.0) - (51.0 / 60.0)).abs() < 1e-6);
        assert_eq!(dbfs_to_vu_level(0.0), 1.0);
        assert_eq!(dbfs_to_vu_level(6.0), 1.0);
        assert_eq!(dbfs_to_vu_level(f32::NAN), 0.0);
    }
}
