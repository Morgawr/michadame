use super::core_sync::{
    ensure_pc88_system_dir, ensure_quasi88_core, pc88_base_dir, pc88_saves_dir,
};
use super::{Pc88Command, Pc88Config, Pc88Event};
use crate::pc98::input::RETROK_F12;
use crate::pc98::libretro::{
    convert_rgb1555_to_rgba, convert_rgb565_to_rgba, convert_xrgb8888_to_rgba,
    ContinuousStereoResampler, EmulatorLifecycleState, FloppySeekMixer,
};
use crate::pc98::Pc98InputState;
use crate::video::types::{ColorRange, RawFrame};
use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender};
use libloading::Library;
use rodio::Source;
use rtrb::{Consumer, Producer, RingBuffer};
use std::cell::{Cell, UnsafeCell};
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
use std::fs;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

const RETRO_ENVIRONMENT_SET_ROTATION: c_uint = 1;
const RETRO_ENVIRONMENT_GET_OVERSCAN: c_uint = 2;
const RETRO_ENVIRONMENT_GET_CAN_DUPE: c_uint = 3;
const RETRO_ENVIRONMENT_SET_MESSAGE: c_uint = 6;
const RETRO_ENVIRONMENT_SET_PERFORMANCE_LEVEL: c_uint = 8;
const RETRO_ENVIRONMENT_GET_SYSTEM_DIRECTORY: c_uint = 9;
const RETRO_ENVIRONMENT_SET_PIXEL_FORMAT: c_uint = 10;
const RETRO_ENVIRONMENT_SET_INPUT_DESCRIPTORS: c_uint = 11;
const RETRO_ENVIRONMENT_SET_KEYBOARD_CALLBACK: c_uint = 12;
const RETRO_ENVIRONMENT_SET_DISK_CONTROL_INTERFACE: c_uint = 13;
const RETRO_ENVIRONMENT_GET_VARIABLE: c_uint = 15;
const RETRO_ENVIRONMENT_SET_VARIABLES: c_uint = 16;
const RETRO_ENVIRONMENT_GET_VARIABLE_UPDATE: c_uint = 17;
const RETRO_ENVIRONMENT_SET_SUPPORT_NO_GAME: c_uint = 18;
const RETRO_ENVIRONMENT_GET_RUMBLE_INTERFACE: c_uint = 23;
const RETRO_ENVIRONMENT_GET_LOG_INTERFACE: c_uint = 27;
const RETRO_ENVIRONMENT_GET_SAVE_DIRECTORY: c_uint = 31;
const RETRO_ENVIRONMENT_SET_SYSTEM_AV_INFO: c_uint = 32;
const RETRO_ENVIRONMENT_SET_CONTROLLER_INFO: c_uint = 35;
const RETRO_ENVIRONMENT_SET_GEOMETRY: c_uint = 37;
const RETRO_ENVIRONMENT_GET_LANGUAGE: c_uint = 39;
const RETRO_ENVIRONMENT_GET_CORE_OPTIONS_VERSION: c_uint = 52;
const RETRO_ENVIRONMENT_SET_CORE_OPTIONS: c_uint = 53;
const RETRO_ENVIRONMENT_SET_CORE_OPTIONS_INTL: c_uint = 54;
const RETRO_ENVIRONMENT_SET_CORE_OPTIONS_DISPLAY: c_uint = 55;
const RETRO_ENVIRONMENT_GET_PREFERRED_HW_RENDER: c_uint = 56;
const RETRO_ENVIRONMENT_GET_DISK_CONTROL_INTERFACE_VERSION: c_uint = 57;
const RETRO_ENVIRONMENT_SET_DISK_CONTROL_EXT_INTERFACE: c_uint = 58;
const RETRO_ENVIRONMENT_SET_AUDIO_BUFFER_STATUS_CALLBACK: c_uint = 62;
const RETRO_ENVIRONMENT_SET_MINIMUM_AUDIO_LATENCY: c_uint = 63;
const RETRO_ENVIRONMENT_SET_FASTFORWARDING_OVERRIDE: c_uint = 64;
const RETRO_ENVIRONMENT_SET_CONTENT_INFO_OVERRIDE: c_uint = 65;
const RETRO_ENVIRONMENT_SET_CORE_OPTIONS_V2: c_uint = 67;
const RETRO_ENVIRONMENT_SET_CORE_OPTIONS_V2_INTL: c_uint = 68;
const RETRO_ENVIRONMENT_SET_CORE_OPTIONS_UPDATE_DISPLAY_CALLBACK: c_uint = 69;
const RETRO_ENVIRONMENT_SET_VARIABLE: c_uint = 70;

const RETRO_PIXEL_FORMAT_0RGB1555: c_uint = 0;
const RETRO_PIXEL_FORMAT_XRGB8888: c_uint = 1;
const RETRO_PIXEL_FORMAT_RGB565: c_uint = 2;

const RETRO_DEVICE_JOYPAD: c_uint = 1;
const RETRO_DEVICE_MOUSE: c_uint = 2;
const RETRO_DEVICE_KEYBOARD: c_uint = 3;

const RETRO_DEVICE_ID_JOYPAD_SELECT: c_uint = 2;

const RETRO_DEVICE_ID_MOUSE_X: c_uint = 0;
const RETRO_DEVICE_ID_MOUSE_Y: c_uint = 1;
const RETRO_DEVICE_ID_MOUSE_LEFT: c_uint = 2;
const RETRO_DEVICE_ID_MOUSE_RIGHT: c_uint = 3;
const RETRO_DEVICE_ID_MOUSE_MIDDLE: c_uint = 4;

const RETRO_MEMORY_SAVE_RAM: c_uint = 0;

const PC88_AUDIO_SAMPLE_RATE: u32 = 44_100;
const PC88_REPLAY_SAMPLE_RATE: u32 = 48_000;
const PC88_AUDIO_CHANNELS: u16 = 2;

#[repr(C)]
#[derive(Debug, Copy, Clone)]
struct RetroVariable {
    key: *const c_char,
    value: *const c_char,
}

#[repr(C)]
#[derive(Debug, Copy, Clone, Default)]
struct RetroGameGeometry {
    base_width: c_uint,
    base_height: c_uint,
    max_width: c_uint,
    max_height: c_uint,
    aspect_ratio: f32,
}

#[repr(C)]
#[derive(Debug, Copy, Clone, Default)]
struct RetroSystemTiming {
    fps: f64,
    sample_rate: f64,
}

#[repr(C)]
#[derive(Debug, Copy, Clone, Default)]
struct RetroSystemAvInfo {
    geometry: RetroGameGeometry,
    timing: RetroSystemTiming,
}

#[repr(C)]
#[derive(Debug, Copy, Clone)]
struct RetroGameInfo {
    path: *const c_char,
    data: *const c_void,
    size: usize,
    meta: *const c_char,
}

#[repr(C)]
#[derive(Debug, Copy, Clone)]
struct RetroRumbleInterface {
    set_rumble_state: unsafe extern "C" fn(port: c_uint, effect: c_uint, strength: u16) -> bool,
}

type RetroEnvironmentFn = unsafe extern "C" fn(cmd: c_uint, data: *mut c_void) -> bool;
type RetroVideoRefreshFn =
    unsafe extern "C" fn(data: *const c_void, width: c_uint, height: c_uint, pitch: usize);
type RetroAudioSampleFn = unsafe extern "C" fn(left: i16, right: i16);
type RetroAudioSampleBatchFn = unsafe extern "C" fn(data: *const i16, frames: usize) -> usize;
type RetroInputPollFn = unsafe extern "C" fn();
type RetroInputStateFn =
    unsafe extern "C" fn(port: c_uint, device: c_uint, index: c_uint, id: c_uint) -> i16;

fn update_rumble_seek(
    seek_mixer: &mut FloppySeekMixer,
    rumble_seek_frames: &mut u32,
    strength: u16,
) {
    if strength == 0 {
        if *rumble_seek_frames > 0 {
            seek_mixer.stop(0);
            *rumble_seek_frames = 0;
        }
        return;
    }

    if *rumble_seek_frames == 0 {
        seek_mixer.stop(1);
        seek_mixer.play(1, false);
        *rumble_seek_frames = 1;
        return;
    }

    *rumble_seek_frames = rumble_seek_frames.saturating_add(1);
    if *rumble_seek_frames >= 2 {
        seek_mixer.play(0, true);
    }
}

unsafe extern "C" fn dummy_rumble_set(_port: c_uint, effect: c_uint, strength: u16) -> bool {
    if effect != 0 {
        return true;
    }
    let rt_ptr = CURRENT_PC88_REALTIME_STATE.with(|c| c.get());
    if !rt_ptr.is_null() {
        (*rt_ptr).handle_rumble(strength);
        return true;
    }
    with_bridge_ctx(|ctx| {
        update_rumble_seek(&mut ctx.seek_mixer, &mut ctx.rumble_seek_frames, strength);
    });
    true
}

unsafe extern "C" fn dummy_env_cb(_cmd: c_uint, _data: *mut c_void) -> bool {
    true
}

const PC88_AUDIO_RING_CAPACITY: usize = 32_768;
const PC88_AUDIO_BATCH_SAMPLES: usize = 512;

struct Pc88AudioSource {
    consumer: Consumer<f32>,
    read_buf: [f32; PC88_AUDIO_BATCH_SAMPLES],
    read_pos: usize,
    read_len: usize,
    volume_bits: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    flush: Arc<AtomicBool>,
}

impl Pc88AudioSource {
    fn new(
        consumer: Consumer<f32>,
        volume_bits: Arc<AtomicU32>,
        stop: Arc<AtomicBool>,
        flush: Arc<AtomicBool>,
    ) -> Self {
        Self {
            consumer,
            read_buf: [0.0; PC88_AUDIO_BATCH_SAMPLES],
            read_pos: 0,
            read_len: 0,
            volume_bits,
            stop,
            flush,
        }
    }
    #[inline]
    fn scaled_sample(&self, sample: f32) -> f32 {
        sample * f32::from_bits(self.volume_bits.load(Ordering::Relaxed))
    }

    #[inline]
    fn drop_even_samples(&mut self, count: usize) {
        let drop_even = count & !1;
        if drop_even > 0 {
            if let Ok(chunk) = self.consumer.read_chunk(drop_even) {
                chunk.commit_all();
            }
        }
    }

    #[inline]
    fn trim_queued_audio(&mut self) {
        if self.flush.swap(false, Ordering::Acquire) {
            self.drop_even_samples(self.consumer.slots());
        }
        // Cap queued latency to ~70ms at 44.1kHz stereo so audio never drifts behind video.
        const MAX_QUEUED_SAMPLES: usize = (44100 * 2 / 14) & !1;
        let total_slots = self.consumer.slots();
        if total_slots > MAX_QUEUED_SAMPLES {
            self.drop_even_samples(total_slots - MAX_QUEUED_SAMPLES);
        }
    }

    #[inline]
    fn refill_from_ring(&mut self) -> bool {
        let available_even = (self.consumer.slots() & !1).min(PC88_AUDIO_BATCH_SAMPLES);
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
}

impl Iterator for Pc88AudioSource {
    type Item = f32;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.read_pos < self.read_len {
            let sample = self.read_buf[self.read_pos];
            self.read_pos += 1;
            return Some(self.scaled_sample(sample));
        }
        self.read_pos = 0;
        self.read_len = 0;

