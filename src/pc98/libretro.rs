use super::{
    core_sync::{ensure_np2kai_core, ensure_system_dir_for_model, prepare_boot_cmd, saves_dir},
    input::{
        RETROK_F12, RETRO_DEVICE_ID_MOUSE_LEFT, RETRO_DEVICE_ID_MOUSE_MIDDLE,
        RETRO_DEVICE_ID_MOUSE_RIGHT, RETRO_DEVICE_ID_MOUSE_X, RETRO_DEVICE_ID_MOUSE_Y,
        RETRO_DEVICE_KEYBOARD, RETRO_DEVICE_MOUSE,
    },
    savestate::{
        LoadStateCallbacks, MountedFloppyDrives, SaveStateCommitRequest, SaveStateCommitWorker,
        SaveStateMeta, SessionSlotValidationRequest,
    },
    KeyPulse, Pc98Command, Pc98Config, Pc98Event, Pc98InputState,
};
use crate::video::types::{ColorRange, RawFrame};
use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender};
use rodio::Source;
use rtrb::{Consumer, Producer, RingBuffer};
use std::cell::{Cell, UnsafeCell};
use std::collections::{BTreeMap, VecDeque};
use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    Arc, Condvar, Mutex, OnceLock,
};
use std::time::{Duration, Instant};

const RETRO_ENVIRONMENT_GET_SYSTEM_DIRECTORY: c_uint = 9;
const RETRO_ENVIRONMENT_SET_PIXEL_FORMAT: c_uint = 10;
const RETRO_ENVIRONMENT_SET_DISK_CONTROL_INTERFACE: c_uint = 13;
const RETRO_ENVIRONMENT_GET_VARIABLE: c_uint = 15;
const RETRO_ENVIRONMENT_SET_VARIABLES: c_uint = 16;
const RETRO_ENVIRONMENT_GET_VARIABLE_UPDATE: c_uint = 17;
const RETRO_ENVIRONMENT_SET_SUPPORT_NO_GAME: c_uint = 18;
const RETRO_ENVIRONMENT_GET_LOG_INTERFACE: c_uint = 27;
const RETRO_ENVIRONMENT_GET_SAVE_DIRECTORY: c_uint = 31;
const RETRO_ENVIRONMENT_SET_SERIALIZATION_QUIRKS: c_uint = 44;
const RETRO_ENVIRONMENT_GET_CORE_OPTIONS_VERSION: c_uint = 52;
const RETRO_ENVIRONMENT_SET_CORE_OPTIONS: c_uint = 53;
const RETRO_ENVIRONMENT_SET_CORE_OPTIONS_INTL: c_uint = 54;
const RETRO_ENVIRONMENT_SET_CORE_OPTIONS_DISPLAY: c_uint = 55;

const PC98_AUDIO_SAMPLE_RATE: u32 = 44100;
const PC98_REPLAY_SAMPLE_RATE: u32 = 48000;
const PC98_AUDIO_CHANNELS: u16 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetroPixelFormat {
    Rgb1555 = 0,
    Xrgb8888 = 1,
    Rgb565 = 2,
}

#[repr(C)]
struct RetroVariable {
    key: *const c_char,
    value: *const c_char,
}

#[repr(C)]
struct RetroGameInfo {
    path: *const c_char,
    data: *const c_void,
    size: usize,
    meta: *const c_char,
}

#[repr(C)]
struct RetroGameGeometry {
    base_width: c_uint,
    base_height: c_uint,
    max_width: c_uint,
    max_height: c_uint,
    aspect_ratio: f32,
}

#[repr(C)]
struct RetroSystemTiming {
    fps: f64,
    sample_rate: f64,
}

#[repr(C)]
struct RetroSystemAvInfo {
    geometry: RetroGameGeometry,
    timing: RetroSystemTiming,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct RetroDiskControlCallback {
    set_eject_state: Option<unsafe extern "C" fn(ejected: bool) -> bool>,
    get_eject_state: Option<unsafe extern "C" fn() -> bool>,
    get_image_index: Option<unsafe extern "C" fn() -> c_uint>,
    set_image_index: Option<unsafe extern "C" fn(index: c_uint) -> bool>,
    get_num_images: Option<unsafe extern "C" fn() -> c_uint>,
    replace_image_index:
        Option<unsafe extern "C" fn(index: c_uint, info: *const RetroGameInfo) -> bool>,
    add_image_index: Option<unsafe extern "C" fn() -> bool>,
}

type RetroEnvironmentFn = unsafe extern "C" fn(cmd: c_uint, data: *mut c_void) -> bool;
type RetroVideoRefreshFn =
    unsafe extern "C" fn(data: *const c_void, width: c_uint, height: c_uint, pitch: usize);
type RetroAudioSampleFn = unsafe extern "C" fn(left: i16, right: i16);
type RetroAudioSampleBatchFn = unsafe extern "C" fn(data: *const i16, frames: usize) -> usize;
type RetroInputPollFn = unsafe extern "C" fn();
type RetroInputStateFn =
    unsafe extern "C" fn(port: c_uint, device: c_uint, index: c_uint, id: c_uint) -> i16;

const PC98_AUDIO_RING_CAPACITY: usize = 32_768;
const PC98_AUDIO_BATCH_SAMPLES: usize = 512;

struct Pc98AudioSource {
    consumer: Consumer<f32>,
    read_buf: [f32; PC98_AUDIO_BATCH_SAMPLES],
    read_pos: usize,
    read_len: usize,
    volume_bits: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    flush: Arc<AtomicBool>,
}

impl Pc98AudioSource {
    fn new(
        consumer: Consumer<f32>,
        volume_bits: Arc<AtomicU32>,
        stop: Arc<AtomicBool>,
        flush: Arc<AtomicBool>,
    ) -> Self {
        Self {
            consumer,
            read_buf: [0.0; PC98_AUDIO_BATCH_SAMPLES],
            read_pos: 0,
            read_len: 0,
            volume_bits,
            stop,
            flush,
        }
    }

    #[inline]
    fn scale_sample(&self, sample: f32) -> f32 {
        sample * f32::from_bits(self.volume_bits.load(Ordering::Relaxed))
    }

    #[inline]
    fn discard_even_slots(&mut self, count: usize) {
        let drop_even = count & !1;
        if drop_even > 0 {
            if let Ok(chunk) = self.consumer.read_chunk(drop_even) {
                chunk.commit_all();
            }
        }
    }

    #[inline]
    fn refill_from_ring(&mut self) -> Option<f32> {
        let available_even = (self.consumer.slots() & !1).min(PC98_AUDIO_BATCH_SAMPLES);
        if available_even < 2 {
            return None;
        }
        let chunk = self.consumer.read_chunk(available_even).ok()?;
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
        Some(self.scale_sample(self.read_buf[0]))
    }
}

impl Iterator for Pc98AudioSource {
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

        if self.stop.load(Ordering::Relaxed) {
            return None;
        }
        if self.flush.swap(false, Ordering::Acquire) {
            self.discard_even_slots(self.consumer.slots());
        }

        // Cap queued latency to ~70ms at 44.1kHz stereo so audio never drifts behind video.
        const MAX_QUEUED_SAMPLES: usize = (44100 * 2 / 14) & !1;
        let total_slots = self.consumer.slots();
        if total_slots > MAX_QUEUED_SAMPLES {
            self.discard_even_slots(total_slots - MAX_QUEUED_SAMPLES);
        }
        if let Some(sample) = self.refill_from_ring() {
            return Some(sample);
        }
        if self.consumer.is_abandoned() {
            return None;
        }

        self.read_buf[0] = 0.0;
        self.read_buf[1] = 0.0;
        self.read_len = 2;
        self.read_pos = 1;
        Some(0.0)
    }
}

impl Source for Pc98AudioSource {
    #[inline]
    fn current_frame_len(&self) -> Option<usize> {
        None
    }

    #[inline]
    fn channels(&self) -> u16 {
        PC98_AUDIO_CHANNELS
    }

    #[inline]
    fn sample_rate(&self) -> u32 {
        PC98_AUDIO_SAMPLE_RATE
    }

    #[inline]
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

struct Pc98AudioPlayback {
    _guard: crate::devices::audio::SharedPlaybackGuard,
    _handle: rodio::OutputStreamHandle,
    volume_bits: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    flush: Arc<AtomicBool>,
}

impl Drop for Pc98AudioPlayback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct WavPcmSpec {
    channels: usize,
    bits_per_sample: u16,
}

fn parse_wav_fmt_chunk(fmt: &[u8]) -> (u16, u16, u16) {
    let audio_format = u16::from_le_bytes([fmt[0], fmt[1]]);
    let channels = u16::from_le_bytes([fmt[2], fmt[3]]).max(1);
    let bits_per_sample = u16::from_le_bytes([fmt[14], fmt[15]]);
    (audio_format, channels, bits_per_sample)
}

fn find_wav_pcm_data(wav_bytes: &[u8]) -> Option<(WavPcmSpec, &[u8])> {
    if wav_bytes.len() < 44 || &wav_bytes[0..4] != b"RIFF" || &wav_bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut pos = 12usize;
    let (mut audio_format, mut channels, mut bits_per_sample) = (1u16, 1u16, 16u16);
    let mut data_slice: Option<&[u8]> = None;

    while pos + 8 <= wav_bytes.len() {
        let chunk_id = &wav_bytes[pos..pos + 4];
        let size_bytes: [u8; 4] = wav_bytes[pos + 4..pos + 8].try_into().ok()?;
        let chunk_size = u32::from_le_bytes(size_bytes) as usize;
        pos += 8;
        let end = pos.saturating_add(chunk_size).min(wav_bytes.len());
        if chunk_id == b"fmt " && end - pos >= 16 {
            (audio_format, channels, bits_per_sample) = parse_wav_fmt_chunk(&wav_bytes[pos..end]);
        } else if chunk_id == b"data" {
            data_slice = Some(&wav_bytes[pos..end]);
            break;
        }
        pos = end + (chunk_size & 1);
    }

    (audio_format == 1).then_some((
        WavPcmSpec {
            channels: channels as usize,
            bits_per_sample,
        },
        data_slice?,
    ))
}

fn decode_pcm16_mono(raw: &[u8], channels: usize) -> Option<Vec<f32>> {
    let frame_bytes = 2 * channels;
    if frame_bytes == 0 {
        return None;
    }
    let out: Vec<f32> = raw
        .chunks_exact(frame_bytes)
        .map(|frame| {
            let sum: f32 = frame
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| i16::from_le_bytes(*b) as f32 / 32768.0)
                .sum();
            sum / (channels as f32)
        })
        .collect();
    (!out.is_empty()).then_some(out)
}

fn decode_pcm8_mono(raw: &[u8], channels: usize) -> Option<Vec<f32>> {
    if channels == 0 {
        return None;
    }
    let out: Vec<f32> = raw
        .chunks_exact(channels)
        .map(|frame| {
            let sum: f32 = frame.iter().map(|&b| ((b as f32) - 128.0) / 128.0).sum();
            sum / (channels as f32)
        })
        .collect();
    (!out.is_empty()).then_some(out)
}

pub fn parse_wav_mono_f32(wav_bytes: &[u8]) -> Option<Vec<f32>> {
    let (spec, raw) = find_wav_pcm_data(wav_bytes)?;
    match spec.bits_per_sample {
        16 => decode_pcm16_mono(raw, spec.channels),
        8 => decode_pcm8_mono(raw, spec.channels),
        _ => None,
    }
}

pub struct SeekPcmChannel {
    pub samples: Arc<[f32]>,
    pub pos: usize,
    pub playing: bool,
    pub looping: bool,
    pub volume: f32,
}

impl SeekPcmChannel {
    fn new(samples: Vec<f32>) -> Self {
        Self {
            samples: Arc::from(samples),
            pos: 0,
            playing: false,
            looping: false,
            volume: 1.0,
        }
    }

    fn stop(&mut self) {
        self.playing = false;
        self.pos = 0;
    }

    fn next_sample(&mut self, master_vol: f32) -> f32 {
        if !self.playing {
            return 0.0;
        }
        let sample = self.samples.get(self.pos).copied().unwrap_or(0.0) * self.volume * master_vol;
        self.pos += 1;
        if self.pos >= self.samples.len() {
            if self.looping && !self.samples.is_empty() {
                self.pos = 0;
            } else {
                self.stop();
            }
        }
        sample
    }
}

/// Channel index and volume percentage (0..=100) for `FloppySeekMixer::set_channel_volume`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeekChannelVolume {
    pub channel: usize,
    pub volume_pct: i32,
}

fn load_seek_wav_samples(path: &Path, embedded: &[u8]) -> Vec<f32> {
    std::fs::read(path)
        .ok()
        .and_then(|b| parse_wav_mono_f32(&b))
        .or_else(|| parse_wav_mono_f32(embedded))
        .unwrap_or_default()
}

