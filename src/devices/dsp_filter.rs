use anyhow::{Context, Result};
use ff::{format, frame};
use ffmpeg_next as ff;
use std::collections::VecDeque;
use std::ffi::CStr;

#[derive(Clone, Copy, Debug)]
pub struct BiquadSpec {
    pub freq_hz: f32,
    pub q: f32,
    pub sample_rate_hz: f32,
}

#[derive(Clone, Debug)]
pub struct Biquad {
    b0: f32,
    b1: f32,
    b2: f32,
    a1: f32,
    a2: f32,
    s1: [f32; 2],
    s2: [f32; 2],
}

impl Biquad {
    pub fn notch(spec: BiquadSpec) -> Self {
        let w0 =
            2.0 * std::f32::consts::PI * (spec.freq_hz / spec.sample_rate_hz).clamp(0.0001, 0.499);
        let alpha = w0.sin() / (2.0 * spec.q.max(0.1));
        let cos_w0 = w0.cos();

        let b0 = 1.0;
        let b1 = -2.0 * cos_w0;
        let b2 = 1.0;
        let a0 = 1.0 + alpha;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha;

        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
            s1: [0.0; 2],
            s2: [0.0; 2],
        }
    }

    pub fn highpass(spec: BiquadSpec) -> Self {
        let w0 =
            2.0 * std::f32::consts::PI * (spec.freq_hz / spec.sample_rate_hz).clamp(0.0001, 0.499);
        let alpha = w0.sin() / (2.0 * spec.q.max(0.1));
        let cos_w0 = w0.cos();

        let b0 = (1.0 + cos_w0) * 0.5;
        let b1 = -(1.0 + cos_w0);
        let b2 = (1.0 + cos_w0) * 0.5;
        let a0 = 1.0 + alpha;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha;

        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
            s1: [0.0; 2],
            s2: [0.0; 2],
        }
    }

    pub fn lowpass(spec: BiquadSpec) -> Self {
        let w0 =
            2.0 * std::f32::consts::PI * (spec.freq_hz / spec.sample_rate_hz).clamp(0.0001, 0.499);
        let alpha = w0.sin() / (2.0 * spec.q.max(0.1));
        let cos_w0 = w0.cos();

        let b0 = (1.0 - cos_w0) * 0.5;
        let b1 = 1.0 - cos_w0;
        let b2 = (1.0 - cos_w0) * 0.5;
        let a0 = 1.0 + alpha;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha;

        Self {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
            s1: [0.0; 2],
            s2: [0.0; 2],
        }
    }

    #[inline(always)]
    pub fn tick(&mut self, ch: usize, x: f32) -> f32 {
        let c = ch.min(1);
        let y = self.b0 * x + self.s1[c];
        self.s1[c] = self.b1 * x - self.a1 * y + self.s2[c];
        self.s2[c] = self.b2 * x - self.a2 * y;
        y
    }

    pub fn reset(&mut self) {
        self.s1 = [0.0; 2];
        self.s2 = [0.0; 2];
    }

    #[inline]
    fn update_coeffs_from(&mut self, other: &Self) {
        self.b0 = other.b0;
        self.b1 = other.b1;
        self.b2 = other.b2;
        self.a1 = other.a1;
        self.a2 = other.a2;
    }
}

/// 4th-Order Linkwitz-Riley (LR4) Crossover Filter
///
/// Splits stereo audio into Low (< fc) and High (>= fc) bands.
/// Composed of two cascaded 2nd-order Butterworth filters (Q = 1/√2).
/// When summed, low + high produces an exact flat magnitude response (0.00 dB)
/// across all frequencies with zero ripple.
#[derive(Clone, Debug)]
pub struct Lr4Crossover {
    lp1: Biquad,
    lp2: Biquad,
    hp1: Biquad,
    hp2: Biquad,
}

impl Lr4Crossover {
    pub fn new(fc: f32, fs: f32) -> Self {
        let spec = BiquadSpec {
            freq_hz: fc,
            q: 1.0 / std::f32::consts::SQRT_2,
            sample_rate_hz: fs,
        };
        Self {
            lp1: Biquad::lowpass(spec),
            lp2: Biquad::lowpass(spec),
            hp1: Biquad::highpass(spec),
            hp2: Biquad::highpass(spec),
        }
    }

    pub fn update_crossover(&mut self, fc: f32, fs: f32) {
        let spec = BiquadSpec {
            freq_hz: fc,
            q: 1.0 / std::f32::consts::SQRT_2,
            sample_rate_hz: fs,
        };
        let lp = Biquad::lowpass(spec);
        let hp = Biquad::highpass(spec);
        self.lp1.update_coeffs_from(&lp);
        self.lp2.update_coeffs_from(&lp);
        self.hp1.update_coeffs_from(&hp);
        self.hp2.update_coeffs_from(&hp);
    }

    #[inline(always)]
    pub fn split(&mut self, ch: usize, x: f32) -> (f32, f32) {
        let low = self.lp2.tick(ch, self.lp1.tick(ch, x));
        let high = self.hp2.tick(ch, self.hp1.tick(ch, x));
        (low, high)
    }

    pub fn reset(&mut self) {
        self.lp1.reset();
        self.lp2.reset();
        self.hp1.reset();
        self.hp2.reset();
    }
}

#[derive(Clone, Copy, Debug)]
pub struct DownwardExpanderConfig {
    pub threshold_db: f32,
    pub ratio: f32,
    pub attack_ms: f32,
    pub release_ms: f32,
    pub sample_rate_hz: f32,
}

#[derive(Clone, Debug)]
pub struct DownwardExpander {
    threshold_linear: f32,
    ratio: f32,
    attack_coeff: f32,
    release_coeff: f32,
    env: [f32; 2],
}

impl DownwardExpander {
    pub fn new(config: DownwardExpanderConfig) -> Self {
        let fs = config.sample_rate_hz;
        let threshold_linear = 10.0f32.powf(config.threshold_db.clamp(-80.0, -10.0) / 20.0);
        let attack_sec = (config.attack_ms.max(0.5) * 0.001).max(1.0 / fs);
        let release_sec = (config.release_ms.max(1.0) * 0.001).max(1.0 / fs);

        let attack_coeff = (-1.0 / (attack_sec * fs)).exp();
        let release_coeff = (-1.0 / (release_sec * fs)).exp();

        Self {
            threshold_linear,
            ratio: config.ratio.clamp(1.5, 16.0),
            attack_coeff,
            release_coeff,
            env: [0.0; 2],
        }
    }

    #[inline]
    pub fn set_threshold_db(&mut self, threshold_db: f32) {
        self.threshold_linear = 10.0f32.powf(threshold_db.clamp(-80.0, -10.0) / 20.0);
    }

    #[inline(always)]
    pub fn tick(&mut self, ch: usize, x: f32) -> f32 {
        let c = ch.min(1);
        let level = x.abs();

        if level > self.env[c] {
            self.env[c] = self.attack_coeff * self.env[c] + (1.0 - self.attack_coeff) * level;
        } else {
            self.env[c] = self.release_coeff * self.env[c] + (1.0 - self.release_coeff) * level;
        }

        let env_safe = self.env[c].max(1e-6);
        let gain = if env_safe < self.threshold_linear {
            let t = env_safe / self.threshold_linear;
            let raw = if (self.ratio - 6.0).abs() <= 1e-5 {
                let t2 = t * t;
                t2 * t2 * t
            } else {
                t.powf(self.ratio - 1.0)
            };
            raw.clamp(1e-3, 1.0)
        } else {
            1.0
        };

        x * gain
    }

