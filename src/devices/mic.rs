use anyhow::{Context, Result};
use crossbeam_channel::TryRecvError;
use rodio::Source;
use rtrb::{Consumer, Producer, RingBuffer};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::MicConfig;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateState {
    Closed,
    Opening,
    Open,
    Holding,
    Closing,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NoiseGateParams {
    pub close_threshold_db: f32,
    pub open_threshold_db: f32,
    pub attack_time_ms: f32,
    pub hold_time_ms: f32,
    pub release_time_ms: f32,
}

fn db_to_gate_linear(db: f32) -> f32 {
    if db <= -120.0 {
        0.0
    } else {
        10.0f32.powf(db / 20.0)
    }
}

fn ms_to_ramp_step(time_ms: f32, sample_rate: f32) -> f32 {
    let samples = (time_ms * 0.001 * sample_rate).max(0.0);
    if samples > 0.0 {
        1.0 / samples
    } else {
        1.0
    }
}

#[derive(Clone, Debug)]
pub struct NoiseGateFilter {
    state: GateState,
    gain: f32,
    hold_countdown: usize,
    sample_rate: f32,
    params: Option<NoiseGateParams>,
    close_threshold_linear: f32,
    open_threshold_linear: f32,
    attack_step: f32,
    release_step: f32,
    hold_total_samples: usize,
}

impl NoiseGateFilter {
    pub fn new(sample_rate: f32) -> Self {
        let mut filter = Self {
            state: GateState::Closed,
            gain: 0.0,
            hold_countdown: 0,
            sample_rate,
            params: None,
            close_threshold_linear: 0.0,
            open_threshold_linear: 0.0,
            attack_step: 1.0,
            release_step: 1.0,
            hold_total_samples: 0,
        };
        filter.update_params(NoiseGateParams {
            close_threshold_db: -52.0,
            open_threshold_db: -42.0,
            attack_time_ms: 5.0,
            hold_time_ms: 200.0,
            release_time_ms: 120.0,
        });
        filter
    }

    #[inline]
    pub fn update_params(&mut self, params: NoiseGateParams) {
        if self.params == Some(params) {
            return;
        }
        self.params = Some(params);
        self.close_threshold_linear = db_to_gate_linear(params.close_threshold_db);
        self.open_threshold_linear = db_to_gate_linear(params.open_threshold_db);
        self.attack_step = ms_to_ramp_step(params.attack_time_ms, self.sample_rate);
        self.release_step = ms_to_ramp_step(params.release_time_ms, self.sample_rate);
        self.hold_total_samples =
            (params.hold_time_ms * 0.001 * self.sample_rate).max(0.0) as usize;
    }

    #[inline]
    fn step_opening(&mut self) {
        self.state = GateState::Opening;
        self.gain = (self.gain + self.attack_step).min(1.0);
        if self.gain >= 1.0 {
            self.state = GateState::Open;
        }
    }

    #[inline]
    fn step_closing(&mut self) {
        self.state = GateState::Closing;
        self.gain = (self.gain - self.release_step).max(0.0);
        if self.gain <= 0.0 {
            self.state = GateState::Closed;
        }
    }

    #[inline]
    fn handle_above_open_threshold(&mut self) {
        if self.gain >= 1.0 {
            self.state = GateState::Open;
            self.gain = 1.0;
        } else {
            self.step_opening();
        }
        self.hold_countdown = self.hold_total_samples;
    }

    #[inline]
    fn handle_open_or_holding(&mut self, level: f32) {
        if level >= self.close_threshold_linear {
            self.state = GateState::Open;
            self.gain = 1.0;
            self.hold_countdown = self.hold_total_samples;
            return;
        }
        self.state = GateState::Holding;
        if self.hold_countdown > 0 {
            self.hold_countdown -= 1;
            self.gain = 1.0;
        } else {
            self.step_closing();
        }
    }

    #[inline]
    pub fn compute_gain(&mut self, peak_level: f32) -> f32 {
        let level = peak_level.abs();
        // Gate state machine with hysteresis using precomputed linear thresholds
        if level >= self.open_threshold_linear {
            self.handle_above_open_threshold();
        } else {
            match self.state {
                GateState::Open | GateState::Holding => self.handle_open_or_holding(level),
                GateState::Closing => self.step_closing(),
                GateState::Opening => self.step_opening(),
                GateState::Closed => self.gain = 0.0,
            }
        }
        self.gain
    }

    #[cfg(test)]
    #[inline]
    pub fn process_sample(&mut self, sample: f32, params: NoiseGateParams) -> f32 {
        self.update_params(params);
        sample * self.compute_gain(sample.abs())
    }
}

#[cfg(test)]
#[derive(Clone, Debug, Default)]
pub struct GainFilter {}

#[cfg(test)]
impl GainFilter {
    #[inline]
    pub fn process_sample(sample: f32, gain_db: f32) -> f32 {
        let linear = 10.0f32.powf(gain_db / 20.0);
        sample * linear
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompressorParams {
    pub ratio: f32,
    pub threshold_db: f32,
    pub attack_time_ms: f32,
    pub release_time_ms: f32,
    pub output_gain_db: f32,
}

#[derive(Clone, Debug)]
pub struct CompressorFilter {
    env: f32,
    sample_rate: f32,
    params: Option<CompressorParams>,
    threshold_linear: f32,
    slope_exp: f32,
    attack_coeff: f32,
    release_coeff: f32,
    makeup_linear: f32,
}

impl CompressorFilter {
    pub fn new(sample_rate: f32) -> Self {
        let mut filter = Self {
            env: 0.0,
            sample_rate,
            params: None,
            threshold_linear: 1.0,
            slope_exp: 0.0,
            attack_coeff: 0.0,
            release_coeff: 0.0,
            makeup_linear: 1.0,
        };
        filter.update_params(CompressorParams {
            ratio: 4.0,
            threshold_db: -18.0,
            attack_time_ms: 5.0,
            release_time_ms: 80.0,
            output_gain_db: 0.0,
        });
        filter
    }

    #[inline]
    pub fn update_params(&mut self, params: CompressorParams) {
        if self.params == Some(params) {
            return;
        }
        self.params = Some(params);

        let attack_sec = (params.attack_time_ms.max(0.1) * 0.001).max(1.0 / self.sample_rate);
        let release_sec = (params.release_time_ms.max(1.0) * 0.001).max(1.0 / self.sample_rate);

        self.attack_coeff = (-1.0 / (attack_sec * self.sample_rate)).exp();
        self.release_coeff = (-1.0 / (release_sec * self.sample_rate)).exp();
        self.threshold_linear = 10.0f32.powf(params.threshold_db / 20.0);
        let ratio_clamped = params.ratio.max(1.0);
        self.slope_exp = (1.0 / ratio_clamped) - 1.0;
        self.makeup_linear = 10.0f32.powf(params.output_gain_db / 20.0);
    }

    #[inline]
    pub fn compute_gain(&mut self, peak_level: f32) -> f32 {
        let level = peak_level.abs();
        if level > self.env {
            self.env = self.attack_coeff * self.env + (1.0 - self.attack_coeff) * level;
        } else {
            self.env = self.release_coeff * self.env + (1.0 - self.release_coeff) * level;
        }

        let env_safe = self.env.max(1e-6);
        let gain_reduction_linear = if env_safe > self.threshold_linear {
            (env_safe / self.threshold_linear).powf(self.slope_exp)
        } else {
            1.0
        };

        gain_reduction_linear * self.makeup_linear
    }

    #[cfg(test)]
    #[inline]
    pub fn process_sample(&mut self, sample: f32, params: CompressorParams) -> f32 {
        self.update_params(params);
        sample * self.compute_gain(sample.abs())
    }
}

pub struct MicDspPipeline {
    sample_rate_hz: u32,
    gate: NoiseGateFilter,
    pre_denoiser: Option<crate::devices::dsp_filter::RnnoiseStream>,
    pre_denoiser_active: bool,
    vc_bridge: Option<crate::devices::voice_changer::worker::VoiceChangerBridge>,
    vc_telemetry: Arc<crate::devices::voice_changer::VoiceChangerTelemetry>,
    compressor: CompressorFilter,
}

impl MicDspPipeline {
    #[cfg(test)]
    pub fn new(sample_rate: f32) -> Self {
        Self::with_telemetry(
            sample_rate,
            Arc::new(crate::devices::voice_changer::VoiceChangerTelemetry::new()),
        )
    }

    pub fn with_telemetry(
        sample_rate: f32,
        vc_telemetry: Arc<crate::devices::voice_changer::VoiceChangerTelemetry>,
    ) -> Self {
        Self {
            sample_rate_hz: sample_rate.round().max(8000.0) as u32,
            gate: NoiseGateFilter::new(sample_rate),
            pre_denoiser: None,
            pre_denoiser_active: false,
            vc_bridge: None,
            vc_telemetry,
            compressor: CompressorFilter::new(sample_rate),
        }
    }

    /// Returns current algorithmic lookahead/chunk delay in frames at capture sample rate
    /// (`0` when Voice Changer is disabled).
    pub fn voice_changer_delay_frames(&self) -> i64 {
        let Some(bridge) = &self.vc_bridge else {
            return 0;
        };
        let rnnoise_delay = if self.pre_denoiser_active {
            crate::devices::dsp_filter::RnnoiseStream::FRAME_SIZE as i64
        } else {
            0
        };
        bridge.delay_frames() as i64 + rnnoise_delay
    }

    fn sync_filter_params(&mut self, config: &MicConfig) {
        if config.noise_gate.enabled {
            self.gate.update_params(NoiseGateParams {
                close_threshold_db: config.noise_gate.close_threshold_db,
                open_threshold_db: config.noise_gate.open_threshold_db,
                attack_time_ms: config.noise_gate.attack_time_ms,
                hold_time_ms: config.noise_gate.hold_time_ms,
                release_time_ms: config.noise_gate.release_time_ms,
            });
        }
        if config.compressor.enabled {
            self.compressor.update_params(CompressorParams {
                ratio: config.compressor.ratio,
                threshold_db: config.compressor.threshold_db,
                attack_time_ms: config.compressor.attack_time_ms,
                release_time_ms: config.compressor.release_time_ms,
                output_gain_db: config.compressor.output_gain_db,
            });
        }
    }

    fn apply_noise_gate(&mut self, samples: &mut [f32], num_ch: usize) {
        for frame in samples.chunks_exact_mut(num_ch) {
            let frame_max = frame.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
            let gate_gain = self.gate.compute_gain(frame_max);
            for s in frame.iter_mut() {
                *s *= gate_gain;
            }
        }
    }

    fn apply_pre_denoiser(&mut self, samples: &mut [f32], num_ch: usize, config: &MicConfig) {
        if config.voice_changer.enabled && config.voice_changer.current.pre_denoise {
            let denoiser = self.pre_denoiser.get_or_insert_with(|| {
                crate::devices::dsp_filter::RnnoiseStream::with_buffer_size(1024)
            });
            denoiser.process_interleaved(samples, num_ch);
            self.pre_denoiser_active = true;
            return;
        }
        self.pre_denoiser_active = false;
        if !config.voice_changer.enabled {
            self.pre_denoiser = None;
        }
    }

    fn apply_voice_changer(&mut self, samples: &mut [f32], num_ch: usize, config: &MicConfig) {
        if config.voice_changer.enabled {
            let bridge = self.vc_bridge.get_or_insert_with(|| {
                crate::devices::voice_changer::worker::VoiceChangerBridge::spawn(
                    self.sample_rate_hz,
                    &config.voice_changer,
                    Arc::clone(&self.vc_telemetry),
                )
            });
            bridge.process_interleaved(samples, num_ch, &config.voice_changer);
        } else if self.vc_bridge.is_some() {
            self.vc_bridge = None;
        }
    }

    fn apply_post_dynamics(&mut self, samples: &mut [f32], num_ch: usize, config: &MicConfig) {
        let vol = config.volume.clamp(0.0, 2.0);
        for frame in samples.chunks_exact_mut(num_ch) {
            if config.compressor.enabled {
                let gated_gain_max = frame.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
                let comp_gain = self.compressor.compute_gain(gated_gain_max);
                for s in frame.iter_mut() {
                    *s *= comp_gain;
                }
            }
            // Kept within full scale so the mic can never overdrive the replay mix or monitor output
            for s in frame.iter_mut() {
                *s = (*s * vol).clamp(-1.0, 1.0);
            }
        }
    }

    /// Process interleaved audio samples through the pipeline in order:
    /// Raw Input -> Noise Gate -> [Optional Pre-Denoise] -> Gain -> [Optional Voice Changer] -> Compressor -> Master Volume
    pub fn process_interleaved(
        &mut self,
        samples: &mut [f32],
        channels: usize,
        config: &MicConfig,
    ) {
        if samples.is_empty() {
            return;
        }
        let num_ch = channels.max(1);
        self.sync_filter_params(config);

        if config.noise_gate.enabled {
            self.apply_noise_gate(samples, num_ch);
        }
        self.apply_pre_denoiser(samples, num_ch, config);
        if config.gain.enabled {
            let gain_linear = 10.0f32.powf(config.gain.gain_db / 20.0);
            for s in samples.iter_mut() {
                *s *= gain_linear;
            }
        }
        self.apply_voice_changer(samples, num_ch, config);
        self.apply_post_dynamics(samples, num_ch, config);
    }
}

const MONITOR_BATCH_SAMPLES: usize = 512;

#[derive(Clone, Copy, Debug)]
struct MonitorAudioFormat {
    channels: u16,
    sample_rate: u32,
}

struct MicMonitorSourceParams {
    consumer: Consumer<f32>,
    stop: Arc<AtomicBool>,
    source_stop: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    volume_bits: Arc<AtomicU32>,
    format: MonitorAudioFormat,
}

/// Source for Rodio monitor playback reading from an rtrb lock-free ring buffer.
struct MicMonitorSource {
    consumer: Consumer<f32>,
    read_buf: [f32; MONITOR_BATCH_SAMPLES],
    read_pos: usize,
    read_len: usize,
    stop: Arc<AtomicBool>,
    source_stop: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    volume_bits: Arc<AtomicU32>,
    format: MonitorAudioFormat,
}

impl MicMonitorSource {
    fn new(params: MicMonitorSourceParams) -> Self {
        Self {
            consumer: params.consumer,
            read_buf: [0.0; MONITOR_BATCH_SAMPLES],
            read_pos: 0,
            read_len: 0,
            stop: params.stop,
            source_stop: params.source_stop,
            muted: params.muted,
            volume_bits: params.volume_bits,
            format: params.format,
        }
    }

    #[inline]
    fn scale_sample(&self, sample: f32) -> f32 {
        if self.muted.load(Ordering::Relaxed) {
            0.0
        } else {
            sample * f32::from_bits(self.volume_bits.load(Ordering::Relaxed))
        }
    }

    fn try_refill_batch(&mut self) -> bool {
        let available_even = (self.consumer.slots() & !1).min(MONITOR_BATCH_SAMPLES);
        if available_even < 2 {
            return false;
        }
        let Ok(chunk) = self.consumer.read_chunk(available_even) else {
            return false;
        };
        let (first, second) = chunk.as_slices();
        let first_len = first.len();
        let second_len = second.len();
        self.read_buf[..first_len].copy_from_slice(first);
        if second_len > 0 {
            self.read_buf[first_len..first_len + second_len].copy_from_slice(second);
        }
        chunk.commit_all();
        self.read_len = first_len + second_len;
        self.read_pos = 1;
        true
    }

    fn emit_silent_pair(&mut self) -> f32 {
        // Underrun: emit an intact silent stereo pair so L/R channel phase never shifts.
        self.read_buf[0] = 0.0;
        self.read_buf[1] = 0.0;
        self.read_len = 2;
        self.read_pos = 1;
        0.0
    }
}

impl Iterator for MicMonitorSource {
    type Item = f32;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.read_pos < self.read_len {
            let sample = self.read_buf[self.read_pos];
            self.read_pos += 1;
            return Some(self.scale_sample(sample));
        }
        self.read_pos = 0;
        self.read_len = 0;

        if self.stop.load(Ordering::Relaxed) || self.source_stop.load(Ordering::Relaxed) {
            return None;
        }
        if self.try_refill_batch() {
            return Some(self.scale_sample(self.read_buf[0]));
        }
        if self.consumer.is_abandoned() {
            return None;
        }
        Some(self.emit_silent_pair())
    }
}

impl Source for MicMonitorSource {
    #[inline]
    fn current_frame_len(&self) -> Option<usize> {
        None
    }

    #[inline]
    fn channels(&self) -> u16 {
        self.format.channels
    }

    #[inline]
    fn sample_rate(&self) -> u32 {
        self.format.sample_rate
    }

    #[inline]
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

#[inline]
fn push_stereo_pair(prod: &mut Producer<f32>, left: f32, right: f32) {
    if prod.slots() >= 2 {
        let _ = prod.push(left);
        let _ = prod.push(right);
    }
}

#[derive(Default)]
struct MonitorResampler {
    phase: f64,
    prev_frame: [f32; 2],
}

impl MonitorResampler {
    fn reset(&mut self) {
        self.phase = 0.0;
        self.prev_frame = [0.0; 2];
    }

    fn push_passthrough(&mut self, prod: &mut Producer<f32>, active_buf: &[f32], ch: usize) {
        if ch == 1 {
            for &s in active_buf {
                push_stereo_pair(prod, s, s);
            }
            if let Some(&last) = active_buf.last() {
                self.prev_frame = [last, last];
            }
            return;
        }
        for frame in active_buf.chunks_exact(ch) {
            push_stereo_pair(prod, frame[0], frame[1]);
        }
        if let Some(last) = active_buf.chunks_exact(ch).last() {
            self.prev_frame = [last[0], last[1]];
        }
    }

    fn push_resampled(
        &mut self,
        prod: &mut Producer<f32>,
        active_buf: &[f32],
        format: MonitorAudioFormat,
    ) {
        let ch = format.channels.max(1) as usize;
        let step = format.sample_rate as f64 / 48000.0;
        for frame in active_buf.chunks_exact(ch) {
            let curr = if ch == 1 {
                [frame[0], frame[0]]
            } else {
                [frame[0], frame[1]]
            };
            while self.phase <= 1.0 {
                let t = self.phase as f32;
                let l = self.prev_frame[0] + (curr[0] - self.prev_frame[0]) * t;
                let r = self.prev_frame[1] + (curr[1] - self.prev_frame[1]) * t;
                push_stereo_pair(prod, l, r);
                self.phase += step;
            }
            self.phase -= 1.0;
            self.prev_frame = curr;
        }
    }

    fn push_stereo(
        &mut self,
        prod: &mut Producer<f32>,
        active_buf: &[f32],
        format: MonitorAudioFormat,
    ) {
        let ch = format.channels.max(1) as usize;
        if format.sample_rate == 48000 || format.sample_rate == 0 {
            self.push_passthrough(prod, active_buf, ch);
        } else {
            self.push_resampled(prod, active_buf, format);
        }
    }
}

struct MonitorPlayback {
    _guard: crate::devices::audio::SharedPlaybackGuard,
    _handle: rodio::OutputStreamHandle,
    source_stop: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
}

impl Drop for MonitorPlayback {
    fn drop(&mut self) {
        self.source_stop.store(true, Ordering::Relaxed);
    }
}

type MonitorInitResult = Result<(MonitorPlayback, Producer<f32>)>;
type PendingMonitorInitRx = crossbeam_channel::Receiver<MonitorInitResult>;

pub struct MicLevelMeterHandles {
    pub current_level_db: Arc<AtomicU32>,
    pub peak_level_db: Arc<AtomicU32>,
    pub is_clipping: Arc<AtomicBool>,
}

pub struct MicStreamParams {
    pub device_name: String,
    pub initial_config: MicConfig,
    pub meter: MicLevelMeterHandles,
    pub vc_telemetry: Arc<crate::devices::voice_changer::VoiceChangerTelemetry>,
    pub replay: Arc<crate::replay::AudioTap>,
}

pub struct MicStreamHandle {
    pub device_name: String,
    pub stop: Arc<AtomicBool>,
    pub thread: Option<thread::JoinHandle<()>>,
    pub config: Arc<RwLock<MicConfig>>,
    monitor_guard: Arc<std::sync::Mutex<Option<MonitorPlayback>>>,
}

#[cfg(test)]
impl MicStreamHandle {
    pub(crate) fn mock_for_test() -> Self {
        Self {
            device_name: "test-mic".to_string(),
            stop: Arc::new(AtomicBool::new(true)),
            thread: None,
            config: Arc::new(RwLock::new(MicConfig::default())),
            monitor_guard: Arc::new(std::sync::Mutex::new(None)),
        }
    }
}

fn reap_mic_capture_thread(handle: thread::JoinHandle<()>) {
    if handle.is_finished() {
        if let Err(error) = handle.join() {
            tracing::warn!("Mic capture thread join failed: {:?}", error);
        }
        return;
    }

    // ALSA and audio driver calls can occasionally fail to return promptly.
    // Never make GUI or process shutdown wait on them.
    if let Err(error) = thread::Builder::new()
        .name("mic-capture-reaper".to_string())
        .spawn(move || {
            if let Err(error) = handle.join() {
                tracing::warn!("Mic capture thread join failed: {:?}", error);
            }
        })
    {
        tracing::warn!("Could not start mic capture reaper: {}", error);
    }
}

impl Drop for MicStreamHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut guard) = self.monitor_guard.lock() {
            *guard = None;
        }
        if let Some(handle) = self.thread.take() {
            reap_mic_capture_thread(handle);
        }
    }
}