        if self.stop.load(Ordering::Relaxed) {
            return None;
        }

        self.trim_queued_audio();
        if self.refill_from_ring() {
            return Some(self.scaled_sample(self.read_buf[0]));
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

impl Source for Pc88AudioSource {
    #[inline]
    fn current_frame_len(&self) -> Option<usize> {
        None
    }

    #[inline]
    fn channels(&self) -> u16 {
        PC88_AUDIO_CHANNELS
    }

    #[inline]
    fn sample_rate(&self) -> u32 {
        PC88_AUDIO_SAMPLE_RATE
    }

    #[inline]
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

struct Pc88AudioPlayback {
    _guard: crate::devices::audio::SharedPlaybackGuard,
    _handle: rodio::OutputStreamHandle,
    volume_bits: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    flush: Arc<AtomicBool>,
}

impl Drop for Pc88AudioPlayback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone)]
struct Pc88LatchedInputState {
    joypad_buttons: u16,
    analog_axes: [[i16; 2]; 2],
    keys: [bool; 512],
    mouse_dx: i16,
    mouse_dy: i16,
    mouse_left: bool,
    mouse_right: bool,
    mouse_middle: bool,
}

impl Default for Pc88LatchedInputState {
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

impl Pc88LatchedInputState {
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
    fn query_joypad(&self, id: c_uint) -> i16 {
        let f12_select = (RETROK_F12 as usize) < self.keys.len() && self.keys[RETROK_F12 as usize];
        let buttons = if f12_select {
            self.joypad_buttons | (1 << RETRO_DEVICE_ID_JOYPAD_SELECT)
        } else {
            self.joypad_buttons
        };
        if id == 256 {
            buttons as i16
        } else if id < 16 {
            i16::from((buttons & (1 << id)) != 0)
        } else {
            0
        }
    }

    #[inline]
    fn query_mouse(&self, id: c_uint) -> i16 {
        match id {
            RETRO_DEVICE_ID_MOUSE_X => self.mouse_dx,
            RETRO_DEVICE_ID_MOUSE_Y => self.mouse_dy,
            RETRO_DEVICE_ID_MOUSE_LEFT => i16::from(self.mouse_left),
            RETRO_DEVICE_ID_MOUSE_RIGHT => i16::from(self.mouse_right),
            RETRO_DEVICE_ID_MOUSE_MIDDLE => i16::from(self.mouse_middle),
            _ => 0,
        }
    }