    pub fn reset(&mut self) {
        self.env = [0.0; 2];
    }
}

const DEFAULT_DSP_BUFFER_FRAMES: usize = 2048;
const DEFAULT_DSP_CHANNELS: usize = 2;

#[derive(Clone, Copy, Debug)]
struct DspBufferGeometry {
    buffer_size: usize,
    channels: usize,
}

#[inline]
fn dsp_fifo_capacity(geom: DspBufferGeometry) -> usize {
    geom.buffer_size.max(DEFAULT_DSP_BUFFER_FRAMES) * geom.channels.max(DEFAULT_DSP_CHANNELS) * 4
}

#[inline]
fn pop_deque_slice(deque: &mut VecDeque<f32>, dst: &mut [f32]) {
    let n = dst.len();
    let (first, second) = deque.as_slices();
    let first_copy = first.len().min(n);
    dst[..first_copy].copy_from_slice(&first[..first_copy]);
    if first_copy < n {
        let rem = n - first_copy;
        let second_copy = second.len().min(rem);
        dst[first_copy..first_copy + second_copy].copy_from_slice(&second[..second_copy]);
        if first_copy + second_copy < n {
            dst[first_copy + second_copy..].fill(0.0);
        }
    }
    let drain_len = n.min(deque.len());
    let _ = deque.drain(..drain_len);
}

pub struct RnnoiseStream {
    left: Box<nnnoiseless::DenoiseState<'static>>,
    right: Box<nnnoiseless::DenoiseState<'static>>,
    in_l: VecDeque<f32>,
    in_r: VecDeque<f32>,
    out_l: VecDeque<f32>,
    out_r: VecDeque<f32>,
}

impl RnnoiseStream {
    pub const FRAME_SIZE: usize = nnnoiseless::DenoiseState::FRAME_SIZE;
    pub const DELAY_SAMPLES: usize = Self::FRAME_SIZE * 2;

    #[cfg(test)]
    pub fn new() -> Self {
        Self::with_buffer_size(DEFAULT_DSP_BUFFER_FRAMES)
    }

    pub fn with_buffer_size(buffer_size: usize) -> Self {
        let cap = dsp_fifo_capacity(DspBufferGeometry {
            buffer_size,
            channels: DEFAULT_DSP_CHANNELS,
        })
        .max(Self::FRAME_SIZE * 4);
        let mut stream = Self {
            left: nnnoiseless::DenoiseState::new(),
            right: nnnoiseless::DenoiseState::new(),
            in_l: VecDeque::with_capacity(cap),
            in_r: VecDeque::with_capacity(cap),
            out_l: VecDeque::with_capacity(cap),
            out_r: VecDeque::with_capacity(cap),
        };
        stream.prime();
        stream
    }

    fn prime(&mut self) {
        self.in_l.clear();
        self.in_r.clear();
        self.out_l.clear();
        self.out_r.clear();
        self.out_l.resize(Self::FRAME_SIZE, 0.0);
        self.out_r.resize(Self::FRAME_SIZE, 0.0);
    }

    pub fn reset(&mut self) {
        self.left = nnnoiseless::DenoiseState::new();
        self.right = nnnoiseless::DenoiseState::new();
        self.prime();
    }

    fn enqueue_interleaved(&mut self, samples: &[f32], channels: usize) {
        if channels == 1 {
            self.in_l.extend(
                samples
                    .iter()
                    .map(|&s| (s * 32767.0).clamp(-32768.0, 32767.0)),
            );
            return;
        }
        for frame in samples.chunks_exact(channels) {
            self.in_l
                .push_back((frame[0] * 32767.0).clamp(-32768.0, 32767.0));
            self.in_r
                .push_back((frame[1] * 32767.0).clamp(-32768.0, 32767.0));
        }
    }

    fn process_queued_frames(&mut self, channels: usize) {
        let mut block_in_l = [0.0f32; Self::FRAME_SIZE];
        let mut block_in_r = [0.0f32; Self::FRAME_SIZE];
        let mut block_out_l = [0.0f32; Self::FRAME_SIZE];
        let mut block_out_r = [0.0f32; Self::FRAME_SIZE];

        while self.in_l.len() >= Self::FRAME_SIZE {
            pop_deque_slice(&mut self.in_l, &mut block_in_l);
            self.left.process_frame(&mut block_out_l, &block_in_l);
            self.out_l.extend(&block_out_l);

            if channels > 1 {
                pop_deque_slice(&mut self.in_r, &mut block_in_r);
                self.right.process_frame(&mut block_out_r, &block_in_r);
                self.out_r.extend(&block_out_r);
            }
        }
    }

    fn dequeue_interleaved(&mut self, samples: &mut [f32], channels: usize) {
        if channels == 1 {
            for s in samples.iter_mut() {
                let val = self.out_l.pop_front().unwrap_or(0.0);
                *s = (val / 32767.0).clamp(-1.0, 1.0);
            }
            return;
        }
        for frame in samples.chunks_exact_mut(channels) {
            let l = self.out_l.pop_front().unwrap_or(0.0);
            let r = self.out_r.pop_front().unwrap_or(0.0);
            frame[0] = (l / 32767.0).clamp(-1.0, 1.0);
            frame[1] = (r / 32767.0).clamp(-1.0, 1.0);
        }
    }

    pub fn process_interleaved(&mut self, samples: &mut [f32], channels: usize) {
        if channels == 0 || samples.is_empty() {
            return;
        }
        self.enqueue_interleaved(samples, channels);
        self.process_queued_frames(channels);
        self.dequeue_interleaved(samples, channels);
    }
}

#[derive(Clone, Copy, Debug)]
pub struct AfftdnParams {
    pub sample_rate: u32,
    pub nr_db: f32,
    pub nf_db: f32,
    pub track_noise: bool,
    pub gain_smooth: u32,
}

struct AfftdnGraphHandles {
    graph: ff::filter::Graph,
    in_ctx: *mut ff::sys::AVFilterContext,
    out_ctx: *mut ff::sys::AVFilterContext,
}

pub struct FfmpegAfftdnStream {
    graph: ff::filter::Graph,
    in_ctx: *mut ff::sys::AVFilterContext,
    out_ctx: *mut ff::sys::AVFilterContext,
    in_frame: frame::Audio,
    out_frame: frame::Audio,
    params: AfftdnParams,
    pts: i64,
    frame_size: usize,
    buffer_size: usize,
    in_l: VecDeque<f32>,
    in_r: VecDeque<f32>,
    out_l: VecDeque<f32>,
    out_r: VecDeque<f32>,
}

// SAFETY: `in_ctx` and `out_ctx` point to filter nodes owned exclusively by `self.graph`,
// and `FfmpegAfftdnStream` is accessed only via `&mut self` on a single worker thread at a time.
unsafe impl Send for FfmpegAfftdnStream {}

#[cfg(test)]
pub type FfmpegFilterPipeline = FfmpegAfftdnStream;

impl FfmpegAfftdnStream {
    pub fn frame_size_for(sample_rate: u32) -> usize {
        (sample_rate as usize * 125) / 10000 // exact 12.5 ms (600 at 48000 Hz)
    }

    pub fn delay_samples_for(sample_rate: u32) -> usize {
        // Algorithmic filter delay (2 * frame_size) + FIFO pre-buffer (1 * frame_size) = 3 * frame_size
        Self::frame_size_for(sample_rate) * 3
    }

