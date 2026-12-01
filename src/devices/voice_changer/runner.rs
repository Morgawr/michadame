use crate::config::{VcExecutionProvider, VoiceChangerPreset, VoiceModelId, VoiceModelKind};
use crate::devices::voice_changer::model_sync::{
    builtin_voice_model_path, contentvec_model_path, rmvpe_model_path, runtime_dir,
    runtime_dylib_path, ORT_LIB_LINKNAME,
};
use crate::devices::voice_changer::rmvpe::{
    decode_rmvpe_salience, shift_and_quantize_f0, RmvpeFrontend, SalienceDecodeConfig, RMVPE_N_MEL,
};
use half::f16;
use ort::ep::{self, ExecutionProvider};
use ort::session::builder::{GraphOptimizationLevel, SessionBuilder};
use ort::session::Session;
use ort::value::{DynValue, Tensor, TensorElementType, ValueType};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const CONTENTVEC_DIM: usize = 768;

static ORT_LOADED_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);

fn default_cpu_threads() -> usize {
    let total = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    // Use up to 4 spinning threads for CPU ContentVec so video/CRT rendering,
    // Vulkan submission, and ALSA capture always have dedicated uncontended cores.
    (total / 2).clamp(2, 4)
}

fn ort_library_candidates(vc_dir: &Path, preferred_ep: VcExecutionProvider) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(env_path) = std::env::var("ORT_DYLIB_PATH") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed));
        }
    }
    if preferred_ep == VcExecutionProvider::RocmMiGraphX {
        candidates.push(PathBuf::from("/opt/rocm/lib/libonnxruntime.so"));
    }
    candidates.extend([
        runtime_dylib_path(vc_dir),
        runtime_dir(vc_dir).join(ORT_LIB_LINKNAME),
        PathBuf::from("/opt/rocm/lib/libonnxruntime.so"),
        PathBuf::from("/usr/lib64/libonnxruntime.so"),
        PathBuf::from("/usr/lib/x86_64-linux-gnu/libonnxruntime.so"),
        PathBuf::from("/usr/lib/libonnxruntime.so"),
    ]);
    candidates
}

fn try_init_ort_library(cand: &Path) -> Result<(), String> {
    let builder = ort::init_from(cand).map_err(|e| format!("{}: {e}", cand.display()))?;
    let _ = builder.with_name("michadame-vc").commit();
    if let Ok(env) = ort::environment::Environment::current() {
        env.set_log_level(ort::logging::LogLevel::Error);
    }
    tracing::info!(
        "Voice Changer initialized ONNX Runtime from {}",
        cand.display()
    );
    Ok(())
}