fn expand_short_seek_loop(mut seek_multi: Vec<f32>) -> Vec<f32> {
    // If `fddseek.wav` is the single-period 773-sample X11 loop (~17.5ms), expand it 17x
    // (13,141 samples = ~298ms, matching win9x/resources/fddseek.wav) so non-looping calls
    // from NP2kai's `fdc.c` play the full multi-track stepper burst while looping calls loop seamlessly.
    if !seek_multi.is_empty() && seek_multi.len() < 4000 {
        let period = seek_multi.clone();
        seek_multi.reserve(period.len() * 16);
        for _ in 0..16 {
            seek_multi.extend_from_slice(&period);
        }
    }
    seek_multi
}

/// Mixes authentic NEC PC-98 / PC-88 mechanical floppy drive stepper motor seek sounds
/// (`fddseek.wav` for multi-track seeks and `fddseek1.wav` for single-track head steps)
/// directly into the 44.1 kHz stereo Libretro audio stream.
pub struct FloppySeekMixer {
    pub enabled: bool,
    pub volume: f32,
    pub channels: [SeekPcmChannel; 2],
}

impl FloppySeekMixer {
    pub fn new(enabled: bool, volume_pct: u32) -> Self {
        let np2_dir = super::core_sync::np2kai_system_subdir();
        let seek_multi = expand_short_seek_loop(load_seek_wav_samples(
            &np2_dir.join("fddseek.wav"),
            super::core_sync::EMBEDDED_FDDSEEK_WAV,
        ));
        let seek_step = load_seek_wav_samples(
            &np2_dir.join("fddseek1.wav"),
            super::core_sync::EMBEDDED_FDDSEEK1_WAV,
        );
        Self {
            enabled,
            volume: (volume_pct.clamp(0, 100) as f32) / 100.0,
            channels: [
                SeekPcmChannel::new(seek_multi),
                SeekPcmChannel::new(seek_step),
            ],
        }
    }

    pub fn set_config(&mut self, enabled: bool, volume_pct: u32) {
        self.enabled = enabled;
        self.volume = (volume_pct.clamp(0, 100) as f32) / 100.0;
        if !enabled {
            for ch in &mut self.channels {
                ch.stop();
            }
        }
    }

    pub fn play(&mut self, ch_idx: usize, looping: bool) {
        if !self.enabled || ch_idx >= self.channels.len() {
            return;
        }
        let ch = &mut self.channels[ch_idx];
        if ch.samples.is_empty() {
            return;
        }
        ch.looping = looping;
        // Matches DirectSound `CSoundDeviceDSound3::PlayPCM` in NP21W:
        // only reset `pos` to 0 when the channel is not already playing (or after `stop()`).
        if !ch.playing {
            ch.pos = 0;
            ch.playing = true;
        }
    }

    pub fn stop(&mut self, ch_idx: usize) {
        if let Some(ch) = self.channels.get_mut(ch_idx) {
            ch.stop();
        }
    }

    pub fn set_channel_volume(&mut self, setting: SeekChannelVolume) {
        if let Some(ch) = self.channels.get_mut(setting.channel) {
            ch.volume = (setting.volume_pct.clamp(0, 100) as f32) / 100.0;
        }
    }

    pub fn mix_into_stereo(&mut self, stereo_samples: &mut [f32]) {
        if !self.enabled || self.volume <= 0.0 {
            for ch in &mut self.channels {
                ch.stop();
            }
            return;
        }
        if !self.channels[0].playing && !self.channels[1].playing {
            return;
        }

        let master_vol = self.volume;
        for frame in stereo_samples.as_chunks_mut::<2>().0 {
            let seek_mono: f32 = self
                .channels
                .iter_mut()
                .map(|ch| ch.next_sample(master_vol))
                .sum();
            if seek_mono != 0.0 {
                frame[0] = (frame[0] + seek_mono).clamp(-1.0, 1.0);
                frame[1] = (frame[1] + seek_mono).clamp(-1.0, 1.0);
            }
        }
    }
}

/// Matches `pcm_channel_t` in NP2kai's `x11/soundmng.c`.
#[repr(C)]
struct Np2PcmChannel {
    cookie: *mut c_void,
    path: *mut c_char,
    volume: c_int,
}

static mut NP2_PCM_CHANNELS: [Np2PcmChannel; 3] = [
    Np2PcmChannel {
        cookie: std::ptr::dangling_mut::<c_void>(),
        path: std::ptr::null_mut(),
        volume: 80,
    },
    Np2PcmChannel {
        cookie: std::ptr::dangling_mut::<c_void>(),
        path: std::ptr::null_mut(),
        volume: 80,
    },
    Np2PcmChannel {
        cookie: std::ptr::dangling_mut::<c_void>(),
        path: std::ptr::null_mut(),
        volume: 80,
    },
];

unsafe extern "C" fn np2_snddrv_pcmplay(_cookie: *mut c_void, num: c_uint, loop_flag: c_int) {
    let rt_ptr = CURRENT_REALTIME_STATE.with(|c| c.get());
    if !rt_ptr.is_null() {
        (*rt_ptr).seek_mixer.play(num as usize, loop_flag != 0);
        return;
    }
    if let Ok(mut guard) = ACTIVE_BRIDGE.lock() {
        if let Some(ctx) = guard.as_mut() {
            ctx.seek_mixer.play(num as usize, loop_flag != 0);
        }
    }
}

unsafe extern "C" fn np2_snddrv_pcmstop(_cookie: *mut c_void, num: c_uint) {
    let rt_ptr = CURRENT_REALTIME_STATE.with(|c| c.get());
    if !rt_ptr.is_null() {
        (*rt_ptr).seek_mixer.stop(num as usize);
        return;
    }
    if let Ok(mut guard) = ACTIVE_BRIDGE.lock() {
        if let Some(ctx) = guard.as_mut() {
            ctx.seek_mixer.stop(num as usize);
        }
    }
}

unsafe extern "C" fn np2_snddrv_pcmvolume(_cookie: *mut c_void, num: c_uint, volume: c_int) {
    let setting = SeekChannelVolume {
        channel: num as usize,
        volume_pct: volume,
    };
    let rt_ptr = CURRENT_REALTIME_STATE.with(|c| c.get());
    if !rt_ptr.is_null() {
        (*rt_ptr).seek_mixer.set_channel_volume(setting);
        return;
    }
    if let Ok(mut guard) = ACTIVE_BRIDGE.lock() {
        if let Some(ctx) = guard.as_mut() {
            ctx.seek_mixer.set_channel_volume(setting);
        }
    }
}

/// Input and output sample rates for `ContinuousStereoResampler`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResampleRatePair {
    pub in_rate: u32,
    pub out_rate: u32,
}

/// Stateful continuous stereo linear resampler (e.g. 44,100 Hz -> 48,000 Hz) that preserves
/// exact rational phase and boundary samples across arbitrary callback chunk sizes (F18).
#[derive(Debug, Clone)]
pub struct ContinuousStereoResampler {
    in_rate: u64,
    out_rate: u64,
    phase: u64,
    prev_frame: Option<[f32; 2]>,
}

impl ContinuousStereoResampler {
    pub fn new(rates: ResampleRatePair) -> Self {
        Self {
            in_rate: (rates.in_rate as u64).max(1),
            out_rate: (rates.out_rate as u64).max(1),
            phase: 0,
            prev_frame: None,
        }
    }

    pub fn reset(&mut self) {
        self.phase = 0;
        self.prev_frame = None;
    }

    pub fn process_stereo(&mut self, input: &[f32]) -> Vec<f32> {
        let in_frames = input.len() / 2;
        if in_frames == 0 {
            return Vec::new();
        }
        let est_out = ((in_frames as u64 * self.out_rate) / self.in_rate) as usize + 2;
        let mut out = Vec::with_capacity(est_out * 2);
        self.process_stereo_chunks(input, |chunk| out.extend_from_slice(chunk));
        out
    }