    #[inline]
    fn query(&self, device: c_uint, index: c_uint, id: c_uint) -> i16 {
        match device & 0xFF {
            RETRO_DEVICE_JOYPAD => self.query_joypad(id),
            crate::pc98::input::RETRO_DEVICE_ANALOG => self
                .analog_axes
                .get(index as usize)
                .and_then(|axis| axis.get(id as usize))
                .copied()
                .unwrap_or(0),
            RETRO_DEVICE_KEYBOARD => {
                i16::from(self.keys.get(id as usize).copied().unwrap_or(false))
            }
            RETRO_DEVICE_MOUSE => self.query_mouse(id),
            _ => 0,
        }
    }
}

struct ReplayAudioClock {
    enabled: bool,
    now_at: i64,
    submitted_frames: i64,
}

impl ReplayAudioClock {
    #[inline]
    fn start(
        replay_audio: &crate::replay::AudioTap,
        resampler: &mut ContinuousStereoResampler,
    ) -> Self {
        let enabled = replay_audio.is_enabled();
        if !enabled {
            resampler.reset();
        }
        let now_at = if enabled { crate::replay::now_us() } else { 0 };
        Self {
            enabled,
            now_at,
            submitted_frames: 0,
        }
    }
}

#[inline]
fn convert_i16_stereo_to_f32<'a>(
    raw_chunk: &[i16],
    dst_buf: &'a mut [f32; PC88_AUDIO_BATCH_SAMPLES],
) -> &'a mut [f32] {
    let count = raw_chunk.len() & !1;
    let slice_f32 = &mut dst_buf[..count];
    for (dst, &src) in slice_f32.iter_mut().zip(&raw_chunk[..count]) {
        *dst = (src as f32) / 32768.0;
    }
    slice_f32
}

#[inline]
fn peak_abs(samples: &[f32]) -> f32 {
    samples.iter().map(|v| v.abs()).fold(0.0f32, f32::max)
}

#[inline]
fn write_audio_producer_chunk(producer: &mut Producer<f32>, samples: &[f32]) {
    let writable = (producer.slots() & !1).min(samples.len());
    if writable < 2 {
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

#[inline]
fn submit_replay_audio_chunk(
    resampler: &mut ContinuousStereoResampler,
    replay_audio: &crate::replay::AudioTap,
    samples: &[f32],
    clock: &mut ReplayAudioClock,
) {
    replay_audio.observe_reactive(
        samples,
        crate::replay::AudioFormat {
            rate: PC88_AUDIO_SAMPLE_RATE,
            channels: PC88_AUDIO_CHANNELS,
        },
    );
    if !clock.enabled {
        return;
    }
    resampler.process_stereo_chunks(samples, |resampled| {
        let chunk_at =
            clock.now_at + clock.submitted_frames * 1_000_000 / (PC88_REPLAY_SAMPLE_RATE as i64);
        replay_audio.submit(
            resampled,
            crate::replay::AudioFormat {
                rate: PC88_REPLAY_SAMPLE_RATE,
                channels: PC88_AUDIO_CHANNELS,
            },
            chunk_at,
        );
        clock.submitted_frames += (resampled.len() / 2) as i64;
    });
}

struct Pc88RealtimeState {
    input_state: Arc<Mutex<Pc98InputState>>,
    latched_input: Pc88LatchedInputState,
    audio_producer: Option<Producer<f32>>,
    peak_amplitude: Arc<AtomicU64>,
    audio_latency_ms: Arc<AtomicU64>,
    replay_audio: Arc<crate::replay::AudioTap>,
    seek_mixer: FloppySeekMixer,
    rumble_seek_frames: u32,
    resampler: ContinuousStereoResampler,
}

impl Pc88RealtimeState {
    #[inline]
    fn handle_rumble(&mut self, strength: u16) {
        update_rumble_seek(&mut self.seek_mixer, &mut self.rumble_seek_frames, strength);
    }

    #[inline]
    fn process_audio_batch(&mut self, raw_samples: &[i16]) {
        let mut chunk_f32 = [0.0f32; PC88_AUDIO_BATCH_SAMPLES];
        let mut max_abs = 0.0f32;
        let mut clock = ReplayAudioClock::start(&self.replay_audio, &mut self.resampler);

        for raw_chunk in raw_samples.chunks(PC88_AUDIO_BATCH_SAMPLES) {
            let slice_f32 = convert_i16_stereo_to_f32(raw_chunk, &mut chunk_f32);
            if slice_f32.is_empty() {
                continue;
            }
            self.seek_mixer.mix_into_stereo(slice_f32);
            max_abs = max_abs.max(peak_abs(slice_f32));
            if let Some(ref mut prod) = self.audio_producer {
                write_audio_producer_chunk(prod, slice_f32);
            }
            submit_replay_audio_chunk(
                &mut self.resampler,
                &self.replay_audio,
                slice_f32,
                &mut clock,
            );
        }

        let peak_bits = (max_abs * 1000.0) as u64;
        self.peak_amplitude.fetch_max(peak_bits, Ordering::Relaxed);
        self.audio_latency_ms.store(18, Ordering::Relaxed);
    }
}

thread_local! {
    static CURRENT_INPUT_LATCH: Cell<*const Pc88LatchedInputState> =
        const { Cell::new(ptr::null()) };
    static CURRENT_PC88_REALTIME_STATE: Cell<*mut Pc88RealtimeState> =
        const { Cell::new(ptr::null_mut()) };
}

struct Pc88RetroRunScopeGuard;

impl Pc88RetroRunScopeGuard {
    #[inline]
    fn enter(rt_cell: &UnsafeCell<Pc88RealtimeState>) -> Self {
        let rt_ptr = rt_cell.get();
        let latch_ptr = unsafe { ptr::addr_of!((*rt_ptr).latched_input) };
        CURRENT_PC88_REALTIME_STATE.with(|c| c.set(rt_ptr));
        CURRENT_INPUT_LATCH.with(|c| c.set(latch_ptr));
        Self
    }
}

impl Drop for Pc88RetroRunScopeGuard {
    #[inline]
    fn drop(&mut self) {
        CURRENT_INPUT_LATCH.with(|c| c.set(ptr::null()));
        CURRENT_PC88_REALTIME_STATE.with(|c| c.set(ptr::null_mut()));
    }
}

struct Pc88SessionCoordinatorState {
    active_session_id: Option<u64>,
    lifecycle: EmulatorLifecycleState,
    next_session_id: u64,
}

struct Pc88SessionCoordinator {
    state: Mutex<Pc88SessionCoordinatorState>,
    cv: Condvar,
}

impl Pc88SessionCoordinator {
    fn new() -> Self {
        Self {
            state: Mutex::new(Pc88SessionCoordinatorState {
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

fn pc88_session_coordinator() -> &'static Pc88SessionCoordinator {
    static COORD: OnceLock<Pc88SessionCoordinator> = OnceLock::new();
    COORD.get_or_init(Pc88SessionCoordinator::new)
}

pub fn pc88_lifecycle_state() -> EmulatorLifecycleState {
    pc88_session_coordinator().current_lifecycle()
}

struct Pc88SessionGuard {
    session_id: u64,
}

impl Pc88SessionGuard {
    fn acquire(stop_requested: &AtomicBool) -> Option<Self> {
        let coord = pc88_session_coordinator();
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

    fn install_bridge(&self, mut ctx: LibretroBridgeContext, stop_requested: &AtomicBool) -> bool {
        if stop_requested.load(Ordering::Acquire) {
            return false;
        }
        ctx.session_id = self.session_id;
        {
            let mut bridge_guard = ACTIVE_PC88_BRIDGE.lock().unwrap_or_else(|p| p.into_inner());
            if stop_requested.load(Ordering::Acquire) {
                return false;
            }
            *bridge_guard = Some(Box::new(ctx));
        }
        let coord = pc88_session_coordinator();
        let mut guard = coord.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.active_session_id == Some(self.session_id) {
            guard.lifecycle = EmulatorLifecycleState::Running(self.session_id);
        }
        true
    }

    fn mark_stopping(&self) {
        let coord = pc88_session_coordinator();
        let mut guard = coord.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.active_session_id == Some(self.session_id) {
            guard.lifecycle = EmulatorLifecycleState::Stopping(self.session_id);
        }
    }
}

impl Drop for Pc88SessionGuard {
    fn drop(&mut self) {
        if let Ok(mut bridge_guard) = ACTIVE_PC88_BRIDGE.lock() {
            if bridge_guard.as_ref().map(|c| c.session_id) == Some(self.session_id) {
                *bridge_guard = None;
            }
        }
        let coord = pc88_session_coordinator();
        let mut guard = coord.state.lock().unwrap_or_else(|p| p.into_inner());
        if guard.active_session_id == Some(self.session_id) {
            guard.active_session_id = None;
            guard.lifecycle = EmulatorLifecycleState::Idle;
            coord.cv.notify_all();
        }
    }
}

struct LibretroBridgeContext {
    session_id: u64,
    system_dir_c: CString,
    save_dir_c: CString,
    variables: HashMap<String, CString>,
    variables_dirty: bool,
    pixel_format: c_uint,
    av_info: RetroSystemAvInfo,
    last_resolution: (u32, u32),
    last_frame: Option<Arc<RawFrame>>,
    frame_tx: Sender<Arc<RawFrame>>,
    event_tx: Sender<Pc88Event>,
    request_repaint: Arc<dyn Fn() + Send + Sync>,
    peak_amplitude: Arc<AtomicU64>,
    audio_latency_ms: Arc<AtomicU64>,
    replay_audio: Arc<crate::replay::AudioTap>,
    input_state: Arc<Mutex<Pc98InputState>>,
    latched_input: Pc88LatchedInputState,
    seek_mixer: FloppySeekMixer,
    rumble_seek_frames: u32,
    resampler: ContinuousStereoResampler,
}

static ACTIVE_PC88_BRIDGE: Mutex<Option<Box<LibretroBridgeContext>>> = Mutex::new(None);

fn with_bridge_ctx<F, R>(f: F) -> Option<R>
where
    F: FnOnce(&mut LibretroBridgeContext) -> R,
{
    let mut guard = ACTIVE_PC88_BRIDGE.lock().ok()?;
    let ctx = guard.as_mut()?;
    Some(f(ctx))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FrameDimensions {
    width: u32,
    height: u32,
}

impl LibretroBridgeContext {
    fn update_resolution(&mut self, dims: FrameDimensions) {
        if dims.width == 0 || dims.height == 0 {
            return;
        }
        let next = (dims.width, dims.height);
        if next != self.last_resolution {
            self.last_resolution = next;
            let _ = self.event_tx.send(Pc88Event::ResolutionChanged {
                width: dims.width,
                height: dims.height,
            });
        }
    }

    fn process_audio_batch(&mut self, raw_samples: &[i16]) {
        let mut chunk_f32 = [0.0f32; PC88_AUDIO_BATCH_SAMPLES];
        let mut max_abs = 0.0f32;
        let mut clock = ReplayAudioClock::start(&self.replay_audio, &mut self.resampler);

        for raw_chunk in raw_samples.chunks(PC88_AUDIO_BATCH_SAMPLES) {
            let slice_f32 = convert_i16_stereo_to_f32(raw_chunk, &mut chunk_f32);
            if slice_f32.is_empty() {
                continue;
            }
            self.seek_mixer.mix_into_stereo(slice_f32);
            max_abs = max_abs.max(peak_abs(slice_f32));
            submit_replay_audio_chunk(
                &mut self.resampler,
                &self.replay_audio,
                slice_f32,
                &mut clock,
            );
        }

        let peak_bits = (max_abs * 1000.0) as u64;
        self.peak_amplitude.fetch_max(peak_bits, Ordering::Relaxed);
        self.audio_latency_ms.store(18, Ordering::Relaxed);
    }
}

fn enabled_flag(enabled: bool) -> &'static str {
    if enabled {
        "enabled"
    } else {
        "disabled"
    }
}

pub fn populate_quasi88_variables(vars: &mut HashMap<String, CString>, config: &Pc88Config) {
    let sub_cpu = config.sub_cpu_mode.to_string();
    let entries = [
        ("q88_basic_mode", config.basic_mode.as_str()),
        ("q88_sub_cpu_mode", sub_cpu.as_str()),
        ("q88_cpu_clock", config.cpu_clock.as_str()),
        ("q88_sound_board", config.sound_board.as_str()),
        ("q88_use_fdc_wait", enabled_flag(config.fdc_wait)),
        ("q88_pcg-8100", enabled_flag(config.pcg_8100)),
        ("q88_screen_size", config.screen_size.as_str()),
        (
            "q88_save_to_disk_image",
            enabled_flag(config.save_to_disk_image),
        ),
        ("q88_rumble", enabled_flag(config.floppy_seek_sound)),
    ];

    for (key, value) in entries {
        if let Ok(c_val) = CString::new(value) {
            vars.insert(key.to_string(), c_val);
        }
    }
}

fn is_noop_accepted_env_cmd(cmd: c_uint) -> bool {
    matches!(
        cmd,
        RETRO_ENVIRONMENT_SET_PERFORMANCE_LEVEL
            | RETRO_ENVIRONMENT_SET_INPUT_DESCRIPTORS
            | RETRO_ENVIRONMENT_SET_KEYBOARD_CALLBACK
            | RETRO_ENVIRONMENT_SET_CONTROLLER_INFO
            | RETRO_ENVIRONMENT_SET_SUPPORT_NO_GAME
            | RETRO_ENVIRONMENT_SET_VARIABLES
            | RETRO_ENVIRONMENT_SET_CORE_OPTIONS
            | RETRO_ENVIRONMENT_SET_CORE_OPTIONS_INTL
            | RETRO_ENVIRONMENT_SET_CORE_OPTIONS_DISPLAY
            | RETRO_ENVIRONMENT_SET_CORE_OPTIONS_V2
            | RETRO_ENVIRONMENT_SET_CORE_OPTIONS_V2_INTL
            | RETRO_ENVIRONMENT_SET_CORE_OPTIONS_UPDATE_DISPLAY_CALLBACK
            | RETRO_ENVIRONMENT_SET_AUDIO_BUFFER_STATUS_CALLBACK
            | RETRO_ENVIRONMENT_SET_MINIMUM_AUDIO_LATENCY
            | RETRO_ENVIRONMENT_SET_FASTFORWARDING_OVERRIDE
            | RETRO_ENVIRONMENT_SET_CONTENT_INFO_OVERRIDE
            | RETRO_ENVIRONMENT_SET_ROTATION
            | RETRO_ENVIRONMENT_SET_MESSAGE
            | RETRO_ENVIRONMENT_SET_DISK_CONTROL_INTERFACE
            | RETRO_ENVIRONMENT_SET_DISK_CONTROL_EXT_INTERFACE
    )
}

unsafe extern "C" fn dummy_log_printf(_level: c_uint, _fmt: *const c_char) {}

unsafe fn write_opt_out<T>(data: *mut c_void, value: T) -> bool {
    if !data.is_null() {
        *(data as *mut T) = value;
    }
    true
}

unsafe fn handle_simple_env_query(cmd: c_uint, data: *mut c_void) -> Option<bool> {
    match cmd {
        RETRO_ENVIRONMENT_GET_OVERSCAN => Some(write_opt_out(data, false)),
        RETRO_ENVIRONMENT_GET_CAN_DUPE => Some(write_opt_out(data, true)),
        RETRO_ENVIRONMENT_GET_RUMBLE_INTERFACE => {
            if !data.is_null() {
                (*(data as *mut RetroRumbleInterface)).set_rumble_state = dummy_rumble_set;
            }
            Some(true)
        }
        RETRO_ENVIRONMENT_GET_LOG_INTERFACE => {
            if data.is_null() {
                return Some(false);
            }
            *(data as *mut usize) = dummy_log_printf as *const () as usize;
            Some(true)
        }
        RETRO_ENVIRONMENT_GET_LANGUAGE => Some(write_opt_out::<c_uint>(data, 1)),
        RETRO_ENVIRONMENT_GET_CORE_OPTIONS_VERSION
        | RETRO_ENVIRONMENT_GET_DISK_CONTROL_INTERFACE_VERSION
        | RETRO_ENVIRONMENT_GET_PREFERRED_HW_RENDER => Some(write_opt_out::<c_uint>(data, 0)),
        _ => None,
    }
}

unsafe fn env_get_variable(data: *mut c_void) -> bool {
    if data.is_null() {
        return false;
    }
    let var = &mut *(data as *mut RetroVariable);
    if var.key.is_null() {
        return false;
    }
    let key_str = CStr::from_ptr(var.key).to_string_lossy().into_owned();
    with_bridge_ctx(|ctx| match ctx.variables.get(&key_str) {
        Some(val_c) => {
            var.value = val_c.as_ptr();
            true
        }
        None => {
            var.value = ptr::null();
            false
        }
    })
    .unwrap_or(false)
}

unsafe fn env_set_variable(data: *mut c_void) -> bool {
    if data.is_null() {
        return true;
    }
    let var = &*(data as *const RetroVariable);
    if var.key.is_null() || var.value.is_null() {
        return false;
    }
    let key = CStr::from_ptr(var.key).to_string_lossy().into_owned();
    let val = CStr::from_ptr(var.value).to_string_lossy().into_owned();
    with_bridge_ctx(|ctx| {
        if let Ok(c_val) = CString::new(val) {
            ctx.variables.insert(key, c_val);
        }
        true
    })
    .unwrap_or(false)
}

unsafe fn handle_variable_env_cmd(cmd: c_uint, data: *mut c_void) -> Option<bool> {
    match cmd {
        RETRO_ENVIRONMENT_GET_VARIABLE => Some(env_get_variable(data)),
        RETRO_ENVIRONMENT_GET_VARIABLE_UPDATE => {
            let Some(dirty) = with_bridge_ctx(|ctx| {
                let dirty = ctx.variables_dirty;
                ctx.variables_dirty = false;
                dirty
            }) else {
                return Some(false);
            };
            Some(write_opt_out(data, dirty))
        }
        RETRO_ENVIRONMENT_SET_VARIABLE => Some(env_set_variable(data)),
        _ => None,
    }
}

unsafe fn env_set_system_av_info(data: *mut c_void) -> bool {
    if data.is_null() {
        return false;
    }
    let info = *(data as *const RetroSystemAvInfo);
    with_bridge_ctx(|ctx| {
        ctx.av_info = info;
        ctx.update_resolution(FrameDimensions {
            width: info.geometry.base_width,
            height: info.geometry.base_height,
        });
        true
    })
    .unwrap_or(false)
}

unsafe fn env_set_geometry(data: *mut c_void) -> bool {
    if data.is_null() {
        return false;
    }
    let geom = *(data as *const RetroGameGeometry);
    with_bridge_ctx(|ctx| {
        ctx.av_info.geometry = geom;
        ctx.update_resolution(FrameDimensions {
            width: geom.base_width,
            height: geom.base_height,
        });
        true
    })
    .unwrap_or(false)
}

unsafe fn handle_bridge_env_cmd(cmd: c_uint, data: *mut c_void) -> Option<bool> {
    match cmd {
        RETRO_ENVIRONMENT_GET_SYSTEM_DIRECTORY => {
            let Some(ptr) = with_bridge_ctx(|ctx| ctx.system_dir_c.as_ptr()) else {
                return Some(false);
            };
            Some(write_opt_out(data, ptr))
        }
        RETRO_ENVIRONMENT_GET_SAVE_DIRECTORY => {
            let Some(ptr) = with_bridge_ctx(|ctx| ctx.save_dir_c.as_ptr()) else {
                return Some(false);
            };
            Some(write_opt_out(data, ptr))
        }
        RETRO_ENVIRONMENT_SET_PIXEL_FORMAT if !data.is_null() => {
            let fmt = *(data as *const c_uint);
            Some(
                with_bridge_ctx(|ctx| {
                    ctx.pixel_format = fmt;
                    true
                })
                .unwrap_or(false),
            )
        }
        RETRO_ENVIRONMENT_SET_PIXEL_FORMAT => Some(false),
        RETRO_ENVIRONMENT_SET_SYSTEM_AV_INFO => Some(env_set_system_av_info(data)),
        RETRO_ENVIRONMENT_SET_GEOMETRY => Some(env_set_geometry(data)),
        _ => None,
    }
}

unsafe extern "C" fn bridge_environment_cb(cmd: c_uint, data: *mut c_void) -> bool {
    if is_noop_accepted_env_cmd(cmd) {
        return true;
    }
    if let Some(handled) = handle_simple_env_query(cmd, data) {
        return handled;
    }
    if let Some(handled) = handle_variable_env_cmd(cmd, data) {
        return handled;
    }
    handle_bridge_env_cmd(cmd, data).unwrap_or(false)
}

struct VideoBridgeSnapshot {
    pixel_format: c_uint,
    frame_tx: Sender<Arc<RawFrame>>,
    event_tx: Sender<Pc88Event>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    res_changed: bool,
}

fn snapshot_video_bridge(dims: FrameDimensions) -> Option<VideoBridgeSnapshot> {
    let mut guard = ACTIVE_PC88_BRIDGE.lock().ok()?;
    let ctx = guard.as_mut()?;
    let res_changed = ctx.last_resolution != (dims.width, dims.height);
    if res_changed {
        ctx.last_resolution = (dims.width, dims.height);
    }
    Some(VideoBridgeSnapshot {
        pixel_format: ctx.pixel_format,
        frame_tx: ctx.frame_tx.clone(),
        event_tx: ctx.event_tx.clone(),
        repaint: ctx.request_repaint.clone(),
        res_changed,
    })
}

fn convert_pixel_buffer(
    pixel_format: c_uint,
    src_bytes: &[u8],
    dims: FrameDimensions,
    pitch: usize,
) -> Vec<u8> {
    let layout = crate::pc98::libretro::FrameLayout {
        width: dims.width,
        height: dims.height,
        pitch,
    };
    match pixel_format {
        RETRO_PIXEL_FORMAT_XRGB8888 => convert_xrgb8888_to_rgba(src_bytes, layout),
        RETRO_PIXEL_FORMAT_RGB565 => convert_rgb565_to_rgba(src_bytes, layout),
        RETRO_PIXEL_FORMAT_0RGB1555 => convert_rgb1555_to_rgba(src_bytes, layout),
        _ => convert_rgb1555_to_rgba(src_bytes, layout),
    }
}

fn build_raw_frame(rgba: Vec<u8>, dims: FrameDimensions) -> Arc<RawFrame> {
    Arc::new(RawFrame {
        data: rgba,
        width: dims.width,
        height: dims.height,
        format: ffmpeg_next::format::Pixel::RGBA,
        color_range: ColorRange::Full,
        captured_at: crate::replay::now_us(),
        rate: crate::replay::config::Rate {
            num: 5994,
            den: 100,
        },
    })
}

fn publish_video_frame(raw_frame: Arc<RawFrame>, snapshot: VideoBridgeSnapshot) {
    if let Ok(mut guard) = ACTIVE_PC88_BRIDGE.lock() {
        if let Some(ctx) = guard.as_mut() {
            ctx.last_frame = Some(raw_frame.clone());
        }
    }
    if snapshot.frame_tx.try_send(raw_frame).is_ok() {
        (snapshot.repaint)();
    }
}

unsafe extern "C" fn bridge_video_refresh_cb(
    data: *const c_void,
    width: c_uint,
    height: c_uint,
    pitch: usize,
) {
    if data.is_null() || width == 0 || height == 0 || pitch == 0 {
        return;
    }
    let dims = FrameDimensions { width, height };
    let Some(snapshot) = snapshot_video_bridge(dims) else {
        return;
    };
    if snapshot.res_changed {
        let _ = snapshot
            .event_tx
            .send(Pc88Event::ResolutionChanged { width, height });
    }
    let total_src_bytes = pitch.saturating_mul(height as usize);
    let src_bytes = std::slice::from_raw_parts(data as *const u8, total_src_bytes);
    let rgba = convert_pixel_buffer(snapshot.pixel_format, src_bytes, dims, pitch);
    let raw_frame = build_raw_frame(rgba, dims);
    publish_video_frame(raw_frame, snapshot);
}

unsafe extern "C" fn bridge_audio_sample_cb(left: i16, right: i16) {
    let pair = [left, right];
    bridge_audio_sample_batch_cb(pair.as_ptr(), 1);
}

unsafe extern "C" fn bridge_audio_sample_batch_cb(data: *const i16, frames: usize) -> usize {
    if data.is_null() || frames == 0 {
        return 0;
    }
    let sample_count = frames.saturating_mul(2);
    let raw_samples = std::slice::from_raw_parts(data, sample_count);

    let rt_ptr = CURRENT_PC88_REALTIME_STATE.with(|c| c.get());
    if !rt_ptr.is_null() {
        (*rt_ptr).process_audio_batch(raw_samples);
        return frames;
    }

    with_bridge_ctx(|ctx| ctx.process_audio_batch(raw_samples));
    frames
}

unsafe extern "C" fn bridge_input_poll_cb() {
    let rt_ptr = CURRENT_PC88_REALTIME_STATE.with(|c| c.get());
    if !rt_ptr.is_null() {
        let rt = &mut *rt_ptr;
        if let Ok(mut input) = rt.input_state.lock() {
            rt.latched_input.latch_from(&mut input);
        }
        return;
    }

    let Ok(mut guard) = ACTIVE_PC88_BRIDGE.lock() else {
        return;
    };
    let Some(ctx) = guard.as_mut() else {
        return;
    };

    if let Ok(mut input) = ctx.input_state.lock() {
        ctx.latched_input.latch_from(&mut input);
    };
}

unsafe extern "C" fn bridge_input_state_cb(
    _port: c_uint,
    device: c_uint,
    index: c_uint,
    id: c_uint,
) -> i16 {
    let latch_ptr = CURRENT_INPUT_LATCH.with(|c| c.get());
    if !latch_ptr.is_null() {
        return (*latch_ptr).query(device, index, id);
    }

    let Ok(guard) = ACTIVE_PC88_BRIDGE.lock() else {
        return 0;
    };
    let Some(ctx) = guard.as_ref() else {
        return 0;
    };

    ctx.latched_input.query(device, index, id)
}

/// Parameters required to spawn the PC-88 Libretro worker thread.
pub struct Pc88WorkerParams {
    pub config: Pc88Config,
    pub active_game_floppies: Vec<PathBuf>,
    pub master_volume: f32,
    pub input_state: Arc<Mutex<Pc98InputState>>,
    pub frame_tx: Sender<Arc<RawFrame>>,
    pub event_tx: Sender<Pc88Event>,
    pub command_rx: Receiver<Pc88Command>,
    pub stop_requested: Arc<AtomicBool>,
    pub request_repaint: Arc<dyn Fn() + Send + Sync>,
    pub peak_amplitude: Arc<AtomicU64>,
    pub audio_latency_ms: Arc<AtomicU64>,
    pub replay_audio: Arc<crate::replay::AudioTap>,
}

struct BootMediaPlan {
    content_path: Option<PathBuf>,
    disk_list: Vec<PathBuf>,
}

fn collect_boot_disk_list(config: &Pc88Config, active_game_floppies: &[PathBuf]) -> Vec<PathBuf> {
    let mut disk_list: Vec<PathBuf> = Vec::new();
    let initial = [config.fdd1_path.trim(), config.fdd2_path.trim()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    for path in initial.chain(active_game_floppies.iter().cloned()) {
        if path.is_file() && !disk_list.contains(&path) && disk_list.len() < 16 {
            disk_list.push(path);
        }
    }
    disk_list
}

fn write_boot_m3u(disk_list: &[PathBuf]) -> Result<PathBuf> {
    let m3u_path = pc88_base_dir().join("boot.m3u");
    let m3u_body: String = disk_list
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&m3u_path, m3u_body)
        .with_context(|| format!("Failed to write PC-88 playlist {}", m3u_path.display()))?;
    Ok(m3u_path)
}

fn prepare_pc88_boot_media(
    config: &Pc88Config,
    active_game_floppies: &[PathBuf],
) -> Result<BootMediaPlan> {
    let fdd1 = config.fdd1_path.trim();
    let fdd2 = config.fdd2_path.trim();
    let tape = config.tape_path.trim();

    if fdd1.is_empty() && fdd2.is_empty() && !tape.is_empty() {
        let tape_p = PathBuf::from(tape);
        if tape_p.is_file() {
            return Ok(BootMediaPlan {
                content_path: Some(tape_p),
                disk_list: Vec::new(),
            });
        }
    }

    let disk_list = collect_boot_disk_list(config, active_game_floppies);
    let content_path = if disk_list.is_empty() {
        None
    } else {
        Some(write_boot_m3u(&disk_list)?)
    };
    Ok(BootMediaPlan {
        content_path,
        disk_list,
    })
}

struct Pc88WorkerDirs {
    sys_dir: PathBuf,
    save_dir: PathBuf,
}

fn copy_core_to_temp(core_so_path: &Path) -> Result<tempfile::NamedTempFile> {
    let temp_so = tempfile::Builder::new()
        .prefix("michadame-quasi88-")
        .suffix(".so")
        .tempfile()
        .context("Failed to create temporary Quasi88 core copy")?;
    fs::copy(core_so_path, temp_so.path())
        .with_context(|| format!("Failed to copy {:?} to temp path", core_so_path))?;
    Ok(temp_so)
}

fn init_pc88_audio_playback(
    master_volume: f32,
) -> (Option<Pc88AudioPlayback>, Option<Producer<f32>>) {
    let (stream_guard, stream_handle) = match crate::devices::audio::initialize_rodio_playback() {
        Ok(pair) => pair,
        Err(e) => {
            tracing::warn!("Failed to open audio output for PC-88: {e}");
            return (None, None);
        }
    };

    let volume_bits = Arc::new(AtomicU32::new(master_volume.clamp(0.0, 1.0).to_bits()));
    let stop = Arc::new(AtomicBool::new(false));
    let flush = Arc::new(AtomicBool::new(false));
    let (audio_producer, audio_consumer) = RingBuffer::<f32>::new(PC88_AUDIO_RING_CAPACITY);
    let source = Pc88AudioSource::new(
        audio_consumer,
        Arc::clone(&volume_bits),
        Arc::clone(&stop),
        Arc::clone(&flush),
    );

    match stream_handle.play_raw(source) {
        Ok(()) => (
            Some(Pc88AudioPlayback {
                _guard: stream_guard,
                _handle: stream_handle,
                volume_bits,
                stop,
                flush,
            }),
            Some(audio_producer),
        ),
        Err(e) => {
            tracing::warn!("Failed to start PC-88 raw audio stream: {e}");
            (None, None)
        }
    }
}

fn build_realtime_state(
    params: &Pc88WorkerParams,
    audio_producer: Option<Producer<f32>>,
) -> UnsafeCell<Pc88RealtimeState> {
    UnsafeCell::new(Pc88RealtimeState {
        input_state: params.input_state.clone(),
        latched_input: Pc88LatchedInputState::default(),
        audio_producer,
        peak_amplitude: params.peak_amplitude.clone(),
        audio_latency_ms: params.audio_latency_ms.clone(),
        replay_audio: params.replay_audio.clone(),
        seek_mixer: FloppySeekMixer::new(
            params.config.floppy_seek_sound,
            params.config.floppy_seek_volume,
        ),
        rumble_seek_frames: 0,
        resampler: ContinuousStereoResampler::new(crate::pc98::libretro::ResampleRatePair {
            in_rate: PC88_AUDIO_SAMPLE_RATE,
            out_rate: PC88_REPLAY_SAMPLE_RATE,
        }),
    })
}

fn default_pc88_av_info() -> RetroSystemAvInfo {
    RetroSystemAvInfo {
        geometry: RetroGameGeometry {
            base_width: 640,
            base_height: 400,
            max_width: 640,
            max_height: 400,
            aspect_ratio: 1.6,
        },
        timing: RetroSystemTiming {
            fps: 59.94,
            sample_rate: 44100.0,
        },
    }
}

fn build_bridge_context(
    session_id: u64,
    dirs: &Pc88WorkerDirs,
    params: &Pc88WorkerParams,
) -> Result<LibretroBridgeContext> {
    let mut variables = HashMap::new();
    populate_quasi88_variables(&mut variables, &params.config);

    Ok(LibretroBridgeContext {
        session_id,
        system_dir_c: CString::new(dirs.sys_dir.to_string_lossy().as_bytes())?,
        save_dir_c: CString::new(dirs.save_dir.to_string_lossy().as_bytes())?,
        variables,
        variables_dirty: false,
        pixel_format: RETRO_PIXEL_FORMAT_RGB565,
        av_info: default_pc88_av_info(),
        last_resolution: (640, 400),
        last_frame: None,
        frame_tx: params.frame_tx.clone(),
        event_tx: params.event_tx.clone(),
        request_repaint: params.request_repaint.clone(),
        peak_amplitude: params.peak_amplitude.clone(),
        audio_latency_ms: params.audio_latency_ms.clone(),
        replay_audio: params.replay_audio.clone(),
        input_state: params.input_state.clone(),
        latched_input: Pc88LatchedInputState::default(),
        seek_mixer: FloppySeekMixer::new(
            params.config.floppy_seek_sound,
            params.config.floppy_seek_volume,
        ),
        rumble_seek_frames: 0,
        resampler: ContinuousStereoResampler::new(crate::pc98::libretro::ResampleRatePair {
            in_rate: PC88_AUDIO_SAMPLE_RATE,
            out_rate: PC88_REPLAY_SAMPLE_RATE,
        }),
    })
}

struct CoreRunInputs {
    core_so_path: PathBuf,
    boot_plan: BootMediaPlan,
    initial_config: Pc88Config,
    command_rx: Receiver<Pc88Command>,
    event_tx: Sender<Pc88Event>,
    stop_requested: Arc<AtomicBool>,
    audio_playback: Option<Pc88AudioPlayback>,
}

fn prepare_worker_environment(
    params: &Pc88WorkerParams,
) -> Result<Option<(Pc88WorkerDirs, tempfile::NamedTempFile)>> {
    let sys_dir = ensure_pc88_system_dir(Some(&params.config.games_dir))?;
    if params.stop_requested.load(Ordering::Acquire) {
        return Ok(None);
    }

    let save_dir = pc88_saves_dir();
    let core_so_path = ensure_quasi88_core(Some(&params.event_tx))?;
    if params.stop_requested.load(Ordering::Acquire) {
        return Ok(None);
    }

    let _ = params.event_tx.send(Pc88Event::SyncProgress(
        "Booting NEC PC-8801 hardware...".to_string(),
    ));
    let temp_so = copy_core_to_temp(&core_so_path)?;
    if params.stop_requested.load(Ordering::Acquire) {
        return Ok(None);
    }

    Ok(Some((Pc88WorkerDirs { sys_dir, save_dir }, temp_so)))
}

/// Entry point for the background PC-88 emulator thread.
pub fn run_pc88_worker(params: Pc88WorkerParams) -> Result<()> {
    let Some(session_guard) = Pc88SessionGuard::acquire(&params.stop_requested) else {
        return Ok(());
    };
    let Some((dirs, temp_so)) = prepare_worker_environment(&params)? else {
        return Ok(());
    };

    let boot_plan = prepare_pc88_boot_media(&params.config, &params.active_game_floppies)?;
    let (audio_playback, audio_producer) = init_pc88_audio_playback(params.master_volume);
    let rt_state = build_realtime_state(&params, audio_producer);
    let bridge_ctx = build_bridge_context(session_guard.session_id, &dirs, &params)?;
    if !session_guard.install_bridge(bridge_ctx, &params.stop_requested) {
        return Ok(());
    }

    let run_inputs = CoreRunInputs {
        core_so_path: temp_so.path().to_path_buf(),
        boot_plan,
        initial_config: params.config,
        command_rx: params.command_rx,
        event_tx: params.event_tx,
        stop_requested: params.stop_requested,
        audio_playback,
    };
    let result = unsafe { run_loaded_core(run_inputs, &rt_state) };

    session_guard.mark_stopping();
    // `session_guard` drops here AFTER `run_loaded_core` has called `retro_unload_game()`,
    // `retro_deinit()`, and dropped `Library` (`dlclose`).
    drop(session_guard);
    result
}

#[inline]
fn advance_frame_deadline(
    next_frame_deadline: Instant,
    now: Instant,
    frame_interval: Duration,
) -> (Option<Duration>, Instant) {
    if next_frame_deadline > now {
        (
            Some(next_frame_deadline - now),
            next_frame_deadline + frame_interval,
        )
    } else if now.saturating_duration_since(next_frame_deadline) > frame_interval * 4 {
        (None, now + frame_interval)
    } else {
        (None, next_frame_deadline + frame_interval)
    }
}

struct CoreCallbackSetters {
    set_environment: unsafe extern "C" fn(RetroEnvironmentFn),
    set_video_refresh: unsafe extern "C" fn(RetroVideoRefreshFn),
    set_audio_sample: unsafe extern "C" fn(RetroAudioSampleFn),
    set_audio_sample_batch: unsafe extern "C" fn(RetroAudioSampleBatchFn),
    set_input_poll: unsafe extern "C" fn(RetroInputPollFn),
    set_input_state: unsafe extern "C" fn(RetroInputStateFn),
}

struct CoreLifecycleApi {
    init: unsafe extern "C" fn(),
    deinit: unsafe extern "C" fn(),
    get_system_av_info: unsafe extern "C" fn(*mut RetroSystemAvInfo),
    load_game: unsafe extern "C" fn(*const RetroGameInfo) -> bool,
    unload_game: unsafe extern "C" fn(),
    run: unsafe extern "C" fn(),
    reset: unsafe extern "C" fn(),
    serialize_size: unsafe extern "C" fn() -> usize,
    serialize: unsafe extern "C" fn(*mut c_void, usize) -> bool,
    unserialize: unsafe extern "C" fn(*const c_void, usize) -> bool,
}

struct CoreOptionalApi {
    get_memory_data: Option<unsafe extern "C" fn(c_uint) -> *mut c_void>,
    get_memory_size: Option<unsafe extern "C" fn(c_uint) -> usize>,
    disks_append: Option<unsafe extern "C" fn(*const c_char) -> c_int>,
    disks_start: Option<unsafe extern "C" fn(RetroEnvironmentFn, c_int)>,
    disks_cycle: Option<unsafe extern "C" fn(RetroEnvironmentFn, c_int)>,
    disks_set: Option<unsafe extern "C" fn(RetroEnvironmentFn)>,
}

struct LoadedQuasi88Core {
    callbacks: CoreCallbackSetters,
    api: CoreLifecycleApi,
    optional: CoreOptionalApi,
    _lib: Library,
}

unsafe fn load_sym<T: Copy>(lib: &Library, name: &[u8]) -> Result<T> {
    let sym: libloading::Symbol<'_, T> = lib.get(name)?;
    Ok(*sym)
}

unsafe fn load_opt_sym<T: Copy>(lib: &Library, name: &[u8]) -> Option<T> {
    let sym: libloading::Symbol<'_, T> = lib.get(name).ok()?;
    Some(*sym)
}

unsafe fn load_callback_setters(lib: &Library) -> Result<CoreCallbackSetters> {
    Ok(CoreCallbackSetters {
        set_environment: load_sym(lib, b"retro_set_environment\0")?,
        set_video_refresh: load_sym(lib, b"retro_set_video_refresh\0")?,
        set_audio_sample: load_sym(lib, b"retro_set_audio_sample\0")?,
        set_audio_sample_batch: load_sym(lib, b"retro_set_audio_sample_batch\0")?,
        set_input_poll: load_sym(lib, b"retro_set_input_poll\0")?,
        set_input_state: load_sym(lib, b"retro_set_input_state\0")?,
    })
}

unsafe fn load_lifecycle_api(lib: &Library) -> Result<CoreLifecycleApi> {
    Ok(CoreLifecycleApi {
        init: load_sym(lib, b"retro_init\0")?,
        deinit: load_sym(lib, b"retro_deinit\0")?,
        get_system_av_info: load_sym(lib, b"retro_get_system_av_info\0")?,
        load_game: load_sym(lib, b"retro_load_game\0")?,
        unload_game: load_sym(lib, b"retro_unload_game\0")?,
        run: load_sym(lib, b"retro_run\0")?,
        reset: load_sym(lib, b"retro_reset\0")?,
        serialize_size: load_sym(lib, b"retro_serialize_size\0")?,
        serialize: load_sym(lib, b"retro_serialize\0")?,
        unserialize: load_sym(lib, b"retro_unserialize\0")?,
    })
}

unsafe fn load_optional_api(lib: &Library) -> CoreOptionalApi {
    CoreOptionalApi {
        get_memory_data: load_opt_sym(lib, b"retro_get_memory_data\0"),
        get_memory_size: load_opt_sym(lib, b"retro_get_memory_size\0"),
        disks_append: load_opt_sym(lib, b"retro_disks_append\0"),
        disks_start: load_opt_sym(lib, b"retro_disks_start\0"),
        disks_cycle: load_opt_sym(lib, b"retro_disks_cycle\0"),
        disks_set: load_opt_sym(lib, b"retro_disks_set\0"),
    }
}

impl LoadedQuasi88Core {
    unsafe fn load(core_so_path: &Path) -> Result<Self> {
        let lib = Library::new(core_so_path)
            .with_context(|| format!("Failed to dlopen {}", core_so_path.display()))?;
        let callbacks = load_callback_setters(&lib)?;
        let api = load_lifecycle_api(&lib)?;
        let optional = load_optional_api(&lib);
        Ok(Self {
            callbacks,
            api,
            optional,
            _lib: lib,
        })
    }

    unsafe fn register_callbacks_and_init(&self) {
        (self.callbacks.set_environment)(bridge_environment_cb);
        (self.callbacks.set_video_refresh)(bridge_video_refresh_cb);
        (self.callbacks.set_audio_sample)(bridge_audio_sample_cb);
        (self.callbacks.set_audio_sample_batch)(bridge_audio_sample_batch_cb);
        (self.callbacks.set_input_poll)(bridge_input_poll_cb);
        (self.callbacks.set_input_state)(bridge_input_state_cb);
        (self.api.init)();
    }

    unsafe fn load_boot_content(&self, content_path: Option<&Path>) -> Result<()> {
        let content_path_c = match content_path {
            Some(p) => Some(CString::new(p.to_string_lossy().as_bytes())?),
            None => None,
        };
        let game_info = RetroGameInfo {
            path: content_path_c.as_ref().map_or(ptr::null(), |c| c.as_ptr()),
            data: ptr::null(),
            size: 0,
            meta: ptr::null(),
        };
        if !(self.api.load_game)(&game_info) {
            (self.api.deinit)();
            anyhow::bail!("Quasi88 retro_load_game returned false");
        }
        Ok(())
    }

    unsafe fn resolve_or_append_disk_index(
        &self,
        target: &Path,
        disk_list: &mut Vec<PathBuf>,
    ) -> Option<usize> {
        if let Some(pos) = disk_list.iter().position(|x| x == target) {
            return Some(pos);
        }
        if disk_list.len() >= 16 {
            return None;
        }
        let append_fn = self.optional.disks_append?;
        let c_path = CString::new(target.to_string_lossy().as_bytes()).ok()?;
        if append_fn(c_path.as_ptr()) == 0 {
            return None;
        }
        disk_list.push(target.to_path_buf());
        Some(disk_list.len() - 1)
    }

    unsafe fn mount_fdd_live(
        &self,
        drive: usize,
        target_path: Option<&Path>,
        disk_list: &mut Vec<PathBuf>,
    ) -> bool {
        let (Some(start_fn), Some(cycle_fn), Some(set_fn)) = (
            self.optional.disks_start,
            self.optional.disks_cycle,
            self.optional.disks_set,
        ) else {
            return false;
        };

        let target_idx = match target_path {
            Some(p) => self.resolve_or_append_disk_index(p, disk_list),
            None => None,
        };
        if target_path.is_some() && target_idx.is_none() {
            return false;
        }

        let drive_inv: c_int = if drive == 0 { 1 } else { 0 };
        start_fn(dummy_env_cb, drive_inv);
        for _ in 0..16 {
            cycle_fn(dummy_env_cb, 0);
        }
        if let Some(idx) = target_idx {
            for _ in 0..=idx {
                cycle_fn(dummy_env_cb, 1);
            }
        }
        set_fn(dummy_env_cb);
        true
    }

    unsafe fn load_sram(&self, sram_path: &Path) {
        let (Some(get_data), Some(get_size)) =
            (self.optional.get_memory_data, self.optional.get_memory_size)
        else {
            return;
        };
        let size = get_size(RETRO_MEMORY_SAVE_RAM);
        let ptr = get_data(RETRO_MEMORY_SAVE_RAM) as *mut u8;
        if size == 0 || ptr.is_null() || !sram_path.is_file() {
            return;
        }
        if let Ok(bytes) = fs::read(sram_path) {
            ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len().min(size));
        }
    }

    unsafe fn save_sram(&self, sram_path: &Path) {
        let (Some(get_data), Some(get_size)) =
            (self.optional.get_memory_data, self.optional.get_memory_size)
        else {
            return;
        };
        let size = get_size(RETRO_MEMORY_SAVE_RAM);
        let ptr = get_data(RETRO_MEMORY_SAVE_RAM) as *const u8;
        if size == 0 || ptr.is_null() {
            return;
        }
        let slice = std::slice::from_raw_parts(ptr, size);
        if slice.iter().any(|&b| b != 0) {
            let _ = fs::write(sram_path, slice);
        }
    }

    unsafe fn capture_state_snapshot(&self, size: usize) -> Option<Vec<u8>> {
        if size == 0 {
            return None;
        }
        let mut snap = vec![0u8; size];
        (self.api.serialize)(snap.as_mut_ptr() as *mut c_void, size).then_some(snap)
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
}

fn existing_media_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    (!trimmed.is_empty() && Path::new(trimmed).is_file()).then(|| PathBuf::from(trimmed))
}

fn sanitized_av_metrics(av_info: &RetroSystemAvInfo) -> (FrameDimensions, f64) {
    let fps = if av_info.timing.fps > 10.0 && av_info.timing.fps < 240.0 {
        av_info.timing.fps
    } else {
        59.94
    };
    let dims = FrameDimensions {
        width: av_info.geometry.base_width.max(320),
        height: av_info.geometry.base_height.max(200),
    };
    (dims, fps)
}

#[derive(Clone, Copy)]
struct LoadSlotRequest {
    slot: u8,
    max_state_size: usize,
}

struct Pc88CoreRunner {
    core: LoadedQuasi88Core,
    boot_plan: BootMediaPlan,
    active_config: Pc88Config,
    current_fdd1: Option<PathBuf>,
    current_fdd2: Option<PathBuf>,
    command_rx: Receiver<Pc88Command>,
    event_tx: Sender<Pc88Event>,
    stop_requested: Arc<AtomicBool>,
    audio_playback: Option<Pc88AudioPlayback>,
    save_commit_worker: Option<crate::pc98::savestate::SaveStateCommitWorker>,
    default_dims: FrameDimensions,
}

impl Pc88CoreRunner {
    fn sync_multi_d88_or_notify(&self, context_prefix: &str) {
        if let Err(e) = super::library::try_sync_back_multi_d88_files(&self.boot_plan.disk_list) {
            let _ = self
                .event_tx
                .send(Pc88Event::Info(format!("{context_prefix}: {e}")));
        }
    }

    unsafe fn handle_reset(&self, rt_cell: &UnsafeCell<Pc88RealtimeState>) {
        if let Some(ref playback) = self.audio_playback {
            playback.flush.store(true, Ordering::Release);
        }
        let rt = &mut *rt_cell.get();
        rt.rumble_seek_frames = 0;
        rt.seek_mixer.stop(0);
        rt.seek_mixer.stop(1);
        rt.resampler.reset();
        (self.core.api.reset)();
        let _ = self
            .event_tx
            .send(Pc88Event::Info("PC-88 system reset.".to_string()));
    }

    unsafe fn handle_mount_fdd(&mut self, drive: u8, path: Option<PathBuf>) {
        self.sync_multi_d88_or_notify("Failed to sync multi-disk D88 changes");
        if !self.core.mount_fdd_live(
            drive as usize,
            path.as_deref(),
            &mut self.boot_plan.disk_list,
        ) {
            let _ = self.event_tx.send(Pc88Event::Info(format!(
                "Could not swap FDD{} disk",
                drive + 1
            )));
            return;
        }
        if drive == 0 {
            self.current_fdd1 = path.clone();
        } else if drive == 1 {
            self.current_fdd2 = path.clone();
        }
        let msg = match path {
            Some(p) => {
                let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("disk");
                format!("Mounted '{}' in FDD{}", name, drive + 1)
            }
            None => format!("Ejected FDD{}", drive + 1),
        };
        let _ = self.event_tx.send(Pc88Event::Info(msg));
    }

    unsafe fn handle_update_options(
        &mut self,
        new_cfg: Pc88Config,
        rt_cell: &UnsafeCell<Pc88RealtimeState>,
    ) {
        (*rt_cell.get())
            .seek_mixer
            .set_config(new_cfg.floppy_seek_sound, new_cfg.floppy_seek_volume);
        with_bridge_ctx(|ctx| {
            populate_quasi88_variables(&mut ctx.variables, &new_cfg);
            ctx.variables_dirty = true;
            ctx.seek_mixer
                .set_config(new_cfg.floppy_seek_sound, new_cfg.floppy_seek_volume);
        });
        self.active_config = new_cfg;
    }

    fn build_save_state_meta(
        &self,
        slot: u8,
        last_res: (u32, u32),
        state_len: usize,
    ) -> (String, crate::pc98::savestate::SaveStateMeta) {
        let (game_key, game_title) =
            crate::pc98::savestate::derive_pc88_game_key(&self.active_config);
        let meta = crate::pc98::savestate::SaveStateMeta {
            slot,
            created_at: crate::pc98::savestate::current_unix_timestamp(),
            system: "PC-88".to_string(),
            game_key: game_key.clone(),
            game_title,
            fdd1_path: self
                .current_fdd1
                .as_ref()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default(),
            fdd2_path: self
                .current_fdd2
                .as_ref()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default(),
            hdd1_path: String::new(),
            tape_path: self.active_config.tape_path.trim().to_string(),
            resolution: last_res,
            size_bytes: state_len,
            state_len: Some(state_len as u64),
        };
        (game_key, meta)
    }

    fn submit_save_state_commit(&self, slot: u8, state_buf: Vec<u8>) {
        let fallback_res = (self.default_dims.width, self.default_dims.height);
        let (last_frame, last_res, repaint) = with_bridge_ctx(|ctx| {
            (
                ctx.last_frame.clone(),
                ctx.last_resolution,
                Some(ctx.request_repaint.clone()),
            )
        })
        .unwrap_or((None, fallback_res, None));
        let (game_key, meta) = self.build_save_state_meta(slot, last_res, state_buf.len());
        let tx = self.event_tx.clone();
        let Some(ref worker) = self.save_commit_worker else {
            return;
        };
        worker.submit(crate::pc98::savestate::SaveStateCommitRequest {
            states_root: crate::pc98::savestate::pc88_states_root(),
            game_key,
            meta,
            state_bytes: state_buf,
            frame: last_frame,
            core_id: Some("quasi88_libretro".to_string()),
            on_complete: Box::new(move |res| {
                let event = match res {
                    Ok(committed_meta) => Pc88Event::StateSaved {
                        slot,
                        meta: committed_meta,
                    },
                    Err(e) => Pc88Event::Info(format!("Failed to write PC-88 slot {}: {e}", slot)),
                };
                let _ = tx.send(event);
                if let Some(cb) = repaint {
                    cb();
                }
            }),
        });
    }

    unsafe fn handle_save_state(&self, slot: u8) {
        let slot = slot.clamp(1, crate::pc98::savestate::SAVE_SLOT_COUNT as u8);
        self.sync_multi_d88_or_notify("Failed to sync multi-disk D88 changes");
        let state_size = (self.core.api.serialize_size)();
        if state_size == 0 {
            let _ = self.event_tx.send(Pc88Event::Info(
                "PC-88 save state failed (serialize size is 0).".to_string(),
            ));
            return;
        }
        let Some(state_buf) = self.core.capture_state_snapshot(state_size) else {
            let _ = self.event_tx.send(Pc88Event::Info(format!(
                "PC-88 core failed to serialize state into slot {}.",
                slot
            )));
            return;
        };
        self.submit_save_state_commit(slot, state_buf);
    }

    unsafe fn reset_runtime_after_load(&self, rt_cell: &UnsafeCell<Pc88RealtimeState>) {
        if let Some(ref playback) = self.audio_playback {
            playback.flush.store(true, Ordering::Release);
        }
        let rt = &mut *rt_cell.get();
        rt.latched_input = Pc88LatchedInputState::default();
        rt.rumble_seek_frames = 0;
        rt.seek_mixer.stop(0);
        rt.seek_mixer.stop(1);
        rt.resampler.reset();
        if let Ok(mut inp) = rt.input_state.lock() {
            inp.release_all();
        }
        with_bridge_ctx(|ctx| {
            ctx.latched_input = Pc88LatchedInputState::default();
            ctx.rumble_seek_frames = 0;
            ctx.seek_mixer.stop(0);
            ctx.seek_mixer.stop(1);
            ctx.resampler.reset();
        });
    }

    fn validate_load_slot(
        &self,
        req: LoadSlotRequest,
    ) -> Result<(crate::pc98::savestate::SaveStateMeta, Vec<u8>)> {
        let (game_key, _) = crate::pc98::savestate::derive_pc88_game_key(&self.active_config);
        crate::pc98::savestate::validate_slot_for_session_load(
            &crate::pc98::savestate::SessionSlotValidationRequest {
                states_root: crate::pc98::savestate::pc88_states_root(),
                game_key,
                slot: req.slot,
                expected_system: "PC-88".to_string(),
                expected_core_id: Some("quasi88_libretro".to_string()),
                expected_serialize_size: (req.max_state_size > 0).then_some(req.max_state_size),
            },
        )
    }

    unsafe fn apply_validated_load_state(
        &mut self,
        meta: &crate::pc98::savestate::SaveStateMeta,
        state_bytes: &[u8],
        max_state_size: usize,
    ) -> Result<()> {
        let pre_load_snapshot = self.core.capture_state_snapshot(max_state_size);
        let prev_disk_list = self.boot_plan.disk_list.clone();
        let core = &self.core;
        let disk_list = &mut self.boot_plan.disk_list;
        let mut drives = crate::pc98::savestate::MountedFloppyDrives {
            fdd1: self.current_fdd1.clone(),
            fdd2: self.current_fdd2.clone(),
        };
        let callbacks = crate::pc98::savestate::LoadStateCallbacks {
            mount_drive: |drive: u8, path: Option<&Path>| unsafe {
                core.mount_fdd_live(drive as usize, path, disk_list)
            },
            unserialize: |bytes: &[u8]| unsafe {
                core.unserialize_with_rollback(bytes, pre_load_snapshot.as_deref())
            },
        };
        let load_res = crate::pc98::savestate::execute_load_state_with_rollback(
            meta,
            state_bytes,
            &mut drives,
            callbacks,
        );
        self.current_fdd1 = drives.fdd1;
        self.current_fdd2 = drives.fdd2;
        if load_res.is_err() {
            self.boot_plan.disk_list = prev_disk_list;
        }
        load_res
    }

    unsafe fn handle_load_state(&mut self, slot: u8, rt_cell: &UnsafeCell<Pc88RealtimeState>) {
        if let Some(ref worker) = self.save_commit_worker {
            worker.flush();
        }
        let slot = slot.clamp(1, crate::pc98::savestate::SAVE_SLOT_COUNT as u8);
        let max_state_size = (self.core.api.serialize_size)();
        let req = LoadSlotRequest {
            slot,
            max_state_size,
        };
        let (meta, state_bytes) = match self.validate_load_slot(req) {
            Ok(pair) => pair,
            Err(e) => {
                let _ = self.event_tx.send(Pc88Event::Info(format!("{e}")));
                return;
            }
        };

        match self.apply_validated_load_state(&meta, &state_bytes, max_state_size) {
            Ok(()) => {
                self.reset_runtime_after_load(rt_cell);
                let _ = self.event_tx.send(Pc88Event::StateLoaded { slot, meta });
            }
            Err(e) => {
                let _ = self.event_tx.send(Pc88Event::Info(format!("{e}")));
            }
        }
    }

    unsafe fn handle_command(&mut self, cmd: Pc88Command, rt_cell: &UnsafeCell<Pc88RealtimeState>) {
        match cmd {
            Pc88Command::Stop => self.stop_requested.store(true, Ordering::SeqCst),
            Pc88Command::Reset => self.handle_reset(rt_cell),
            Pc88Command::TriggerMenu => {
                if let Ok(mut guard) = (*rt_cell.get()).input_state.lock() {
                    guard.pulse_keys.push((RETROK_F12, 4));
                }
            }
            Pc88Command::SetVolume(vol) => {
                if let Some(ref playback) = self.audio_playback {
                    playback
                        .volume_bits
                        .store(vol.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
                }
            }
            Pc88Command::MountFdd { drive, path } => self.handle_mount_fdd(drive, path),
            Pc88Command::UpdateOptions(new_cfg) => self.handle_update_options(*new_cfg, rt_cell),
            Pc88Command::SaveState { slot } => self.handle_save_state(slot),
            Pc88Command::LoadState { slot } => self.handle_load_state(slot, rt_cell),
        }
    }

    unsafe fn run_frame_loop(&mut self, fps: f64, rt_cell: &UnsafeCell<Pc88RealtimeState>) {
        let frame_interval = Duration::from_secs_f64(1.0 / fps);
        let mut next_frame_deadline = Instant::now() + frame_interval;

        while !self.stop_requested.load(Ordering::Relaxed) {
            while let Ok(cmd) = self.command_rx.try_recv() {
                self.handle_command(cmd, rt_cell);
            }
            if self.stop_requested.load(Ordering::Relaxed) {
                break;
            }
            {
                let _run_guard = Pc88RetroRunScopeGuard::enter(rt_cell);
                (self.core.api.run)();
            }
            let (sleep_dur, updated_deadline) =
                advance_frame_deadline(next_frame_deadline, Instant::now(), frame_interval);
            next_frame_deadline = updated_deadline;
            if let Some(dur) = sleep_dur {
                std::thread::sleep(dur);
            }
        }
    }

    unsafe fn shutdown(&mut self, sram_path: &Path) {
        if let Some(worker) = self.save_commit_worker.take() {
            worker.flush();
            drop(worker);
        }
        self.core.save_sram(sram_path);
        (self.core.api.unload_game)();
        (self.core.api.deinit)();
        self.sync_multi_d88_or_notify("Failed to sync multi-disk D88 changes on exit");
    }
    fn from_inputs(
        core: LoadedQuasi88Core,
        inputs: CoreRunInputs,
        default_dims: FrameDimensions,
    ) -> Self {
        let current_fdd1 = existing_media_path(&inputs.initial_config.fdd1_path);
        let current_fdd2 = existing_media_path(&inputs.initial_config.fdd2_path);
        Self {
            core,
            boot_plan: inputs.boot_plan,
            active_config: inputs.initial_config,
            current_fdd1,
            current_fdd2,
            command_rx: inputs.command_rx,
            event_tx: inputs.event_tx,
            stop_requested: inputs.stop_requested,
            audio_playback: inputs.audio_playback,
            save_commit_worker: Some(crate::pc98::savestate::SaveStateCommitWorker::new(
                "pc88-savestate-commit",
            )),
            default_dims,
        }
    }
}

unsafe fn apply_initial_fdd2_only_mount(
    core: &LoadedQuasi88Core,
    config: &Pc88Config,
    disk_list: &mut Vec<PathBuf>,
) {
    // Note: retro_load_game(&game_info) with boot.m3u already populates the
    // internal disk list and mounts index 0 in Drive 1 and index 1 in Drive 2
    // before calling quasi88_init() -> quasi88_reset().
    // We only need mount_fdd_live if fdd1_path was empty (ejected) while fdd2_path was set.
    if disk_list.is_empty() || !config.fdd1_path.trim().is_empty() {
        return;
    }
    let fdd2_opt =
        (!config.fdd2_path.trim().is_empty()).then(|| PathBuf::from(config.fdd2_path.trim()));
    core.mount_fdd_live(0, None, disk_list);
    core.mount_fdd_live(1, fdd2_opt.as_deref(), disk_list);
}

unsafe fn run_loaded_core(
    mut inputs: CoreRunInputs,
    rt_cell: &UnsafeCell<Pc88RealtimeState>,
) -> Result<()> {
    let core = LoadedQuasi88Core::load(&inputs.core_so_path)?;
    core.register_callbacks_and_init();
    core.load_boot_content(inputs.boot_plan.content_path.as_deref())?;
    apply_initial_fdd2_only_mount(
        &core,
        &inputs.initial_config,
        &mut inputs.boot_plan.disk_list,
    );

    let sram_path = pc88_saves_dir().join("pc88_system.srm");
    core.load_sram(&sram_path);

    let mut av_info = RetroSystemAvInfo::default();
    (core.api.get_system_av_info)(&mut av_info);
    with_bridge_ctx(|ctx| ctx.av_info = av_info);

    // Execute one frame before emitting Started so the core is fully stepped and ready
    // for immediate save/load state commands on boot.
    {
        let _run_guard = Pc88RetroRunScopeGuard::enter(rt_cell);
        (core.api.run)();
    }

    let (default_dims, fps) = sanitized_av_metrics(&av_info);
    let _ = inputs.event_tx.send(Pc88Event::Started {
        width: default_dims.width,
        height: default_dims.height,
        fps,
    });

    let mut runner = Pc88CoreRunner::from_inputs(core, inputs, default_dims);
    runner.run_frame_loop(fps, rt_cell);
    runner.shutdown(&sram_path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_f18_pc88_single_sample_and_batch_resampling_equivalence() {
        let rates = crate::pc98::libretro::ResampleRatePair {
            in_rate: PC88_AUDIO_SAMPLE_RATE,
            out_rate: PC88_REPLAY_SAMPLE_RATE,
        };
        let mut resampler_single = ContinuousStereoResampler::new(rates);
        let mut resampler_batch = ContinuousStereoResampler::new(rates);

        let in_frames = 44_100usize;
        let mut input = Vec::with_capacity(in_frames * 2);
        for i in 0..in_frames {
            let phase = (i as f32) / 44_100.0;
            input.push((phase * 200.0).sin() * 0.5);
            input.push((phase * 300.0).cos() * 0.5);
        }

        let mut single_out = Vec::with_capacity(48_000 * 2);
        for frame in input.as_chunks::<2>().0 {
            single_out.extend(resampler_single.process_stereo(frame));
        }

        let batch_out = resampler_batch.process_stereo(&input);
        assert_eq!(single_out.len(), 48_000 * 2);
        assert_eq!(batch_out.len(), 48_000 * 2);
        for (i, (&s, &b)) in single_out.iter().zip(batch_out.iter()).enumerate() {
            assert!((s - b).abs() <= 1e-6, "Mismatch at sample {i}: {s} vs {b}");
        }
    }

    #[test]
    fn test_f01_pc88_session_lifecycle_isolation_and_pointer_validity() {
        use std::sync::Barrier;

        let make_ctx = |sys_dir: &str, save_dir: &str| -> LibretroBridgeContext {
            let (frame_tx, _frame_rx) = crossbeam_channel::bounded(2);
            let (event_tx, _event_rx) = crossbeam_channel::unbounded();
            let mut variables = HashMap::new();
            populate_quasi88_variables(&mut variables, &Pc88Config::default());
            LibretroBridgeContext {
                session_id: 0,
                system_dir_c: CString::new(sys_dir).unwrap(),
                save_dir_c: CString::new(save_dir).unwrap(),
                variables,
                variables_dirty: false,
                pixel_format: RETRO_PIXEL_FORMAT_RGB565,
                av_info: RetroSystemAvInfo::default(),
                last_resolution: (640, 400),
                last_frame: None,
                frame_tx,
                event_tx,
                request_repaint: Arc::new(|| {}),
                peak_amplitude: Arc::new(AtomicU64::new(0)),
                audio_latency_ms: Arc::new(AtomicU64::new(0)),
                replay_audio: Arc::new(crate::replay::AudioTap::default()),
                input_state: Arc::new(Mutex::new(Pc98InputState::default())),
                latched_input: Pc88LatchedInputState::default(),
                seek_mixer: FloppySeekMixer::new(false, 0),
                rumble_seek_frames: 0,
                resampler: ContinuousStereoResampler::new(
                    crate::pc98::libretro::ResampleRatePair {
                        in_rate: 44100,
                        out_rate: 48000,
                    },
                ),
            }
        };

        // 1. Start A -> Stop A during download/init -> Start B
        let stop_a1 = Arc::new(AtomicBool::new(false));
        let guard_a1 = Pc88SessionGuard::acquire(&stop_a1).unwrap();
        stop_a1.store(true, Ordering::SeqCst);
        assert!(!guard_a1.install_bridge(make_ctx("/sys/88_a1", "/save/88_a1"), &stop_a1));
        drop(guard_a1);
        assert_eq!(pc88_lifecycle_state(), EmulatorLifecycleState::Idle);

        // 2. Start A -> Stop A while A is shutting down, while Start B is waiting on the session gate
        let stop_a2 = Arc::new(AtomicBool::new(false));
        let stop_b2 = Arc::new(AtomicBool::new(false));
        let a_running_barrier = Arc::new(Barrier::new(2));
        let a_allow_finish_barrier = Arc::new(Barrier::new(2));

        let stop_a2_thread = stop_a2.clone();
        let a_run_b = a_running_barrier.clone();
        let a_fin_b = a_allow_finish_barrier.clone();
        let ctx_a2 = make_ctx("/sys/pc88_a", "/save/pc88_a");

        let handle_a = std::thread::spawn(move || {
            let guard = Pc88SessionGuard::acquire(&stop_a2_thread).unwrap();
            assert!(guard.install_bridge(ctx_a2, &stop_a2_thread));

            let mut sys_ptr: *const c_char = std::ptr::null();
            let mut save_ptr: *const c_char = std::ptr::null();
            unsafe {
                assert!(bridge_environment_cb(
                    RETRO_ENVIRONMENT_GET_SYSTEM_DIRECTORY,
                    (&mut sys_ptr as *mut *const c_char).cast(),
                ));
                assert!(bridge_environment_cb(
                    RETRO_ENVIRONMENT_GET_SAVE_DIRECTORY,
                    (&mut save_ptr as *mut *const c_char).cast(),
                ));
            }
            a_run_b.wait();
            a_fin_b.wait();

            guard.mark_stopping();
            let sys_str = unsafe { CStr::from_ptr(sys_ptr).to_str().unwrap().to_string() };
            let save_str = unsafe { CStr::from_ptr(save_ptr).to_str().unwrap().to_string() };
            assert_eq!(sys_str, "/sys/pc88_a");
            assert_eq!(save_str, "/save/pc88_a");
            drop(guard);
        });

        a_running_barrier.wait();
        stop_a2.store(true, Ordering::SeqCst);

        let stop_b2_thread = stop_b2.clone();
        let ctx_b2 = make_ctx("/sys/pc88_b", "/save/pc88_b");
        let handle_b = std::thread::spawn(move || {
            let guard = Pc88SessionGuard::acquire(&stop_b2_thread).unwrap();
            assert!(guard.install_bridge(ctx_b2, &stop_b2_thread));
            let mut sys_ptr: *const c_char = std::ptr::null();
            unsafe {
                assert!(bridge_environment_cb(
                    RETRO_ENVIRONMENT_GET_SYSTEM_DIRECTORY,
                    (&mut sys_ptr as *mut *const c_char).cast(),
                ));
                let sys_str = CStr::from_ptr(sys_ptr).to_str().unwrap();
                assert_eq!(sys_str, "/sys/pc88_b");
            }
            drop(guard);
        });

        std::thread::sleep(Duration::from_millis(25));
        a_allow_finish_barrier.wait();

        handle_a.join().unwrap();
        handle_b.join().unwrap();
        assert_eq!(pc88_lifecycle_state(), EmulatorLifecycleState::Idle);
        assert!(ACTIVE_PC88_BRIDGE.lock().unwrap().is_none());
    }

    #[test]
    fn test_pc88_lock_free_input_latch_and_rtrb_audio_batch() {
        let input_state = Arc::new(Mutex::new(Pc98InputState::default()));
        {
            let mut inp = input_state.lock().unwrap();
            inp.joypad_buttons = 1 << 0;
            inp.analog_axes[0][0] = -12_345;
            inp.keys[crate::pc98::input::RETROK_RETURN as usize] = true;
            inp.pulse_key(crate::pc98::KeyPulse {
                retro_key: RETROK_F12,
                frames: 1,
            });
            inp.mouse_dx = 32;
            inp.mouse_dy = -16;
            inp.mouse_middle = true;
        }

        let (prod, cons) = RingBuffer::<f32>::new(PC88_AUDIO_RING_CAPACITY);
        let volume_bits = Arc::new(AtomicU32::new(0.5f32.to_bits()));
        let stop = Arc::new(AtomicBool::new(false));
        let flush = Arc::new(AtomicBool::new(false));
        let mut source = Pc88AudioSource::new(
            cons,
            Arc::clone(&volume_bits),
            Arc::clone(&stop),
            Arc::clone(&flush),
        );
        assert_eq!(source.current_frame_len(), None);

        let rt_cell = UnsafeCell::new(Pc88RealtimeState {
            input_state: Arc::clone(&input_state),
            latched_input: Pc88LatchedInputState::default(),
            audio_producer: Some(prod),
            peak_amplitude: Arc::new(AtomicU64::new(0)),
            audio_latency_ms: Arc::new(AtomicU64::new(0)),
            replay_audio: Arc::new(crate::replay::AudioTap::default()),
            seek_mixer: FloppySeekMixer::new(false, 0),
            rumble_seek_frames: 0,
            resampler: ContinuousStereoResampler::new(crate::pc98::libretro::ResampleRatePair {
                in_rate: PC88_AUDIO_SAMPLE_RATE,
                out_rate: PC88_REPLAY_SAMPLE_RATE,
            }),
        });

        // Hold ACTIVE_PC88_BRIDGE locked while running callbacks inside Pc88RetroRunScopeGuard
        // to prove zero global bridge mutex locks occur on the real-time path.
        let _bridge_lock = ACTIVE_PC88_BRIDGE.lock().unwrap();
        {
            let _run_guard = Pc88RetroRunScopeGuard::enter(&rt_cell);
            unsafe {
                bridge_input_poll_cb();

                // Joypad button 0 + pulsed F12 mapped to Joypad Select (id 2)
                assert_eq!(bridge_input_state_cb(0, RETRO_DEVICE_JOYPAD, 0, 0), 1);
                assert_eq!(
                    bridge_input_state_cb(0, RETRO_DEVICE_JOYPAD, 0, RETRO_DEVICE_ID_JOYPAD_SELECT),
                    1
                );
                assert_eq!(
                    bridge_input_state_cb(0, crate::pc98::input::RETRO_DEVICE_ANALOG, 0, 0),
                    -12_345
                );
                assert_eq!(
                    bridge_input_state_cb(
                        0,
                        RETRO_DEVICE_KEYBOARD,
                        0,
                        crate::pc98::input::RETROK_RETURN
                    ),
                    1
                );
                assert_eq!(
                    bridge_input_state_cb(0, RETRO_DEVICE_MOUSE, 0, RETRO_DEVICE_ID_MOUSE_X),
                    32
                );
                assert_eq!(
                    bridge_input_state_cb(0, RETRO_DEVICE_MOUSE, 0, RETRO_DEVICE_ID_MOUSE_Y),
                    -16
                );
                assert_eq!(
                    bridge_input_state_cb(0, RETRO_DEVICE_MOUSE, 0, RETRO_DEVICE_ID_MOUSE_MIDDLE),
                    1
                );

                // Push 300 stereo frames (600 samples > 512 batch size)
                let raw = vec![16_384i16; 600];
                assert_eq!(bridge_audio_sample_batch_cb(raw.as_ptr(), 300), 300);
            }
        }
        assert!(CURRENT_INPUT_LATCH.with(|c| c.get().is_null()));
        assert!(CURRENT_PC88_REALTIME_STATE.with(|c| c.get().is_null()));
        drop(_bridge_lock);

        for _ in 0..600 {
            let s = source.next().unwrap();
            assert!((s - 0.25).abs() < 1e-5, "unexpected scaled sample {s}");
        }

        stop.store(true, Ordering::Relaxed);
        assert_eq!(source.next(), None);
    }

    #[test]
    fn test_pc88_frame_pacing_no_drift_on_overshoot_and_resync_on_lag() {
        let base = Instant::now();
        let frame_interval = Duration::from_micros(16_683);
        let mut deadline = base + frame_interval;

        // 1. Frame finishes 4ms early: sleeps 4ms and advances deadline by exact frame_interval.
        let (sleep_dur, d1) = advance_frame_deadline(
            deadline,
            deadline - Duration::from_millis(4),
            frame_interval,
        );
        assert_eq!(sleep_dur, Some(Duration::from_millis(4)));
        assert_eq!(d1, base + frame_interval * 2);
        deadline = d1;

        // 2. OS sleep overshoots by 250us: does NOT reset to `now + frame_interval` (zero drift!).
        let overshoot_now = deadline + Duration::from_micros(250);
        let (sleep_dur, d2) = advance_frame_deadline(deadline, overshoot_now, frame_interval);
        assert_eq!(sleep_dur, None);
        assert_eq!(d2, base + frame_interval * 3);
        deadline = d2;

        // 3. Up to 4 * frame_interval behind still catches up without phase drift.
        let catchup_now = deadline + frame_interval * 4;
        let (sleep_dur, d3) = advance_frame_deadline(deadline, catchup_now, frame_interval);
        assert_eq!(sleep_dur, None);
        assert_eq!(d3, base + frame_interval * 4);
        deadline = d3;

        // 4. Severe stall (> 4 * frame_interval) resyncs cleanly to `now + frame_interval`.
        let lag_now = deadline + frame_interval * 4 + Duration::from_micros(1);
        let (sleep_dur, d4) = advance_frame_deadline(deadline, lag_now, frame_interval);
        assert_eq!(sleep_dur, None);
        assert_eq!(d4, lag_now + frame_interval);
    }
}