    #[cfg(test)]
    pub fn new(params: AfftdnParams) -> Result<Self> {
        Self::with_buffer_size(params, DEFAULT_DSP_BUFFER_FRAMES)
    }

    fn format_afftdn_args(params: AfftdnParams) -> String {
        let nr = params.nr_db.clamp(1.0, 60.0);
        let nf = params.nf_db.clamp(-80.0, -20.0);
        let tn = i32::from(params.track_noise);
        let gs = params.gain_smooth.min(50);
        format!("nr={:.1}:nf={:.1}:tn={}:tr=0:gs={}", nr, nf, tn, gs)
    }

    fn build_graph(params: AfftdnParams) -> Result<AfftdnGraphHandles> {
        let mut graph = ff::filter::Graph::new();
        let abuffer = ff::filter::find("abuffer").context("abuffer filter not found")?;
        let abuffersink =
            ff::filter::find("abuffersink").context("abuffersink filter not found")?;
        let afftdn_filter = ff::filter::find("afftdn").context("afftdn filter not found")?;

        let args = format!(
            "time_base=1/{}:sample_rate={}:sample_fmt=fltp:channel_layout=stereo",
            params.sample_rate, params.sample_rate
        );
        let mut in_filter = graph
            .add(&abuffer, "in", &args)
            .context("Failed to add abuffer source")?;
        let afftdn_args = Self::format_afftdn_args(params);
        let mut afftdn_ctx = graph
            .add(&afftdn_filter, "afftdn", &afftdn_args)
            .context("Failed to add afftdn filter")?;
        let mut out_filter = graph
            .add(&abuffersink, "out", "")
            .context("Failed to add abuffersink sink")?;

        in_filter.link(0, &mut afftdn_ctx, 0);
        afftdn_ctx.link(0, &mut out_filter, 0);
        graph.validate().context("validate graph")?;

        let in_ctx = unsafe { in_filter.as_mut_ptr() };
        let out_ctx = unsafe { out_filter.as_mut_ptr() };
        Ok(AfftdnGraphHandles {
            graph,
            in_ctx,
            out_ctx,
        })
    }

    pub fn with_buffer_size(params: AfftdnParams, buffer_size: usize) -> Result<Self> {
        let _ = ff::init();
        let handles = Self::build_graph(params)?;
        let frame_size = Self::frame_size_for(params.sample_rate);
        let mut in_frame = frame::Audio::new(
            format::Sample::F32(format::sample::Type::Planar),
            frame_size,
            ff::ChannelLayout::STEREO,
        );
        in_frame.set_rate(params.sample_rate);
        let cap = dsp_fifo_capacity(DspBufferGeometry {
            buffer_size,
            channels: DEFAULT_DSP_CHANNELS,
        })
        .max(frame_size * 4);

        let mut stream = Self {
            graph: handles.graph,
            in_ctx: handles.in_ctx,
            out_ctx: handles.out_ctx,
            in_frame,
            out_frame: frame::Audio::empty(),
            params,
            pts: 0,
            frame_size,
            buffer_size,
            in_l: VecDeque::with_capacity(cap),
            in_r: VecDeque::with_capacity(cap),
            out_l: VecDeque::with_capacity(cap),
            out_r: VecDeque::with_capacity(cap),
        };
        stream.prime();
        Ok(stream)
    }

    fn send_filter_command(&mut self, cmd: &CStr, arg: &str) -> bool {
        let Ok(arg_c) = std::ffi::CString::new(arg) else {
            return false;
        };
        let rc = unsafe {
            ff::sys::avfilter_graph_send_command(
                self.graph.as_mut_ptr(),
                c"afftdn".as_ptr(),
                cmd.as_ptr(),
                arg_c.as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
            )
        };
        rc >= 0
    }

    fn try_send_if_changed(&mut self, changed: bool, cmd: &CStr, arg: &str) -> bool {
        !changed || self.send_filter_command(cmd, arg)
    }

    /// Updates `afftdn` parameters live via `avfilter_graph_send_command` without tearing down
    /// the FFT filter graph. Returns `false` if the sample rate changed or FFmpeg rejected a command.
    pub fn try_update_params(&mut self, next: AfftdnParams) -> bool {
        if self.params.sample_rate != next.sample_rate {
            return false;
        }
        let nr = next.nr_db.clamp(1.0, 60.0);
        let nf = next.nf_db.clamp(-80.0, -20.0);
        let gs = next.gain_smooth.min(50);

        let nr_changed = (self.params.nr_db.clamp(1.0, 60.0) - nr).abs() > 1e-4;
        if !self.try_send_if_changed(nr_changed, c"nr", &format!("{:.1}", nr)) {
            return false;
        }
        self.params.nr_db = next.nr_db;

        let nf_changed = (self.params.nf_db.clamp(-80.0, -20.0) - nf).abs() > 1e-4;
        if !self.try_send_if_changed(nf_changed, c"nf", &format!("{:.1}", nf)) {
            return false;
        }
        self.params.nf_db = next.nf_db;

        let tn_changed = self.params.track_noise != next.track_noise;
        let tn_arg = if next.track_noise { "1" } else { "0" };
        if !self.try_send_if_changed(tn_changed, c"tn", tn_arg) {
            return false;
        }
        self.params.track_noise = next.track_noise;

        let gs_changed = self.params.gain_smooth.min(50) != gs;
        if !self.try_send_if_changed(gs_changed, c"gs", &format!("{}", gs)) {
            return false;
        }
        self.params.gain_smooth = next.gain_smooth;
        true
    }

    pub fn reset(&mut self) {
        if let Ok(fresh) = Self::with_buffer_size(self.params, self.buffer_size) {
            *self = fresh;
        } else {
            self.pts = 0;
            self.prime();
        }
    }

    fn prime(&mut self) {
        self.in_l.clear();
        self.in_r.clear();
        self.out_l.clear();
        self.out_r.clear();
        // Pre-fill output FIFO with exactly frame_size zeros.
        // in_l/in_r start empty.
        // This ensures every sample experiences a fixed, deterministic delay of 3 * frame_size.
        self.out_l.resize(self.frame_size, 0.0);
        self.out_r.resize(self.frame_size, 0.0);
    }

    fn drain_into_buffers(&mut self) {
        loop {
            let ret = unsafe {
                ff::sys::av_frame_unref(self.out_frame.as_mut_ptr());
                ff::sys::av_buffersink_get_frame(self.out_ctx, self.out_frame.as_mut_ptr())
            };
            if ret < 0 {
                break;
            }
            let n_samples = self.out_frame.samples();
            let plane_l = self.out_frame.plane::<f32>(0);
            let plane_r = if self.out_frame.channels() > 1 {
                self.out_frame.plane::<f32>(1)
            } else {
                plane_l
            };
            self.out_l.extend(&plane_l[..n_samples.min(plane_l.len())]);
            self.out_r.extend(&plane_r[..n_samples.min(plane_r.len())]);
        }
        unsafe {
            ff::sys::av_frame_unref(self.out_frame.as_mut_ptr());
        }
    }

    fn enqueue_interleaved(&mut self, samples: &[f32], channels: usize) {
        if channels == 1 {
            for &s in samples {
                self.in_l.push_back(s);
                self.in_r.push_back(s);
            }
            return;
        }
        for frame in samples.chunks_exact(channels) {
            self.in_l.push_back(frame[0]);
            self.in_r.push_back(frame[1]);
        }
    }

