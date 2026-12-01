use crate::config::{VcExecutionProvider, VoiceChangerConfig, VoiceChangerPreset, VoiceModelKind};
use crate::devices::voice_changer::model_sync::{
    query_vc_install_status, resolve_voice_changer_directory,
};
use crate::devices::voice_changer::resampler::StreamingResampler;
use crate::devices::voice_changer::runner::{ExtractedFeatures, FeatureExtractor, VoiceVocoder};
use crate::devices::voice_changer::sola::{SolaConfig, SolaStitcher};
use crate::devices::voice_changer::{VoiceChangerStatus, VoiceChangerTelemetry};
use crossbeam_channel::{Receiver, RecvTimeoutError, SendTimeoutError, Sender};
use rtrb::{Consumer, Producer, RingBuffer};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const SOLA_OVERLAP_MS: f32 = 28.0;
const SOLA_SEARCH_MS: f32 = 12.0;
const RIGHT_MARGIN_MS: usize = 20;
const SILENCE_HANGOVER_CHUNKS: u32 = 3;

/// Audio stream timing parameters used to compute ring priming and acoustic delay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChunkTiming {
    pub sample_rate_hz: u32,
    pub chunk_ms: u32,
}

impl ChunkTiming {
    fn clamped_sr(self) -> u32 {
        self.sample_rate_hz.max(8_000)
    }

    fn chunk_frames(self) -> usize {
        ((self.clamped_sr() as usize * self.chunk_ms as usize) / 1000).max(160)
    }

    fn sola_config(self) -> SolaConfig {
        SolaConfig {
            sample_rate_hz: self.clamped_sr(),
            overlap_ms: SOLA_OVERLAP_MS,
            search_ms: SOLA_SEARCH_MS,
        }
    }
}

/// Ring-buffer pre-prime frames needed so 2-stage pipeline fill (`Stage 1 + Stage 2`)
/// on cold speech onset plus parallel steady-state chunks never underrun `out_cons`.
pub fn compute_ring_prime_frames(timing: ChunkTiming) -> usize {
    let sr = timing.clamped_sr() as usize;
    let chunk_frames = timing.chunk_frames();
    let cushion_frames = (chunk_frames * 2).max((sr * 145) / 1000);
    chunk_frames + cushion_frames
}

/// Total nominal acoustic delay (`ring_prime + right_margin + sola_delay`) used for
/// phase-aligned dry/wet mixing and Replay / Twitch / VTuber lip-sync compensation.
pub fn compute_nominal_delay_frames(timing: ChunkTiming) -> usize {
    let sr = timing.clamped_sr();
    let prime_frames = compute_ring_prime_frames(timing);
    let right_margin_frames = (sr as usize * RIGHT_MARGIN_MS) / 1000;
    prime_frames + right_margin_frames + timing.sola_config().algorithmic_delay_frames()
}

#[derive(Clone, Debug, PartialEq)]
struct WorkerParams {
    execution_provider: VcExecutionProvider,
    preset: VoiceChangerPreset,
}