fn try_open_initial_monitor(
    enabled: bool,
    stop: &Arc<AtomicBool>,
) -> (Option<MonitorPlayback>, Option<Producer<f32>>) {
    if !enabled {
        return (None, None);
    }
    match initialize_monitor_playback(stop) {
        Ok((playback, prod)) => (Some(playback), Some(prod)),
        Err(e) => {
            tracing::warn!("Failed to initialize mic monitor audio output: {}", e);
            (None, None)
        }
    }
}

pub fn start_mic_stream(params: MicStreamParams) -> Result<MicStreamHandle> {
    let stop = Arc::new(AtomicBool::new(false));
    let (monitor_output, monitor_producer) =
        try_open_initial_monitor(params.initial_config.monitor, &stop);
    let monitor_guard = Arc::new(std::sync::Mutex::new(monitor_output));
    let config = Arc::new(RwLock::new(params.initial_config));
    let device_name = params.device_name;

    let worker_ctx = MicWorkerContext {
        device_name: device_name.clone(),
        stop: Arc::clone(&stop),
        config: Arc::clone(&config),
        meter: params.meter,
        vc_telemetry: params.vc_telemetry,
        replay: params.replay,
    };
    let monitor_bridge = MonitorBridge::new(Arc::clone(&monitor_guard), monitor_producer);

    let thread = thread::Builder::new()
        .name("michadame-mic-capture".to_string())
        .spawn(move || run_mic_capture_worker(worker_ctx, monitor_bridge))
        .context("Failed to spawn mic capture thread")?;

    Ok(MicStreamHandle {
        device_name,
        stop,
        thread: Some(thread),
        config,
        monitor_guard,
    })
}