    #[inline]
    pub fn process_stereo_chunks<F>(&mut self, input: &[f32], mut on_chunk: F)
    where
        F: FnMut(&[f32]),
    {
        if input.len() < 2 {
            return;
        }
        let mut stack_out = [0.0f32; PC98_AUDIO_BATCH_SAMPLES];
        let mut out_len = 0usize;
        let out_rate_f = self.out_rate as f32;

        for &curr in input.as_chunks::<2>().0 {
            let prev = self.prev_frame.unwrap_or(curr);
            while self.phase < self.out_rate {
                let frac = (self.phase as f32) / out_rate_f;
                let l = prev[0] + (curr[0] - prev[0]) * frac;
                let r = prev[1] + (curr[1] - prev[1]) * frac;
                if out_len + 2 > stack_out.len() {
                    on_chunk(&stack_out[..out_len]);
                    out_len = 0;
                }
                stack_out[out_len] = l;
                stack_out[out_len + 1] = r;
                out_len += 2;
                self.phase += self.in_rate;
            }
            self.phase -= self.out_rate;
            self.prev_frame = Some(curr);
        }

        if out_len > 0 {
            on_chunk(&stack_out[..out_len]);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmulatorLifecycleState {
    Idle,
    Starting(u64),
    Running(u64),
    Stopping(u64),
}

struct SessionCoordinatorState {
    active_session_id: Option<u64>,
    lifecycle: EmulatorLifecycleState,
    next_session_id: u64,
}

struct SessionCoordinator {
    state: Mutex<SessionCoordinatorState>,
    cv: Condvar,
}

impl SessionCoordinator {
    fn new() -> Self {
        Self {
            state: Mutex::new(SessionCoordinatorState {
                active_session_id: None,
                lifecycle: EmulatorLifecycleState::Idle,
                next_session_id: 1,
            }),
            cv: Condvar::new(),
        }
    }

    fn current_lifecycle(&self) -> EmulatorLifecycleState {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .lifecycle
    }
}

fn pc98_session_coordinator() -> &'static SessionCoordinator {
    static COORD: OnceLock<SessionCoordinator> = OnceLock::new();
    COORD.get_or_init(SessionCoordinator::new)
}

pub fn pc98_lifecycle_state() -> EmulatorLifecycleState {
    pc98_session_coordinator().current_lifecycle()
}

struct Pc98SessionGuard {
    session_id: u64,
}

impl Pc98SessionGuard {
    fn acquire(stop_requested: &AtomicBool) -> Option<Self> {
        let coord = pc98_session_coordinator();
        let mut guard = coord.state.lock().unwrap_or_else(|p| p.into_inner());
        while guard.active_session_id.is_some() {
            if stop_requested.load(Ordering::Acquire) {
                return None;
            }
            let (next_guard, _) = coord
                .cv
                .wait_timeout(guard, Duration::from_millis(10))
                .unwrap_or_else(|p| p.into_inner());
            guard = next_guard;
        }
        if stop_requested.load(Ordering::Acquire) {
            return None;
        }
        let session_id = guard.next_session_id;
        guard.next_session_id = guard.next_session_id.saturating_add(1);
        guard.active_session_id = Some(session_id);
        guard.lifecycle = EmulatorLifecycleState::Starting(session_id);
        Some(Self { session_id })
    }

    fn install_bridge(&self, mut ctx: BridgeContext, stop_requested: &AtomicBool) -> bool {
        if stop_requested.load(Ordering::Acquire) {
            return false;
        }
        ctx.session_id = self.session_id;
        {
            let mut bridge_guard = ACTIVE_BRIDGE.lock().unwrap_or_else(|p| p.into_inner());
            if stop_requested.load(Ordering::Acquire) {
                return false;
            }
            *bridge_guard = Some(Box::new(ctx));
        }
        let coord = pc98_session_coordinator();
        let mut guard = coord.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.active_session_id == Some(self.session_id) {
            guard.lifecycle = EmulatorLifecycleState::Running(self.session_id);
        }
        true
    }

    fn mark_stopping(&self) {
        let coord = pc98_session_coordinator();
        let mut guard = coord.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.active_session_id == Some(self.session_id) {
            guard.lifecycle = EmulatorLifecycleState::Stopping(self.session_id);
        }
    }
}

impl Drop for Pc98SessionGuard {
    fn drop(&mut self) {
        if let Ok(mut bridge_guard) = ACTIVE_BRIDGE.lock() {
            if bridge_guard.as_ref().map(|c| c.session_id) == Some(self.session_id) {
                *bridge_guard = None;
            }
        }
        let coord = pc98_session_coordinator();
        let mut guard = coord.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.active_session_id == Some(self.session_id) {
            guard.active_session_id = None;
            guard.lifecycle = EmulatorLifecycleState::Idle;
            coord.cv.notify_all();
        }
    }
}

#[derive(Clone)]
struct LatchedInputState {
    joypad_buttons: u16,
    analog_axes: [[i16; 2]; 2],
    keys: [bool; 512],
    mouse_dx: i16,
    mouse_dy: i16,
    mouse_left: bool,
    mouse_right: bool,
    mouse_middle: bool,
}

impl Default for LatchedInputState {
    fn default() -> Self {
        Self {
            joypad_buttons: 0,
            analog_axes: [[0; 2]; 2],
            keys: [false; 512],
            mouse_dx: 0,
            mouse_dy: 0,
            mouse_left: false,
            mouse_right: false,
            mouse_middle: false,
        }
    }
}

impl LatchedInputState {
    #[inline]
    fn latch_from(&mut self, input: &mut Pc98InputState) {
        self.joypad_buttons = input.joypad_buttons;
        self.analog_axes = input.analog_axes;
        self.keys = input.keys;
        for (key_code, ref mut rem) in input.pulse_keys.iter_mut() {
            if *rem > 0 && (*key_code as usize) < self.keys.len() {
                self.keys[*key_code as usize] = true;
                *rem -= 1;
            }
        }
        input.pulse_keys.retain(|(_, rem)| *rem > 0);

        self.mouse_dx = input.mouse_dx.clamp(-127, 127) as i16;
        self.mouse_dy = input.mouse_dy.clamp(-127, 127) as i16;
        input.mouse_dx -= self.mouse_dx as i32;
        input.mouse_dy -= self.mouse_dy as i32;

        self.mouse_left = input.mouse_left;
        self.mouse_right = input.mouse_right;
        self.mouse_middle = input.mouse_middle;
    }

    #[inline]
    fn query(&self, device: c_uint, index: c_uint, id: c_uint) -> i16 {
        match device & 0xff {
            1 if id == 256 => self.joypad_buttons as i16,
            1 if id < 16 => i16::from((self.joypad_buttons & (1 << id)) != 0),
            5 => self
                .analog_axes
                .get(index as usize)
                .and_then(|axis| axis.get(id as usize))
                .copied()
                .unwrap_or(0),
            RETRO_DEVICE_KEYBOARD => {
                if (id as usize) < self.keys.len() && self.keys[id as usize] {
                    1
                } else {
                    0
                }
            }
            RETRO_DEVICE_MOUSE => match id {
                RETRO_DEVICE_ID_MOUSE_X => self.mouse_dx,
                RETRO_DEVICE_ID_MOUSE_Y => self.mouse_dy,
                RETRO_DEVICE_ID_MOUSE_LEFT => i16::from(self.mouse_left),
                RETRO_DEVICE_ID_MOUSE_RIGHT => i16::from(self.mouse_right),
                RETRO_DEVICE_ID_MOUSE_MIDDLE => i16::from(self.mouse_middle),
                _ => 0,
            },
            _ => 0,
        }
    }
}

struct Pc98RealtimeState {
    input_state: Arc<Mutex<Pc98InputState>>,
    latched_input: LatchedInputState,
    audio_producer: Option<Producer<f32>>,
    peak_amplitude: Arc<AtomicU64>,
    audio_latency_ms: Arc<AtomicU64>,
    replay_audio: Arc<crate::replay::AudioTap>,
    seek_mixer: FloppySeekMixer,
    resampler: ContinuousStereoResampler,
}

struct ReplayAudioClock {
    enabled: bool,
    now_at: i64,
    submitted_frames: i64,
}

impl ReplayAudioClock {
    fn start(
        replay_audio: &crate::replay::AudioTap,
        resampler: &mut ContinuousStereoResampler,
    ) -> Self {
        let enabled = replay_audio.is_enabled();
        if !enabled {
            resampler.reset();
        }
        Self {
            enabled,
            now_at: if enabled { crate::replay::now_us() } else { 0 },
            submitted_frames: 0,
        }
    }
}

fn convert_and_mix_audio_chunk(
    raw_chunk: &[i16],
    chunk_f32: &mut [f32; PC98_AUDIO_BATCH_SAMPLES],
    seek_mixer: &mut FloppySeekMixer,
) -> (usize, f32) {
    let count = raw_chunk.len() & !1;
    if count == 0 {
        return (0, 0.0);
    }
    let slice_f32 = &mut chunk_f32[..count];
    for (dst, &src) in slice_f32.iter_mut().zip(&raw_chunk[..count]) {
        *dst = (src as f32) / 32768.0;
    }
    seek_mixer.mix_into_stereo(slice_f32);
    let max_abs = slice_f32.iter().map(|val| val.abs()).fold(0.0f32, f32::max);
    (count, max_abs)
}

fn push_f32_to_ring(prod: &mut Producer<f32>, slice_f32: &[f32]) {
    let writable = (prod.slots() & !1).min(slice_f32.len());
    if writable < 2 {
        return;
    }
    let Ok(mut wchunk) = prod.write_chunk(writable) else {
        return;
    };
    let (first, second) = wchunk.as_mut_slices();
    let f_len = first.len();
    let s_len = second.len();
    first.copy_from_slice(&slice_f32[..f_len]);
    if s_len > 0 {
        second.copy_from_slice(&slice_f32[f_len..f_len + s_len]);
    }
    wchunk.commit_all();
}

fn observe_and_submit_replay_audio(
    replay_audio: &crate::replay::AudioTap,
    resampler: &mut ContinuousStereoResampler,
    slice_f32: &[f32],
    clock: &mut ReplayAudioClock,
) {
    replay_audio.observe_reactive(
        slice_f32,
        crate::replay::AudioFormat {
            rate: PC98_AUDIO_SAMPLE_RATE,
            channels: PC98_AUDIO_CHANNELS,
        },
    );
    if !clock.enabled {
        return;
    }
    resampler.process_stereo_chunks(slice_f32, |resampled| {
        let chunk_at =
            clock.now_at + clock.submitted_frames * 1_000_000 / (PC98_REPLAY_SAMPLE_RATE as i64);
        replay_audio.submit(
            resampled,
            crate::replay::AudioFormat {
                rate: PC98_REPLAY_SAMPLE_RATE,
                channels: PC98_AUDIO_CHANNELS,
            },
            chunk_at,
        );
        clock.submitted_frames += (resampled.len() / 2) as i64;
    });
}

impl Pc98RealtimeState {
    #[inline]
    fn process_audio_batch(&mut self, raw_samples: &[i16]) {
        let mut chunk_f32 = [0.0f32; PC98_AUDIO_BATCH_SAMPLES];
        let mut max_abs = 0.0f32;
        let mut clock = ReplayAudioClock::start(&self.replay_audio, &mut self.resampler);

        for raw_chunk in raw_samples.chunks(PC98_AUDIO_BATCH_SAMPLES) {
            let (count, chunk_peak) =
                convert_and_mix_audio_chunk(raw_chunk, &mut chunk_f32, &mut self.seek_mixer);
            if count == 0 {
                continue;
            }
            max_abs = max_abs.max(chunk_peak);
            let slice_f32 = &chunk_f32[..count];
            if let Some(ref mut prod) = self.audio_producer {
                push_f32_to_ring(prod, slice_f32);
            }
            observe_and_submit_replay_audio(
                &self.replay_audio,
                &mut self.resampler,
                slice_f32,
                &mut clock,
            );
        }

        self.peak_amplitude
            .fetch_max((max_abs * 1000.0) as u64, Ordering::Relaxed);
        self.audio_latency_ms.store(18, Ordering::Relaxed);
    }
}

thread_local! {
    static CURRENT_INPUT_LATCH: Cell<*const LatchedInputState> =
        const { Cell::new(std::ptr::null()) };
    static CURRENT_REALTIME_STATE: Cell<*mut Pc98RealtimeState> =
        const { Cell::new(std::ptr::null_mut()) };
}

struct RetroRunScopeGuard;

impl RetroRunScopeGuard {
    #[inline]
    fn enter(rt_cell: &UnsafeCell<Pc98RealtimeState>) -> Self {
        let rt_ptr = rt_cell.get();
        let latch_ptr = unsafe { std::ptr::addr_of!((*rt_ptr).latched_input) };
        CURRENT_REALTIME_STATE.with(|c| c.set(rt_ptr));
        CURRENT_INPUT_LATCH.with(|c| c.set(latch_ptr));
        Self
    }
}

impl Drop for RetroRunScopeGuard {
    #[inline]
    fn drop(&mut self) {
        CURRENT_INPUT_LATCH.with(|c| c.set(std::ptr::null()));
        CURRENT_REALTIME_STATE.with(|c| c.set(std::ptr::null_mut()));
    }
}

struct BridgeContext {
    session_id: u64,
    sys_dir_cstr: CString,
    save_dir_cstr: CString,
    variables: BTreeMap<String, CString>,
    variables_dirty: bool,
    disk_control: Option<RetroDiskControlCallback>,
    pixel_format: RetroPixelFormat,
    frame_tx: Sender<Arc<RawFrame>>,
    event_tx: Sender<Pc98Event>,
    request_repaint: Arc<dyn Fn() + Send + Sync>,
    last_resolution: (u32, u32),
    last_frame: Option<Arc<RawFrame>>,
    input_state: Arc<Mutex<Pc98InputState>>,
    latched_input: LatchedInputState,
    peak_amplitude: Arc<AtomicU64>,
    audio_latency_ms: Arc<AtomicU64>,
    replay_audio: Arc<crate::replay::AudioTap>,
    seek_mixer: FloppySeekMixer,
    resampler: ContinuousStereoResampler,
}

static ACTIVE_BRIDGE: Mutex<Option<Box<BridgeContext>>> = Mutex::new(None);

const STATIC_NP2KAI_CORE_VARIABLES: &[(&str, &str)] = &[
    ("np2kai_drive", "FDD2"),
    ("np2kai_keyboard", "Ja"),
    ("np2kai_keyrepeat", "ON"),
    ("np2kai_keyrepeat_delay", "500ms"),
    ("np2kai_keyrepeat_interval", "50ms"),
    ("np2kai_uselasthddmount", "OFF"),
    ("np2kai_realpal", "OFF"),
    ("np2kai_lcd", "OFF"),
    ("np2kai_118ROM", "OFF"),
    ("np2kai_jast_snd", "OFF"),
    ("np2kai_usefmgen", "fmgen"),
    ("np2kai_xroll", "ON"),
    ("np2kai_volume_M", "100"),
    ("np2kai_volume_F", "64"),
    ("np2kai_volume_S", "64"),
    ("np2kai_volume_A", "64"),
    ("np2kai_volume_P", "92"),
    ("np2kai_volume_R", "64"),
    ("np2kai_volume_C", "128"),
    ("np2kai_PEGC", "ON"),
    ("np2kai_inputmouse", "ON"),
    ("np2kai_joymode", "OFF"),
    ("np2kai_stick2mouse", "OFF"),
];

fn insert_core_var_pairs(vars: &mut BTreeMap<String, CString>, pairs: &[(&str, &str)]) {
    for &(key, value) in pairs {
        if let Ok(c) = CString::new(value) {
            vars.insert(key.to_string(), c);
        }
    }
}

pub fn build_core_variables(cfg: &Pc98Config) -> BTreeMap<String, CString> {
    let mut vars = BTreeMap::new();
    insert_core_var_pairs(&mut vars, STATIC_NP2KAI_CORE_VARIABLES);

    let clk_mult = cfg.clock_mult.to_string();
    let ram_mb = cfg.ram_mb.to_string();
    let seek_vol = cfg.floppy_seek_volume.clamp(0, 100).to_string();
    let beep_vol = cfg.beep_volume.clamp(0, 3).to_string();
    let fast_mc = if cfg.fast_memcheck { "ON" } else { "OFF" };
    let skipline = if cfg.skipline_revisions {
        "Full 255 lines"
    } else {
        "OFF"
    };
    let seek_snd = if cfg.floppy_seek_sound { "ON" } else { "OFF" };

    insert_core_var_pairs(
        &mut vars,
        &[
            ("np2kai_model", &cfg.model),
            ("np2kai_clk_base", &cfg.base_clock),
            ("np2kai_clk_mult", &clk_mult),
            ("np2kai_cpu_feature", &cfg.cpu_feature),
            ("np2kai_ExMemory", &ram_mb),
            ("np2kai_FastMC", fast_mc),
            ("np2kai_gdc", &cfg.gdc_type),
            ("np2kai_skipline", skipline),
            ("np2kai_SNDboard", &cfg.sound_board),
            ("np2kai_Seek_Snd", seek_snd),
            ("np2kai_Seek_Vol", &seek_vol),
            ("np2kai_BEEP_vol", &beep_vol),
        ],
    );
    vars
}

/// Dimensions and row stride of a raw Libretro framebuffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameLayout {
    pub width: u32,
    pub height: u32,
    pub pitch: usize,
}

pub fn convert_rgb565_to_rgba(src_bytes: &[u8], layout: FrameLayout) -> Vec<u8> {
    let w = layout.width as usize;
    let h = layout.height as usize;
    let mut out = crate::video::types::checkout_frame_buffer(w * h * 4);
    for y in 0..h {
        let row_start = y * layout.pitch;
        if row_start + w * 2 > src_bytes.len() {
            out[y * w * 4..].fill(0);
            break;
        }
        let row = &src_bytes[row_start..row_start + w * 2];
        let dst_row = &mut out[y * w * 4..(y + 1) * w * 4];
        for (dst, chunk) in dst_row
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(row.as_chunks::<2>().0)
        {
            let px = u16::from_le_bytes(*chunk);
            let r5 = ((px >> 11) & 0x1F) as u8;
            let g6 = ((px >> 5) & 0x3F) as u8;
            let b5 = (px & 0x1F) as u8;
            dst[0] = (r5 << 3) | (r5 >> 2);
            dst[1] = (g6 << 2) | (g6 >> 4);
            dst[2] = (b5 << 3) | (b5 >> 2);
            dst[3] = 255;
        }
    }
    out
}

pub fn convert_xrgb8888_to_rgba(src_bytes: &[u8], layout: FrameLayout) -> Vec<u8> {
    let w = layout.width as usize;
    let h = layout.height as usize;
    let mut out = crate::video::types::checkout_frame_buffer(w * h * 4);
    for y in 0..h {
        let row_start = y * layout.pitch;
        if row_start + w * 4 > src_bytes.len() {
            out[y * w * 4..].fill(0);
            break;
        }
        let row = &src_bytes[row_start..row_start + w * 4];
        let dst_row = &mut out[y * w * 4..(y + 1) * w * 4];
        for (dst, chunk) in dst_row
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(row.as_chunks::<4>().0)
        {
            let px = u32::from_le_bytes(*chunk);
            dst[0] = ((px >> 16) & 0xFF) as u8;
            dst[1] = ((px >> 8) & 0xFF) as u8;
            dst[2] = (px & 0xFF) as u8;
            dst[3] = 255;
        }
    }
    out
}

pub fn convert_rgb1555_to_rgba(src_bytes: &[u8], layout: FrameLayout) -> Vec<u8> {
    let w = layout.width as usize;
    let h = layout.height as usize;
    let mut out = crate::video::types::checkout_frame_buffer(w * h * 4);
    for y in 0..h {
        let row_start = y * layout.pitch;
        if row_start + w * 2 > src_bytes.len() {
            out[y * w * 4..].fill(0);
            break;
        }
        let row = &src_bytes[row_start..row_start + w * 2];
        let dst_row = &mut out[y * w * 4..(y + 1) * w * 4];
        for (dst, chunk) in dst_row
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(row.as_chunks::<2>().0)
        {
            let px = u16::from_le_bytes(*chunk);
            let r5 = ((px >> 10) & 0x1F) as u8;
            let g5 = ((px >> 5) & 0x1F) as u8;
            let b5 = (px & 0x1F) as u8;
            dst[0] = (r5 << 3) | (r5 >> 2);
            dst[1] = (g5 << 3) | (g5 >> 2);
            dst[2] = (b5 << 3) | (b5 >> 2);
            dst[3] = 255;
        }
    }
    out
}

unsafe fn write_cstr_env_ptr(cstr: &CString, data: *mut c_void) -> bool {
    if data.is_null() {
        return false;
    }
    *(data as *mut *const c_char) = cstr.as_ptr();
    true
}

impl BridgeContext {
    unsafe fn env_set_pixel_format(&mut self, data: *mut c_void) -> bool {
        if data.is_null() {
            return false;
        }
        self.pixel_format = match *(data as *const c_uint) {
            0 => RetroPixelFormat::Rgb1555,
            1 => RetroPixelFormat::Xrgb8888,
            _ => RetroPixelFormat::Rgb565,
        };
        true
    }