    fn push_queued_frames(&mut self) {
        let frame_size = self.frame_size;
        while self.in_l.len() >= frame_size {
            let writable_rc =
                unsafe { ff::sys::av_frame_make_writable(self.in_frame.as_mut_ptr()) };
            if writable_rc < 0 {
                break;
            }
            self.in_frame.set_samples(frame_size);
            self.in_frame.set_rate(self.params.sample_rate);
            self.in_frame.set_pts(Some(self.pts));
            self.pts += frame_size as i64;

            let plane_l = &mut self.in_frame.plane_mut::<f32>(0)[..frame_size];
            pop_deque_slice(&mut self.in_l, plane_l);
            let plane_r = &mut self.in_frame.plane_mut::<f32>(1)[..frame_size];
            pop_deque_slice(&mut self.in_r, plane_r);

            let write_rc =
                unsafe { ff::sys::av_buffersrc_write_frame(self.in_ctx, self.in_frame.as_ptr()) };
            if write_rc >= 0 {
                self.drain_into_buffers();
            }
        }
    }

    fn dequeue_interleaved(&mut self, samples: &mut [f32], channels: usize) {
        if channels == 1 {
            for s in samples.iter_mut() {
                *s = self.out_l.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0);
            }
            return;
        }
        for frame in samples.chunks_exact_mut(channels) {
            frame[0] = self.out_l.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0);
            frame[1] = self.out_r.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0);
        }
    }

    pub fn process_interleaved(&mut self, samples: &mut [f32], channels: usize) {
        if channels == 0 || samples.is_empty() {
            return;
        }
        self.enqueue_interleaved(samples, channels);
        self.push_queued_frames();
        self.dequeue_interleaved(samples, channels);
    }
}

#[derive(Clone, Copy, Debug)]
pub struct LiveAudioDspInit {
    pub sample_rate: u32,
    pub buffer_size: usize,
}

#[derive(Clone, Copy, Debug)]
struct HarmonicNotchSeries {
    base_hz: f32,
    count: usize,
    sample_rate_hz: f32,
}

pub struct LiveAudioDsp {
    pub enabled: bool,
    rumble_filter: Option<Biquad>,
    hum_notches: Vec<Biquad>,
    crossover: Option<Lr4Crossover>,
    high_delay_l: VecDeque<f32>,
    high_delay_r: VecDeque<f32>,
    crt_notch: Option<Biquad>, // 15.734 kHz flyback whine
    rnnoise: Option<RnnoiseStream>,
    afftdn: Option<FfmpegAfftdnStream>,
    expander: Option<DownwardExpander>,
    sample_rate: u32,
    buffer_size: usize,
    current_config: crate::replay::config::AudioFilterConfig,
}

impl LiveAudioDsp {
    pub fn new(config: &crate::replay::config::AudioFilterConfig, sample_rate: u32) -> Self {
        Self::with_buffer_size(
            config,
            LiveAudioDspInit {
                sample_rate,
                buffer_size: DEFAULT_DSP_BUFFER_FRAMES,
            },
        )
    }

    pub fn with_buffer_size(
        config: &crate::replay::config::AudioFilterConfig,
        init: LiveAudioDspInit,
    ) -> Self {
        let cap = dsp_fifo_capacity(DspBufferGeometry {
            buffer_size: init.buffer_size,
            channels: DEFAULT_DSP_CHANNELS,
        });
        let mut dsp = Self {
            enabled: false,
            rumble_filter: None,
            hum_notches: Vec::new(),
            crossover: None,
            high_delay_l: VecDeque::with_capacity(cap),
            high_delay_r: VecDeque::with_capacity(cap),
            crt_notch: None,
            rnnoise: None,
            afftdn: None,
            expander: None,
            sample_rate: 0,
            buffer_size: init.buffer_size.max(DEFAULT_DSP_BUFFER_FRAMES),
            current_config: crate::replay::config::AudioFilterConfig::default(),
        };
        dsp.reconfigure(config, init.sample_rate);
        dsp
    }

    fn build_harmonic_notches(series: HarmonicNotchSeries) -> Vec<Biquad> {
        (1..=series.count)
            .map(|k| {
                let freq_hz = series.base_hz * (k as f32);
                let q = (freq_hz / 3.0).max(15.0);
                Biquad::notch(BiquadSpec {
                    freq_hz,
                    q,
                    sample_rate_hz: series.sample_rate_hz,
                })
            })
            .collect()
    }

    fn build_hum_notches(
        mode: crate::replay::config::HumFilterMode,
        hum_freq: f32,
        fs: f32,
    ) -> Vec<Biquad> {
        use crate::replay::config::HumFilterMode;
        let single = |freq_hz: f32| {
            vec![Biquad::notch(BiquadSpec {
                freq_hz,
                q: 35.0,
                sample_rate_hz: fs,
            })]
        };
        match mode {
            HumFilterMode::SingleNotch60Hz => single(60.0),
            HumFilterMode::SingleNotch50Hz => single(50.0),
            HumFilterMode::HarmonicNotch60Hz => Self::build_harmonic_notches(HarmonicNotchSeries {
                base_hz: 59.938,
                count: 24,
                sample_rate_hz: fs,
            }),
            HumFilterMode::HarmonicNotch50Hz => Self::build_harmonic_notches(HarmonicNotchSeries {
                base_hz: 50.0,
                count: 30,
                sample_rate_hz: fs,
            }),
            HumFilterMode::Custom => single(hum_freq.clamp(20.0, 1000.0)),
            HumFilterMode::Disabled => Vec::new(),
        }
    }

    fn clear_stages(&mut self) {
        self.rumble_filter = None;
        self.hum_notches.clear();
        self.crossover = None;
        self.high_delay_l.clear();
        self.high_delay_r.clear();
        self.crt_notch = None;
        self.rnnoise = None;
        self.afftdn = None;
        self.expander = None;
    }

    fn reconfigure_rumble(
        &mut self,
        config: &crate::replay::config::AudioFilterConfig,
        prev: &crate::replay::config::AudioFilterConfig,
        same_rate_live: bool,
    ) {
        if same_rate_live && prev.rumble_filter == config.rumble_filter {
            return;
        }
        self.rumble_filter = config.rumble_filter.then(|| {
            Biquad::highpass(BiquadSpec {
                freq_hz: 40.0,
                q: 0.707,
                sample_rate_hz: self.sample_rate as f32,
            })
        });
    }

    fn reconfigure_hum(
        &mut self,
        config: &crate::replay::config::AudioFilterConfig,
        prev: &crate::replay::config::AudioFilterConfig,
        same_rate_live: bool,
    ) {
        let fs = self.sample_rate as f32;
        if !same_rate_live || prev.hum_filter != config.hum_filter {
            self.hum_notches = Self::build_hum_notches(config.hum_filter, config.hum_freq, fs);
            return;
        }
        let custom_changed = config.hum_filter == crate::replay::config::HumFilterMode::Custom
            && (prev.hum_freq - config.hum_freq).abs() > 1e-4;
        if !custom_changed {
            return;
        }
        let fresh = Biquad::notch(BiquadSpec {
            freq_hz: config.hum_freq.clamp(20.0, 1000.0),
            q: 35.0,
            sample_rate_hz: fs,
        });
        if let Some(existing) = self.hum_notches.first_mut() {
            existing.update_coeffs_from(&fresh);
        } else {
            self.hum_notches = vec![fresh];
        }
    }

    fn afftdn_params_from(
        &self,
        config: &crate::replay::config::AudioFilterConfig,
    ) -> AfftdnParams {
        AfftdnParams {
            sample_rate: self.sample_rate,
            nr_db: config.denoise_reduction_db,
            nf_db: config.denoise_noise_floor_db,
            track_noise: config.denoise_track_noise,
            gain_smooth: config.denoise_gain_smooth,
        }
    }