fn initialize_monitor_playback(stop: &Arc<AtomicBool>) -> MonitorInitResult {
    let (guard, handle) = crate::devices::audio::initialize_rodio_playback()?;

    // 48 kHz stereo ring buffer (~150 ms capacity)
    let ring_size = (48000.0 * 2.0 * 0.15) as usize;
    let (producer, consumer) = RingBuffer::<f32>::new(ring_size);
    let source_stop = Arc::new(AtomicBool::new(false));
    let muted = Arc::new(AtomicBool::new(false));
    let volume_bits = Arc::new(AtomicU32::new(1.0f32.to_bits()));

    let source = MicMonitorSource::new(MicMonitorSourceParams {
        consumer,
        stop: Arc::clone(stop),
        source_stop: Arc::clone(&source_stop),
        muted: Arc::clone(&muted),
        volume_bits,
        format: MonitorAudioFormat {
            channels: 2,
            sample_rate: 48000,
        },
    });
    handle
        .play_raw(source)
        .context("Failed to start monitor rodio raw stream")?;

    Ok((
        MonitorPlayback {
            _guard: guard,
            _handle: handle,
            source_stop,
            muted,
        },
        producer,
    ))
}

fn sleep_until_reconnect(stop: &Arc<AtomicBool>) {
    let deadline = Instant::now() + Duration::from_millis(500);
    while Instant::now() < deadline {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MicSampleFormat {
    F32LE,
    S32LE,
    S16LE,
}

impl MicSampleFormat {
    fn label(self) -> &'static str {
        match self {
            Self::F32LE => "F32LE",
            Self::S32LE => "S32LE",
            Self::S16LE => "S16LE",
        }
    }
}

struct OpenedMicCapture {
    pcm: alsa::pcm::PCM,
    format: MicSampleFormat,
    rate: u32,
    channels: u16,
    period_frames: u32,
}

fn negotiate_mic_sample_format(hwp: &alsa::pcm::HwParams<'_>) -> Option<MicSampleFormat> {
    use alsa::pcm::Format;
    if hwp.set_format(Format::FloatLE).is_ok() {
        Some(MicSampleFormat::F32LE)
    } else if hwp.set_format(Format::S32LE).is_ok() {
        Some(MicSampleFormat::S32LE)
    } else if hwp.set_format(Format::S16LE).is_ok() {
        Some(MicSampleFormat::S16LE)
    } else {
        None
    }
}

fn open_mic_pcm(device_name: &str) -> Result<OpenedMicCapture> {
    use alsa::pcm::{Access, HwParams, PCM};
    use alsa::Direction;

    let pcm = PCM::new(device_name, Direction::Capture, true)
        .with_context(|| format!("Could not open mic device {device_name}"))?;
    let hwp = HwParams::any(&pcm).context("Mic HwParams::any failed")?;
    hwp.set_access(Access::RWInterleaved)
        .context("Mic set_access failed")?;
    let format = negotiate_mic_sample_format(&hwp)
        .context("Mic device supports neither FloatLE, S32LE, nor S16LE")?;
    let rate = hwp
        .set_rate_near(48000, alsa::ValueOr::Nearest)
        .context("Mic set_rate_near failed")?;
    let channels = hwp
        .set_channels_near(1)
        .context("Mic set_channels_near failed")? as u16;
    let period_frames = (rate / 100).clamp(128, 1024);
    let _ = hwp.set_period_size_near(period_frames as alsa::pcm::Frames, alsa::ValueOr::Nearest);
    pcm.hw_params(&hwp).context("Mic hw_params failed")?;
    drop(hwp);

    Ok(OpenedMicCapture {
        pcm,
        format,
        rate,
        channels,
        period_frames,
    })
}

struct MicReadBuffers {
    f32_buf: Vec<f32>,
    i32_buf: Vec<i32>,
    i16_buf: Vec<i16>,
}

impl MicReadBuffers {
    fn new(format: MicSampleFormat, sample_count: usize) -> Self {
        Self {
            f32_buf: vec![0.0f32; sample_count],
            i32_buf: vec![
                0i32;
                if format == MicSampleFormat::S32LE {
                    sample_count
                } else {
                    0
                }
            ],
            i16_buf: vec![
                0i16;
                if format == MicSampleFormat::S16LE {
                    sample_count
                } else {
                    0
                }
            ],
        }
    }

    fn read_s32_into_f32(
        &mut self,
        pcm: &alsa::pcm::PCM,
        channels: usize,
    ) -> Option<std::result::Result<usize, alsa::Error>> {
        let io = pcm.io_i32().ok()?;
        let frames = match io.readi(&mut self.i32_buf) {
            Ok(frames) => frames,
            Err(e) => return Some(Err(e)),
        };
        let count = frames * channels;
        for (out, &inp) in self.f32_buf.iter_mut().zip(&self.i32_buf[..count]) {
            *out = (inp as f64 / 2_147_483_648.0) as f32;
        }
        Some(Ok(frames))
    }

    fn read_s16_into_f32(
        &mut self,
        pcm: &alsa::pcm::PCM,
        channels: usize,
    ) -> Option<std::result::Result<usize, alsa::Error>> {
        let io = pcm.io_i16().ok()?;
        let frames = match io.readi(&mut self.i16_buf) {
            Ok(frames) => frames,
            Err(e) => return Some(Err(e)),
        };
        let count = frames * channels;
        for (out, &inp) in self.f32_buf.iter_mut().zip(&self.i16_buf[..count]) {
            *out = (inp as f32) / 32768.0;
        }
        Some(Ok(frames))
    }

    fn read_into_f32(
        &mut self,
        pcm: &alsa::pcm::PCM,
        format: MicSampleFormat,
        channels: usize,
    ) -> Option<std::result::Result<usize, alsa::Error>> {
        match format {
            MicSampleFormat::F32LE => pcm.io_f32().ok().map(|io| io.readi(&mut self.f32_buf)),
            MicSampleFormat::S32LE => self.read_s32_into_f32(pcm, channels),
            MicSampleFormat::S16LE => self.read_s16_into_f32(pcm, channels),
        }
    }
}

struct MicMeterState {
    last_peak_instant: Instant,
    current_peak_val: f32,
}

impl MicMeterState {
    fn new() -> Self {
        Self {
            last_peak_instant: Instant::now(),
            current_peak_val: -100.0,
        }
    }

    fn update(&mut self, samples: &[f32], handles: &MicLevelMeterHandles) {
        let max_abs = samples.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
        let cur_db = crate::devices::audio::linear_peak_to_dbfs(max_abs);
        handles
            .current_level_db
            .store(cur_db.to_bits(), Ordering::Relaxed);

        // Peak hold decay: hold for 1.2s, then decay smoothly
        if cur_db > self.current_peak_val
            || self.last_peak_instant.elapsed() > Duration::from_millis(1200)
        {
            self.current_peak_val = cur_db;
            self.last_peak_instant = Instant::now();
        } else {
            self.current_peak_val = (self.current_peak_val - 0.3).max(-100.0);
        }
        handles
            .peak_level_db
            .store(self.current_peak_val.to_bits(), Ordering::Relaxed);
        handles
            .is_clipping
            .store(max_abs >= 0.999, Ordering::Relaxed);
    }

    fn clear_handles(handles: &MicLevelMeterHandles) {
        handles
            .current_level_db
            .store((-100.0f32).to_bits(), Ordering::Relaxed);
        handles
            .peak_level_db
            .store((-100.0f32).to_bits(), Ordering::Relaxed);
        handles.is_clipping.store(false, Ordering::Relaxed);
    }
}

struct MonitorBridge {
    guard: Arc<std::sync::Mutex<Option<MonitorPlayback>>>,
    producer: Option<Producer<f32>>,
    resampler: MonitorResampler,
    last_init_attempt: Option<Instant>,
    pending_init_rx: Option<PendingMonitorInitRx>,
}

impl MonitorBridge {
    fn new(
        guard: Arc<std::sync::Mutex<Option<MonitorPlayback>>>,
        producer: Option<Producer<f32>>,
    ) -> Self {
        Self {
            guard,
            producer,
            resampler: MonitorResampler::default(),
            last_init_attempt: None,
            pending_init_rx: None,
        }
    }

    fn install_playback(
        &mut self,
        playback: MonitorPlayback,
        prod: Producer<f32>,
        cfg: &MicConfig,
    ) {
        playback
            .muted
            .store(!cfg.enabled || !cfg.monitor, Ordering::Relaxed);
        if let Ok(mut guard) = self.guard.lock() {
            *guard = Some(playback);
        }
        self.producer = Some(prod);
        self.resampler.reset();
    }

    fn ensure_before_open(&mut self, cfg: &MicConfig, stop: &Arc<AtomicBool>) {
        if !cfg.monitor || self.producer.is_some() {
            return;
        }
        match initialize_monitor_playback(stop) {
            Ok((playback, prod)) => self.install_playback(playback, prod, cfg),
            Err(e) => tracing::warn!("Failed to initialize mic monitor audio output: {}", e),
        }
    }

    fn poll_pending_init(&mut self, cfg: &MicConfig) {
        let Some(recv_res) = self
            .pending_init_rx
            .as_ref()
            .map(crossbeam_channel::Receiver::try_recv)
        else {
            return;
        };
        match recv_res {
            Ok(Ok((playback, prod))) => {
                self.install_playback(playback, prod, cfg);
                self.pending_init_rx = None;
            }
            Ok(Err(e)) => {
                tracing::warn!("Failed to initialize mic monitor audio output: {}", e);
                self.pending_init_rx = None;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => self.pending_init_rx = None,
        }
    }

    fn maybe_spawn_async_init(&mut self, stop: &Arc<AtomicBool>) {
        if self.pending_init_rx.is_some() || self.producer.is_some() {
            return;
        }
        let should_attempt = self
            .last_init_attempt
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1));
        if !should_attempt {
            return;
        }
        self.last_init_attempt = Some(Instant::now());
        let (tx, rx) = crossbeam_channel::bounded(1);
        let stop_for_init = Arc::clone(stop);
        if thread::Builder::new()
            .name("michadame-mic-monitor-init".to_string())
            .spawn(move || {
                let _ = tx.send(initialize_monitor_playback(&stop_for_init));
            })
            .is_ok()
        {
            self.pending_init_rx = Some(rx);
        }
    }

    fn teardown(&mut self) {
        if self.producer.is_none() && self.pending_init_rx.is_none() {
            return;
        }
        self.pending_init_rx = None;
        self.producer = None;
        if let Ok(mut guard) = self.guard.lock() {
            *guard = None;
        }
        self.last_init_attempt = None;
    }

    fn sync_and_push(
        &mut self,
        samples: &[f32],
        format: MonitorAudioFormat,
        cfg: &MicConfig,
        stop: &Arc<AtomicBool>,
    ) {
        if !cfg.monitor {
            self.teardown();
            return;
        }
        self.poll_pending_init(cfg);
        self.maybe_spawn_async_init(stop);

        if let Ok(guard) = self.guard.try_lock() {
            if let Some(playback) = guard.as_ref() {
                playback
                    .muted
                    .store(!cfg.enabled || !cfg.monitor, Ordering::Relaxed);
            }
        }
        if let Some(prod) = self.producer.as_mut() {
            self.resampler.push_stereo(prod, samples, format);
        }
    }
}