    unsafe fn env_get_variable(&self, data: *mut c_void) -> bool {
        if data.is_null() {
            return false;
        }
        let var = &mut *(data as *mut RetroVariable);
        let found = (!var.key.is_null())
            .then(|| CStr::from_ptr(var.key).to_str().ok())
            .flatten()
            .and_then(|key_str| self.variables.get(key_str));
        if let Some(val_cstr) = found {
            var.value = val_cstr.as_ptr();
            return true;
        }
        var.value = std::ptr::null();
        false
    }

    unsafe fn env_get_variable_update(&mut self, data: *mut c_void) -> bool {
        if data.is_null() {
            return false;
        }
        *(data as *mut bool) = self.variables_dirty;
        self.variables_dirty = false;
        true
    }

    unsafe fn handle_environment(&mut self, cmd: c_uint, data: *mut c_void) -> bool {
        match cmd {
            RETRO_ENVIRONMENT_GET_SYSTEM_DIRECTORY => write_cstr_env_ptr(&self.sys_dir_cstr, data),
            RETRO_ENVIRONMENT_GET_SAVE_DIRECTORY => write_cstr_env_ptr(&self.save_dir_cstr, data),
            RETRO_ENVIRONMENT_SET_PIXEL_FORMAT => self.env_set_pixel_format(data),
            RETRO_ENVIRONMENT_GET_VARIABLE => self.env_get_variable(data),
            RETRO_ENVIRONMENT_GET_VARIABLE_UPDATE => self.env_get_variable_update(data),
            RETRO_ENVIRONMENT_SET_DISK_CONTROL_INTERFACE => {
                if !data.is_null() {
                    self.disk_control = Some(*(data as *const RetroDiskControlCallback));
                }
                true
            }
            RETRO_ENVIRONMENT_SET_VARIABLES
            | RETRO_ENVIRONMENT_SET_SUPPORT_NO_GAME
            | RETRO_ENVIRONMENT_SET_SERIALIZATION_QUIRKS
            | RETRO_ENVIRONMENT_SET_CORE_OPTIONS
            | RETRO_ENVIRONMENT_SET_CORE_OPTIONS_INTL
            | RETRO_ENVIRONMENT_SET_CORE_OPTIONS_DISPLAY => true,
            RETRO_ENVIRONMENT_GET_CORE_OPTIONS_VERSION => {
                if data.is_null() {
                    return false;
                }
                *(data as *mut c_uint) = 1;
                true
            }
            RETRO_ENVIRONMENT_GET_LOG_INTERFACE => false,
            _ => false,
        }
    }