    fn reconfigure_afftdn(
        &mut self,
        config: &crate::replay::config::AudioFilterConfig,
        prev: &crate::replay::config::AudioFilterConfig,
        same_rate_live: bool,
    ) -> bool {
        self.rnnoise = None;
        let params = self.afftdn_params_from(config);
        let can_update =
            same_rate_live && prev.denoise_backend == crate::replay::config::DenoiseBackend::Afftdn;
        let updated_live = can_update
            && self
                .afftdn
                .as_mut()
                .is_some_and(|stream| stream.try_update_params(params));
        if !updated_live {
            self.afftdn = FfmpegAfftdnStream::with_buffer_size(params, self.buffer_size)
                .map_err(|e| tracing::warn!("Failed to init afftdn: {}", e))
                .ok();
        }
        updated_live
    }

    fn reconfigure_denoiser(
        &mut self,
        config: &crate::replay::config::AudioFilterConfig,
        prev: &crate::replay::config::AudioFilterConfig,
        same_rate_live: bool,
    ) -> bool {
        use crate::replay::config::DenoiseBackend;
        match config.denoise_backend {
            DenoiseBackend::Afftdn => self.reconfigure_afftdn(config, prev, same_rate_live),
            DenoiseBackend::Rnnoise => {
                self.afftdn = None;
                if same_rate_live && self.rnnoise.is_some() {
                    return true;
                }
                self.rnnoise = Some(RnnoiseStream::with_buffer_size(self.buffer_size));
                false
            }
            DenoiseBackend::Disabled => {
                self.afftdn = None;
                self.rnnoise = None;
                false
            }
        }
    }

    fn denoiser_delay_frames(&self, backend: crate::replay::config::DenoiseBackend) -> usize {
        use crate::replay::config::DenoiseBackend;
        match backend {
            DenoiseBackend::Rnnoise => RnnoiseStream::DELAY_SAMPLES,
            DenoiseBackend::Afftdn => FfmpegAfftdnStream::delay_samples_for(self.sample_rate),
            DenoiseBackend::Disabled => 0,
        }
    }

    fn reset_high_delay_lines(&mut self, backend: crate::replay::config::DenoiseBackend) {
        let delay_frames = self.denoiser_delay_frames(backend);
        let needed_cap = dsp_fifo_capacity(DspBufferGeometry {
            buffer_size: self.buffer_size,
            channels: DEFAULT_DSP_CHANNELS,
        }) + delay_frames;
        if self.high_delay_l.capacity() < needed_cap {
            self.high_delay_l
                .reserve(needed_cap - self.high_delay_l.capacity());
        }
        if self.high_delay_r.capacity() < needed_cap {
            self.high_delay_r
                .reserve(needed_cap - self.high_delay_r.capacity());
        }
        self.high_delay_l.clear();
        self.high_delay_r.clear();
        self.high_delay_l.resize(delay_frames, 0.0);
        self.high_delay_r.resize(delay_frames, 0.0);
    }

    fn reconfigure_crossover(
        &mut self,
        config: &crate::replay::config::AudioFilterConfig,
        prev: &crate::replay::config::AudioFilterConfig,
        keep_live: bool,
    ) {
        let has_denoiser =
            config.denoise_backend != crate::replay::config::DenoiseBackend::Disabled;
        if !config.treble_bypass || !has_denoiser {
            self.crossover = None;
            self.high_delay_l.clear();
            self.high_delay_r.clear();
            return;
        }
        let fs = self.sample_rate as f32;
        let fc = config.treble_crossover_hz.clamp(1000.0, 16000.0);
        if !keep_live || !prev.treble_bypass {
            self.crossover = Some(Lr4Crossover::new(fc, fs));
            self.reset_high_delay_lines(config.denoise_backend);
            return;
        }
        let Some(ref mut xo) = self.crossover else {
            self.crossover = Some(Lr4Crossover::new(fc, fs));
            return;
        };
        if (prev.treble_crossover_hz - config.treble_crossover_hz).abs() > 1e-4 {
            xo.update_crossover(fc, fs);
        }
    }

    fn reconfigure_crt_notch(
        &mut self,
        config: &crate::replay::config::AudioFilterConfig,
        prev: &crate::replay::config::AudioFilterConfig,
        same_rate_live: bool,
    ) {
        if !config.crt_notch {
            self.crt_notch = None;
            return;
        }
        let fs = self.sample_rate as f32;
        let spec = BiquadSpec {
            freq_hz: config.crt_freq.clamp(10000.0, fs * 0.49),
            q: 50.0,
            sample_rate_hz: fs,
        };
        if !same_rate_live || !prev.crt_notch {
            self.crt_notch = Some(Biquad::notch(spec));
            return;
        }
        if (prev.crt_freq - config.crt_freq).abs() <= 1e-4 {
            return;
        }
        let fresh = Biquad::notch(spec);
        if let Some(ref mut cn) = self.crt_notch {
            cn.update_coeffs_from(&fresh);
        } else {
            self.crt_notch = Some(fresh);
        }
    }

    fn reconfigure_expander(
        &mut self,
        config: &crate::replay::config::AudioFilterConfig,
        prev: &crate::replay::config::AudioFilterConfig,
        same_rate_live: bool,
    ) {
        if !config.gate {
            self.expander = None;
            return;
        }
        let default_spec = DownwardExpanderConfig {
            threshold_db: config.gate_threshold_db,
            ratio: 6.0,
            attack_ms: 5.0,
            release_ms: 80.0,
            sample_rate_hz: self.sample_rate as f32,
        };
        if !same_rate_live || !prev.gate {
            self.expander = Some(DownwardExpander::new(default_spec));
            return;
        }
        if let Some(ref mut exp) = self.expander {
            if (prev.gate_threshold_db - config.gate_threshold_db).abs() > 1e-4 {
                exp.set_threshold_db(config.gate_threshold_db);
            }
        } else {
            self.expander = Some(DownwardExpander::new(default_spec));
        }
    }

    pub fn reconfigure(
        &mut self,
        config: &crate::replay::config::AudioFilterConfig,
        sample_rate: u32,
    ) {
        if self.enabled == config.enabled
            && self.sample_rate == sample_rate
            && &self.current_config == config
        {
            return;
        }
        let same_rate_live = self.enabled && config.enabled && self.sample_rate == sample_rate;
        let prev = self.current_config.clone();

        self.enabled = config.enabled;
        self.sample_rate = sample_rate;
        self.current_config = config.clone();

        if !self.enabled {
            self.clear_stages();
            return;
        }
        self.reconfigure_rumble(config, &prev, same_rate_live);
        self.reconfigure_hum(config, &prev, same_rate_live);
        let denoiser_kept = self.reconfigure_denoiser(config, &prev, same_rate_live);
        self.reconfigure_crossover(config, &prev, same_rate_live && denoiser_kept);
        self.reconfigure_crt_notch(config, &prev, same_rate_live);
        self.reconfigure_expander(config, &prev, same_rate_live);
    }

    fn apply_low_band_filters(&mut self, samples: &mut [f32], channels: usize) {
        let num_ch = channels.min(2);
        for frame in samples.chunks_exact_mut(channels) {
            for (ch, sample) in frame[..num_ch].iter_mut().enumerate() {
                let mut x = *sample;
                if let Some(rf) = &mut self.rumble_filter {
                    x = rf.tick(ch, x);
                }
                for hn in &mut self.hum_notches {
                    x = hn.tick(ch, x);
                }
                *sample = x;
            }
        }
    }