struct MicWorkerContext {
    device_name: String,
    stop: Arc<AtomicBool>,
    config: Arc<RwLock<MicConfig>>,
    meter: MicLevelMeterHandles,
    vc_telemetry: Arc<crate::devices::voice_changer::VoiceChangerTelemetry>,
    replay: Arc<crate::replay::AudioTap>,
}

struct MicCaptureSession {
    capture: OpenedMicCapture,
    pipeline: MicDspPipeline,
    cfg: MicConfig,
    buffers: MicReadBuffers,
}

impl MicCaptureSession {
    fn new(capture: OpenedMicCapture, ctx: &MicWorkerContext) -> Self {
        let buffer_samples = capture.period_frames as usize * capture.channels as usize;
        let buffers = MicReadBuffers::new(capture.format, buffer_samples);
        let pipeline =
            MicDspPipeline::with_telemetry(capture.rate as f32, Arc::clone(&ctx.vc_telemetry));
        let cfg = ctx.config.read().map(|c| c.clone()).unwrap_or_default();
        Self {
            capture,
            pipeline,
            cfg,
            buffers,
        }
    }

    fn handle_captured_frames(
        &mut self,
        frames: usize,
        ctx: &MicWorkerContext,
        monitor: &mut MonitorBridge,
        meter_state: &mut MicMeterState,
    ) {
        // Never block on the UI thread's writer; keep the last snapshot.
        if let Ok(latest) = ctx.config.try_read() {
            self.cfg.clone_from(&latest);
        }
        let channels = self.capture.channels;
        let rate = self.capture.rate;
        let active_buf = &mut self.buffers.f32_buf[..frames * channels as usize];
        self.pipeline
            .process_interleaved(active_buf, channels as usize, &self.cfg);
        meter_state.update(active_buf, &ctx.meter);

        let format = MonitorAudioFormat {
            channels,
            sample_rate: rate,
        };
        monitor.sync_and_push(active_buf, format, &self.cfg, &ctx.stop);

        // Submit to replay buffer (compensating for ALSA hardware + Voice Changer algorithmic delay)
        if ctx.replay.is_enabled() {
            let delay = self.capture.pcm.delay().unwrap_or(0).max(0);
            let dsp_delay = self.pipeline.voice_changer_delay_frames();
            let at = crate::replay::now_us()
                - (delay + frames as i64 + dsp_delay) * 1_000_000 / rate as i64;
            ctx.replay.submit_mic(
                active_buf,
                crate::replay::AudioFormat { rate, channels },
                at,
            );
        }
    }