    fn process_audio_batch(&mut self, raw_samples: &[i16]) {
        let mut chunk_f32 = [0.0f32; PC98_AUDIO_BATCH_SAMPLES];
        let mut max_abs = 0.0f32;
        let mut clock = ReplayAudioClock::start(&self.replay_audio, &mut self.resampler);

        for raw_chunk in raw_samples.chunks(PC98_AUDIO_BATCH_SAMPLES) {
            let (count, chunk_peak) =
                convert_and_mix_audio_chunk(raw_chunk, &mut chunk_f32, &mut self.seek_mixer);
            if count == 0 {
                continue;
            }
            max_abs = max_abs.max(chunk_peak);
            observe_and_submit_replay_audio(
                &self.replay_audio,
                &mut self.resampler,
                &chunk_f32[..count],
                &mut clock,
            );
        }

        self.peak_amplitude
            .fetch_max((max_abs * 1000.0) as u64, Ordering::Relaxed);
        self.audio_latency_ms.store(18, Ordering::Relaxed);
    }
}

unsafe extern "C" fn retro_environment_cb(cmd: c_uint, data: *mut c_void) -> bool {
    let Ok(mut guard) = ACTIVE_BRIDGE.lock() else {
        return false;
    };
    let Some(ctx) = guard.as_mut() else {
        return false;
    };
    ctx.handle_environment(cmd, data)
}

struct VideoRefreshDispatch {
    pixel_format: RetroPixelFormat,
    frame_tx: Sender<Arc<RawFrame>>,
    event_tx: Sender<Pc98Event>,
    request_repaint: Arc<dyn Fn() + Send + Sync>,
    res_changed: bool,
}

fn take_video_refresh_dispatch(layout: FrameLayout) -> Option<VideoRefreshDispatch> {
    let mut guard = ACTIVE_BRIDGE.lock().ok()?;
    let ctx = guard.as_mut()?;
    let new_res = (layout.width, layout.height);
    let res_changed = ctx.last_resolution != new_res;
    if res_changed {
        ctx.last_resolution = new_res;
    }
    Some(VideoRefreshDispatch {
        pixel_format: ctx.pixel_format,
        frame_tx: ctx.frame_tx.clone(),
        event_tx: ctx.event_tx.clone(),
        request_repaint: ctx.request_repaint.clone(),
        res_changed,
    })
}

fn convert_frame_to_rgba(
    pixel_format: RetroPixelFormat,
    src_slice: &[u8],
    layout: FrameLayout,
) -> Vec<u8> {
    match pixel_format {
        RetroPixelFormat::Rgb565 => convert_rgb565_to_rgba(src_slice, layout),
        RetroPixelFormat::Xrgb8888 => convert_xrgb8888_to_rgba(src_slice, layout),
        RetroPixelFormat::Rgb1555 => convert_rgb1555_to_rgba(src_slice, layout),
    }
}

fn publish_video_frame(dispatch: VideoRefreshDispatch, src_slice: &[u8], layout: FrameLayout) {
    if dispatch.res_changed {
        let _ = dispatch.event_tx.send(Pc98Event::ResolutionChanged {
            width: layout.width,
            height: layout.height,
        });
    }
    let rgba_data = convert_frame_to_rgba(dispatch.pixel_format, src_slice, layout);
    let raw_frame = Arc::new(RawFrame {
        data: rgba_data,
        width: layout.width,
        height: layout.height,
        format: ffmpeg_next::format::Pixel::RGBA,
        color_range: ColorRange::Full,
        captured_at: crate::replay::now_us(),
        rate: crate::replay::config::Rate {
            num: 5642,
            den: 100,
        },
    });

    if let Ok(mut guard) = ACTIVE_BRIDGE.lock() {
        if let Some(ctx) = guard.as_mut() {
            ctx.last_frame = Some(raw_frame.clone());
        }
    }
    if dispatch.frame_tx.try_send(raw_frame).is_ok() {
        (dispatch.request_repaint)();
    }
}

unsafe extern "C" fn retro_video_refresh_cb(
    data: *const c_void,
    width: c_uint,
    height: c_uint,
    pitch: usize,
) {
    if data.is_null() || width == 0 || height == 0 || pitch == 0 {
        return;
    }
    let layout = FrameLayout {
        width,
        height,
        pitch,
    };
    let Some(dispatch) = take_video_refresh_dispatch(layout) else {
        return;
    };
    let total_src_bytes = (height as usize).saturating_mul(pitch);
    let src_slice = std::slice::from_raw_parts(data as *const u8, total_src_bytes);
    publish_video_frame(dispatch, src_slice, layout);
}

unsafe extern "C" fn retro_audio_sample_cb(left: i16, right: i16) {
    let pair = [left, right];
    retro_audio_sample_batch_cb(pair.as_ptr(), 1);
}

unsafe extern "C" fn retro_audio_sample_batch_cb(data: *const i16, frames: usize) -> usize {
    if data.is_null() || frames == 0 {
        return 0;
    }

    let sample_count = frames.saturating_mul(2);
    let raw_samples = std::slice::from_raw_parts(data, sample_count);

    let rt_ptr = CURRENT_REALTIME_STATE.with(|c| c.get());
    if !rt_ptr.is_null() {
        (*rt_ptr).process_audio_batch(raw_samples);
        return frames;
    }

    if let Ok(mut guard) = ACTIVE_BRIDGE.lock() {
        if let Some(ctx) = guard.as_mut() {
            ctx.process_audio_batch(raw_samples);
        }
    }

    frames
}

unsafe extern "C" fn retro_input_poll_cb() {
    let rt_ptr = CURRENT_REALTIME_STATE.with(|c| c.get());
    if !rt_ptr.is_null() {
        let rt = &mut *rt_ptr;
        if let Ok(mut input) = rt.input_state.lock() {
            rt.latched_input.latch_from(&mut input);
        }
        return;
    }

    let Ok(mut guard) = ACTIVE_BRIDGE.lock() else {
        return;
    };
    let Some(ctx) = guard.as_mut() else {
        return;
    };
    if let Ok(mut input) = ctx.input_state.lock() {
        ctx.latched_input.latch_from(&mut input);
    };
}

unsafe extern "C" fn retro_input_state_cb(
    _port: c_uint,
    device: c_uint,
    index: c_uint,
    id: c_uint,
) -> i16 {
    let latch_ptr = CURRENT_INPUT_LATCH.with(|c| c.get());
    if !latch_ptr.is_null() {
        return (*latch_ptr).query(device, index, id);
    }

    let Ok(guard) = ACTIVE_BRIDGE.lock() else {
        return 0;
    };
    let Some(ctx) = guard.as_ref() else {
        return 0;
    };
    ctx.latched_input.query(device, index, id)
}

pub struct Pc98WorkerParams {
    pub config: Pc98Config,
    pub master_volume: f32,
    pub input_state: Arc<Mutex<Pc98InputState>>,
    pub frame_tx: Sender<Arc<RawFrame>>,
    pub event_tx: Sender<Pc98Event>,
    pub command_rx: Receiver<Pc98Command>,
    pub stop_requested: Arc<AtomicBool>,
    pub request_repaint: Arc<dyn Fn() + Send + Sync>,
    pub peak_amplitude: Arc<AtomicU64>,
    pub audio_latency_ms: Arc<AtomicU64>,
    pub replay_audio: Arc<crate::replay::AudioTap>,
}

fn copy_core_to_temp_so(core_so_path: &Path) -> Result<tempfile::NamedTempFile> {
    // Copy the core .so to a unique temporary file so each session maps a fresh ELF image
    // with clean static globals (`firstcall = 1`, `PARAMCOUNT = 0`, `ARGUC = 0`).
    let temp_so = tempfile::Builder::new()
        .prefix("michadame-np2kai-")
        .suffix(".so")
        .tempfile()
        .context("Failed to create temporary NP2kai core copy")?;
    std::fs::copy(core_so_path, temp_so.path())
        .with_context(|| format!("Failed to copy {:?} to temp path", core_so_path))?;
    Ok(temp_so)
}

fn start_pc98_audio_playback(
    master_volume: f32,
) -> (Option<Pc98AudioPlayback>, Option<Producer<f32>>) {
    let volume_bits = Arc::new(AtomicU32::new(master_volume.clamp(0.0, 1.0).to_bits()));
    let audio_stop = Arc::new(AtomicBool::new(false));
    let audio_flush = Arc::new(AtomicBool::new(false));
    let (audio_producer, audio_consumer) = RingBuffer::<f32>::new(PC98_AUDIO_RING_CAPACITY);

    let (stream_guard, stream_handle) = match crate::devices::audio::initialize_rodio_playback() {
        Ok(pair) => pair,
        Err(e) => {
            tracing::warn!("Failed to open audio output for PC-98: {e}");
            return (None, None);
        }
    };
    let source = Pc98AudioSource::new(
        audio_consumer,
        Arc::clone(&volume_bits),
        Arc::clone(&audio_stop),
        Arc::clone(&audio_flush),
    );
    if let Err(e) = stream_handle.play_raw(source) {
        tracing::warn!("Failed to start PC-98 raw audio stream: {e}");
        return (None, None);
    }
    let playback = Pc98AudioPlayback {
        _guard: stream_guard,
        _handle: stream_handle,
        volume_bits,
        stop: audio_stop,
        flush: audio_flush,
    };
    (Some(playback), Some(audio_producer))
}

fn pc98_resampler() -> ContinuousStereoResampler {
    ContinuousStereoResampler::new(ResampleRatePair {
        in_rate: PC98_AUDIO_SAMPLE_RATE,
        out_rate: PC98_REPLAY_SAMPLE_RATE,
    })
}

fn build_realtime_state(
    params: &Pc98WorkerParams,
    audio_producer_opt: Option<Producer<f32>>,
) -> UnsafeCell<Pc98RealtimeState> {
    UnsafeCell::new(Pc98RealtimeState {
        input_state: params.input_state.clone(),
        latched_input: LatchedInputState::default(),
        audio_producer: audio_producer_opt,
        peak_amplitude: params.peak_amplitude.clone(),
        audio_latency_ms: params.audio_latency_ms.clone(),
        replay_audio: params.replay_audio.clone(),
        seek_mixer: FloppySeekMixer::new(
            params.config.floppy_seek_sound,
            params.config.floppy_seek_volume,
        ),
        resampler: pc98_resampler(),
    })
}

fn build_bridge_context(
    params: &Pc98WorkerParams,
    session_id: u64,
    dirs: (&Path, &Path),
) -> Result<BridgeContext> {
    let (sys_dir, save_dir) = dirs;
    let sys_dir_cstr =
        CString::new(sys_dir.to_string_lossy().as_bytes()).context("Invalid system dir path")?;
    let save_dir_cstr =
        CString::new(save_dir.to_string_lossy().as_bytes()).context("Invalid save dir path")?;

    Ok(BridgeContext {
        session_id,
        sys_dir_cstr,
        save_dir_cstr,
        variables: build_core_variables(&params.config),
        variables_dirty: false,
        disk_control: None,
        pixel_format: RetroPixelFormat::Rgb565,
        frame_tx: params.frame_tx.clone(),
        event_tx: params.event_tx.clone(),
        request_repaint: params.request_repaint.clone(),
        last_resolution: (640, 400),
        last_frame: None,
        input_state: params.input_state.clone(),
        latched_input: LatchedInputState::default(),
        peak_amplitude: params.peak_amplitude.clone(),
        audio_latency_ms: params.audio_latency_ms.clone(),
        replay_audio: params.replay_audio.clone(),
        seek_mixer: FloppySeekMixer::new(
            params.config.floppy_seek_sound,
            params.config.floppy_seek_volume,
        ),
        resampler: pc98_resampler(),
    })
}

struct PreparedWorkerFiles {
    sys_dir: PathBuf,
    save_dir: PathBuf,
    temp_so: tempfile::NamedTempFile,
}

fn prepare_worker_files(params: &Pc98WorkerParams) -> Result<Option<PreparedWorkerFiles>> {
    let sys_dir = ensure_system_dir_for_model(&params.config.model)?;
    if params.stop_requested.load(Ordering::Acquire) {
        return Ok(None);
    }
    let save_dir = saves_dir();
    let core_so_path = ensure_np2kai_core(Some(&params.event_tx))?;
    if params.stop_requested.load(Ordering::Acquire) {
        return Ok(None);
    }
    let _ = params.event_tx.send(Pc98Event::SyncProgress(format!(
        "Booting NEC PC-98 ({}) hardware...",
        params.config.model
    )));
    let temp_so = copy_core_to_temp_so(&core_so_path)?;
    if params.stop_requested.load(Ordering::Acquire) {
        return Ok(None);
    }
    Ok(Some(PreparedWorkerFiles {
        sys_dir,
        save_dir,
        temp_so,
    }))
}

pub fn run_pc98_worker(params: Pc98WorkerParams) -> Result<()> {
    let Some(session_guard) = Pc98SessionGuard::acquire(&params.stop_requested) else {
        return Ok(());
    };
    let Some(files) = prepare_worker_files(&params)? else {
        return Ok(());
    };

    let (audio_playback_opt, audio_producer_opt) = start_pc98_audio_playback(params.master_volume);
    let rt_state = build_realtime_state(&params, audio_producer_opt);
    let bridge_ctx = build_bridge_context(
        &params,
        session_guard.session_id,
        (&files.sys_dir, &files.save_dir),
    )?;
    if !session_guard.install_bridge(bridge_ctx, &params.stop_requested) {
        return Ok(());
    }

    let session = CoreRunSession {
        so_path: files.temp_so.path().to_path_buf(),
        initial_config: params.config,
        command_rx: params.command_rx,
        event_tx: params.event_tx,
        stop_requested: params.stop_requested,
        input_state: params.input_state,
        audio_playback: audio_playback_opt,
    };
    let result = unsafe { run_loaded_core(session, &rt_state) };

    session_guard.mark_stopping();
    // `session_guard` drops here AFTER `run_loaded_core` has called `retro_unload_game()`,
    // `retro_deinit()`, and dropped `Library` (`dlclose`).
    drop(session_guard);

    result
}

fn select_drive_and_get_disk_control(drive: u8) -> Option<RetroDiskControlCallback> {
    let mut guard = ACTIVE_BRIDGE.lock().ok()?;
    let ctx = guard.as_mut()?;
    let drive_str = if drive == 0 { "FDD1" } else { "FDD2" };
    if let Ok(c_drv) = CString::new(drive_str) {
        ctx.variables.insert("np2kai_drive".to_string(), c_drv);
    }
    ctx.disk_control
}

unsafe fn mount_fdd_via_disk_control(drive: u8, path: Option<&Path>) -> bool {
    let Some(dc) = select_drive_and_get_disk_control(drive) else {
        return false;
    };
    let (Some(get_num), Some(add_img), Some(replace_img), Some(set_idx)) = (
        dc.get_num_images,
        dc.add_image_index,
        dc.replace_image_index,
        dc.set_image_index,
    ) else {
        return false;
    };

    if get_num() == 0 {
        add_img();
    }
    let path_str = path
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let Ok(c_path) = CString::new(path_str.as_bytes()) else {
        return false;
    };
    let info = RetroGameInfo {
        path: c_path.as_ptr(),
        data: std::ptr::null(),
        size: 0,
        meta: std::ptr::null(),
    };
    replace_img(0, &info);
    set_idx(0)
}

#[derive(Clone, Copy)]
struct AutoTypeKey {
    retro_key: u32,
    shifted: bool,
    hold_frames: u8,
    pause_frames: u8,
}

fn enqueue_dos_command(queue: &mut VecDeque<AutoTypeKey>, cmd: &str) {
    for ch in cmd.chars() {
        let mapped: Option<(u32, bool, u8, u8)> = match ch {
            'a'..='z' | 'A'..='Z' => Some((ch.to_ascii_lowercase() as u32, false, 2, 4)),
            '0'..='9' => Some((ch as u32, false, 2, 4)),
            ':' => Some((super::input::RETROK_QUOTE, false, 2, 4)),
            ' ' => Some((super::input::RETROK_SPACE, false, 2, 4)),
            '/' => Some((super::input::RETROK_SLASH, false, 2, 4)),
            '-' => Some((super::input::RETROK_MINUS, false, 2, 4)),
            '.' => Some((super::input::RETROK_PERIOD, false, 2, 4)),
            '\\' => Some((super::input::RETROK_BACKSLASH, false, 2, 4)),
            '_' => Some((2, true, 2, 4)),
            '\n' => Some((super::input::RETROK_RETURN, false, 2, 12)),
            _ => None,
        };
        if let Some((retro_key, shifted, hold_frames, pause_frames)) = mapped {
            queue.push_back(AutoTypeKey {
                retro_key,
                shifted,
                hold_frames,
                pause_frames,
            });
        }
    }
}

const DOS_PROMPT_SCAN_MAX_FRAMES: u32 = 600;

fn tvram_contains_dos_prompt(tvram: &[u8]) -> bool {
    tvram.windows(14).any(|w| w == b"A\0:\0\\\0>\0 \0 \0 \0")
        || tvram.windows(10).any(|w| w == b"A\0>\0 \0 \0 \0")
}

struct Np2CoreApi {
    set_environment: unsafe extern "C" fn(RetroEnvironmentFn),
    set_video_refresh: unsafe extern "C" fn(RetroVideoRefreshFn),
    set_audio_sample: unsafe extern "C" fn(RetroAudioSampleFn),
    set_audio_sample_batch: unsafe extern "C" fn(RetroAudioSampleBatchFn),
    set_input_poll: unsafe extern "C" fn(RetroInputPollFn),
    set_input_state: unsafe extern "C" fn(RetroInputStateFn),
    init: unsafe extern "C" fn(),
    deinit: unsafe extern "C" fn(),
    load_game: unsafe extern "C" fn(*const RetroGameInfo) -> bool,
    unload_game: unsafe extern "C" fn(),
    get_system_av_info: unsafe extern "C" fn(*mut RetroSystemAvInfo),
    run: unsafe extern "C" fn(),
    reset: unsafe extern "C" fn(),
    serialize_size: unsafe extern "C" fn() -> usize,
    serialize: unsafe extern "C" fn(*mut c_void, usize) -> bool,
    unserialize: unsafe extern "C" fn(*const c_void, usize) -> bool,
    get_memory_data: Option<unsafe extern "C" fn(c_uint) -> *mut c_void>,
}

struct LoadedNp2Core {
    api: Np2CoreApi,
    _lib: libloading::Library,
}

unsafe fn load_core_symbol<T: Copy>(lib: &libloading::Library, name: &[u8]) -> Result<T> {
    Ok(*lib.get::<T>(name)?)
}

impl LoadedNp2Core {
    unsafe fn load(so_path: &Path) -> Result<Self> {
        let lib = libloading::Library::new(so_path)
            .with_context(|| format!("Failed to dlopen NP2kai core at {:?}", so_path))?;
        let api = Np2CoreApi {
            set_environment: load_core_symbol(&lib, b"retro_set_environment\0")?,
            set_video_refresh: load_core_symbol(&lib, b"retro_set_video_refresh\0")?,
            set_audio_sample: load_core_symbol(&lib, b"retro_set_audio_sample\0")?,
            set_audio_sample_batch: load_core_symbol(&lib, b"retro_set_audio_sample_batch\0")?,
            set_input_poll: load_core_symbol(&lib, b"retro_set_input_poll\0")?,
            set_input_state: load_core_symbol(&lib, b"retro_set_input_state\0")?,
            init: load_core_symbol(&lib, b"retro_init\0")?,
            deinit: load_core_symbol(&lib, b"retro_deinit\0")?,
            load_game: load_core_symbol(&lib, b"retro_load_game\0")?,
            unload_game: load_core_symbol(&lib, b"retro_unload_game\0")?,
            get_system_av_info: load_core_symbol(&lib, b"retro_get_system_av_info\0")?,
            run: load_core_symbol(&lib, b"retro_run\0")?,
            reset: load_core_symbol(&lib, b"retro_reset\0")?,
            serialize_size: load_core_symbol(&lib, b"retro_serialize_size\0")?,
            serialize: load_core_symbol(&lib, b"retro_serialize\0")?,
            unserialize: load_core_symbol(&lib, b"retro_unserialize\0")?,
            get_memory_data: lib.get(b"retro_get_memory_data\0").ok().map(|sym| *sym),
        };
        Ok(Self { api, _lib: lib })
    }