    fn split_crossover(&mut self, samples: &mut [f32], channels: usize) {
        let Some(xo) = &mut self.crossover else {
            return;
        };
        let num_ch = channels.min(2);
        for frame in samples.chunks_exact_mut(channels) {
            let (low_l, high_l) = xo.split(0, frame[0]);
            frame[0] = low_l;
            self.high_delay_l.push_back(high_l);
            if num_ch > 1 {
                let (low_r, high_r) = xo.split(1, frame[1]);
                frame[1] = low_r;
                self.high_delay_r.push_back(high_r);
            }
        }
    }

    fn apply_denoiser(&mut self, samples: &mut [f32], channels: usize) {
        if let Some(afftdn) = &mut self.afftdn {
            afftdn.process_interleaved(samples, channels);
        } else if let Some(rnnoise) = &mut self.rnnoise {
            rnnoise.process_interleaved(samples, channels);
        }
    }

    fn recombine_crossover(&mut self, samples: &mut [f32], channels: usize) {
        if self.crossover.is_none() {
            return;
        }
        let num_ch = channels.min(2);
        for frame in samples.chunks_exact_mut(channels) {
            frame[0] += self.high_delay_l.pop_front().unwrap_or(0.0);
            if num_ch > 1 {
                frame[1] += self.high_delay_r.pop_front().unwrap_or(0.0);
            }
        }
    }

    fn apply_post_filters(&mut self, samples: &mut [f32], channels: usize) {
        let num_ch = channels.min(2);
        for frame in samples.chunks_exact_mut(channels) {
            for (ch, sample) in frame[..num_ch].iter_mut().enumerate() {
                let mut x = *sample;
                if let Some(cn) = &mut self.crt_notch {
                    x = cn.tick(ch, x);
                }
                if let Some(exp) = &mut self.expander {
                    x = exp.tick(ch, x);
                }
                *sample = x;
            }
        }
    }

    #[inline]
    pub fn process_interleaved(&mut self, samples: &mut [f32], channels: usize) {
        if !self.enabled || channels == 0 || samples.is_empty() {
            return;
        }
        self.apply_low_band_filters(samples, channels);
        self.split_crossover(samples, channels);
        self.apply_denoiser(samples, channels);
        self.recombine_crossover(samples, channels);
        self.apply_post_filters(samples, channels);
    }