impl WorkerParams {
    fn from_config(cfg: &VoiceChangerConfig) -> Self {
        Self {
            execution_provider: cfg.execution_provider,
            preset: cfg.current.sanitized(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct RingChunkBounds {
    target_prime: usize,
    chunk_frames: usize,
}

#[derive(Clone, Debug)]
struct Stage1Envelope {
    params: WorkerParams,
    bounds: RingChunkBounds,
    force_reload: bool,
}

enum Stage1Action {
    MissingModels,
    Error,
    Silence,
    Synthesize {
        feats: Box<ExtractedFeatures>,
        stage1_ms: f32,
        formant_ratio: f64,
    },
}

struct Stage1Msg {
    envelope: Stage1Envelope,
    action: Stage1Action,
}

#[derive(Clone, Copy)]
struct FrameMixConfig {
    worker_active: bool,
    out_gain: f32,
    wet_mix: f32,
    dry_mix: f32,
}

struct BridgeThreads {
    feat_thread: Option<JoinHandle<()>>,
    synth_thread: Option<JoinHandle<()>>,
}

struct BridgeFrontendBuffers {
    ring_cap: usize,
    in_prod: Producer<f32>,
    out_cons: Consumer<f32>,
    dry_delay: VecDeque<f32>,
    initial_delay: usize,
}

struct WorkerRingEnds {
    ring_cap: usize,
    initial_prime: usize,
    in_cons: Consumer<f32>,
    out_prod: Producer<f32>,
}

fn init_bridge_rings(timing: ChunkTiming) -> (BridgeFrontendBuffers, WorkerRingEnds) {
    let sr = timing.clamped_sr();
    let ring_cap = (sr as usize) * 2; // 2.0 seconds lock-free ring capacity at capture rate
    let (in_prod, in_cons) = RingBuffer::<f32>::new(ring_cap);
    let (mut out_prod, out_cons) = RingBuffer::<f32>::new(ring_cap);

    let initial_prime = compute_ring_prime_frames(timing);
    let initial_delay = compute_nominal_delay_frames(timing);

    // Pre-prime output ring with pipeline cushion so speech onset + parallel Stage 1/2
    // inference never underrun `out_cons`.
    for _ in 0..initial_prime {
        let _ = out_prod.push(0.0);
    }
    // `dry_delay` holds the full acoustic delay (`prime + right_margin + sola`) so
    // dry/wet blending and Replay/Twitch/VTuber sync are sample-aligned.
    let mut dry_delay = VecDeque::with_capacity(initial_delay + 4096);
    dry_delay.resize(initial_delay, 0.0);

    let frontend = BridgeFrontendBuffers {
        ring_cap,
        in_prod,
        out_cons,
        dry_delay,
        initial_delay,
    };
    let workers = WorkerRingEnds {
        ring_cap,
        initial_prime,
        in_cons,
        out_prod,
    };
    (frontend, workers)
}

struct StageChannels {
    stage_tx: Sender<Stage1Msg>,
    stage_rx: Receiver<Stage1Msg>,
    recycle_tx: Sender<Box<ExtractedFeatures>>,
    recycle_rx: Receiver<Box<ExtractedFeatures>>,
}

impl StageChannels {
    fn new() -> Self {
        let (stage_tx, stage_rx) = crossbeam_channel::bounded::<Stage1Msg>(1);
        let (recycle_tx, recycle_rx) = crossbeam_channel::bounded::<Box<ExtractedFeatures>>(3);
        for _ in 0..3 {
            let _ = recycle_tx.try_send(Box::default());
        }
        Self {
            stage_tx,
            stage_rx,
            recycle_tx,
            recycle_rx,
        }
    }
}

fn spawn_pipeline_threads(
    sample_rate_hz: u32,
    ring_ends: WorkerRingEnds,
    shared: &BridgeSharedState,
    telemetry: &Arc<VoiceChangerTelemetry>,
) -> BridgeThreads {
    let ch = StageChannels::new();
    let synth_cfg = SynthWorkerConfig {
        sample_rate_hz,
        ring_cap: ring_ends.ring_cap,
        initial_prime: ring_ends.initial_prime,
        stage_rx: ch.stage_rx,
        recycle_tx: ch.recycle_tx,
        out_prod: ring_ends.out_prod,
        stop: Arc::clone(&shared.stop),
        underrun_deficit: Arc::clone(&shared.underrun_deficit),
        telemetry: Arc::clone(telemetry),
    };
    let feat_cfg = FeatWorkerConfig {
        sample_rate_hz,
        in_cons: ring_ends.in_cons,
        stage_tx: ch.stage_tx,
        recycle_rx: ch.recycle_rx,
        shared_params: Arc::clone(&shared.shared_params),
        stop: Arc::clone(&shared.stop),
        telemetry: Arc::clone(telemetry),
    };
    BridgeThreads {
        synth_thread: thread::Builder::new()
            .name("michadame-vc-synth".to_string())
            .spawn(move || SynthWorker::new(synth_cfg).run())
            .ok(),
        feat_thread: thread::Builder::new()
            .name("michadame-vc-feat".to_string())
            .spawn(move || FeatWorker::new(feat_cfg).run())
            .ok(),
    }
}

struct FeatWorkerConfig {
    sample_rate_hz: u32,
    in_cons: Consumer<f32>,
    stage_tx: Sender<Stage1Msg>,
    recycle_rx: Receiver<Box<ExtractedFeatures>>,
    shared_params: Arc<RwLock<WorkerParams>>,
    stop: Arc<AtomicBool>,
    telemetry: Arc<VoiceChangerTelemetry>,
}

struct SynthWorkerConfig {
    sample_rate_hz: u32,
    ring_cap: usize,
    initial_prime: usize,
    stage_rx: Receiver<Stage1Msg>,
    recycle_tx: Sender<Box<ExtractedFeatures>>,
    out_prod: Producer<f32>,
    stop: Arc<AtomicBool>,
    underrun_deficit: Arc<AtomicUsize>,
    telemetry: Arc<VoiceChangerTelemetry>,
}

#[derive(Clone, Copy)]
struct TailFrameSpec {
    req_out: usize,
    sample_rate_hz: u32,
    formant_ratio: f64,
}

#[derive(Clone, Copy)]
struct ResampleSegmentSpec {
    gen_sr_hz: u32,
    formant_ratio: f64,
    req_out: usize,
}

struct SynthPayload {
    feats: Box<ExtractedFeatures>,
    stage1_ms: f32,
    formant_ratio: f64,
    was_active: bool,
}

#[derive(Clone, Copy)]
struct EnvelopeParams {
    sample_rate_hz: u32,
    formant_ratio: f64,
    silence_threshold_db: f32,
}

#[derive(Clone, Copy)]
struct GainRamp {
    start: f32,
    end: f32,
}

/// Real-time lock-free bridge owned by `MicDspPipeline` on the ALSA capture thread.
/// Communicates with the 2-stage pipelined inference workers (`michadame-vc-feat` and
/// `michadame-vc-synth`) via lock-free `rtrb` ring buffers.
pub struct VoiceChangerBridge {
    sample_rate: u32,
    ring_cap: usize,
    in_prod: Producer<f32>,
    out_cons: Consumer<f32>,
    dry_delay: VecDeque<f32>,
    shared_params: Arc<RwLock<WorkerParams>>,
    last_params: WorkerParams,
    stop: Arc<AtomicBool>,
    underrun_deficit: Arc<AtomicUsize>,
    feat_thread: Option<JoinHandle<()>>,
    synth_thread: Option<JoinHandle<()>>,
    telemetry: Arc<VoiceChangerTelemetry>,
    last_wet_sample: f32,
    primed_nominal_delay: usize,
}

struct BridgeSharedState {
    shared_params: Arc<RwLock<WorkerParams>>,
    stop: Arc<AtomicBool>,
    underrun_deficit: Arc<AtomicUsize>,
}

impl BridgeSharedState {
    fn new(initial_params: &WorkerParams) -> Self {
        Self {
            shared_params: Arc::new(RwLock::new(initial_params.clone())),
            stop: Arc::new(AtomicBool::new(false)),
            underrun_deficit: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl VoiceChangerBridge {
    pub fn spawn(
        sample_rate: u32,
        initial_cfg: &VoiceChangerConfig,
        telemetry: Arc<VoiceChangerTelemetry>,
    ) -> Self {
        let sr = sample_rate.max(8_000);
        let initial_params = WorkerParams::from_config(initial_cfg);
        let (frontend, worker_ends) = init_bridge_rings(ChunkTiming {
            sample_rate_hz: sr,
            chunk_ms: initial_params.preset.chunk_ms,
        });
        telemetry.set_delay_frames(frontend.initial_delay as u32);
        telemetry.set_latency_ms(frontend.initial_delay as f32 * 1000.0 / sr as f32);

        let shared = BridgeSharedState::new(&initial_params);
        let threads = spawn_pipeline_threads(sr, worker_ends, &shared, &telemetry);

        Self {
            sample_rate: sr,
            ring_cap: frontend.ring_cap,
            in_prod: frontend.in_prod,
            out_cons: frontend.out_cons,
            dry_delay: frontend.dry_delay,
            shared_params: shared.shared_params,
            last_params: initial_params,
            stop: shared.stop,
            underrun_deficit: shared.underrun_deficit,
            feat_thread: threads.feat_thread,
            synth_thread: threads.synth_thread,
            telemetry,
            last_wet_sample: 0.0,
            primed_nominal_delay: frontend.initial_delay,
        }
    }

    pub fn delay_frames(&self) -> u32 {
        self.telemetry.delay_frames()
    }

    fn sync_params(&mut self, cfg: &VoiceChangerConfig) {
        if self.last_params.execution_provider == cfg.execution_provider
            && self.last_params.preset == cfg.current
        {
            return;
        }
        let next = WorkerParams::from_config(cfg);
        if let Ok(mut guard) = self.shared_params.try_write() {
            *guard = next.clone();
            self.last_params = next;
        }
    }

    fn sync_delay_and_backlog(&mut self) -> usize {
        let timing = ChunkTiming {
            sample_rate_hz: self.sample_rate,
            chunk_ms: self.last_params.preset.chunk_ms,
        };
        let target_delay = compute_nominal_delay_frames(timing);
        if target_delay != self.primed_nominal_delay {
            self.primed_nominal_delay = target_delay;
            while self.dry_delay.len() < target_delay {
                self.dry_delay.push_front(0.0);
            }
            while self.dry_delay.len() > target_delay {
                self.dry_delay.pop_front();
            }
        }

        // Bound output queue backlog so lowering Chunk Size or recovering from an OS stall
        // trims excess latency immediately.
        let chunk_frames = timing.chunk_frames();
        let target_prime = compute_ring_prime_frames(timing);
        let max_backlog = target_prime + chunk_frames + (self.sample_rate as usize * 35) / 1000;
        while self.out_cons.slots() > max_backlog {
            let _ = self.out_cons.pop();
        }
        chunk_frames
    }

    fn mix_frame(&mut self, frame: &mut [f32], mix: FrameMixConfig) -> bool {
        let mono_in = if frame.len() == 1 {
            frame[0]
        } else {
            0.5 * (frame[0] + frame[1])
        };

        let _ = self.in_prod.push(mono_in);
        self.dry_delay.push_back(mono_in);
        let delayed_dry = self.dry_delay.pop_front().unwrap_or(mono_in);

        let (wet_raw, underran) = match self.out_cons.pop() {
            Ok(s) => {
                self.last_wet_sample = s;
                (s, false)
            }
            Err(_) => {
                self.last_wet_sample *= 0.992;
                (self.last_wet_sample, true)
            }
        };

        let mixed = if mix.worker_active {
            (wet_raw * mix.out_gain) * mix.wet_mix + delayed_dry * mix.dry_mix
        } else {
            // Keep microphone audible while models download or warm up
            delayed_dry
        };
        frame.fill(mixed);
        underran
    }

    fn current_mix_config(&self) -> FrameMixConfig {
        let wet_mix = self.last_params.preset.dry_wet.clamp(0.0, 1.0);
        FrameMixConfig {
            worker_active: self.telemetry.status() == VoiceChangerStatus::Active,
            out_gain: 10.0f32.powf(self.last_params.preset.output_gain_db / 20.0),
            wet_mix,
            dry_mix: 1.0 - wet_mix,
        }
    }

    /// Processes `samples` (interleaved `channels`) through the lock-free voice changer bridge,
    /// applying post-VC output gain trim and phase-aligned dry/wet mix.
    pub fn process_interleaved(
        &mut self,
        samples: &mut [f32],
        channels: usize,
        cfg: &VoiceChangerConfig,
    ) {
        if samples.is_empty() || channels == 0 {
            return;
        }

        self.sync_params(cfg);
        let chunk_frames = self.sync_delay_and_backlog();
        let mix = self.current_mix_config();

        let missing_out = samples
            .chunks_exact_mut(channels)
            .fold(0usize, |acc, frame| {
                acc + usize::from(self.mix_frame(frame, mix))
            });

        if missing_out > 0 {
            self.underrun_deficit
                .fetch_add(missing_out, Ordering::Relaxed);
            if mix.worker_active {
                self.telemetry.set_xrun(true);
            }
        }

        // Wake Stage 1 immediately as soon as a full chunk is ready in `in_prod`
        if self.ring_cap.saturating_sub(self.in_prod.slots()) >= chunk_frames {
            if let Some(h) = &self.feat_thread {
                h.thread().unpark();
            }
        }
    }
}

impl Drop for VoiceChangerBridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = &self.feat_thread {
            h.thread().unpark();
        }
        if let Some(handle) = self.feat_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.synth_thread.take() {
            let _ = handle.join();
        }
        self.telemetry.set_status(VoiceChangerStatus::Disabled);
        self.telemetry.set_delay_frames(0);
        self.telemetry.set_latency_ms(0.0);
        self.telemetry.set_inference_ms(0.0);
        self.telemetry.set_xrun(false);
    }
}

fn send_stage1_msg(tx: &Sender<Stage1Msg>, stop: &AtomicBool, mut msg: Stage1Msg) -> bool {
    while !stop.load(Ordering::Relaxed) {
        match tx.send_timeout(msg, Duration::from_millis(20)) {
            Ok(()) => return true,
            Err(SendTimeoutError::Timeout(returned)) => msg = returned,
            Err(SendTimeoutError::Disconnected(_)) => return false,
        }
    }
    false
}

fn chunk_rms_db(samples: &[f32]) -> f32 {
    let sum_sq: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    let rms = (sum_sq / samples.len().max(1) as f64).sqrt() as f32;
    if rms > 1e-6 {
        20.0 * rms.log10()
    } else {
        -100.0
    }
}

/// Scales max context cap gently on short 40ms/60ms/80ms chunks so CPU ContentVec
/// always finishes well inside the chunk budget alongside video/CRT rendering.
fn max_context_ms_for_chunk(chunk_ms: u32) -> u32 {
    match chunk_ms {
        0..=45 => 180,
        46..=65 => 220,
        66..=90 => 280,
        _ => 640,
    }
}

fn update_sliding_context(context: &mut Vec<f32>, chunk: &[f32], target_len: usize) {
    if context.len() < target_len {
        let missing = target_len - context.len();
        let mut grown = vec![0.0f32; missing];
        grown.extend_from_slice(context);
        *context = grown;
    }
    context.extend_from_slice(chunk);
    if context.len() > target_len {
        let drain_n = context.len() - target_len;
        context.drain(0..drain_n);
    }
}

fn compute_tail_cv_frames(spec: TailFrameSpec) -> usize {
    let usable_cv = ((spec.req_out as f64 * spec.formant_ratio * 50.0 / spec.sample_rate_hz as f64)
        + 0.15)
        .ceil() as usize;
    // `usable_cv` + 1 frame right-edge trim (20 ms) + 3 frames NetG conv warmup (60 ms),
    // clamped <= 15 so RMVPE `t_padded` is always 32.
    (usable_cv + 1 + 3).clamp(8, 15)
}

/// Stage 1 worker (`michadame-vc-feat`): resamples mic chunks to 16 kHz, maintains the
/// sliding phonetic context window, runs `ContentVec` + tail `MelSTFT`, and feeds Stage 2.
struct FeatWorker {
    sample_rate_hz: u32,
    vc_dir: PathBuf,
    in_cons: Consumer<f32>,
    stage_tx: Sender<Stage1Msg>,
    recycle_rx: Receiver<Box<ExtractedFeatures>>,
    shared_params: Arc<RwLock<WorkerParams>>,
    stop: Arc<AtomicBool>,
    telemetry: Arc<VoiceChangerTelemetry>,
    params: WorkerParams,
    extractor: Option<FeatureExtractor>,
    failed_ep: Option<VcExecutionProvider>,
    in_resampler: StreamingResampler,
    sola_overhead_frames: usize,
    chunk_in_buf: Vec<f32>,
    resampled_16k_chunk: Vec<f32>,
    context_16k: Vec<f32>,
    hangover_chunks: u32,
}

impl FeatWorker {
    fn new(cfg: FeatWorkerConfig) -> Self {
        let params = cfg
            .shared_params
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|_| WorkerParams::from_config(&VoiceChangerConfig::default()));
        let sola_cfg = SolaConfig {
            sample_rate_hz: cfg.sample_rate_hz,
            overlap_ms: SOLA_OVERLAP_MS,
            search_ms: SOLA_SEARCH_MS,
        };
        Self {
            sample_rate_hz: cfg.sample_rate_hz,
            vc_dir: resolve_voice_changer_directory(),
            in_cons: cfg.in_cons,
            stage_tx: cfg.stage_tx,
            recycle_rx: cfg.recycle_rx,
            shared_params: cfg.shared_params,
            stop: cfg.stop,
            telemetry: cfg.telemetry,
            params,
            extractor: None,
            failed_ep: None,
            in_resampler: StreamingResampler::new(cfg.sample_rate_hz as f64, 16_000.0),
            sola_overhead_frames: sola_cfg.overlap_frames() + sola_cfg.search_frames(),
            chunk_in_buf: Vec::with_capacity(8192),
            resampled_16k_chunk: Vec::with_capacity(4096),
            context_16k: Vec::with_capacity(16_000),
            hangover_chunks: 0,
        }
    }

    fn run(mut self) {
        while !self.stop.load(Ordering::Relaxed) {
            if !self.step() {
                break;
            }
        }
    }

    fn refresh_params_and_reload(&mut self) -> bool {
        if let Ok(latest) = self.shared_params.try_read() {
            if *latest != self.params {
                self.params = latest.clone();
                self.failed_ep = None;
            }
        }
        let mut force_reload = false;
        if self.telemetry.take_reload_request() {
            self.extractor = None;
            self.failed_ep = None;
            self.context_16k.clear();
            self.hangover_chunks = 0;
            force_reload = true;
        }
        if self
            .extractor
            .as_ref()
            .is_some_and(|e| e.execution_provider_pref() != self.params.execution_provider)
        {
            self.extractor = None;
            self.failed_ep = None;
            force_reload = true;
        }
        force_reload
    }

    fn read_input_chunk(&mut self, chunk_frames: usize) -> bool {
        if self.in_cons.slots() < chunk_frames {
            thread::park_timeout(Duration::from_millis(2));
            return false;
        }
        // Drop stale input backlog if a model load or desktop stall accumulated old mic data
        let max_stale_in = chunk_frames * 2 + (self.sample_rate_hz as usize * 40) / 1000;
        if self.in_cons.slots() > max_stale_in {
            while self.in_cons.slots() > chunk_frames {
                let _ = self.in_cons.pop();
            }
        }
        self.chunk_in_buf.clear();
        for _ in 0..chunk_frames {
            if let Ok(s) = self.in_cons.pop() {
                self.chunk_in_buf.push(s);
            }
        }
        true
    }

    fn is_models_ready(&self) -> bool {
        let status = query_vc_install_status(&self.vc_dir);
        let voice_ready = match self.params.preset.model_kind {
            VoiceModelKind::BuiltIn => status.is_voice_installed(self.params.preset.builtin_model),
            VoiceModelKind::CustomOnnx => {
                let p = self.params.preset.custom_model_path.trim();
                !p.is_empty() && std::path::Path::new(p).is_file()
            }
        };
        status.is_engine_ready() && voice_ready
    }

    fn ensure_extractor_loaded(&mut self) -> bool {
        if self.extractor.is_some() {
            return true;
        }
        self.telemetry.set_status(VoiceChangerStatus::Loading);
        self.telemetry.set_active_ep_label("Loading ONNX Engine...");
        match FeatureExtractor::load(&self.vc_dir, self.params.execution_provider) {
            Ok(ext) => {
                self.telemetry.set_last_error(None);
                self.extractor = Some(ext);
                true
            }
            Err(err) => {
                tracing::error!("Voice Changer Stage 1 feature extractor load failed: {err}");
                self.telemetry.set_last_error(Some(err));
                self.telemetry.set_status(VoiceChangerStatus::Error);
                self.failed_ep = Some(self.params.execution_provider);
                false
            }
        }
    }

    fn update_context_and_gate(&mut self, formant_ratio: f64) -> bool {
        let rms_db = chunk_rms_db(&self.chunk_in_buf);
        let eff_in_16k = 16_000.0 * formant_ratio;
        self.in_resampler
            .set_rates(self.sample_rate_hz as f64, eff_in_16k);
        self.resampled_16k_chunk.clear();
        self.in_resampler
            .process(&self.chunk_in_buf, &mut self.resampled_16k_chunk);

        let chunk_ms = self.params.preset.chunk_ms;
        let effective_extra_ms = self
            .params
            .preset
            .extra_context_ms
            .min(max_context_ms_for_chunk(chunk_ms));
        let total_window_ms = chunk_ms + effective_extra_ms + 60;
        let raw_target_16k = ((total_window_ms as f64 / 1000.0) * eff_in_16k).round() as usize;
        let target_ctx_len = raw_target_16k.div_ceil(320).max(8) * 320;
        update_sliding_context(
            &mut self.context_16k,
            &self.resampled_16k_chunk,
            target_ctx_len,
        );

        if rms_db >= self.params.preset.silence_threshold_db {
            self.hangover_chunks = SILENCE_HANGOVER_CHUNKS;
            return true;
        }
        if self.hangover_chunks > 0 {
            self.hangover_chunks -= 1;
            return true;
        }
        false
    }

    fn send_action(&self, envelope: Stage1Envelope, action: Stage1Action) -> bool {
        send_stage1_msg(&self.stage_tx, &self.stop, Stage1Msg { envelope, action })
    }

    fn extract_and_send(&mut self, envelope: Stage1Envelope, formant_ratio: f64) -> bool {
        let tail_cv_frames = compute_tail_cv_frames(TailFrameSpec {
            req_out: envelope.bounds.chunk_frames + self.sola_overhead_frames,
            sample_rate_hz: self.sample_rate_hz,
            formant_ratio,
        });
        let mut feats_box = self.recycle_rx.try_recv().unwrap_or_default();
        let Some(ext) = self.extractor.as_mut() else {
            return true;
        };
        let t0 = Instant::now();
        match ext.extract_tail(&self.context_16k, tail_cv_frames, &mut feats_box) {
            Ok(()) => self.send_action(
                envelope,
                Stage1Action::Synthesize {
                    feats: feats_box,
                    stage1_ms: t0.elapsed().as_secs_f32() * 1000.0,
                    formant_ratio,
                },
            ),
            Err(err) => {
                tracing::error!("Voice Changer Stage 1 extraction error: {err}");
                self.telemetry.set_last_error(Some(err));
                self.telemetry.set_status(VoiceChangerStatus::Error);
                self.failed_ep = Some(self.params.execution_provider);
                self.send_action(envelope, Stage1Action::Error)
            }
        }
    }

    fn step(&mut self) -> bool {
        let force_reload = self.refresh_params_and_reload();
        let timing = ChunkTiming {
            sample_rate_hz: self.sample_rate_hz,
            chunk_ms: self.params.preset.chunk_ms,
        };
        let bounds = RingChunkBounds {
            target_prime: compute_ring_prime_frames(timing),
            chunk_frames: timing.chunk_frames(),
        };
        let nominal_delay = compute_nominal_delay_frames(timing);
        self.telemetry.set_delay_frames(nominal_delay as u32);
        self.telemetry
            .set_latency_ms(nominal_delay as f32 * 1000.0 / self.sample_rate_hz as f32);

        if !self.read_input_chunk(bounds.chunk_frames) {
            return true;
        }
        let envelope = Stage1Envelope {
            params: self.params.clone(),
            bounds,
            force_reload,
        };
        if !self.is_models_ready() {
            self.hangover_chunks = 0;
            return self.send_action(envelope, Stage1Action::MissingModels);
        }
        if self.failed_ep == Some(self.params.execution_provider) || !self.ensure_extractor_loaded()
        {
            return self.send_action(envelope, Stage1Action::Error);
        }

        // Independent vocal-tract formant shift ratio: `2^(formant_st / 12)`
        let formant_ratio = 2.0f64.powf(self.params.preset.formant_shift_semitones as f64 / 12.0);
        if !self.update_context_and_gate(formant_ratio) {
            return self.send_action(envelope, Stage1Action::Silence);
        }
        self.extract_and_send(envelope, formant_ratio)
    }
}

struct OutputRingPusher {
    out_prod: Producer<f32>,
    ring_cap: usize,
    primed_frames: usize,
    underrun_deficit: Arc<AtomicUsize>,
}

impl OutputRingPusher {
    /// Restores output ring cushion when `chunk_ms` increases or after any transient underrun,
    /// returning the underrun deficit observed since the previous chunk.
    fn replenish_cushion(&mut self, bounds: RingChunkBounds) -> usize {
        if bounds.target_prime > self.primed_frames {
            self.push_zeros(bounds.target_prime - self.primed_frames);
        }
        self.primed_frames = bounds.target_prime;

        let deficit = self.underrun_deficit.swap(0, Ordering::Relaxed);
        if deficit > 0 {
            let cur_queued = self.ring_cap.saturating_sub(self.out_prod.slots());
            let max_refill = bounds
                .target_prime
                .saturating_sub(cur_queued + bounds.chunk_frames);
            self.push_zeros(deficit.min(max_refill));
        }
        deficit
    }

    fn push_zeros(&mut self, count: usize) {
        for _ in 0..count {
            let _ = self.out_prod.push(0.0);
        }
    }

    fn push_clamped(&mut self, samples: &[f32]) {
        for &s in samples {
            let _ = self.out_prod.push(s.clamp(-1.0, 1.0));
        }
    }

    fn replenish_and_zero(&mut self, bounds: RingChunkBounds) {
        let _ = self.replenish_cushion(bounds);
        self.push_zeros(bounds.chunk_frames);
    }

    fn top_up_to(&mut self, target_prime: usize) {
        let cur_queued = self.ring_cap.saturating_sub(self.out_prod.slots());
        if cur_queued < target_prime {
            self.push_zeros(target_prime - cur_queued);
        }
    }
}

/// Stage 2 worker (`michadame-vc-synth`): runs GPU `RMVPE` + tail `NetG` synthesis concurrently
/// with Stage 1, trims corrupted right-edge frames, tracks input RMS envelope, stitches via
/// SOLA, and maintains exact output ring-buffer priming.
struct SynthWorker {
    sample_rate_hz: u32,
    vc_dir: PathBuf,
    stage_rx: Receiver<Stage1Msg>,
    recycle_tx: Sender<Box<ExtractedFeatures>>,
    ring: OutputRingPusher,
    stop: Arc<AtomicBool>,
    telemetry: Arc<VoiceChangerTelemetry>,
    vocoder: Option<VoiceVocoder>,
    failed_signature: Option<WorkerParams>,
    out_resampler: StreamingResampler,
    sola: SolaStitcher,
    gen_audio: Vec<f32>,
    resampled_out_seg: Vec<f32>,
    env_seg: Vec<f32>,
    stitched_out: Vec<f32>,
    prev_env_gain: f32,
    smoothed_infer_ms: f32,
    xrun_hold_chunks: u32,
}

impl SynthWorker {
    fn new(cfg: SynthWorkerConfig) -> Self {
        let sola_cfg = SolaConfig {
            sample_rate_hz: cfg.sample_rate_hz,
            overlap_ms: SOLA_OVERLAP_MS,
            search_ms: SOLA_SEARCH_MS,
        };
        Self {
            sample_rate_hz: cfg.sample_rate_hz,
            vc_dir: resolve_voice_changer_directory(),
            stage_rx: cfg.stage_rx,
            recycle_tx: cfg.recycle_tx,
            ring: OutputRingPusher {
                out_prod: cfg.out_prod,
                ring_cap: cfg.ring_cap,
                primed_frames: cfg.initial_prime,
                underrun_deficit: cfg.underrun_deficit,
            },
            stop: cfg.stop,
            telemetry: cfg.telemetry,
            vocoder: None,
            failed_signature: None,
            out_resampler: StreamingResampler::new(40_000.0, cfg.sample_rate_hz as f64),
            sola: SolaStitcher::new(sola_cfg),
            gen_audio: Vec::with_capacity(16_384),
            resampled_out_seg: Vec::with_capacity(16_384),
            env_seg: Vec::with_capacity(16_384),
            stitched_out: Vec::with_capacity(8192),
            prev_env_gain: 0.0,
            smoothed_infer_ms: 0.0,
            xrun_hold_chunks: 0,
        }
    }

    fn run(mut self) {
        while !self.stop.load(Ordering::Relaxed) {
            match self.stage_rx.recv_timeout(Duration::from_millis(20)) {
                Ok(msg) => self.handle_message(msg),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    fn handle_reload_check(&mut self, envelope: &Stage1Envelope) {
        let ep_changed = self
            .vocoder
            .as_ref()
            .is_some_and(|v| v.execution_provider_pref() != envelope.params.execution_provider);
        if envelope.force_reload || ep_changed {
            self.vocoder = None;
            self.failed_signature = None;
            self.sola.reset();
            self.prev_env_gain = 0.0;
        }
        if self
            .failed_signature
            .as_ref()
            .is_some_and(|f| *f != envelope.params)
        {
            self.failed_signature = None;
        }
    }

    fn recycle_action_feats(&self, action: Stage1Action) {
        if let Stage1Action::Synthesize { feats, .. } = action {
            let _ = self.recycle_tx.try_send(feats);
        }
    }

    fn handle_missing_models(&mut self, bounds: RingChunkBounds) {
        self.telemetry.set_status(VoiceChangerStatus::MissingModels);
        self.telemetry
            .set_active_ep_label("Waiting for Model Download");
        self.telemetry.set_inference_ms(0.0);
        self.telemetry.set_xrun(false);
        self.xrun_hold_chunks = 0;
        self.sola.reset();
        self.prev_env_gain = 0.0;
        self.ring.replenish_and_zero(bounds);
    }

    /// Loads Stage 2 base / voice models under `Loading` status so ALSA cleanly passes
    /// dry audio without false XRUNs while GPU shaders compile.
    fn ensure_vocoder_and_voice(&mut self, params: &WorkerParams) -> Result<bool, String> {
        let mut just_loaded = false;
        if self.vocoder.is_none() {
            just_loaded = true;
            self.telemetry.set_status(VoiceChangerStatus::Loading);
            self.telemetry
                .set_active_ep_label("Loading ONNX Vocoder...");
            let voc = VoiceVocoder::load_base(&self.vc_dir, params.execution_provider)?;
            self.telemetry.set_active_ep_label(voc.active_ep_label());
            self.vocoder = Some(voc);
        }
        if let Some(voc) = self.vocoder.as_mut() {
            if voc.needs_voice_load(&params.preset) {
                just_loaded = true;
                self.telemetry.set_status(VoiceChangerStatus::Loading);
                self.telemetry
                    .set_active_ep_label("Compiling Voice Model...");
                self.sola.reset();
                self.prev_env_gain = 0.0;
            }
            voc.ensure_voice_loaded(&params.preset)?;
        }
        Ok(just_loaded)
    }

    fn update_xrun_indicator(&mut self, triggered: bool) {
        if triggered {
            self.xrun_hold_chunks = 8;
            self.telemetry.set_xrun(true);
        } else if self.xrun_hold_chunks > 0 {
            self.xrun_hold_chunks -= 1;
        } else {
            self.telemetry.set_xrun(false);
        }
    }

    fn handle_silence(&mut self, bounds: RingChunkBounds, was_active: bool) {
        self.sola
            .process_silence(bounds.chunk_frames, &mut self.stitched_out);
        self.prev_env_gain = 0.0;
        self.smoothed_infer_ms *= 0.85;
        self.telemetry.set_inference_ms(self.smoothed_infer_ms);
        if let Some(voc) = self.vocoder.as_ref() {
            self.telemetry.set_active_ep_label(voc.active_ep_label());
        }
        self.telemetry.set_last_error(None);

        let deficit = self.ring.replenish_cushion(bounds);
        self.update_xrun_indicator(was_active && deficit > 0);
        self.ring.push_clamped(&self.stitched_out);
        // After `process_silence` has faded `prev_tail` to 0.0, top up any drift back
        // to full `target_prime` so the next speech onset always has 100% cushion.
        self.ring.top_up_to(bounds.target_prime);
        self.telemetry.set_status(VoiceChangerStatus::Active);
    }

    fn resample_and_align_segment(&mut self, spec: ResampleSegmentSpec) {
        // Trim 20 ms (`gen_sr / 50`) right-edge lookahead where ContentVec /
        // HiFi-GAN lack right-side receptive context.
        let right_margin_gen = ((spec.gen_sr_hz as usize) / 50).min(self.gen_audio.len() / 4);
        let usable_end = self.gen_audio.len().saturating_sub(right_margin_gen);
        let eff_gen_sr = f64::from(spec.gen_sr_hz) * spec.formant_ratio;
        let needed_gen = ((spec.req_out as f64 * eff_gen_sr / f64::from(self.sample_rate_hz)).ceil()
            as usize)
            + 32;
        let start_gen = usable_end.saturating_sub(needed_gen);
        let tail_slice = &self.gen_audio[start_gen..usable_end];

        self.out_resampler.reset();
        self.out_resampler
            .set_rates(eff_gen_sr, f64::from(self.sample_rate_hz));
        self.resampled_out_seg.clear();
        self.out_resampler
            .process(tail_slice, &mut self.resampled_out_seg);

        self.env_seg.clear();
        if self.resampled_out_seg.len() >= spec.req_out {
            let start = self.resampled_out_seg.len() - spec.req_out;
            self.env_seg
                .extend_from_slice(&self.resampled_out_seg[start..]);
        } else {
            self.env_seg
                .resize(spec.req_out - self.resampled_out_seg.len(), 0.0);
            self.env_seg.extend_from_slice(&self.resampled_out_seg);
        }
    }

    fn record_inference_timing(&mut self, bottleneck_ms: f32) {
        self.smoothed_infer_ms = if self.smoothed_infer_ms < 0.1 {
            bottleneck_ms
        } else {
            0.7 * self.smoothed_infer_ms + 0.3 * bottleneck_ms
        };
        self.telemetry.set_inference_ms(self.smoothed_infer_ms);
        if let Some(voc) = self.vocoder.as_ref() {
            self.telemetry.set_active_ep_label(voc.active_ep_label());
        }
        self.telemetry.set_last_error(None);
    }

    fn finalize_synthesized_audio(
        &mut self,
        envelope: &Stage1Envelope,
        payload: SynthPayload,
        meta: SynthesizedMeta,
    ) {
        self.record_inference_timing(payload.stage1_ms.max(meta.stage2_ms));
        let req_out = self.sola.required_segment_len(envelope.bounds.chunk_frames);
        self.resample_and_align_segment(ResampleSegmentSpec {
            gen_sr_hz: meta.gen_sr_hz,
            formant_ratio: payload.formant_ratio,
            req_out,
        });
        apply_input_envelope(
            &mut self.env_seg,
            &payload.feats.tail_audio_16k,
            EnvelopeParams {
                sample_rate_hz: self.sample_rate_hz,
                formant_ratio: payload.formant_ratio,
                silence_threshold_db: envelope.params.preset.silence_threshold_db,
            },
            &mut self.prev_env_gain,
        );
        let _ = self.recycle_tx.try_send(payload.feats);

        self.sola.process(
            &self.env_seg,
            envelope.bounds.chunk_frames,
            &mut self.stitched_out,
        );
        let deficit = self.ring.replenish_cushion(envelope.bounds);
        let over_budget = self.smoothed_infer_ms > envelope.params.preset.chunk_ms as f32 * 1.02;
        self.update_xrun_indicator(over_budget || (payload.was_active && deficit > 0));
        self.ring.push_clamped(&self.stitched_out);
        self.telemetry.set_status(VoiceChangerStatus::Active);
    }

    fn handle_synth_error(&mut self, envelope: Stage1Envelope, err: String) {
        tracing::error!("Voice Changer Stage 2 synthesis error: {err}");
        self.telemetry.set_last_error(Some(err));
        self.telemetry.set_status(VoiceChangerStatus::Error);
        self.failed_signature = Some(envelope.params);
        self.sola
            .process_silence(envelope.bounds.chunk_frames, &mut self.stitched_out);
        self.prev_env_gain = 0.0;
        let _ = self.ring.replenish_cushion(envelope.bounds);
        self.ring.push_clamped(&self.stitched_out);
    }

    fn handle_synthesize(&mut self, envelope: Stage1Envelope, payload: SynthPayload) {
        let Some(voc) = self.vocoder.as_mut() else {
            let _ = self.recycle_tx.try_send(payload.feats);
            return;
        };
        let t0 = Instant::now();
        match voc.synthesize_tail(&payload.feats, &envelope.params.preset, &mut self.gen_audio) {
            Ok(gen_sr_hz) => {
                let meta = SynthesizedMeta {
                    gen_sr_hz,
                    stage2_ms: t0.elapsed().as_secs_f32() * 1000.0,
                };
                self.finalize_synthesized_audio(&envelope, payload, meta);
            }
            Err(err) => {
                let _ = self.recycle_tx.try_send(payload.feats);
                self.handle_synth_error(envelope, err);
            }
        }
    }

    fn handle_load_failure(&mut self, envelope: Stage1Envelope, action: Stage1Action, err: String) {
        tracing::error!("Voice Changer Stage 2 load failed: {err}");
        self.telemetry.set_last_error(Some(err));
        self.telemetry.set_status(VoiceChangerStatus::Error);
        self.failed_signature = Some(envelope.params);
        self.recycle_action_feats(action);
        self.ring.replenish_and_zero(envelope.bounds);
    }

    fn dispatch_active_action(
        &mut self,
        envelope: Stage1Envelope,
        action: Stage1Action,
        was_active: bool,
    ) {
        self.stitched_out.clear();
        match action {
            Stage1Action::Silence => self.handle_silence(envelope.bounds, was_active),
            Stage1Action::Synthesize {
                feats,
                stage1_ms,
                formant_ratio,
            } => self.handle_synthesize(
                envelope,
                SynthPayload {
                    feats,
                    stage1_ms,
                    formant_ratio,
                    was_active,
                },
            ),
            Stage1Action::MissingModels | Stage1Action::Error => {}
        }
    }

    fn handle_message(&mut self, msg: Stage1Msg) {
        let Stage1Msg { envelope, action } = msg;
        self.handle_reload_check(&envelope);

        match action {
            Stage1Action::MissingModels => {
                self.handle_missing_models(envelope.bounds);
                return;
            }
            Stage1Action::Error => {
                self.sola.reset();
                self.prev_env_gain = 0.0;
                self.ring.replenish_and_zero(envelope.bounds);
                return;
            }
            Stage1Action::Silence | Stage1Action::Synthesize { .. } => {}
        }

        if self.failed_signature.as_ref() == Some(&envelope.params) {
            self.recycle_action_feats(action);
            self.ring.replenish_and_zero(envelope.bounds);
            return;
        }

        let just_loaded = match self.ensure_vocoder_and_voice(&envelope.params) {
            Ok(loaded) => loaded,
            Err(err) => {
                self.handle_load_failure(envelope, action, err);
                return;
            }
        };
        let was_active = !just_loaded && self.telemetry.status() == VoiceChangerStatus::Active;
        self.dispatch_active_action(envelope, action, was_active);
    }
}

#[derive(Clone, Copy)]
struct SynthesizedMeta {
    gen_sr_hz: u32,
    stage2_ms: f32,
}

fn slice_rms(samples: &[f32]) -> f32 {
    let sum_sq: f64 = samples.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
    (sum_sq / samples.len().max(1) as f64).sqrt() as f32
}

fn compute_subframe_target_gain(in_sub: &[f32], out_sub: &[f32], silence_threshold_db: f32) -> f32 {
    let rms_in = slice_rms(in_sub);
    let rms_out = slice_rms(out_sub);
    let in_db = if rms_in > 1e-6 {
        20.0 * rms_in.log10()
    } else {
        -100.0
    };
    let knee_t = ((in_db - (silence_threshold_db - 4.0)) / 12.0).clamp(0.0, 1.0);
    let gate = knee_t * knee_t * (3.0 - 2.0 * knee_t);
    let denom = rms_out.max(0.04);
    ((rms_in / denom).clamp(0.0, 2.5).powf(0.65) * 1.25 * gate).clamp(0.0, 2.2)
}

fn apply_gain_ramp(samples: &mut [f32], ramp: GainRamp) {
    let span = samples.len().max(1) as f32;
    for (k, sample) in samples.iter_mut().enumerate() {
        let frac = (k as f32 + 1.0) / span;
        *sample *= ramp.start + (ramp.end - ramp.start) * frac;
    }
}

#[derive(Clone, Copy)]
struct SubframeCursor {
    index: usize,
    total: usize,
    silence_threshold_db: f32,
}

fn apply_envelope_subframe(
    seg_out: &mut [f32],
    in_seg: &[f32],
    cursor: SubframeCursor,
    prev_gain: &mut f32,
) {
    let o0 = (cursor.index * seg_out.len()) / cursor.total;
    let o1 = ((cursor.index + 1) * seg_out.len()) / cursor.total;
    let i0 = (cursor.index * in_seg.len()) / cursor.total;
    let i1 = (((cursor.index + 1) * in_seg.len()) / cursor.total)
        .max(i0 + 1)
        .min(in_seg.len());

    let target = compute_subframe_target_gain(
        &in_seg[i0..i1],
        &seg_out[o0..o1],
        cursor.silence_threshold_db,
    );
    let next_gain = 0.35 * (*prev_gain) + 0.65 * target;
    apply_gain_ramp(
        &mut seg_out[o0..o1],
        GainRamp {
            start: *prev_gain,
            end: next_gain,
        },
    );
    *prev_gain = next_gain;
}

/// Tracks 10 ms input-to-output RMS envelope + smoothstep soft-knee silence gate so
/// normalized `ContentVec` vowels preserve natural microphone dynamics, whispers, and
/// word endings without abrupt gating cutoffs.
fn apply_input_envelope(
    seg_out: &mut [f32],
    tail_audio_16k: &[f32],
    params: EnvelopeParams,
    prev_gain: &mut f32,
) {
    if seg_out.is_empty() || tail_audio_16k.len() <= 320 {
        return;
    }

    let eff_in_16k = 16_000.0 * params.formant_ratio;
    let in_end = tail_audio_16k.len() - 320; // Exclude 20 ms right-edge lookahead
    let in_seg_len = ((seg_out.len() as f64 * eff_in_16k) / f64::from(params.sample_rate_hz))
        .round()
        .max(16.0) as usize;
    let in_seg = &tail_audio_16k[in_end.saturating_sub(in_seg_len)..in_end];
    if in_seg.is_empty() {
        return;
    }

    let step_out = (params.sample_rate_hz as usize / 100).max(32); // ~10 ms sub-frames
    let total = (seg_out.len() / step_out).max(2);
    for index in 0..total {
        let cursor = SubframeCursor {
            index,
            total,
            silence_threshold_db: params.silence_threshold_db,
        };
        apply_envelope_subframe(seg_out, in_seg, cursor, prev_gain);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ring_prime_and_nominal_delay_invariants() {
        for sr in [44_100u32, 48_000] {
            let mut prev_prime = 0usize;
            let mut prev_delay = 0usize;
            for chunk_ms in [40u32, 60, 80, 120] {
                let timing = ChunkTiming {
                    sample_rate_hz: sr,
                    chunk_ms,
                };
                let prime = compute_ring_prime_frames(timing);
                let delay = compute_nominal_delay_frames(timing);
                let chunk_frames = (sr as usize * chunk_ms as usize) / 1000;
                // Prime must always exceed 1 full chunk + >= 100 ms inference cushion
                assert!(prime >= chunk_frames + (sr as usize * 100) / 1000);
                // Nominal acoustic delay strictly exceeds ring prime by lookahead
                assert!(delay > prime);
                assert!(prime >= prev_prime);
                assert!(delay >= prev_delay);
                prev_prime = prime;
                prev_delay = delay;
            }
        }
    }

    #[test]
    fn test_input_envelope_follower_attenuates_quiet_tails_smoothly() {
        let sr = 48_000u32;
        let mut seg_out = vec![0.25f32; 4800]; // Loud normalized NetG output (100 ms)
                                               // Quiet whisper input (-58 dB, below -52 dB threshold) + 320-sample right margin
        let tail_16k = vec![0.0012f32; 1600 + 320];
        let mut prev_gain = 1.0f32;
        apply_input_envelope(
            &mut seg_out,
            &tail_16k,
            EnvelopeParams {
                sample_rate_hz: sr,
                formant_ratio: 1.0,
                silence_threshold_db: -52.0,
            },
            &mut prev_gain,
        );
        // Tail end must fade smoothly to near-silence without discontinuities
        assert!(seg_out.last().copied().unwrap_or(1.0).abs() < 0.01);
        let max_step = seg_out
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0f32, f32::max);
        assert!(max_step < 0.02, "Envelope introduced click step {max_step}");
    }

    #[test]
    #[ignore]
    fn verify_live_realtime_streaming_zero_xruns() {
        let vc_dir = resolve_voice_changer_directory();
        let status = query_vc_install_status(&vc_dir);
        if !status.is_engine_ready()
            || !status.is_voice_installed(crate::config::VoiceModelId::TsukuyomiChan)
        {
            println!(
                "Skipping live VC benchmark: models not installed in {}",
                vc_dir.display()
            );
            return;
        }

        let sr = 48_000u32;
        let period = 480usize; // 10 ms real-time ALSA period
        let mut cfg = VoiceChangerConfig {
            enabled: true,
            execution_provider: VcExecutionProvider::AutoGpu,
            ..VoiceChangerConfig::default()
        };

        let telemetry = Arc::new(VoiceChangerTelemetry::new());
        let mut bridge = VoiceChangerBridge::spawn(sr, &cfg, Arc::clone(&telemetry));

        // Wait up to 4s while feeding real-time 10 ms silent ALSA callbacks until Active
        let start_wait = Instant::now();
        let mut period_buf = vec![0.0f32; period];
        let mut next_tick = Instant::now();
        while telemetry.status() != VoiceChangerStatus::Active {
            assert!(
                start_wait.elapsed() < Duration::from_secs(6),
                "Timed out waiting for VoiceChangerStatus::Active (got {:?}, err={:?})",
                telemetry.status(),
                telemetry.last_error()
            );
            period_buf.fill(0.0);
            bridge.process_interleaved(&mut period_buf, 1, &cfg);
            assert!(
                !telemetry.is_xrun(),
                "False XRUN reported during initial model compilation"
            );
            next_tick += Duration::from_millis(10);
            let now = Instant::now();
            if next_tick > now {
                thread::sleep(next_tick - now);
            }
        }
        println!(
            "Engine Active on '{}' in {:.0} ms",
            telemetry.active_ep_label(),
            start_wait.elapsed().as_secs_f64() * 1000.0
        );

        // Synthesize realistic harmonic vowel+formant test speech with silence transitions
        let gen_speech_sample = |sample_idx: usize| -> f32 {
            let t = sample_idx as f32 / sr as f32;
            // Alternate 0.25s silence -> 1.3s speech -> 0.25s silence
            let phase_in_cycle = t % 1.8;
            let env = if !(0.20..1.50).contains(&phase_in_cycle) {
                0.0
            } else if phase_in_cycle < 0.24 {
                (phase_in_cycle - 0.20) / 0.04
            } else if phase_in_cycle > 1.42 {
                (1.50 - phase_in_cycle) / 0.08
            } else {
                1.0
            };
            if env <= 0.0 {
                return 0.0;
            }
            let f0 = 135.0 + 18.0 * (2.0 * std::f32::consts::PI * 2.3 * t).sin();
            let s: f32 = (1..=8)
                .map(|h| {
                    let amp = 1.0 / (h as f32).powf(0.85);
                    amp * (2.0 * std::f32::consts::PI * f0 * (h as f32) * t).sin()
                })
                .sum();
            s * 0.12 * env
        };

        for &chunk_ms in &[60u32, 80, 120, 60] {
            cfg.current.chunk_ms = chunk_ms;
            let mut xrun_periods = 0usize;
            let mut max_infer_ms = 0.0f32;
            let mut out_rms_acc = 0.0f64;
            let mut out_samples = 0usize;
            let mut max_step = 0.0f32;
            let mut prev_s = 0.0f32;

            // Stream 1.8 seconds (180 x 10ms real-time ALSA periods) per chunk setting
            next_tick = Instant::now();
            for p in 0..180usize {
                let base_idx = p * period;
                for (i, slot) in period_buf.iter_mut().enumerate() {
                    *slot = gen_speech_sample(base_idx + i);
                }
                bridge.process_interleaved(&mut period_buf, 1, &cfg);

                if telemetry.is_xrun() {
                    xrun_periods += 1;
                }
                max_infer_ms = max_infer_ms.max(telemetry.inference_ms());
                for &y in &period_buf {
                    assert!(y.is_finite(), "Non-finite output sample");
                    if out_samples > 0 {
                        max_step = max_step.max((y - prev_s).abs());
                    }
                    prev_s = y;
                    out_rms_acc += f64::from(y) * f64::from(y);
                    out_samples += 1;
                }

                next_tick += Duration::from_millis(10);
                let now = Instant::now();
                if next_tick > now {
                    thread::sleep(next_tick - now);
                }
            }

            let out_rms = (out_rms_acc / out_samples.max(1) as f64).sqrt();
            println!(
                "[chunk_ms={chunk_ms:>3}] xrun_periods={xrun_periods}, max_infer_ms={max_infer_ms:.1} ms, nominal_latency={:.0} ms, out_rms={out_rms:.4}, max_step={max_step:.4}",
                telemetry.latency_ms()
            );
            assert_eq!(
                xrun_periods, 0,
                "Expected 0 xruns at chunk_ms={chunk_ms}, got {xrun_periods}"
            );
            assert!(
                max_infer_ms < chunk_ms as f32,
                "Expected max_infer_ms < {chunk_ms} ms, got {max_infer_ms:.1} ms"
            );
            assert!(
                out_rms > 0.01,
                "Expected audible converted voice output at chunk_ms={chunk_ms}, got rms={out_rms}"
            );
        }
    }
}