    unsafe fn boot(&self, initial_config: &Pc98Config) -> Result<()> {
        (self.api.set_environment)(retro_environment_cb);
        (self.api.set_video_refresh)(retro_video_refresh_cb);
        (self.api.set_audio_sample)(retro_audio_sample_cb);
        (self.api.set_audio_sample_batch)(retro_audio_sample_batch_cb);
        (self.api.set_input_poll)(retro_input_poll_cb);
        (self.api.set_input_state)(retro_input_state_cb);
        (self.api.init)();

        let boot_cmd_path = prepare_boot_cmd(initial_config)?;
        let boot_cmd_cstr = boot_cmd_path
            .as_ref()
            .and_then(|p| CString::new(p.to_string_lossy().as_bytes()).ok());
        let loaded = if let Some(ref c_path) = boot_cmd_cstr {
            let info = RetroGameInfo {
                path: c_path.as_ptr(),
                data: std::ptr::null(),
                size: 0,
                meta: std::ptr::null(),
            };
            (self.api.load_game)(&info)
        } else {
            (self.api.load_game)(std::ptr::null())
        };
        if !loaded {
            (self.api.deinit)();
            anyhow::bail!("NP2kai retro_load_game returned false");
        }
        Ok(())
    }

    unsafe fn capture_snapshot(&self, state_size: usize) -> Option<Vec<u8>> {
        if state_size == 0 {
            return None;
        }
        let mut buf = vec![0u8; state_size];
        (self.api.serialize)(buf.as_mut_ptr() as *mut c_void, state_size).then_some(buf)
    }

    unsafe fn unserialize_with_rollback(&self, bytes: &[u8], snapshot: Option<&[u8]>) -> bool {
        if (self.api.unserialize)(bytes.as_ptr() as *const c_void, bytes.len()) {
            return true;
        }
        if let Some(snap) = snapshot {
            let _ = (self.api.unserialize)(snap.as_ptr() as *const c_void, snap.len());
        }
        false
    }

    unsafe fn read_av_metrics(&self) -> ((u32, u32), f64) {
        let mut av_info: RetroSystemAvInfo = std::mem::zeroed();
        (self.api.get_system_av_info)(&mut av_info);
        let width = av_info.geometry.base_width.max(640);
        let height = av_info.geometry.base_height.max(400);
        let fps = if av_info.timing.fps > 10.0 && av_info.timing.fps < 120.0 {
            av_info.timing.fps
        } else {
            56.42
        };
        ((width, height), fps)
    }
}

#[derive(Clone, Copy)]
struct ElfBaseAddr(usize);

struct Np2CoreHooks {
    mem_base: Option<*const u8>,
    pcm_channel_table: Option<*mut *mut Np2PcmChannel>,
}

impl Np2CoreHooks {
    unsafe fn detect_elf_base(core: &LoadedNp2Core) -> Option<ElfBaseAddr> {
        let fn_addr = core.api.get_memory_data? as usize;
        if fn_addr <= 0x16d7a0 {
            return None;
        }
        let elf_base = fn_addr - 0x16d7a0;
        let candidate = (elf_base + 0x1599260) as *const u8;
        (*candidate.add(0xFFFF0) == 0xEA).then_some(ElfBaseAddr(elf_base))
    }

    unsafe fn install_pcm_hook(
        elf_base: ElfBaseAddr,
        seek_volume: u32,
    ) -> Option<*mut *mut Np2PcmChannel> {
        // Hook NP2kai's `x11/soundmng.c` PCM driver (`snddrv` at 0x4f12c0 and `pcm_channel` at 0x4f1280).
        let base = elf_base.0;
        let pcmplay_slot = (base + 0x4f1300) as *mut usize;
        let pcmstop_slot = (base + 0x4f1308) as *mut usize;
        let pcmvol_slot = (base + 0x4f1310) as *mut usize;
        if *pcmplay_slot != base + 0xc28d0 || *pcmstop_slot != base + 0xc28f0 {
            return None;
        }
        let chan_table = (base + 0x4f1280) as *mut *mut Np2PcmChannel;
        let vol = seek_volume.clamp(0, 100) as c_int;
        let base_chan = std::ptr::addr_of_mut!(NP2_PCM_CHANNELS).cast::<Np2PcmChannel>();
        for i in 0..3 {
            let chan_ptr = base_chan.add(i);
            (*chan_ptr).volume = vol;
            *chan_table.add(i) = chan_ptr;
        }
        *pcmplay_slot = np2_snddrv_pcmplay as *const () as usize;
        *pcmstop_slot = np2_snddrv_pcmstop as *const () as usize;
        *pcmvol_slot = np2_snddrv_pcmvolume as *const () as usize;
        Some(chan_table)
    }

    unsafe fn install(core: &LoadedNp2Core, seek_volume: u32) -> Self {
        let elf_base = Self::detect_elf_base(core);
        Self {
            mem_base: elf_base.map(|base| (base.0 + 0x1599260) as *const u8),
            pcm_channel_table: elf_base.and_then(|base| Self::install_pcm_hook(base, seek_volume)),
        }
    }

    unsafe fn teardown(&self) {
        if let Some(chan_table) = self.pcm_channel_table {
            for i in 0..3 {
                *chan_table.add(i) = std::ptr::null_mut();
            }
        }
    }
}

struct BootAutomationState {
    defer_fdd: bool,
    deferred_fdd_pending: bool,
    hdd_boot_detected_frames: u32,
    frames_since_boot: u32,
    startup_cmd: Option<String>,
    startup_cmd_sent: bool,
    dos_prompt_frames: u32,
    dos_prompt_scan_frames: u32,
    auto_type_queue: VecDeque<AutoTypeKey>,
}

impl BootAutomationState {
    fn new(config: &Pc98Config, drives: &MountedFloppyDrives, has_mem_base: bool) -> Self {
        let defer_fdd = super::library::should_defer_fdd_boot(config);
        let startup_cmd = super::library::detect_startup_command(config);
        Self {
            defer_fdd,
            deferred_fdd_pending: defer_fdd && (drives.fdd1.is_some() || drives.fdd2.is_some()),
            hdd_boot_detected_frames: 0,
            frames_since_boot: 0,
            startup_cmd_sent: startup_cmd.is_none() || !has_mem_base,
            startup_cmd,
            dos_prompt_frames: 0,
            dos_prompt_scan_frames: 0,
            auto_type_queue: VecDeque::new(),
        }
    }

    unsafe fn step_deferred_fdd(
        &mut self,
        mem_base: Option<*const u8>,
        drives: &MountedFloppyDrives,
    ) {
        if let Some(base) = mem_base {
            if *base.add(0x00584) == 0x80 {
                self.hdd_boot_detected_frames += 1;
            }
        }
        if self.hdd_boot_detected_frames < 20 && self.frames_since_boot < 520 {
            return;
        }
        if let Some(ref p1) = drives.fdd1 {
            mount_fdd_via_disk_control(0, Some(p1));
        }
        if let Some(ref p2) = drives.fdd2 {
            mount_fdd_via_disk_control(1, Some(p2));
        }
        self.deferred_fdd_pending = false;
    }

    unsafe fn step_dos_prompt_scan(&mut self, mem_base: Option<*const u8>) {
        self.dos_prompt_scan_frames = self.dos_prompt_scan_frames.saturating_add(1);
        if self.dos_prompt_scan_frames > DOS_PROMPT_SCAN_MAX_FRAMES {
            self.startup_cmd_sent = true;
            return;
        }
        let (Some(ref cmd_str), Some(base)) = (&self.startup_cmd, mem_base) else {
            self.startup_cmd_sent = true;
            return;
        };
        let tvram = std::slice::from_raw_parts(base.add(0xA0000), 0x1E00);
        if tvram_contains_dos_prompt(tvram) {
            self.dos_prompt_frames += 1;
        } else {
            self.dos_prompt_frames = 0;
        }
        if self.dos_prompt_frames >= 25 {
            enqueue_dos_command(&mut self.auto_type_queue, cmd_str);
            self.startup_cmd_sent = true;
        }
    }

    unsafe fn step_frame(
        &mut self,
        mem_base: Option<*const u8>,
        drives: &MountedFloppyDrives,
        input_state: &Arc<Mutex<Pc98InputState>>,
    ) {
        self.frames_since_boot = self.frames_since_boot.saturating_add(1);
        if self.deferred_fdd_pending {
            self.step_deferred_fdd(mem_base, drives);
        } else if !self.startup_cmd_sent {
            self.step_dos_prompt_scan(mem_base);
        }
        self.step_auto_type(input_state);
    }

    fn pulse_auto_type_key(input_state: &Arc<Mutex<Pc98InputState>>, key: AutoTypeKey) {
        let Ok(mut inp) = input_state.lock() else {
            return;
        };
        if key.shifted {
            inp.pulse_key(KeyPulse {
                retro_key: super::input::RETROK_LSHIFT,
                frames: 1,
            });
        }
        inp.pulse_key(KeyPulse {
            retro_key: key.retro_key,
            frames: 1,
        });
    }

    fn step_auto_type(&mut self, input_state: &Arc<Mutex<Pc98InputState>>) {
        let Some(front) = self.auto_type_queue.front_mut() else {
            return;
        };
        if front.hold_frames > 0 {
            Self::pulse_auto_type_key(input_state, *front);
            front.hold_frames -= 1;
        } else if front.pause_frames > 0 {
            front.pause_frames -= 1;
        } else {
            self.auto_type_queue.pop_front();
        }
    }

    unsafe fn reset_for_reboot(&mut self, drives: &MountedFloppyDrives, has_mem_base: bool) {
        if self.defer_fdd && (drives.fdd1.is_some() || drives.fdd2.is_some()) {
            mount_fdd_via_disk_control(0, None);
            mount_fdd_via_disk_control(1, None);
            self.deferred_fdd_pending = true;
        }
        self.hdd_boot_detected_frames = 0;
        self.frames_since_boot = 0;
        self.startup_cmd_sent = self.startup_cmd.is_none() || !has_mem_base;
        self.dos_prompt_frames = 0;
        self.dos_prompt_scan_frames = 0;
        self.auto_type_queue.clear();
    }