    pub fn reset(&mut self) {
        if let Some(rf) = &mut self.rumble_filter {
            rf.reset();
        }
        for hn in &mut self.hum_notches {
            hn.reset();
        }
        if let Some(xo) = &mut self.crossover {
            xo.reset();
        }
        if self.crossover.is_some() {
            self.reset_high_delay_lines(self.current_config.denoise_backend);
        }
        if let Some(cn) = &mut self.crt_notch {
            cn.reset();
        }
        if let Some(rnnoise) = &mut self.rnnoise {
            rnnoise.reset();
        }
        if let Some(afftdn) = &mut self.afftdn {
            afftdn.reset();
        }
        if let Some(exp) = &mut self.expander {
            exp.reset();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::config::{AudioFilterConfig, DenoiseBackend};

    #[test]
    fn test_single_notch_attenuation_and_transparency() {
        let fs = 48000.0;
        let mut notch = Biquad::notch(BiquadSpec {
            freq_hz: 60.0,
            q: 30.0,
            sample_rate_hz: fs,
        });

        // 1. At 60 Hz: strong notch attenuation (> 25 dB)
        let mut sum_sq_in = 0.0;
        let mut sum_sq_out = 0.0;
        for i in 0..96000 {
            let t = i as f32 / fs;
            let x = (2.0 * std::f32::consts::PI * 60.0 * t).sin();
            let y = notch.tick(0, x);
            if i >= 48000 {
                sum_sq_in += x * x;
                sum_sq_out += y * y;
            }
        }
        let atten_db = 10.0 * (sum_sq_in / sum_sq_out).log10();
        assert!(atten_db > 25.0, "60Hz notch atten was {:.1} dB", atten_db);

        // 2. At 80 Hz: exact transparency (attenuation < 0.1 dB, zero phaser distortion)
        notch.reset();
        let mut sum_sq_in_80 = 0.0;
        let mut sum_sq_out_80 = 0.0;
        for i in 0..96000 {
            let t = i as f32 / fs;
            let x = (2.0 * std::f32::consts::PI * 80.0 * t).sin();
            let y = notch.tick(0, x);
            if i >= 48000 {
                sum_sq_in_80 += x * x;
                sum_sq_out_80 += y * y;
            }
        }
        let delta_db = 10.0 * (sum_sq_in_80 / sum_sq_out_80).log10().abs();
        assert!(delta_db < 0.1, "80Hz was affected by {:.2} dB", delta_db);
    }

    #[test]
    fn test_lr4_crossover_flat_summing() {
        let fs = 48000.0;
        let mut xo = Lr4Crossover::new(4000.0, fs);

        // Test summing across multiple test frequencies (500 Hz, 2 kHz, 4 kHz, 8 kHz, 12 kHz)
        for &freq in &[500.0, 2000.0, 4000.0, 8000.0, 12000.0] {
            xo.reset();
            let mut sum_sq_in = 0.0;
            let mut sum_sq_out = 0.0;
            for i in 0..48000 {
                let t = i as f32 / fs;
                let x = (2.0 * std::f32::consts::PI * freq * t).sin();
                let (low, high) = xo.split(0, x);
                let y = low + high;
                if i >= 4800 {
                    sum_sq_in += x * x;
                    sum_sq_out += y * y;
                }
            }
            let delta_db = 10.0 * (sum_sq_in / sum_sq_out).log10().abs();
            assert!(
                delta_db < 0.05,
                "LR4 crossover at {:.0} Hz had delta {:.3} dB (expected < 0.05 dB)",
                freq,
                delta_db
            );
        }
    }

    #[test]
    fn test_rnnoise_streaming_exact_frame_sizes() {
        let mut stream = RnnoiseStream::new();
        for sz in [1024, 512, 128, 480, 64] {
            let mut buf = vec![0.1f32; sz * 2];
            stream.process_interleaved(&mut buf, 2);
            assert_eq!(buf.len(), sz * 2);
        }
    }

    #[test]
    fn test_live_audio_dsp_rnnoise_pipeline() {
        let cfg = AudioFilterConfig {
            enabled: true,
            denoise_backend: DenoiseBackend::Rnnoise,
            treble_bypass: true,
            ..AudioFilterConfig::default()
        };
        let mut dsp = LiveAudioDsp::new(&cfg, 48000);
        let mut samples = vec![0.1f32; 1024 * 2];
        dsp.process_interleaved(&mut samples, 2);
        assert_eq!(samples.len(), 1024 * 2);
    }

    #[test]
    fn test_live_dsp_crossover_variable_chunks() {
        for backend in [DenoiseBackend::Afftdn, DenoiseBackend::Rnnoise] {
            let cfg = AudioFilterConfig {
                enabled: true,
                denoise_backend: backend,
                treble_bypass: true,
                treble_crossover_hz: 4000.0,
                ..AudioFilterConfig::default()
            };
            let mut dsp = LiveAudioDsp::new(&cfg, 48000);

            // Feed arbitrary variable chunk sizes
            let chunk_sizes = [256, 128, 512, 384, 1024, 64, 480, 256, 512];
            for &sz in &chunk_sizes {
                let mut buf = vec![0.1f32; sz * 2];
                dsp.process_interleaved(&mut buf, 2);
                assert_eq!(buf.len(), sz * 2);
                // Verify no NaNs or Infinities
                for &s in &buf {
                    assert!(s.is_finite());
                }
            }
        }
    }

    #[test]
    fn test_harmonic_notch_attenuation_and_transparency() {
        let fs = 48000.0;
        let f0 = 59.938;
        let mut notches: Vec<Biquad> = (1..=24)
            .map(|k| {
                let fk = f0 * (k as f32);
                let q = (fk / 3.0).max(15.0);
                Biquad::notch(BiquadSpec {
                    freq_hz: fk,
                    q,
                    sample_rate_hz: fs,
                })
            })
            .collect();

        // 1. Check attenuation at harmonics (e.g. 59.94, 179.8, 359.6, 719.3, 1198.8 Hz)
        for &k in &[1, 3, 6, 12, 20] {
            let fk = f0 * (k as f32);
            for n in &mut notches {
                n.reset();
            }
            let mut sum_sq_in = 0.0;
            let mut sum_sq_out = 0.0;
            for i in 0..96000 {
                let t = i as f32 / fs;
                let x = (2.0 * std::f32::consts::PI * fk * t).sin();
                let mut y = x;
                for n in &mut notches {
                    y = n.tick(0, y);
                }
                if i >= 48000 {
                    sum_sq_in += x * x;
                    sum_sq_out += y * y;
                }
            }
            let atten_db = 10.0 * (sum_sq_in / sum_sq_out).log10();
            assert!(
                atten_db > 15.0,
                "Harmonic notch at {:.1} Hz attenuation was {:.1} dB (expected > 15 dB)",
                fk,
                atten_db
            );
        }

        // 2. Check transparency at off-notch frequencies (90 Hz, 150 Hz, 710.5 Hz, 1000 Hz)
        for &f_pass in &[90.0, 150.0, 710.5, 1000.0] {
            for n in &mut notches {
                n.reset();
            }
            let mut sum_sq_in = 0.0;
            let mut sum_sq_out = 0.0;
            for i in 0..96000 {
                let t = i as f32 / fs;
                let x = (2.0 * std::f32::consts::PI * f_pass * t).sin();
                let mut y = x;
                for n in &mut notches {
                    y = n.tick(0, y);
                }
                if i >= 48000 {
                    sum_sq_in += x * x;
                    sum_sq_out += y * y;
                }
            }
            let delta_db = 10.0 * (sum_sq_in / sum_sq_out).log10().abs();
            assert!(
                delta_db < 0.25,
                "Harmonic notch affected passband {:.1} Hz by {:.3} dB (expected < 0.25 dB)",
                f_pass,
                delta_db
            );
        }
    }

    #[test]
    fn test_afftdn_exact_constant_delay_and_streaming() {
        for spike_at in [0, 50, 255, 256, 300, 599, 600, 750, 1000] {
            let mut stream = FfmpegAfftdnStream::new(AfftdnParams {
                sample_rate: 48000,
                nr_db: 12.0,
                nf_db: -50.0,
                track_noise: false,
                gain_smooth: 0,
            })
            .unwrap();
            let chunk_sizes = [256, 256, 128, 384, 512, 1024, 256, 512, 128, 64, 480, 512];
            let mut total_fed = 0;
            let mut detected_at = None;
            let mut total_out = 0;

            for &sz in &chunk_sizes {
                let mut buf = vec![0.0f32; sz * 2];
                for i in 0..sz {
                    if total_fed + i == spike_at {
                        buf[i * 2] = 1.0;
                        buf[i * 2 + 1] = 1.0;
                    }
                }
                total_fed += sz;
                stream.process_interleaved(&mut buf, 2);
                for i in 0..sz {
                    let val = buf[i * 2];
                    if val.abs() > 0.05 && detected_at.is_none() {
                        detected_at = Some(total_out + i);
                    }
                }
                total_out += sz;
            }

            let delay = detected_at.unwrap() as i64 - spike_at as i64;
            let expected_delay = FfmpegAfftdnStream::delay_samples_for(48000);
            assert_eq!(
                delay, expected_delay as i64,
                "Afftdn spike at {} had delay {} (expected {})",
                spike_at, delay, expected_delay
            );
        }
    }

    #[test]
    fn test_rnnoise_exact_constant_delay_and_streaming() {
        for spike_at in [0, 50, 255, 256, 300, 479, 480, 750, 1000] {
            let mut stream = RnnoiseStream::new();
            let chunk_sizes = [256, 256, 128, 384, 512, 1024, 256, 512, 128, 64, 480, 512];
            let mut total_fed = 0;
            let mut max_val = 0.0f32;
            let mut peak_at = 0;
            let mut total_out = 0;

            for &sz in &chunk_sizes {
                let mut buf = vec![0.0f32; sz * 2];
                for i in 0..sz {
                    if total_fed + i == spike_at {
                        buf[i * 2] = 0.5;
                        buf[i * 2 + 1] = 0.5;
                    }
                }
                total_fed += sz;
                stream.process_interleaved(&mut buf, 2);
                for i in 0..sz {
                    let val = buf[i * 2].abs();
                    if val > max_val {
                        max_val = val;
                        peak_at = total_out + i;
                    }
                }
                total_out += sz;
            }

            let delay = peak_at as i64 - spike_at as i64;
            assert_eq!(
                delay,
                RnnoiseStream::DELAY_SAMPLES as i64,
                "RNNoise spike at {} had delay {} (expected {})",
                spike_at,
                delay,
                RnnoiseStream::DELAY_SAMPLES
            );
        }
    }

    fn write_wav_i16(path: &str, samples: &[f32], channels: usize, sample_rate: u32) {
        use std::io::Write;
        let mut f = std::fs::File::create(path).unwrap();
        let num_samples = samples.len();
        let data_bytes = (num_samples * 2) as u32;
        let file_size = 36 + data_bytes;
        f.write_all(b"RIFF").unwrap();
        f.write_all(&file_size.to_le_bytes()).unwrap();
        f.write_all(b"WAVEfmt ").unwrap();
        f.write_all(&16u32.to_le_bytes()).unwrap();
        f.write_all(&1u16.to_le_bytes()).unwrap();
        f.write_all(&(channels as u16).to_le_bytes()).unwrap();
        f.write_all(&sample_rate.to_le_bytes()).unwrap();
        f.write_all(&(sample_rate * channels as u32 * 2).to_le_bytes())
            .unwrap();
        f.write_all(&(channels as u16 * 2).to_le_bytes()).unwrap();
        f.write_all(&16u16.to_le_bytes()).unwrap();
        f.write_all(b"data").unwrap();
        f.write_all(&data_bytes.to_le_bytes()).unwrap();
        for &s in samples {
            let i = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
            f.write_all(&i.to_le_bytes()).unwrap();
        }
    }

    #[test]
    fn test_process_test_noise_mp3() {
        use crate::replay::config::FilterPreset;
        let input_path = std::path::Path::new("/tmp/test-noise.mp3");
        if !input_path.exists() {
            return;
        }
        let mut input = ff::format::input(&input_path).unwrap();
        let stream = input.streams().best(ff::media::Type::Audio).unwrap();
        let index = stream.index();
        let mut decoder = ff::codec::context::Context::from_parameters(stream.parameters())
            .unwrap()
            .decoder()
            .audio()
            .unwrap();

        let mut interleaved_samples = Vec::<f32>::new();
        let mut frame = ff::frame::Audio::empty();
        for (s, packet) in input.packets() {
            if s.index() != index {
                continue;
            }
            let _ = decoder.send_packet(&packet);
            while decoder.receive_frame(&mut frame).is_ok() {
                let channels = frame.channels() as usize;
                let num_frames = frame.samples();
                if channels == 2 {
                    if frame.is_planar() {
                        let l = frame.plane::<f32>(0);
                        let r = frame.plane::<f32>(1);
                        for i in 0..num_frames {
                            interleaved_samples.push(l[i]);
                            interleaved_samples.push(r[i]);
                        }
                    } else {
                        interleaved_samples.extend_from_slice(frame.plane::<f32>(0));
                    }
                }
            }
        }
        let _ = decoder.send_eof();
        while decoder.receive_frame(&mut frame).is_ok() {
            let channels = frame.channels() as usize;
            let num_frames = frame.samples();
            if channels == 2 {
                if frame.is_planar() {
                    let l = frame.plane::<f32>(0);
                    let r = frame.plane::<f32>(1);
                    for i in 0..num_frames {
                        interleaved_samples.push(l[i]);
                        interleaved_samples.push(r[i]);
                    }
                } else {
                    interleaved_samples.extend_from_slice(frame.plane::<f32>(0));
                }
            }
        }

        assert!(!interleaved_samples.is_empty());

        // 1. Process with RNNoise + Treble Bypass (4 kHz Crossover)
        let mut cfg_rnnoise = AudioFilterConfig {
            enabled: true,
            ..AudioFilterConfig::default()
        };
        cfg_rnnoise.apply_preset(FilterPreset::DreamcastNtsc);
        cfg_rnnoise.denoise_backend = DenoiseBackend::Rnnoise;
        cfg_rnnoise.treble_bypass = true;
        cfg_rnnoise.treble_crossover_hz = 4000.0;
        let mut dsp_rnnoise = LiveAudioDsp::new(&cfg_rnnoise, 48000);

        let mut out_rnnoise = interleaved_samples.clone();
        for chunk in out_rnnoise.chunks_mut(1024 * 2) {
            dsp_rnnoise.process_interleaved(chunk, 2);
        }
        write_wav_i16(
            "/tmp/test-noise-rnnoise-treble-preserved.wav",
            &out_rnnoise,
            2,
            48000,
        );

        // 2. Process with FFmpeg afftdn + Treble Bypass (4 kHz Crossover)
        let mut cfg_afftdn = AudioFilterConfig {
            enabled: true,
            ..AudioFilterConfig::default()
        };
        cfg_afftdn.apply_preset(FilterPreset::DreamcastNtsc);
        cfg_afftdn.denoise_backend = DenoiseBackend::Afftdn;
        cfg_afftdn.treble_bypass = true;
        cfg_afftdn.treble_crossover_hz = 4000.0;
        let mut dsp_afftdn = LiveAudioDsp::new(&cfg_afftdn, 48000);

        let mut out_afftdn = interleaved_samples.clone();
        for chunk in out_afftdn.chunks_mut(1024 * 2) {
            dsp_afftdn.process_interleaved(chunk, 2);
        }
        write_wav_i16(
            "/tmp/test-noise-afftdn-treble-preserved.wav",
            &out_afftdn,
            2,
            48000,
        );
    }

    #[test]
    fn test_ffmpeg_filter_pipeline_reusable_frames_and_live_param_updates() {
        let mut pipeline = FfmpegFilterPipeline::new(AfftdnParams {
            sample_rate: 48000,
            nr_db: 12.0,
            nf_db: -50.0,
            track_noise: true,
            gain_smooth: 10,
        })
        .expect("afftdn pipeline should initialize");
        let in_frame_ptr_before = unsafe { pipeline.in_frame.as_ptr() };
        let graph_ptr_before = unsafe { pipeline.graph.as_ptr() };

        // Generate 16 hops (~200 ms) of 440 Hz tone + small broadband hiss at 48 kHz stereo
        let hop_frames = FfmpegFilterPipeline::frame_size_for(48000);
        assert_eq!(hop_frames, 600);
        assert_eq!(FfmpegFilterPipeline::delay_samples_for(48000), 1800);

        let mut rng = 0x1234_5678u32;
        let mut make_hop = |start_frame: usize| -> Vec<f32> {
            let mut buf = Vec::with_capacity(hop_frames * 2);
            for k in 0..hop_frames {
                let t = (start_frame + k) as f32 / 48000.0;
                rng = rng.wrapping_mul(1664525).wrapping_add(1013904223);
                let hiss = (((rng >> 16) as f32 / 32768.0) - 1.0) * 0.02;
                let tone = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.35;
                buf.push(tone + hiss);
                buf.push(tone - hiss);
            }
            buf
        };

        let mut energy_after_priming = 0.0f32;
        for hop in 0..8 {
            let mut block = make_hop(hop * hop_frames);
            pipeline.process_interleaved(&mut block, 2);
            assert!(block.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
            if hop >= 4 {
                energy_after_priming += block.iter().map(|s| s * s).sum::<f32>();
            }
        }
        assert!(
            energy_after_priming > 1.0,
            "Multi-hop reusable-frame pipeline must output audible denoised signal"
        );
        assert_eq!(unsafe { pipeline.in_frame.as_ptr() }, in_frame_ptr_before);

        // Live parameter update via avfilter_graph_send_command must succeed in-place
        assert!(pipeline.try_update_params(AfftdnParams {
            sample_rate: 48000,
            nr_db: 28.0,
            nf_db: -42.0,
            track_noise: false,
            gain_smooth: 20,
        }));
        assert_eq!(unsafe { pipeline.graph.as_ptr() }, graph_ptr_before);
        assert!(pipeline.in_l.capacity() >= 2048 * 2 * 4);

        let mut post_update_energy = 0.0f32;
        for hop in 8..16 {
            let mut block = make_hop(hop * hop_frames);
            pipeline.process_interleaved(&mut block, 2);
            assert!(block.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
            post_update_energy += block.iter().map(|s| s * s).sum::<f32>();
        }
        assert!(post_update_energy > 1.0);

        // Changing sample rate requires rebuild (try_update_params returns false)
        assert!(!pipeline.try_update_params(AfftdnParams {
            sample_rate: 44100,
            nr_db: 28.0,
            nf_db: -42.0,
            track_noise: false,
            gain_smooth: 20,
        }));

        // Verify LiveAudioDsp::reconfigure keeps the same afftdn graph across slider updates
        let mut cfg = AudioFilterConfig {
            enabled: true,
            denoise_backend: DenoiseBackend::Afftdn,
            denoise_reduction_db: 14.0,
            ..AudioFilterConfig::default()
        };
        let mut dsp = LiveAudioDsp::new(&cfg, 48000);
        let dsp_graph_before = unsafe { dsp.afftdn.as_ref().unwrap().graph.as_ptr() };

        cfg.denoise_reduction_db = 24.0;
        cfg.denoise_noise_floor_db = -45.0;
        cfg.treble_crossover_hz = 5000.0;
        cfg.gate_threshold_db = -48.0;
        dsp.reconfigure(&cfg, 48000);
        let dsp_graph_after = unsafe { dsp.afftdn.as_ref().unwrap().graph.as_ptr() };
        assert_eq!(
            dsp_graph_before, dsp_graph_after,
            "Slider parameter updates must update afftdn live without rebuilding the graph"
        );
    }
}