/// Ensures `libonnxruntime` is dynamically loaded into `ort` once per process.
/// Never panics if no library is installed; returns a descriptive `Err` instead,
/// and allows retrying later after the user finishes a 1-click runtime download.
pub fn ensure_ort_initialized(
    vc_dir: &Path,
    preferred_ep: VcExecutionProvider,
) -> Result<PathBuf, String> {
    let mut guard = ORT_LOADED_PATH
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = guard.as_ref() {
        return Ok(existing.clone());
    }

    let mut last_err = String::from("ONNX Runtime library not found");
    for cand in ort_library_candidates(vc_dir, preferred_ep) {
        if !cand.exists() {
            continue;
        }
        match try_init_ort_library(&cand) {
            Ok(()) => {
                *guard = Some(cand.clone());
                return Ok(cand);
            }
            Err(err) => last_err = err,
        }
    }

    Err(format!(
        "Could not load ONNX Runtime ({last_err}). Click Download in the Voice Changer tab."
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EpChoice {
    WebGpuVulkan,
    MiGraphX,
    Rocm,
    Cuda,
    Cpu,
}

impl EpChoice {
    fn label(self) -> &'static str {
        match self {
            Self::WebGpuVulkan => "GPU (Vulkan / WebGPU)",
            Self::MiGraphX => "GPU (AMD MIGraphX)",
            Self::Rocm => "GPU (AMD ROCm)",
            Self::Cuda => "GPU (NVIDIA CUDA)",
            Self::Cpu => "CPU (Multi-Thread)",
        }
    }
}

fn candidate_eps(pref: VcExecutionProvider) -> &'static [EpChoice] {
    match pref {
        VcExecutionProvider::AutoGpu => &[
            EpChoice::WebGpuVulkan,
            EpChoice::MiGraphX,
            EpChoice::Rocm,
            EpChoice::Cuda,
            EpChoice::Cpu,
        ],
        VcExecutionProvider::WebGpuVulkan => &[EpChoice::WebGpuVulkan, EpChoice::Cpu],
        VcExecutionProvider::RocmMiGraphX => &[EpChoice::MiGraphX, EpChoice::Rocm, EpChoice::Cpu],
        VcExecutionProvider::Cuda => &[EpChoice::Cuda, EpChoice::Cpu],
        VcExecutionProvider::CpuOnly => &[EpChoice::Cpu],
    }
}

fn configure_session_builder(
    choice: EpChoice,
    cpu_threads: usize,
) -> Result<SessionBuilder, String> {
    // Keep GPU session host helper threads minimal (1, non-spinning) so CPU-side Stage 1
    // ContentVec runs at full AVX2 speed without OpenMP/thread-pool contention.
    let is_cpu = choice == EpChoice::Cpu;
    let intra_threads = if is_cpu { cpu_threads } else { 1 };
    let builder = Session::builder().map_err(|e| format!("ORT SessionBuilder failed: {e}"))?;
    Ok(builder
        .with_optimization_level(GraphOptimizationLevel::Level3)
        .unwrap_or_else(|e| e.recover())
        .with_intra_threads(intra_threads)
        .unwrap_or_else(|e| e.recover())
        .with_intra_op_spinning(is_cpu)
        .unwrap_or_else(|e| e.recover())
        .with_inter_threads(1)
        .unwrap_or_else(|e| e.recover())
        .with_inter_op_spinning(false)
        .unwrap_or_else(|e| e.recover()))
}

fn register_execution_provider(builder: &mut SessionBuilder, choice: EpChoice) -> bool {
    match choice {
        EpChoice::WebGpuVulkan => {
            let ep =
                ep::WebGPU::default().with_dawn_backend_type(ep::webgpu::DawnBackendType::Vulkan);
            ep.is_available().unwrap_or(false) && ep.register(builder).is_ok()
        }
        EpChoice::MiGraphX => {
            let ep = ep::MIGraphX::default();
            ep.is_available().unwrap_or(false) && ep.register(builder).is_ok()
        }
        EpChoice::Rocm => {
            let ep = ep::ROCm::default();
            ep.is_available().unwrap_or(false) && ep.register(builder).is_ok()
        }
        EpChoice::Cuda => {
            let ep = ep::CUDA::default();
            ep.is_available().unwrap_or(false) && ep.register(builder).is_ok()
        }
        EpChoice::Cpu => true,
    }
}

fn try_build_session_for_ep(
    model_path: &Path,
    choice: EpChoice,
    cpu_threads: usize,
) -> Result<Option<Session>, String> {
    let mut builder = configure_session_builder(choice, cpu_threads)?;
    if !register_execution_provider(&mut builder, choice) {
        return Ok(None);
    }
    builder
        .commit_from_file(model_path)
        .map(Some)
        .map_err(|e| format!("{} failed on {}: {e}", choice.label(), model_path.display()))
}

fn build_session_with_ep(
    model_path: &Path,
    pref: VcExecutionProvider,
) -> Result<(Session, &'static str), String> {
    if !model_path.is_file() {
        return Err(format!("Model file missing: {}", model_path.display()));
    }

    let cpu_threads = default_cpu_threads();
    let mut last_err = String::new();
    for &choice in candidate_eps(pref) {
        match try_build_session_for_ep(model_path, choice, cpu_threads) {
            Ok(Some(sess)) => return Ok((sess, choice.label())),
            Ok(None) => {}
            Err(err) => {
                tracing::warn!("{err}");
                last_err = err;
            }
        }
    }

    Err(format!(
        "Failed to load ONNX session {}: {last_err}",
        model_path.display()
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ContentVecSchema {
    /// `input_values: f32 [1, N]`, optional `attention_mask: i64 [1, N]` (`TigreGotico/voiceclonnx-rvc`)
    InputValues { has_attention_mask: bool },
    /// `source: f32 [1, 1, N]` (`vec-768-layer-12.onnx` / `ozada` format)
    Source3D,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NetGSchema {
    /// `wok000/vcclient_model` (`VC_CLIENT` v2 / v3): `feats`, `p_len`, `pitch`, `pitchf`, `sid`
    VcClient { has_pitch: bool, feats_f16: bool },
    /// Standard RVC WebUI / Applio / voiceclonnx export: `phone`, `phone_lengths`, `pitch`, `pitchf`, `ds`, `rnd`
    StandardRvc {
        has_pitch: bool,
        has_rnd: bool,
        feats_f16: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LoadedVoiceKey {
    BuiltIn(VoiceModelId),
    Custom(PathBuf),
}

#[derive(Clone, Copy)]
struct NetGBindings {
    feats_name: &'static str,
    len_name: &'static str,
    sid_name: &'static str,
    has_pitch: bool,
    has_rnd: bool,
    use_f16: bool,
}

impl NetGSchema {
    fn bindings(self) -> NetGBindings {
        match self {
            Self::VcClient {
                has_pitch,
                feats_f16,
            } => NetGBindings {
                feats_name: "feats",
                len_name: "p_len",
                sid_name: "sid",
                has_pitch,
                has_rnd: false,
                use_f16: feats_f16,
            },
            Self::StandardRvc {
                has_pitch,
                has_rnd,
                feats_f16,
            } => NetGBindings {
                feats_name: "phone",
                len_name: "phone_lengths",
                sid_name: "ds",
                has_pitch,
                has_rnd,
                use_f16: feats_f16,
            },
        }
    }
}

#[derive(Default)]
struct GeneratorBuffers {
    feats: Vec<f32>,
    pitch: Vec<i64>,
    pitchf: Vec<f32>,
    f16_buf: Vec<f16>,
    rnd_buf: Vec<f32>,
}

#[derive(Clone, Copy)]
struct FeatsTensorSpec {
    name: &'static str,
    t_frames: usize,
    use_f16: bool,
}

#[derive(Clone, Copy)]
struct RndTensorSpec {
    t_frames: usize,
    use_f16: bool,
}

struct VoiceSynthesizer {
    session: Session,
    schema: NetGSchema,
    output_f16: bool,
    sample_rate: u32,
    upsample_feats_2x: bool,
}

impl VoiceSynthesizer {
    fn load(path: &Path, pref: VcExecutionProvider) -> Result<(Self, &'static str), String> {
        let (session, ep_label) = build_session_with_ep(path, pref)?;
        let (schema, output_f16) = inspect_net_g_schema(&session, path)?;
        let sample_rate = detect_model_sample_rate(&session, path);

        let mut synth = Self {
            session,
            schema,
            output_f16,
            sample_rate,
            upsample_feats_2x: true,
        };
        synth.warm_up_and_detect_rate();
        Ok((synth, ep_label))
    }

    /// Warm up GPU compute pipelines across all streaming chunk tail sizes (40/60/80/120 ms)
    /// and auto-detect whether the ONNX graph expects 100 Hz (`upsample_feats_2x = true`)
    /// vs 50 Hz features.
    fn warm_up_and_detect_rate(&mut self) {
        let mut buffers = GeneratorBuffers::default();
        let mut probe_out = Vec::new();
        for &probe_t in &[18usize, 20, 22, 26] {
            buffers.feats.clear();
            buffers.feats.resize(probe_t * CONTENTVEC_DIM, 0.0);
            buffers.pitch.clear();
            buffers.pitch.resize(probe_t, 1);
            buffers.pitchf.clear();
            buffers.pitchf.resize(probe_t, 0.0);
            if self
                .run_generator(&mut buffers, probe_t, &mut probe_out)
                .is_ok()
                && !probe_out.is_empty()
                && probe_t == 22
            {
                let samples_per_frame = probe_out.len() / probe_t;
                // At 40k/48k, 100 Hz yields 400/480 samples/frame; 50 Hz yields 800/960.
                let threshold_50hz = (self.sample_rate as usize) / 70;
                self.upsample_feats_2x = samples_per_frame < threshold_50hz;
            }
        }
    }

    fn run_generator(
        &mut self,
        buffers: &mut GeneratorBuffers,
        t_frames: usize,
        audio_out: &mut Vec<f32>,
    ) -> Result<(), String> {
        let inputs = build_generator_inputs(self.schema, buffers, t_frames)?;
        let outputs = self
            .session
            .run(inputs)
            .map_err(|e| format!("RVC generator inference failed: {e}"))?;

        if outputs.len() == 0 {
            return Err("RVC generator returned zero outputs".to_string());
        }
        extract_generator_audio(&outputs[0], self.output_f16, audio_out)
    }
}

fn is_f16_tensor(dtype: &ValueType) -> bool {
    matches!(
        dtype,
        ValueType::Tensor {
            ty: TensorElementType::Float16,
            ..
        }
    )
}

fn inspect_net_g_schema(session: &Session, path: &Path) -> Result<(NetGSchema, bool), String> {
    let input_names: Vec<&str> = session.inputs().iter().map(|i| i.name()).collect();
    let feats_f16 = session
        .inputs()
        .iter()
        .any(|i| (i.name() == "feats" || i.name() == "phone") && is_f16_tensor(i.dtype()));
    let has = |target: &str| input_names.contains(&target);

    let schema = if has("feats") && has("p_len") {
        NetGSchema::VcClient {
            has_pitch: has("pitch") && has("pitchf"),
            feats_f16,
        }
    } else if has("phone") && has("phone_lengths") {
        NetGSchema::StandardRvc {
            has_pitch: has("pitch") && has("pitchf"),
            has_rnd: has("rnd"),
            feats_f16,
        }
    } else {
        return Err(format!(
            "Unsupported RVC ONNX input signature {:?} in {}",
            input_names,
            path.display()
        ));
    };

    let output_f16 = session
        .outputs()
        .first()
        .is_some_and(|o| is_f16_tensor(o.dtype()));
    Ok((schema, output_f16))
}

fn build_feats_tensor(
    spec: FeatsTensorSpec,
    buffers: &mut GeneratorBuffers,
) -> Result<(&'static str, DynValue), String> {
    let feat_len = spec.t_frames * CONTENTVEC_DIM;
    let shape = [1usize, spec.t_frames, CONTENTVEC_DIM];
    let val = if spec.use_f16 {
        buffers.f16_buf.clear();
        buffers
            .f16_buf
            .extend(buffers.feats[..feat_len].iter().map(|&x| f16::from_f32(x)));
        Tensor::from_array((shape, buffers.f16_buf.clone().into_boxed_slice()))
            .map_err(|e| format!("{} f16 tensor error: {e}", spec.name))?
            .into_dyn()
    } else {
        Tensor::from_array((shape, buffers.feats[..feat_len].to_vec().into_boxed_slice()))
            .map_err(|e| format!("{} f32 tensor error: {e}", spec.name))?
            .into_dyn()
    };
    Ok((spec.name, val))
}

fn build_i64_scalar_tensor(
    name: &'static str,
    value: i64,
) -> Result<(&'static str, DynValue), String> {
    let tensor = Tensor::from_array(([1usize], vec![value].into_boxed_slice()))
        .map_err(|e| format!("{name} tensor error: {e}"))?
        .into_dyn();
    Ok((name, tensor))
}

fn push_pitch_tensors(
    inputs: &mut Vec<(&'static str, DynValue)>,
    buffers: &GeneratorBuffers,
    t_frames: usize,
) -> Result<(), String> {
    let shape = [1usize, t_frames];
    let pitch = Tensor::from_array((shape, buffers.pitch[..t_frames].to_vec().into_boxed_slice()))
        .map_err(|e| format!("pitch tensor error: {e}"))?
        .into_dyn();
    let pitchf = Tensor::from_array((
        shape,
        buffers.pitchf[..t_frames].to_vec().into_boxed_slice(),
    ))
    .map_err(|e| format!("pitchf tensor error: {e}"))?
    .into_dyn();
    inputs.push(("pitch", pitch));
    inputs.push(("pitchf", pitchf));
    Ok(())
}

fn ensure_rnd_buffer(rnd_buf: &mut Vec<f32>, rnd_len: usize) {
    if rnd_buf.len() >= rnd_len {
        return;
    }
    // Deterministic low-variance pseudo-Gaussian excitation vector
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    rnd_buf.resize_with(rnd_len, || {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let u = ((seed >> 40) as f32) / ((1u32 << 24) as f32);
        (u - 0.5) * 0.6
    });
}

fn build_rnd_tensor(
    spec: RndTensorSpec,
    rnd_buf: &mut Vec<f32>,
) -> Result<(&'static str, DynValue), String> {
    let rnd_len = 192 * spec.t_frames;
    ensure_rnd_buffer(rnd_buf, rnd_len);
    let shape = [1usize, 192, spec.t_frames];
    let val = if spec.use_f16 {
        let rnd_f16: Vec<f16> = rnd_buf[..rnd_len]
            .iter()
            .map(|&x| f16::from_f32(x))
            .collect();
        Tensor::from_array((shape, rnd_f16.into_boxed_slice()))
            .map_err(|e| format!("rnd f16 tensor error: {e}"))?
            .into_dyn()
    } else {
        Tensor::from_array((shape, rnd_buf[..rnd_len].to_vec().into_boxed_slice()))
            .map_err(|e| format!("rnd tensor error: {e}"))?
            .into_dyn()
    };
    Ok(("rnd", val))
}

fn build_generator_inputs(
    schema: NetGSchema,
    buffers: &mut GeneratorBuffers,
    t_frames: usize,
) -> Result<Vec<(&'static str, DynValue)>, String> {
    let b = schema.bindings();
    let mut inputs = Vec::with_capacity(6);
    let feats_spec = FeatsTensorSpec {
        name: b.feats_name,
        t_frames,
        use_f16: b.use_f16,
    };
    inputs.push(build_feats_tensor(feats_spec, buffers)?);
    inputs.push(build_i64_scalar_tensor(b.len_name, t_frames as i64)?);
    if b.has_pitch {
        push_pitch_tensors(&mut inputs, buffers, t_frames)?;
    }
    inputs.push(build_i64_scalar_tensor(b.sid_name, 0)?);
    if b.has_rnd {
        let rnd_spec = RndTensorSpec {
            t_frames,
            use_f16: b.use_f16,
        };
        inputs.push(build_rnd_tensor(rnd_spec, &mut buffers.rnd_buf)?);
    }
    Ok(inputs)
}

fn sanitize_audio_sample(sample: f32) -> f32 {
    if sample.is_finite() {
        sample.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

fn extract_generator_audio(
    first: &DynValue,
    output_f16: bool,
    audio_out: &mut Vec<f32>,
) -> Result<(), String> {
    audio_out.clear();
    if output_f16 {
        let (_shape, slice) = first
            .try_extract_tensor::<f16>()
            .map_err(|e| format!("Failed to extract f16 audio output: {e}"))?;
        audio_out.reserve(slice.len());
        audio_out.extend(slice.iter().map(|&v| sanitize_audio_sample(v.to_f32())));
    } else {
        let (_shape, slice) = first
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("Failed to extract f32 audio output: {e}"))?;
        audio_out.reserve(slice.len());
        audio_out.extend(slice.iter().map(|&s| sanitize_audio_sample(s)));
    }
    Ok(())
}

fn valid_sample_rate(sr: u32) -> Option<u32> {
    (16_000..=96_000).contains(&sr).then_some(sr)
}

fn sample_rate_from_metadata_json(json_str: &str) -> Option<u32> {
    let val = serde_json::from_str::<serde_json::Value>(json_str).ok()?;
    ["samplingRate", "sample_rate", "sr"]
        .into_iter()
        .find_map(|field| {
            val.get(field)?
                .as_u64()
                .and_then(|n| valid_sample_rate(n as u32))
        })
}

fn sample_rate_from_session_metadata(session: &Session) -> Option<u32> {
    let meta = session.metadata().ok()?;
    let direct = ["sample_rate", "sr", "samplingRate"]
        .into_iter()
        .find_map(|key| {
            meta.custom(key)?
                .trim()
                .parse::<u32>()
                .ok()
                .and_then(valid_sample_rate)
        });
    direct.or_else(|| sample_rate_from_metadata_json(&meta.custom("metadata")?))
}

fn sample_rate_from_filename(path: &Path) -> u32 {
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if fname.contains("48k") || fname.contains("48000") {
        48_000
    } else if fname.contains("32k") || fname.contains("32000") {
        32_000
    } else {
        40_000
    }
}

fn detect_model_sample_rate(session: &Session, path: &Path) -> u32 {
    sample_rate_from_session_metadata(session).unwrap_or_else(|| sample_rate_from_filename(path))
}

/// Tail-sliced phonetic features + RMVPE log-mel spectrogram passed from Stage 1 (`FeatureExtractor`)
/// to Stage 2 (`VoiceVocoder`) in the pipelined real-time worker.
#[derive(Clone, Default)]
pub struct ExtractedFeatures {
    pub cv_tail_feats: Vec<f32>,
    pub tail_cv_frames: usize,
    pub mel_buf: Vec<f32>,
    pub n_mel_frames: usize,
    pub t_mel_padded: usize,
    pub tail_audio_16k: Vec<f32>,
}

impl ExtractedFeatures {
    fn clear(&mut self) {
        self.cv_tail_feats.clear();
        self.tail_cv_frames = 0;
        self.mel_buf.clear();
        self.n_mel_frames = 0;
        self.t_mel_padded = 0;
        self.tail_audio_16k.clear();
    }
}

fn detect_contentvec_schema(session: &Session) -> ContentVecSchema {
    let has_source = session.inputs().iter().any(|i| i.name() == "source");
    if has_source {
        return ContentVecSchema::Source3D;
    }
    let has_attention_mask = session
        .inputs()
        .iter()
        .any(|i| i.name() == "attention_mask");
    ContentVecSchema::InputValues { has_attention_mask }
}

fn reflect_pad_contentvec(window_16k: &[f32], dst: &mut Vec<f32>) {
    // Reflect-pad `(40, 40)` around ContentVec's 400-sample receptive field so `N` input
    // samples at 16 kHz yield `N / 320` exact 50 Hz phonetic frames.
    dst.clear();
    dst.reserve(window_16k.len() + 80);
    let last = window_16k.len() - 1;
    dst.extend((0..40).map(|i| window_16k[(40 - i).min(last)]));
    dst.extend_from_slice(window_16k);
    dst.extend((0..40).map(|i| window_16k[window_16k.len().saturating_sub(2 + i)]));
}

fn build_attention_mask_tensor(
    n_samples: usize,
    attn_mask_buf: &mut Vec<i64>,
) -> Result<(&'static str, DynValue), String> {
    if attn_mask_buf.len() < n_samples {
        attn_mask_buf.resize(n_samples, 1i64);
    }
    let mask = Tensor::from_array((
        [1usize, n_samples],
        attn_mask_buf[..n_samples].to_vec().into_boxed_slice(),
    ))
    .map_err(|e| format!("ContentVec attention_mask error: {e}"))?
    .into_dyn();
    Ok(("attention_mask", mask))
}

fn build_contentvec_inputs(
    schema: ContentVecSchema,
    padded: &[f32],
    attn_mask_buf: &mut Vec<i64>,
) -> Result<Vec<(&'static str, DynValue)>, String> {
    let n_samples = padded.len();
    let mut inputs = Vec::with_capacity(2);
    match schema {
        ContentVecSchema::Source3D => {
            let src =
                Tensor::from_array(([1usize, 1, n_samples], padded.to_vec().into_boxed_slice()))
                    .map_err(|e| format!("ContentVec source tensor error: {e}"))?
                    .into_dyn();
            inputs.push(("source", src));
        }
        ContentVecSchema::InputValues { has_attention_mask } => {
            let iv = Tensor::from_array(([1usize, n_samples], padded.to_vec().into_boxed_slice()))
                .map_err(|e| format!("ContentVec input_values error: {e}"))?
                .into_dyn();
            inputs.push(("input_values", iv));
            if has_attention_mask {
                inputs.push(build_attention_mask_tensor(n_samples, attn_mask_buf)?);
            }
        }
    }
    Ok(inputs)
}

fn warm_up_contentvec(session: &mut Session, schema: ContentVecSchema) {
    let warm_wav = vec![0.0f32; 8_720];
    let mut mask_buf = Vec::new();
    if let Ok(inputs) = build_contentvec_inputs(schema, &warm_wav, &mut mask_buf) {
        let _ = session.run(inputs);
    }
}

/// Stage 1 of the real-time RVC pipeline: runs full-context `ContentVec` 768d extraction
/// (so `GroupNorm` and `pos_conv` see 400+ ms of past speech + lookahead) and computes
/// the tail-sliced 128-bin RMVPE log-mel spectrogram (`t_padded == 32`).
///
/// Under `AutoGpu` / `WebGpuVulkan`, `ContentVec` is bound to multi-thread CPU so Stage 1
/// executes completely in parallel with Stage 2 (`RMVPE` + `NetG` on Vulkan/WebGPU), avoiding
/// `HubertModel` dynamic-mask CPU/GPU sync stalls and Dawn pipeline switching.
pub struct FeatureExtractor {
    ep_pref: VcExecutionProvider,
    cv_session: Session,
    cv_schema: ContentVecSchema,
    rmvpe_frontend: RmvpeFrontend,
    cv_padded: Vec<f32>,
    cv_full_feats: Vec<f32>,
    attn_mask_buf: Vec<i64>,
}

impl FeatureExtractor {
    pub fn load(vc_dir: &Path, ep_pref: VcExecutionProvider) -> Result<Self, String> {
        ensure_ort_initialized(vc_dir, ep_pref)?;
        let cv_path = contentvec_model_path(vc_dir);

        let cv_ep_pref = match ep_pref {
            VcExecutionProvider::AutoGpu
            | VcExecutionProvider::WebGpuVulkan
            | VcExecutionProvider::CpuOnly => VcExecutionProvider::CpuOnly,
            VcExecutionProvider::RocmMiGraphX | VcExecutionProvider::Cuda => ep_pref,
        };

        let (mut cv_session, _cv_ep) = build_session_with_ep(&cv_path, cv_ep_pref)?;
        let cv_schema = detect_contentvec_schema(&cv_session);
        warm_up_contentvec(&mut cv_session, cv_schema);

        Ok(Self {
            ep_pref,
            cv_session,
            cv_schema,
            rmvpe_frontend: RmvpeFrontend::new(),
            cv_padded: Vec::with_capacity(16_384),
            cv_full_feats: Vec::with_capacity(128 * CONTENTVEC_DIM),
            attn_mask_buf: Vec::with_capacity(16_384),
        })
    }

    pub fn execution_provider_pref(&self) -> VcExecutionProvider {
        self.ep_pref
    }

    fn run_contentvec(&mut self, window_16k: &[f32]) -> Result<usize, String> {
        reflect_pad_contentvec(window_16k, &mut self.cv_padded);
        let cv_inputs =
            build_contentvec_inputs(self.cv_schema, &self.cv_padded, &mut self.attn_mask_buf)?;
        let cv_outputs = self
            .cv_session
            .run(cv_inputs)
            .map_err(|e| format!("ContentVec inference failed: {e}"))?;
        let (shape, slice) = cv_outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("ContentVec output extract error: {e}"))?;
        let frames = if shape.len() == 3 {
            shape[1].max(1) as usize
        } else {
            slice.len() / CONTENTVEC_DIM
        };
        self.cv_full_feats.clear();
        self.cv_full_feats
            .extend_from_slice(&slice[..frames * CONTENTVEC_DIM]);
        Ok(frames)
    }

    /// Runs full-window `ContentVec` for accurate phonetic normalization, then slices only
    /// the last `max_tail_cv_frames` (50 Hz) frames + matching 16 kHz audio tail for `RMVPE`
    /// and `NetG` synthesis.
    pub fn extract_tail(
        &mut self,
        window_16k: &[f32],
        max_tail_cv_frames: usize,
        out: &mut ExtractedFeatures,
    ) -> Result<(), String> {
        if window_16k.len() < 640 {
            out.clear();
            return Ok(());
        }

        let cv_t = self.run_contentvec(window_16k)?;
        let tail_cv = max_tail_cv_frames.clamp(2, cv_t);
        let cv_start = (cv_t - tail_cv) * CONTENTVEC_DIM;
        let cv_end = cv_t * CONTENTVEC_DIM;
        out.cv_tail_feats.clear();
        out.cv_tail_feats
            .extend_from_slice(&self.cv_full_feats[cv_start..cv_end]);
        out.tail_cv_frames = tail_cv;

        let tail_samples = (tail_cv * 320).min(window_16k.len());
        let tail_audio = &window_16k[window_16k.len() - tail_samples..];
        out.tail_audio_16k.clear();
        out.tail_audio_16k.extend_from_slice(tail_audio);

        let (n_mel_frames, t_mel_padded) = self
            .rmvpe_frontend
            .compute_log_mel(tail_audio, &mut out.mel_buf);
        out.n_mel_frames = n_mel_frames;
        out.t_mel_padded = t_mel_padded;
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct F0AlignSpec {
    target_frames: usize,
    upsample_2x: bool,
}

/// Stage 2 of the real-time RVC pipeline: runs GPU-accelerated `RMVPE` F0 decoding (`t_padded = 32`)
/// and tail-sliced `SynthesizerTrnMs768NSFsid` neural vocoding (`~18-26` frames at 100 Hz).
pub struct VoiceVocoder {
    vc_dir: PathBuf,
    ep_pref: VcExecutionProvider,
    active_ep_label: &'static str,
    rmvpe_session: Session,
    voice: Option<(LoadedVoiceKey, VoiceSynthesizer)>,
    f0_100hz: Vec<f32>,
    gen_bufs: GeneratorBuffers,
}

impl VoiceVocoder {
    pub fn load_base(vc_dir: &Path, ep_pref: VcExecutionProvider) -> Result<Self, String> {
        ensure_ort_initialized(vc_dir, ep_pref)?;
        let rm_path = rmvpe_model_path(vc_dir);
        let (mut rmvpe_session, rm_ep) = build_session_with_ep(&rm_path, ep_pref)?;

        // Warm up RMVPE shaders at the exact streaming pad size (`t_padded = 32`) so the
        // first spoken syllable never stalls compiling Vulkan/WebGPU compute pipelines.
        if let Ok(dummy_mel) = Tensor::from_array((
            [1usize, RMVPE_N_MEL, 32usize],
            vec![-11.5f32; RMVPE_N_MEL * 32].into_boxed_slice(),
        )) {
            let _ = rmvpe_session.run(vec![("input", dummy_mel.into_dyn())]);
        }

        Ok(Self {
            vc_dir: vc_dir.to_path_buf(),
            ep_pref,
            active_ep_label: rm_ep,
            rmvpe_session,
            voice: None,
            f0_100hz: Vec::with_capacity(64),
            gen_bufs: GeneratorBuffers {
                feats: Vec::with_capacity(64 * CONTENTVEC_DIM),
                pitch: Vec::with_capacity(64),
                pitchf: Vec::with_capacity(64),
                f16_buf: Vec::new(),
                rnd_buf: Vec::new(),
            },
        })
    }

    pub fn execution_provider_pref(&self) -> VcExecutionProvider {
        self.ep_pref
    }

    pub fn active_ep_label(&self) -> &'static str {
        self.active_ep_label
    }

    fn desired_voice_key(
        &self,
        preset: &VoiceChangerPreset,
    ) -> Result<(LoadedVoiceKey, PathBuf), String> {
        match preset.model_kind {
            VoiceModelKind::BuiltIn => {
                let p = builtin_voice_model_path(&self.vc_dir, preset.builtin_model);
                if !p.is_file() {
                    return Err(format!(
                        "Voice model '{}' is not downloaded yet.",
                        preset.builtin_model.short_label()
                    ));
                }
                Ok((LoadedVoiceKey::BuiltIn(preset.builtin_model), p))
            }
            VoiceModelKind::CustomOnnx => {
                let trimmed = preset.custom_model_path.trim();
                if trimmed.is_empty() {
                    return Err("Select a custom .onnx voice model file.".to_string());
                }
                let p = PathBuf::from(trimmed);
                if !p.is_file() {
                    return Err(format!("Custom .onnx model not found: {}", p.display()));
                }
                Ok((LoadedVoiceKey::Custom(p.clone()), p))
            }
        }
    }

    pub fn needs_voice_load(&self, preset: &VoiceChangerPreset) -> bool {
        let Ok((desired, _)) = self.desired_voice_key(preset) else {
            return false;
        };
        self.voice.as_ref().is_none_or(|(k, _)| *k != desired)
    }

    pub fn ensure_voice_loaded(&mut self, preset: &VoiceChangerPreset) -> Result<u32, String> {
        let (desired_key, model_path) = self.desired_voice_key(preset)?;

        if let Some((loaded_key, synth)) = &self.voice {
            if *loaded_key == desired_key {
                return Ok(synth.sample_rate);
            }
        }

        let (synth, voice_ep) = VoiceSynthesizer::load(&model_path, self.ep_pref)?;
        self.active_ep_label = voice_ep;
        let sr = synth.sample_rate;
        self.voice = Some((desired_key, synth));
        Ok(sr)
    }

    /// Exact nearest-neighbor 2x upsampling (`F.interpolate(scale_factor=2, mode='nearest')`)
    /// matching RVC v2 `SynthesizerTrnMs768NSFsid` training so plosive consonants stay crisp.
    fn prepare_upsampled_feats(&mut self, feats: &ExtractedFeatures, upsample_2x: bool) -> usize {
        let tail_cv = feats.tail_cv_frames;
        let target_frames = if upsample_2x { tail_cv * 2 } else { tail_cv };
        self.gen_bufs.feats.clear();
        if upsample_2x {
            self.gen_bufs.feats.reserve(target_frames * CONTENTVEC_DIM);
            let (frames, _) =
                feats.cv_tail_feats[..tail_cv * CONTENTVEC_DIM].as_chunks::<CONTENTVEC_DIM>();
            for frame in frames {
                self.gen_bufs.feats.extend_from_slice(frame);
                self.gen_bufs.feats.extend_from_slice(frame);
            }
        } else {
            self.gen_bufs
                .feats
                .extend_from_slice(&feats.cv_tail_feats[..tail_cv * CONTENTVEC_DIM]);
        }
        target_frames
    }

    fn run_rmvpe_f0(&mut self, feats: &ExtractedFeatures, protect: f32) -> Result<(), String> {
        let mel_tensor = Tensor::from_array((
            [1usize, RMVPE_N_MEL, feats.t_mel_padded],
            feats.mel_buf.clone().into_boxed_slice(),
        ))
        .map_err(|e| format!("RMVPE mel tensor error: {e}"))?
        .into_dyn();

        // `protect` (`0.0..=0.5`) raises unvoiced sibilant/consonant protection threshold
        // (`0.03 .. 0.085`) so breathy `s`/`sh`/`t`/`k`/`h` stay unvoiced instead of whistling.
        let voicing_threshold = 0.03 + protect.clamp(0.0, 0.5) * 0.11;
        let rm_outputs = self
            .rmvpe_session
            .run(vec![("input", mel_tensor)])
            .map_err(|e| format!("RMVPE inference failed: {e}"))?;
        let (rm_shape, rm_slice) = rm_outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("RMVPE output extract error: {e}"))?;
        decode_rmvpe_salience(
            rm_shape,
            rm_slice,
            SalienceDecodeConfig {
                n_frames: feats.n_mel_frames,
                threshold: voicing_threshold,
            },
            &mut self.f0_100hz,
        );
        Ok(())
    }

    /// Head-align F0 (`f0_100hz[0..target_frames]`) matching `center=True` STFT frame 0
    /// with upsampled ContentVec frame 0 (avoids 10 ms off-by-one pitch lag from `2*N + 1`).
    fn align_f0_frames(&mut self, spec: F0AlignSpec) {
        self.gen_bufs.pitchf.clear();
        if spec.upsample_2x {
            let take = spec.target_frames.min(self.f0_100hz.len());
            self.gen_bufs
                .pitchf
                .extend_from_slice(&self.f0_100hz[..take]);
            self.gen_bufs.pitchf.resize(spec.target_frames, 0.0);
        } else {
            let last_idx = self.f0_100hz.len().saturating_sub(1);
            self.gen_bufs
                .pitchf
                .extend((0..spec.target_frames).map(|i| {
                    let src_idx = (i * 2).min(last_idx);
                    self.f0_100hz.get(src_idx).copied().unwrap_or(0.0)
                }));
        }
    }

    /// Mild unvoiced consonant feature damping when `protect` is active so high-pitched
    /// models don't inject metallic vocal-cord artifacts into sibilants/breaths.
    fn damp_unvoiced_features(&mut self, protect: f32) {
        let blend = protect.clamp(0.0, 0.5) * 0.25;
        let target_frames = self.gen_bufs.pitchf.len();
        if blend <= 0.01 || target_frames < 2 {
            return;
        }
        for t in 1..target_frames {
            if self.gen_bufs.pitchf[t] != 0.0 {
                continue;
            }
            let prev_off = (t - 1) * CONTENTVEC_DIM;
            let cur_off = t * CONTENTVEC_DIM;
            for d in 0..CONTENTVEC_DIM {
                let sm = self.gen_bufs.feats[prev_off + d] * blend
                    + self.gen_bufs.feats[cur_off + d] * (1.0 - blend);
                self.gen_bufs.feats[cur_off + d] = sm;
            }
        }
    }

    /// Synthesizes target voice audio at generator sample rate (`40000` or `48000` Hz)
    /// from Stage 1's tail-sliced features.
    pub fn synthesize_tail(
        &mut self,
        feats: &ExtractedFeatures,
        preset: &VoiceChangerPreset,
        out_gen_audio: &mut Vec<f32>,
    ) -> Result<u32, String> {
        let gen_sr = self.ensure_voice_loaded(preset)?;
        if feats.tail_cv_frames < 2 || feats.t_mel_padded == 0 {
            out_gen_audio.clear();
            return Ok(gen_sr);
        }

        let upsample_2x = self.voice.as_ref().is_none_or(|(_, s)| s.upsample_feats_2x);
        let target_frames = self.prepare_upsampled_feats(feats, upsample_2x);
        self.run_rmvpe_f0(feats, preset.protect)?;
        self.align_f0_frames(F0AlignSpec {
            target_frames,
            upsample_2x,
        });
        shift_and_quantize_f0(
            &mut self.gen_bufs.pitchf,
            preset.pitch_shift_semitones,
            &mut self.gen_bufs.pitch,
        );
        self.damp_unvoiced_features(preset.protect);

        let (_, synth) = self
            .voice
            .as_mut()
            .ok_or_else(|| "Voice synthesizer not loaded".to_string())?;
        synth.run_generator(&mut self.gen_bufs, target_frames, out_gen_audio)?;
        Ok(gen_sr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_candidate_ep_ordering_includes_cpu_fallback() {
        for pref in [
            VcExecutionProvider::AutoGpu,
            VcExecutionProvider::WebGpuVulkan,
            VcExecutionProvider::RocmMiGraphX,
            VcExecutionProvider::Cuda,
            VcExecutionProvider::CpuOnly,
        ] {
            let eps = candidate_eps(pref);
            assert!(!eps.is_empty());
            assert_eq!(eps.last().copied(), Some(EpChoice::Cpu));
        }
    }

    #[test]
    fn test_ort_vulkan_and_vc_client_synthesizer_smoke() {
        let Ok(smoke_dir) = std::env::var("MICHADAME_VC_SMOKE_DIR") else {
            return;
        };
        let smoke_path = Path::new(&smoke_dir);
        let dylib_src = smoke_path.join("libonnxruntime.so.1.27.0");
        let model_path = smoke_path.join("tsukuyomi_simple.onnx");
        if !dylib_src.exists() || !model_path.exists() {
            return;
        }

        let temp_vc_dir = std::env::temp_dir().join(format!(
            "michadame-vc-ort-smoke-{}-{}",
            std::process::id(),
            crate::replay::now_us()
        ));
        let rt_dir = runtime_dir(&temp_vc_dir);
        std::fs::create_dir_all(&rt_dir).unwrap();
        std::fs::copy(&dylib_src, runtime_dylib_path(&temp_vc_dir)).unwrap();
        let shared_src = smoke_path.join("libonnxruntime_providers_shared.so");
        if shared_src.exists() {
            std::fs::copy(
                &shared_src,
                rt_dir.join("libonnxruntime_providers_shared.so"),
            )
            .unwrap();
        }

        let loaded_lib =
            ensure_ort_initialized(&temp_vc_dir, VcExecutionProvider::AutoGpu).unwrap();
        assert!(loaded_lib.exists());

        let (mut synth, ep_label) =
            VoiceSynthesizer::load(&model_path, VcExecutionProvider::AutoGpu).unwrap();
        assert!(!ep_label.is_empty());
        assert_eq!(synth.sample_rate, 40_000);
        assert!(synth.upsample_feats_2x);

        let t_frames = 22usize;
        let mut buffers = GeneratorBuffers {
            feats: vec![0.02f32; t_frames * CONTENTVEC_DIM],
            pitchf: vec![220.0f32; t_frames],
            ..GeneratorBuffers::default()
        };
        shift_and_quantize_f0(&mut buffers.pitchf, 12.0, &mut buffers.pitch);

        let mut audio_out = Vec::new();
        synth
            .run_generator(&mut buffers, t_frames, &mut audio_out)
            .unwrap();

        assert_eq!(audio_out.len(), t_frames * 400);
        assert!(audio_out.iter().all(|s| s.is_finite()));

        let _ = std::fs::remove_dir_all(&temp_vc_dir);
    }
}