    fn clear_after_state_load(&mut self) {
        self.deferred_fdd_pending = false;
        self.startup_cmd_sent = true;
        self.dos_prompt_scan_frames = DOS_PROMPT_SCAN_MAX_FRAMES;
        self.auto_type_queue.clear();
    }
}

fn existing_path_from_str(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    (!trimmed.is_empty() && Path::new(trimmed).exists()).then(|| PathBuf::from(trimmed))
}

struct CoreRunSession {
    so_path: PathBuf,
    initial_config: Pc98Config,
    command_rx: Receiver<Pc98Command>,
    event_tx: Sender<Pc98Event>,
    stop_requested: Arc<AtomicBool>,
    input_state: Arc<Mutex<Pc98InputState>>,
    audio_playback: Option<Pc98AudioPlayback>,
}

struct Pc98CoreRunner {
    core: LoadedNp2Core,
    hooks: Np2CoreHooks,
    active_config: Pc98Config,
    drives: MountedFloppyDrives,
    boot: BootAutomationState,
    command_rx: Receiver<Pc98Command>,
    event_tx: Sender<Pc98Event>,
    stop_requested: Arc<AtomicBool>,
    input_state: Arc<Mutex<Pc98InputState>>,
    audio_playback: Option<Pc98AudioPlayback>,
    save_commit_worker: SaveStateCommitWorker,
    default_res: (u32, u32),
}

fn update_bridge_core_options(new_cfg: &Pc98Config) {
    let Ok(mut guard) = ACTIVE_BRIDGE.lock() else {
        return;
    };
    let Some(ctx) = guard.as_mut() else {
        return;
    };
    let prev_drive = ctx.variables.get("np2kai_drive").cloned();
    ctx.variables = build_core_variables(new_cfg);
    if let Some(drv) = prev_drive {
        ctx.variables.insert("np2kai_drive".to_string(), drv);
    }
    ctx.variables_dirty = true;
    ctx.seek_mixer
        .set_config(new_cfg.floppy_seek_sound, new_cfg.floppy_seek_volume);
}

impl Pc98CoreRunner {
    unsafe fn initialize(
        session: CoreRunSession,
        rt_cell: &UnsafeCell<Pc98RealtimeState>,
    ) -> Result<(Self, f64)> {
        let core = LoadedNp2Core::load(&session.so_path)?;
        core.boot(&session.initial_config)?;
        {
            let _run_guard = RetroRunScopeGuard::enter(rt_cell);
            (core.api.run)();
        }
        let hooks = Np2CoreHooks::install(&core, session.initial_config.floppy_seek_volume);
        let drives = MountedFloppyDrives {
            fdd1: existing_path_from_str(&session.initial_config.fdd1_path),
            fdd2: existing_path_from_str(&session.initial_config.fdd2_path),
        };
        let boot =
            BootAutomationState::new(&session.initial_config, &drives, hooks.mem_base.is_some());
        let ((width, height), fps) = core.read_av_metrics();
        let _ = session
            .event_tx
            .send(Pc98Event::Started { width, height, fps });
        let runner = Self {
            core,
            hooks,
            active_config: session.initial_config,
            drives,
            boot,
            command_rx: session.command_rx,
            event_tx: session.event_tx,
            stop_requested: session.stop_requested,
            input_state: session.input_state,
            audio_playback: session.audio_playback,
            save_commit_worker: SaveStateCommitWorker::new("pc98-savestate-commit"),
            default_res: (width, height),
        };
        Ok((runner, fps))
    }

    unsafe fn handle_reset(&mut self) {
        self.boot
            .reset_for_reboot(&self.drives, self.hooks.mem_base.is_some());
        if let Some(ref playback) = self.audio_playback {
            playback.flush.store(true, Ordering::Release);
        }
        (self.core.api.reset)();
        let _ = self
            .event_tx
            .send(Pc98Event::Info("PC-98 system reset.".to_string()));
    }

    unsafe fn handle_mount_fdd(&mut self, drive: u8, path: Option<PathBuf>) {
        if drive == 0 {
            self.drives.fdd1 = path.clone();
        } else if drive == 1 {
            self.drives.fdd2 = path.clone();
        }
        if let Some(p) = path {
            if mount_fdd_via_disk_control(drive, Some(&p)) {
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| p.display().to_string());
                let _ = self.event_tx.send(Pc98Event::Info(format!(
                    "Mounted FDD{}: {}",
                    drive + 1,
                    name
                )));
            }
        } else if mount_fdd_via_disk_control(drive, None) {
            let _ = self
                .event_tx
                .send(Pc98Event::Info(format!("Ejected FDD{}", drive + 1)));
        }
    }

    unsafe fn handle_update_options(
        &mut self,
        new_cfg: Pc98Config,
        rt_cell: &UnsafeCell<Pc98RealtimeState>,
    ) {
        (*rt_cell.get())
            .seek_mixer
            .set_config(new_cfg.floppy_seek_sound, new_cfg.floppy_seek_volume);
        update_bridge_core_options(&new_cfg);
        self.active_config = new_cfg;
    }

    fn build_save_state_meta(
        &self,
        slot: u8,
        last_res: (u32, u32),
        state_len: usize,
    ) -> (String, SaveStateMeta) {
        let (game_key, game_title) = super::savestate::derive_pc98_game_key(&self.active_config);
        let meta = SaveStateMeta {
            slot,
            created_at: super::savestate::current_unix_timestamp(),
            system: "PC-98".to_string(),
            game_key: game_key.clone(),
            game_title,
            fdd1_path: self
                .drives
                .fdd1
                .as_ref()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default(),
            fdd2_path: self
                .drives
                .fdd2
                .as_ref()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default(),
            hdd1_path: self.active_config.hdd1_path.trim().to_string(),
            tape_path: String::new(),
            resolution: last_res,
            size_bytes: state_len,
            state_len: Some(state_len as u64),
        };
        (game_key, meta)
    }

    fn submit_save_state_commit(&self, slot: u8, state_buf: Vec<u8>) {
        let (last_frame, last_res, repaint) = ACTIVE_BRIDGE
            .lock()
            .ok()
            .and_then(|g| {
                g.as_ref().map(|ctx| {
                    (
                        ctx.last_frame.clone(),
                        ctx.last_resolution,
                        Some(ctx.request_repaint.clone()),
                    )
                })
            })
            .unwrap_or((None, self.default_res, None));
        let (game_key, meta) = self.build_save_state_meta(slot, last_res, state_buf.len());
        let tx = self.event_tx.clone();
        self.save_commit_worker.submit(SaveStateCommitRequest {
            states_root: super::savestate::pc98_states_root(),
            game_key,
            meta,
            state_bytes: state_buf,
            frame: last_frame,
            core_id: Some("np2kai_libretro".to_string()),
            on_complete: Box::new(move |res| {
                let event = match res {
                    Ok(committed_meta) => Pc98Event::StateSaved {
                        slot,
                        meta: committed_meta,
                    },
                    Err(e) => Pc98Event::Info(format!("Failed to write PC-98 slot {}: {e}", slot)),
                };
                let _ = tx.send(event);
                if let Some(cb) = repaint {
                    cb();
                }
            }),
        });
    }

    unsafe fn handle_save_state(&self, slot: u8) {
        let slot = slot.clamp(1, super::savestate::SAVE_SLOT_COUNT as u8);
        let state_size = (self.core.api.serialize_size)();
        if state_size == 0 {
            let _ = self.event_tx.send(Pc98Event::Info(
                "PC-98 save state failed (serialize size is 0).".to_string(),
            ));
            return;
        }
        let Some(state_buf) = self.core.capture_snapshot(state_size) else {
            let _ = self.event_tx.send(Pc98Event::Info(format!(
                "PC-98 core failed to serialize state into slot {}.",
                slot
            )));
            return;
        };
        self.submit_save_state_commit(slot, state_buf);
    }

    unsafe fn reset_runtime_after_load(&mut self, rt_cell: &UnsafeCell<Pc98RealtimeState>) {
        self.boot.clear_after_state_load();
        if let Ok(mut inp) = self.input_state.lock() {
            inp.release_all();
        }
        let rt = &mut *rt_cell.get();
        rt.latched_input = LatchedInputState::default();
        rt.seek_mixer.stop(0);
        rt.seek_mixer.stop(1);
        rt.resampler.reset();
        if let Some(ref playback) = self.audio_playback {
            playback.flush.store(true, Ordering::Release);
        }
        if let Ok(mut guard) = ACTIVE_BRIDGE.lock() {
            if let Some(ctx) = guard.as_mut() {
                ctx.seek_mixer.stop(0);
                ctx.seek_mixer.stop(1);
                ctx.resampler.reset();
            }
        }
    }

    unsafe fn validate_session_slot(&self, slot: u8) -> Result<(SaveStateMeta, Vec<u8>, usize)> {
        let max_state_size = (self.core.api.serialize_size)();
        let (game_key, _) = super::savestate::derive_pc98_game_key(&self.active_config);
        let req = SessionSlotValidationRequest {
            states_root: super::savestate::pc98_states_root(),
            game_key,
            slot,
            expected_system: "PC-98".to_string(),
            expected_core_id: Some("np2kai_libretro".to_string()),
            expected_serialize_size: (max_state_size > 0).then_some(max_state_size),
        };
        let (meta, state_bytes) = super::savestate::validate_slot_for_session_load(&req)?;
        Ok((meta, state_bytes, max_state_size))
    }

    unsafe fn handle_load_state(&mut self, slot: u8, rt_cell: &UnsafeCell<Pc98RealtimeState>) {
        self.save_commit_worker.flush();
        let slot = slot.clamp(1, super::savestate::SAVE_SLOT_COUNT as u8);
        let (meta, state_bytes, max_state_size) = match self.validate_session_slot(slot) {
            Ok(tuple) => tuple,
            Err(e) => {
                let _ = self.event_tx.send(Pc98Event::Info(format!("{e}")));
                return;
            }
        };

        let pre_load_snapshot = self.core.capture_snapshot(max_state_size);
        if self.boot.deferred_fdd_pending {
            self.drives = MountedFloppyDrives::default();
        }
        let core = &self.core;
        let load_res = super::savestate::execute_load_state_with_rollback(
            &meta,
            &state_bytes,
            &mut self.drives,
            LoadStateCallbacks {
                mount_drive: |drive: u8, path: Option<&Path>| {
                    mount_fdd_via_disk_control(drive, path)
                },
                unserialize: |bytes: &[u8]| {
                    core.unserialize_with_rollback(bytes, pre_load_snapshot.as_deref())
                },
            },
        );
        match load_res {
            Ok(()) => {
                self.reset_runtime_after_load(rt_cell);
                let _ = self.event_tx.send(Pc98Event::StateLoaded { slot, meta });
            }
            Err(e) => {
                let _ = self.event_tx.send(Pc98Event::Info(format!("{e}")));
            }
        }
    }