    fn step(
        &mut self,
        ctx: &MicWorkerContext,
        monitor: &mut MonitorBridge,
        meter_state: &mut MicMeterState,
    ) -> bool {
        let Some(read_res) = self.buffers.read_into_f32(
            &self.capture.pcm,
            self.capture.format,
            self.capture.channels as usize,
        ) else {
            return false;
        };
        match read_res {
            Ok(frames) if frames > 0 => {
                self.handle_captured_frames(frames, ctx, monitor, meter_state);
            }
            Ok(_) => {
                let _ = self.capture.pcm.wait(Some(20));
            }
            Err(err) => handle_mic_read_error(&self.capture.pcm, err),
        }
        true
    }
}

fn handle_mic_read_error(pcm: &alsa::pcm::PCM, err: alsa::Error) {
    if err.errno() != alsa::nix::errno::Errno::EAGAIN {
        let _ = pcm.try_recover(err, true);
    }
    let _ = pcm.wait(Some(20));
}

fn run_mic_capture_session(
    ctx: &MicWorkerContext,
    capture: OpenedMicCapture,
    monitor: &mut MonitorBridge,
    meter_state: &mut MicMeterState,
) {
    tracing::info!(
        "Mic capture started on '{}' ({} Hz, {} channels, format {})",
        ctx.device_name,
        capture.rate,
        capture.channels,
        capture.format.label()
    );
    let mut session = MicCaptureSession::new(capture, ctx);
    monitor.resampler.reset();
    monitor.last_init_attempt = None;
    monitor.pending_init_rx = None;

    while !ctx.stop.load(Ordering::Relaxed) {
        if !session.step(ctx, monitor, meter_state) {
            break;
        }
    }
}