    unsafe fn handle_command(&mut self, cmd: Pc98Command, rt_cell: &UnsafeCell<Pc98RealtimeState>) {
        match cmd {
            Pc98Command::Stop => self.stop_requested.store(true, Ordering::Relaxed),
            Pc98Command::Reset => self.handle_reset(),
            Pc98Command::SetVolume(vol) => {
                if let Some(ref playback) = self.audio_playback {
                    playback
                        .volume_bits
                        .store(vol.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
                }
            }
            Pc98Command::MountFdd { drive, path } => self.handle_mount_fdd(drive, path),
            Pc98Command::TriggerMenu => {
                if let Ok(mut inp) = self.input_state.lock() {
                    inp.pulse_key(KeyPulse {
                        retro_key: RETROK_F12,
                        frames: 3,
                    });
                }
            }
            Pc98Command::UpdateOptions(new_cfg) => self.handle_update_options(*new_cfg, rt_cell),
            Pc98Command::SaveState { slot } => self.handle_save_state(slot),
            Pc98Command::LoadState { slot } => self.handle_load_state(slot, rt_cell),
        }
    }

    unsafe fn run_loop(&mut self, rt_cell: &UnsafeCell<Pc98RealtimeState>, fps: f64) {
        let frame_duration = Duration::from_secs_f64(1.0 / fps);
        let mut next_frame_instant = Instant::now();

        while !self.stop_requested.load(Ordering::Relaxed) {
            self.boot
                .step_frame(self.hooks.mem_base, &self.drives, &self.input_state);
            while let Ok(cmd) = self.command_rx.try_recv() {
                self.handle_command(cmd, rt_cell);
            }
            if self.stop_requested.load(Ordering::Relaxed) {
                break;
            }
            {
                let _run_guard = RetroRunScopeGuard::enter(rt_cell);
                (self.core.api.run)();
            }
            next_frame_instant += frame_duration;
            let now = Instant::now();
            if next_frame_instant > now {
                std::thread::sleep(next_frame_instant - now);
            } else if now - next_frame_instant > frame_duration * 3 {
                next_frame_instant = now;
            }
        }
    }
}

unsafe fn run_loaded_core(
    session: CoreRunSession,
    rt_cell: &UnsafeCell<Pc98RealtimeState>,
) -> Result<()> {
    let (mut runner, fps) = Pc98CoreRunner::initialize(session, rt_cell)?;
    runner.run_loop(rt_cell, fps);
    runner.save_commit_worker.flush();
    runner.hooks.teardown();
    (runner.core.api.unload_game)();
    (runner.core.api.deinit)();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_convert_rgb565_to_rgba() {
        // Pure red (0xF800) and pure green (0x07E0)
        let src: [u8; 4] = [0x00, 0xF8, 0xE0, 0x07];
        let rgba = convert_rgb565_to_rgba(
            &src,
            FrameLayout {
                width: 2,
                height: 1,
                pitch: 4,
            },
        );
        assert_eq!(rgba, vec![255, 0, 0, 255, 0, 255, 0, 255]);
    }

    #[test]
    fn test_convert_xrgb8888_to_rgba() {
        // 0x00112233 -> R=0x11, G=0x22, B=0x33
        let src: [u8; 4] = [0x33, 0x22, 0x11, 0x00];
        let rgba = convert_xrgb8888_to_rgba(
            &src,
            FrameLayout {
                width: 1,
                height: 1,
                pitch: 4,
            },
        );
        assert_eq!(rgba, vec![0x11, 0x22, 0x33, 255]);
    }

    #[test]
    fn test_build_core_variables_defaults() {
        let cfg = Pc98Config::default();
        let vars = build_core_variables(&cfg);
        assert_eq!(
            vars.get("np2kai_model").unwrap().to_str().unwrap(),
            "PC-9801VX"
        );
        assert_eq!(
            vars.get("np2kai_SNDboard").unwrap().to_str().unwrap(),
            "PC9801-26K + 86"
        );
        assert_eq!(
            vars.get("np2kai_inputmouse").unwrap().to_str().unwrap(),
            "ON"
        );
    }

    #[test]
    fn test_embedded_floppy_seek_wavs_parse_and_mix() {
        let seek0 = parse_wav_mono_f32(super::super::core_sync::EMBEDDED_FDDSEEK_WAV)
            .expect("embedded fddseek.wav should parse");
        let seek1 = parse_wav_mono_f32(super::super::core_sync::EMBEDDED_FDDSEEK1_WAV)
            .expect("embedded fddseek1.wav should parse");
        assert_eq!(seek0.len(), 773);
        assert_eq!(seek1.len(), 3439);

        let mut mixer = FloppySeekMixer::new(true, 80);
        // Channel 0 (SOUND_PCMSEEK) expands 773 * 17 = 13,141 samples
        assert_eq!(mixer.channels[0].samples.len(), 773 * 17);
        assert_eq!(mixer.channels[1].samples.len(), 3439);

        // Trigger single-track step (channel 1) and verify non-zero audio is mixed into silence
        mixer.play(1, false);
        assert!(mixer.channels[1].playing);
        let mut stereo_buf = vec![0.0f32; 512];
        mixer.mix_into_stereo(&mut stereo_buf);
        let max_mixed = stereo_buf.iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        assert!(
            max_mixed > 0.05,
            "Expected audible seek step waveform, got max_abs={max_mixed}"
        );
    }

    #[test]
    fn test_f18_continuous_resampler_chunk_invariance() {
        // Generate 1 second of 44.1 kHz stereo sine wave (44,100 stereo frames = 88,200 f32 samples)
        let in_frames = 44_100usize;
        let mut input = Vec::with_capacity(in_frames * 2);
        for i in 0..in_frames {
            let t = (i as f32) / 44_100.0;
            let l = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.8;
            let r = (2.0 * std::f32::consts::PI * 880.0 * t).cos() * 0.6;
            input.push(l);
            input.push(r);
        }

        let mut full_resampler = pc98_resampler();
        let reference = full_resampler.process_stereo(&input);
        assert_eq!(
            reference.len(),
            48_000 * 2,
            "Expected 48,000 stereo frames from 44,100 input frames"
        );

        for chunk_frames in [1usize, 7, 64, 512, 735, 1024, 44_100] {
            let mut resampler = pc98_resampler();
            let mut out = Vec::with_capacity(48_000 * 2);
            for chunk in input.chunks(chunk_frames * 2) {
                out.extend(resampler.process_stereo(chunk));
            }
            assert_eq!(
                out.len(),
                48_000 * 2,
                "Chunk size {chunk_frames} produced {} frames instead of 48,000",
                out.len() / 2
            );
            for (idx, (&a, &b)) in out.iter().zip(reference.iter()).enumerate() {
                assert!(
                    (a - b).abs() <= 1e-6,
                    "Sample mismatch at index {idx} for chunk_frames={chunk_frames}: {a} vs {b}"
                );
            }
        }
    }

    #[test]
    fn test_f01_pc98_session_lifecycle_isolation_and_pointer_validity() {
        use std::sync::Barrier;

        let make_ctx = |sys_dir: &str, save_dir: &str| -> BridgeContext {
            let (frame_tx, _frame_rx) = crossbeam_channel::bounded(2);
            let (event_tx, _event_rx) = crossbeam_channel::unbounded();
            BridgeContext {
                session_id: 0,
                sys_dir_cstr: CString::new(sys_dir).unwrap(),
                save_dir_cstr: CString::new(save_dir).unwrap(),
                variables: build_core_variables(&Pc98Config::default()),
                variables_dirty: false,
                disk_control: None,
                pixel_format: RetroPixelFormat::Rgb565,
                frame_tx,
                event_tx,
                request_repaint: Arc::new(|| {}),
                last_resolution: (640, 400),
                last_frame: None,
                input_state: Arc::new(Mutex::new(Pc98InputState::default())),
                latched_input: LatchedInputState::default(),
                peak_amplitude: Arc::new(AtomicU64::new(0)),
                audio_latency_ms: Arc::new(AtomicU64::new(0)),
                replay_audio: Arc::new(crate::replay::AudioTap::default()),
                seek_mixer: FloppySeekMixer::new(false, 0),
                resampler: pc98_resampler(),
            }
        };

        // 1. Start A -> Stop A during download/initialization before bridge installation -> Start B
        let stop_a1 = Arc::new(AtomicBool::new(false));
        let guard_a1 = Pc98SessionGuard::acquire(&stop_a1).unwrap();
        assert_eq!(
            pc98_lifecycle_state(),
            EmulatorLifecycleState::Starting(guard_a1.session_id)
        );
        stop_a1.store(true, Ordering::SeqCst);
        assert!(
            !guard_a1.install_bridge(make_ctx("/sys/a1", "/save/a1"), &stop_a1),
            "Cancelled session A1 must not publish its bridge"
        );
        drop(guard_a1);
        assert_eq!(pc98_lifecycle_state(), EmulatorLifecycleState::Idle);

        // 2. Start A -> Stop A while A is shutting down, while Start B is waiting on the session gate
        let stop_a2 = Arc::new(AtomicBool::new(false));
        let stop_b2 = Arc::new(AtomicBool::new(false));
        let a_running_barrier = Arc::new(Barrier::new(2));
        let a_allow_finish_barrier = Arc::new(Barrier::new(2));

        let stop_a2_thread = stop_a2.clone();
        let a_run_b = a_running_barrier.clone();
        let a_fin_b = a_allow_finish_barrier.clone();
        let ctx_a2 = make_ctx("/sys/session_a", "/save/session_a");

        let handle_a = std::thread::spawn(move || {
            let guard = Pc98SessionGuard::acquire(&stop_a2_thread).unwrap();
            assert!(guard.install_bridge(ctx_a2, &stop_a2_thread));

            // Simulate native core retaining raw CString pointers from environment callback
            let mut sys_ptr: *const c_char = std::ptr::null();
            let mut save_ptr: *const c_char = std::ptr::null();
            unsafe {
                assert!(retro_environment_cb(
                    RETRO_ENVIRONMENT_GET_SYSTEM_DIRECTORY,
                    (&mut sys_ptr as *mut *const c_char).cast(),
                ));
                assert!(retro_environment_cb(
                    RETRO_ENVIRONMENT_GET_SAVE_DIRECTORY,
                    (&mut save_ptr as *mut *const c_char).cast(),
                ));
            }
            a_run_b.wait();
            a_fin_b.wait();

            guard.mark_stopping();
            // Native pointers must remain valid right through retro_deinit / teardown!
            let sys_str = unsafe { CStr::from_ptr(sys_ptr).to_str().unwrap().to_string() };
            let save_str = unsafe { CStr::from_ptr(save_ptr).to_str().unwrap().to_string() };
            assert_eq!(sys_str, "/sys/session_a");
            assert_eq!(save_str, "/save/session_a");
            drop(guard);
        });

        a_running_barrier.wait();
        stop_a2.store(true, Ordering::SeqCst);

        // Spawn B while A is still shutting down
        let stop_b2_thread = stop_b2.clone();
        let ctx_b2 = make_ctx("/sys/session_b", "/save/session_b");
        let handle_b = std::thread::spawn(move || {
            let guard = Pc98SessionGuard::acquire(&stop_b2_thread).unwrap();
            assert!(guard.install_bridge(ctx_b2, &stop_b2_thread));
            let mut sys_ptr: *const c_char = std::ptr::null();
            unsafe {
                assert!(retro_environment_cb(
                    RETRO_ENVIRONMENT_GET_SYSTEM_DIRECTORY,
                    (&mut sys_ptr as *mut *const c_char).cast(),
                ));
                let sys_str = CStr::from_ptr(sys_ptr).to_str().unwrap();
                assert_eq!(sys_str, "/sys/session_b");
            }
            drop(guard);
        });

        // Give B a brief moment to block on A's active session gate, then let A finish teardown
        std::thread::sleep(Duration::from_millis(25));
        a_allow_finish_barrier.wait();

        handle_a.join().unwrap();
        handle_b.join().unwrap();
        assert_eq!(pc98_lifecycle_state(), EmulatorLifecycleState::Idle);
        assert!(ACTIVE_BRIDGE.lock().unwrap().is_none());
    }

    #[test]
    fn test_pc98_lock_free_input_latch_and_rtrb_audio_batch() {
        let input_state = Arc::new(Mutex::new(Pc98InputState::default()));
        {
            let mut inp = input_state.lock().unwrap();
            inp.joypad_buttons = (1 << 0) | (1 << 4);
            inp.analog_axes[0][1] = -12345;
            inp.keys[super::super::input::RETROK_RETURN as usize] = true;
            inp.mouse_dx = 42;
            inp.mouse_dy = -17;
            inp.mouse_left = true;
            inp.pulse_key(KeyPulse {
                retro_key: RETROK_F12,
                frames: 1,
            });
        }

        let (prod, cons) = RingBuffer::<f32>::new(PC98_AUDIO_RING_CAPACITY);
        let volume_bits = Arc::new(AtomicU32::new(0.5f32.to_bits()));
        let stop = Arc::new(AtomicBool::new(false));
        let flush = Arc::new(AtomicBool::new(false));
        let mut source = Pc98AudioSource::new(
            cons,
            Arc::clone(&volume_bits),
            Arc::clone(&stop),
            Arc::clone(&flush),
        );
        assert_eq!(source.current_frame_len(), None);

        let rt_cell = UnsafeCell::new(Pc98RealtimeState {
            input_state: Arc::clone(&input_state),
            latched_input: LatchedInputState::default(),
            audio_producer: Some(prod),
            peak_amplitude: Arc::new(AtomicU64::new(0)),
            audio_latency_ms: Arc::new(AtomicU64::new(0)),
            replay_audio: Arc::new(crate::replay::AudioTap::default()),
            seek_mixer: FloppySeekMixer::new(false, 0),
            resampler: pc98_resampler(),
        });

        unsafe {
            let _guard = RetroRunScopeGuard::enter(&rt_cell);
            retro_input_poll_cb();

            // Hold input_state mutex to prove retro_input_state_cb never locks input_state!
            let _held_input_lock = input_state.lock().unwrap();
            assert_eq!(retro_input_state_cb(0, 1, 0, 0), 1);
            assert_eq!(retro_input_state_cb(0, 1, 0, 4), 1);
            assert_eq!(retro_input_state_cb(0, 5, 0, 1), -12345);
            assert_eq!(
                retro_input_state_cb(0, RETRO_DEVICE_KEYBOARD, 0, RETROK_F12),
                1
            );
            assert_eq!(
                retro_input_state_cb(0, RETRO_DEVICE_MOUSE, 0, RETRO_DEVICE_ID_MOUSE_X),
                42
            );
            assert_eq!(
                retro_input_state_cb(0, RETRO_DEVICE_MOUSE, 0, RETRO_DEVICE_ID_MOUSE_LEFT),
                1
            );

            // Feed 600 stereo frames (1200 i16 samples) into audio_sample_batch_cb
            let raw_pcm = [16384i16; 1200]; // 0.5 linear
            assert_eq!(retro_audio_sample_batch_cb(raw_pcm.as_ptr(), 600), 600);
        }

        // Guard dropped: thread-local latch pointer must be cleared back to null
        assert!(CURRENT_INPUT_LATCH.with(|c| c.get().is_null()));

        // Source scales 0.5 * 0.5 volume = 0.25 and batch-pops 512 samples
        let first = source.next().unwrap();
        assert!((first - 0.25).abs() < 1e-4);
        assert_eq!(source.read_len, PC98_AUDIO_BATCH_SAMPLES);

        stop.store(true, Ordering::Relaxed);
    }

    #[test]
    fn test_tvram_contains_dos_prompt() {
        let mut tvram = vec![0u8; 0x1E00];
        assert!(!tvram_contains_dos_prompt(&tvram));
        tvram[64..78].copy_from_slice(b"A\0:\0\\\0>\0 \0 \0 \0");
        assert!(tvram_contains_dos_prompt(&tvram));
    }
}