fn run_mic_capture_worker(ctx: MicWorkerContext, mut monitor: MonitorBridge) {
    let mut meter_state = MicMeterState::new();
    while !ctx.stop.load(Ordering::Relaxed) {
        ctx.replay.mark_mic_discontinuity();
        // Ensure monitor playback is initialized BEFORE opening ALSA PCM so stream setup
        // never stalls active ALSA capture reads.
        let initial_cfg = ctx.config.read().map(|c| c.clone()).unwrap_or_default();
        monitor.ensure_before_open(&initial_cfg, &ctx.stop);

        match open_mic_pcm(&ctx.device_name) {
            Ok(capture) => run_mic_capture_session(&ctx, capture, &mut monitor, &mut meter_state),
            Err(e) => {
                tracing::warn!("{:#}; retrying...", e);
                sleep_until_reconnect(&ctx.stop);
            }
        }
    }
    MicMeterState::clear_handles(&ctx.meter);
    tracing::debug!("Mic capture thread stopped.");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gain_filter() {
        let sample = 0.5f32;
        let unity = GainFilter::process_sample(sample, 0.0);
        assert!((unity - 0.5).abs() < 1e-5);

        // +6.02 dB should approximately double amplitude
        let boosted = GainFilter::process_sample(sample, 6.0206);
        assert!((boosted - 1.0).abs() < 1e-3);

        // -6.02 dB should halve amplitude
        let attenuated = GainFilter::process_sample(sample, -6.0206);
        assert!((attenuated - 0.25).abs() < 1e-3);
    }

    #[test]
    fn test_noise_gate_attenuation_and_opening() {
        let fs = 48000.0;
        let mut gate = NoiseGateFilter::new(fs);
        let params = NoiseGateParams {
            close_threshold_db: -52.0,
            open_threshold_db: -42.0,
            attack_time_ms: 0.0,
            hold_time_ms: 400.0,
            release_time_ms: 0.0,
        };

        // Signal below close threshold (-52 dB = 0.0025 linear)
        // With input = 0.001 linear (~ -60 dB), gate should be closed (gain = 0.0)
        let quiet = 0.001;
        let out = gate.process_sample(quiet, params);
        assert_eq!(out, 0.0);
        assert_eq!(gate.state, GateState::Closed);

        // Signal above open threshold (-42 dB = 0.0079 linear)
        // With input = 0.1 linear (~ -20 dB), gate should open instantaneously (attack = 0ms)
        let loud = 0.1;
        let out_loud = gate.process_sample(loud, params);
        assert!((out_loud - loud).abs() < 1e-5);
        assert_eq!(gate.state, GateState::Open);

        // Signal drops below close threshold: should remain holding for 400ms (19200 samples)
        let _ = gate.process_sample(0.0001, params);
        assert_eq!(gate.state, GateState::Holding);
    }

    #[test]
    fn test_compressor_above_threshold() {
        let fs = 48000.0;
        let mut comp = CompressorFilter::new(fs);
        let params = CompressorParams {
            ratio: 4.0,
            threshold_db: -18.0,
            attack_time_ms: 1.0,
            release_time_ms: 50.0,
            output_gain_db: 0.0,
        };

        // Warm up compressor with a loud signal at 0 dB (1.0 amplitude)
        // Threshold is -18 dB, Ratio is 4:1, Output gain is 0 dB
        for _ in 0..4800 {
            comp.process_sample(1.0, params);
        }

        // Overshoot above -18 dB is 18 dB.
        // With 4:1 ratio, 18 dB overshoot is compressed to 18 / 4 = 4.5 dB.
        // Total level is -18 + 4.5 = -13.5 dB (linear ~ 0.211).
        let out = comp.process_sample(1.0, params);
        let out_db = 20.0 * out.log10();
        assert!(
            (out_db - (-13.5)).abs() < 1.0,
            "Expected ~ -13.5 dB, got {:.2}",
            out_db
        );
    }

    #[test]
    fn test_mic_dsp_pipeline_ordering() {
        let mut pipeline = MicDspPipeline::new(48000.0);
        let mut config = MicConfig::default();

        // 1. When mic quiet, noise gate gates it to 0.0
        let mut quiet_buf = vec![0.001; 64];
        pipeline.process_interleaved(&mut quiet_buf, 1, &config);
        assert_eq!(quiet_buf[0], 0.0);

        // 2. Disable noise gate, enable gain +6dB, master vol 1.0
        config.noise_gate.enabled = false;
        config.compressor.enabled = false;
        config.gain.enabled = true;
        config.gain.gain_db = 6.0206;
        config.volume = 1.0;

        let mut buf = vec![0.5; 64];
        pipeline.process_interleaved(&mut buf, 1, &config);
        assert!((buf[0] - 1.0).abs() < 1e-3);

        // 3. Test master volume scaling
        config.volume = 0.5;
        let mut buf2 = vec![0.5; 64];
        pipeline.process_interleaved(&mut buf2, 1, &config);
        assert!((buf2[0] - 0.5).abs() < 1e-3);
    }

    #[test]
    fn test_mic_monitor_stereo_alignment_and_resampling() {
        let stop = Arc::new(AtomicBool::new(false));
        let source_stop = Arc::new(AtomicBool::new(false));
        let muted = Arc::new(AtomicBool::new(false));
        let volume_bits = Arc::new(AtomicU32::new(1.0f32.to_bits()));
        let (mut prod, cons) = RingBuffer::<f32>::new(3); // Odd capacity (3 slots)
        let mut source = MicMonitorSource::new(MicMonitorSourceParams {
            consumer: cons,
            stop: Arc::clone(&stop),
            source_stop: Arc::clone(&source_stop),
            muted: Arc::clone(&muted),
            volume_bits: Arc::clone(&volume_bits),
            format: MonitorAudioFormat {
                channels: 2,
                sample_rate: 48000,
            },
        });
        assert_eq!(source.current_frame_len(), None);

        // Underrun emits a full (0.0, 0.0) stereo pair without shifting L/R phase.
        assert_eq!(source.next(), Some(0.0));
        // Even if a stereo pair arrives mid-underrun, read_buf finishes the silent pair first.
        let mut resampler = MonitorResampler::default();
        resampler.push_stereo(
            &mut prod,
            &[0.25, 0.75, 0.5, 0.9],
            MonitorAudioFormat {
                channels: 2,
                sample_rate: 48000,
            },
        );
        // Only 1 stereo pair fit in the 3-slot buffer (the second pair was rejected intact).
        assert_eq!(source.next(), Some(0.0));
        assert_eq!(source.next(), Some(0.25));
        assert_eq!(source.next(), Some(0.75));

        // Verify 24 kHz -> 48 kHz upsampling produces 2x stereo frames.
        let (mut prod2, mut cons2) = RingBuffer::<f32>::new(64);
        let mut resampler2 = MonitorResampler::default();
        resampler2.push_stereo(
            &mut prod2,
            &[1.0; 8],
            MonitorAudioFormat {
                channels: 1,
                sample_rate: 24000,
            },
        );
        let mut popped = Vec::new();
        while let Ok(s) = cons2.pop() {
            popped.push(s);
        }
        assert_eq!(popped.len() % 2, 0);
        assert!(popped.len() >= 16);
    }

    #[test]
    fn test_mic_monitor_batch_pop_volume_mute_and_stop() {
        let stop = Arc::new(AtomicBool::new(false));
        let source_stop = Arc::new(AtomicBool::new(false));
        let muted = Arc::new(AtomicBool::new(false));
        let volume_bits = Arc::new(AtomicU32::new(0.5f32.to_bits()));
        let (mut prod, cons) = RingBuffer::<f32>::new(2048);
        let mut source = MicMonitorSource::new(MicMonitorSourceParams {
            consumer: cons,
            stop: Arc::clone(&stop),
            source_stop: Arc::clone(&source_stop),
            muted: Arc::clone(&muted),
            volume_bits: Arc::clone(&volume_bits),
            format: MonitorAudioFormat {
                channels: 2,
                sample_rate: 48000,
            },
        });
        assert_eq!(source.current_frame_len(), None);

        // Push 1200 samples (600 stereo pairs) > MONITOR_BATCH_SAMPLES (512)
        for i in 0..1200 {
            prod.push((i % 2 + 1) as f32 * 0.2).unwrap(); // 0.2, 0.4, ...
        }

        // First sample triggers a 512-sample batch pop and scales by 0.5
        assert!((source.next().unwrap() - 0.1).abs() < 1e-6);
        assert_eq!(source.read_len, MONITOR_BATCH_SAMPLES);
        assert!((source.next().unwrap() - 0.2).abs() < 1e-6);

        // Mute atomically zeroes samples immediately even mid-batch
        muted.store(true, Ordering::Relaxed);
        assert_eq!(source.next(), Some(0.0));
        assert_eq!(source.next(), Some(0.0));
        muted.store(false, Ordering::Relaxed);

        // Drain the rest of the 1200 samples across multiple 512-sample batches
        for _ in 4..1200 {
            assert!(source.next().is_some());
        }

        // Stopping source_stop ends iteration cleanly with None
        source_stop.store(true, Ordering::Relaxed);
        assert_eq!(source.next(), None);
    }

    #[test]
    fn test_mic_dsp_voice_changer_bypass_and_delay_compensation() {
        let mut pipeline = MicDspPipeline::new(48_000.0);
        let mut config = MicConfig::default();
        config.noise_gate.enabled = false;
        config.gain.enabled = false;
        config.compressor.enabled = false;
        config.volume = 1.0;

        // Disabled -> zero delay and direct bypass
        assert_eq!(pipeline.voice_changer_delay_frames(), 0);
        let mut dry = vec![0.42f32; 128];
        pipeline.process_interleaved(&mut dry, 1, &config);
        assert!((dry[0] - 0.42).abs() < 1e-6);
        assert_eq!(pipeline.voice_changer_delay_frames(), 0);

        // Enabled with unready custom path -> reports nominal delay and passes delayed dry audio
        config.voice_changer.enabled = true;
        config.voice_changer.current.pre_denoise = false;
        config.voice_changer.current.chunk_ms = 60;
        config.voice_changer.current.dry_wet = 1.0;
        config.voice_changer.current.model_kind = crate::config::VoiceModelKind::CustomOnnx;
        config.voice_changer.current.custom_model_path =
            "/nonexistent/michadame_test_voice.onnx".to_string();

        let expected_vc_delay = crate::devices::voice_changer::worker::compute_nominal_delay_frames(
            crate::devices::voice_changer::worker::ChunkTiming {
                sample_rate_hz: 48_000,
                chunk_ms: 60,
            },
        );
        let total_test_frames = expected_vc_delay + 512;
        let mut signal: Vec<f32> = (0..total_test_frames)
            .map(|i| ((i as f32) * 0.05).sin() * 0.5)
            .collect();
        let orig = signal.clone();

        pipeline.process_interleaved(&mut signal, 1, &config);
        assert_eq!(
            pipeline.voice_changer_delay_frames(),
            expected_vc_delay as i64
        );
        // After `expected_vc_delay` frames, the phase-aligned dry fallback matches input
        for i in 0..256 {
            let got = signal[expected_vc_delay + i];
            let exp = orig[i];
            assert!(
                (got - exp).abs() < 1e-5,
                "Mismatch at delayed frame {i}: got {got}, expected {exp}"
            );
        }

        // Enabling pre_denoise adds RnnoiseStream::FRAME_SIZE (480) to delay compensation
        config.voice_changer.current.pre_denoise = true;
        let mut block = vec![0.1f32; 512];
        pipeline.process_interleaved(&mut block, 1, &config);
        assert_eq!(
            pipeline.voice_changer_delay_frames(),
            expected_vc_delay as i64 + crate::devices::dsp_filter::RnnoiseStream::FRAME_SIZE as i64
        );

        // Disabling tears down bridge and resets delay compensation to 0
        config.voice_changer.enabled = false;
        let mut tail = vec![0.25f32; 64];
        pipeline.process_interleaved(&mut tail, 1, &config);
        assert_eq!(pipeline.voice_changer_delay_frames(), 0);
        assert!(pipeline.vc_bridge.is_none());
        assert!((tail[0] - 0.25).abs() < 1e-6);
    }
}
