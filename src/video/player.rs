use crate::video::decoder::{normalize_decoded_video_frame, VideoFrameNormalizer};
use crate::video::hwdec::VideoDecoderSession;
use crate::video::types::RawFrame;
use anyhow::{Context, Result};
use rodio::{Sink, Source};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const AUDIO_OUTPUT_RATE: u32 = 48000;
const AUDIO_REFILL_MAX_FRAMES: usize = 512;
const AUDIO_GEN_CHECK_INTERVAL_SAMPLES: u32 = 64;
const AUDIO_PTS_UPDATE_SAMPLES: u64 = 32;

static DEFAULT_VIDEO_HWDEC: AtomicBool = AtomicBool::new(true);

pub fn set_default_video_hwdec(enabled: bool) {
    DEFAULT_VIDEO_HWDEC.store(enabled, Ordering::Relaxed);
}

pub fn default_video_hwdec() -> bool {
    DEFAULT_VIDEO_HWDEC.load(Ordering::Relaxed)
}

pub(crate) fn create_audio_resampler(
    format: ffmpeg_next::format::Sample,
    layout: ffmpeg_next::ChannelLayout,
    rate: u32,
) -> Option<ffmpeg_next::software::resampling::context::Context> {
    ffmpeg_next::software::resampling::context::Context::get(
        format,
        layout,
        rate,
        ffmpeg_next::format::Sample::F32(ffmpeg_next::format::sample::Type::Packed),
        ffmpeg_next::ChannelLayout::STEREO,
        AUDIO_OUTPUT_RATE,
    )
    .ok()
}

/// Resamples one decoded frame into a reusable 48 kHz packed stereo `f32` `Audio` buffer,
/// reallocating only when the required output sample capacity grows.
pub(crate) fn resample_audio_frame_into(
    rsm: &mut ffmpeg_next::software::resampling::context::Context,
    input: &ffmpeg_next::frame::Audio,
    output: &mut ffmpeg_next::frame::Audio,
    output_capacity: &mut usize,
) -> bool {
    let in_rate = i64::from(if input.rate() > 0 {
        input.rate()
    } else {
        rsm.input().rate
    })
    .max(1);
    let pending = rsm.delay().map(|d| d.output).unwrap_or(0).max(0);
    let converted = (input.samples() as i64 * i64::from(AUDIO_OUTPUT_RATE) + in_rate - 1) / in_rate;
    let needed_capacity = (pending + converted + 256) as usize;

    if unsafe { output.is_empty() } || *output_capacity < needed_capacity {
        let alloc_capacity = needed_capacity.max(2048);
        *output = ffmpeg_next::frame::Audio::new(
            ffmpeg_next::format::Sample::F32(ffmpeg_next::format::sample::Type::Packed),
            alloc_capacity,
            ffmpeg_next::ChannelLayout::STEREO,
        );
        *output_capacity = alloc_capacity;
    } else {
        output.set_samples(*output_capacity);
        unsafe {
            (*output.as_mut_ptr()).linesize[0] = (*output_capacity
                * usize::from(AUDIO_OUTPUT_CHANNELS)
                * std::mem::size_of::<f32>())
                as libc::c_int;
        }
    }

    rsm.run(input, output).is_ok()
}

/// Resamples one decoded frame to 48 kHz packed stereo f32.
///
/// `Context::run` with an empty output frame allocates only `input.samples()` of
/// capacity. When upsampling (e.g. 44.1 kHz -> 48 kHz) swr then can't emit everything
/// it produced and silently buffers the rest, so the backlog grows by ~81 ms for every
/// second of 44.1 kHz audio. That delays all audio relative to its PTS and carries stale
/// audio across seeks. Allocating room for the pending delay plus the converted input
/// lets swr drain completely on every call.
#[cfg(test)]
pub(crate) fn resample_audio_frame(
    rsm: &mut ffmpeg_next::software::resampling::context::Context,
    input: &ffmpeg_next::frame::Audio,
) -> Option<ffmpeg_next::frame::Audio> {
    let mut output = ffmpeg_next::frame::Audio::empty();
    let mut cap = 0usize;
    if resample_audio_frame_into(rsm, input, &mut output, &mut cap) {
        Some(output)
    } else {
        None
    }
}

/// Flushes any remaining delayed samples buffered inside the `SwrContext` at EOF.
pub(crate) fn flush_audio_resampler(
    rsm: &mut ffmpeg_next::software::resampling::context::Context,
) -> Option<ffmpeg_next::frame::Audio> {
    let pending = rsm.delay().map(|d| d.output).unwrap_or(0).max(0);
    let capacity = (pending + 256) as usize;
    let mut output = ffmpeg_next::frame::Audio::new(
        ffmpeg_next::format::Sample::F32(ffmpeg_next::format::sample::Type::Packed),
        capacity,
        ffmpeg_next::ChannelLayout::STEREO,
    );
    rsm.flush(&mut output).ok()?;
    if output.samples() > 0 {
        Some(output)
    } else {
        None
    }
}

const AUDIO_OUTPUT_CHANNELS: u16 = 2;
const MAX_VIDEO_BUFFER_FRAMES: usize = 32;
const MAX_CONSECUTIVE_PACKET_READ_ERRORS: u32 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PacketReadErrorAction {
    DrainAndEof,
    RetryTransient,
    AbortDemux,
}

pub(crate) fn classify_packet_read_error(
    err: &ffmpeg_next::Error,
    consecutive_errors: &mut u32,
) -> PacketReadErrorAction {
    match err {
        ffmpeg_next::Error::Eof => PacketReadErrorAction::DrainAndEof,
        ffmpeg_next::Error::Other { errno } if *errno == libc::EAGAIN => {
            PacketReadErrorAction::RetryTransient
        }
        _ => {
            *consecutive_errors = consecutive_errors.saturating_add(1);
            if *consecutive_errors >= MAX_CONSECUTIVE_PACKET_READ_ERRORS {
                PacketReadErrorAction::AbortDemux
            } else {
                PacketReadErrorAction::RetryTransient
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SeekTarget {
    pub target_us: i64,
    pub stream_index: i32,
    pub time_base: ffmpeg_next::Rational,
}

pub(crate) fn apply_seek_if_supported<F>(target: SeekTarget, mut seek_fn: F) -> bool
where
    F: FnMut(i32, i64) -> i32,
{
    if seek_fn(-1, target.target_us) >= 0 {
        return true;
    }
    let target_ts = unsafe {
        ffmpeg_next::sys::av_rescale_q(
            target.target_us,
            ffmpeg_next::Rational(1, 1_000_000).into(),
            target.time_base.into(),
        )
    };
    seek_fn(target.stream_index, target_ts) >= 0
}

/// Formats a time in seconds to "MM:SS" or "HH:MM:SS".
pub fn format_time(seconds: f64) -> String {
    if seconds.is_nan() || seconds <= 0.0 {
        return "00:00".to_string();
    }
    let total_secs = seconds.round() as u64;
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        format!("{:02}:{:02}:{:02}", hours, minutes, secs)
    } else {
        format!("{:02}:{:02}", minutes, secs)
    }
}

/// Formats a time in seconds with context of total duration (includes HH if duration >= 3600).
pub fn format_time_with_duration(seconds: f64, duration_seconds: f64) -> String {
    let show_hours = duration_seconds >= 3600.0;
    if seconds.is_nan() || seconds <= 0.0 {
        return if show_hours {
            "00:00:00".to_string()
        } else {
            "00:00".to_string()
        };
    }
    let total_secs = seconds.round() as u64;
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    if show_hours || hours > 0 {
        format!("{:02}:{:02}:{:02}", hours, minutes, secs)
    } else {
        format!("{:02}:{:02}", minutes, secs)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PlayerCommand {
    Play,
    Pause,
    TogglePause,
    Seek(f64),
    Stop,
    SetVolume(f32),
}

#[derive(Debug, Clone)]
enum DemuxCommand {
    Seek {
        target_us: i64,
        ack: crossbeam_channel::Sender<bool>,
    },
    Stop,
}

#[derive(Debug, Clone)]
pub enum PlayerEvent {
    Started {
        width: u32,
        height: u32,
        duration_secs: f64,
        framerate: f64,
    },
    Eof,
    Failed(String),
    Stopped,
}

pub struct VideoFileConfig {
    pub file_path: PathBuf,
    pub scaler_filter: Arc<AtomicU8>,
    pub color_range: Arc<AtomicU8>,
    pub stop_requested: Arc<AtomicBool>,
    pub request_repaint: Arc<dyn Fn() + Send + Sync>,
    pub peak_amplitude: Arc<AtomicU64>,
    pub audio_latency_ms: Arc<AtomicU64>,
    pub replay_audio: Arc<crate::replay::AudioTap>,
    pub master_volume: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SeekGeneration(pub u64);

#[derive(Debug, Clone, Copy)]
pub(crate) struct AudioDrainQuery {
    pub generation: SeekGeneration,
    pub sink_active: bool,
    pub fallback_clock_us: i64,
}

pub(crate) struct SharedAudioQueue {
    samples: VecDeque<f32>,
    /// PTS in microseconds of the sample currently at the front of `samples`.
    head_pts_us: i64,
    /// Total samples played since last seek / PTS sync.
    samples_consumed: u64,
    /// Generation token for the queue to discard stale samples across seeks.
    generation: u64,
}

impl SharedAudioQueue {
    fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(AUDIO_OUTPUT_RATE as usize * 2),
            head_pts_us: 0,
            samples_consumed: 0,
            generation: 0,
        }
    }

    fn clear(&mut self, new_pts_us: i64, generation: SeekGeneration) {
        self.samples.clear();
        self.head_pts_us = new_pts_us;
        self.samples_consumed = 0;
        self.generation = generation.0;
    }

    pub(crate) fn end_pts_us(&self) -> i64 {
        let channels = AUDIO_OUTPUT_CHANNELS as u64;
        let total_samples = self.samples_consumed + self.samples.len() as u64;
        let total_frames = total_samples / channels;
        let elapsed_us = (total_frames as f64 / AUDIO_OUTPUT_RATE as f64 * 1_000_000.0) as i64;
        self.head_pts_us + elapsed_us
    }

    pub(crate) fn has_unplayed_audio(&mut self, query: AudioDrainQuery) -> bool {
        if self.generation < query.generation.0 {
            self.samples.clear();
            self.generation = query.generation.0;
            return false;
        }
        if self.samples.is_empty() {
            return false;
        }
        if query.sink_active || query.fallback_clock_us < self.end_pts_us() {
            true
        } else {
            self.samples.clear();
            false
        }
    }
}

pub(crate) struct VideoDecodeConfig {
    pub time_base: ffmpeg_next::Rational,
    pub frame_interval_us: i64,
    pub color_range: Arc<AtomicU8>,
    pub replay_rate: crate::replay::config::Rate,
    pub initial_scaler_filter: u8,
}

type VideoFrameQueue = Arc<Mutex<VecDeque<(i64, Arc<RawFrame>, u64)>>>;

struct VideoFramePacker {
    normalizer: VideoFrameNormalizer,
    color_range: Arc<AtomicU8>,
    replay_rate: crate::replay::config::Rate,
}

impl VideoFramePacker {
    fn pack(
        &mut self,
        frame: &ffmpeg_next::frame::Video,
        desired_scaler_filter: u8,
    ) -> Option<Arc<RawFrame>> {
        let packed =
            normalize_decoded_video_frame(frame, &mut self.normalizer, desired_scaler_filter)
                .ok()
                .flatten()?;
        let range_val = self.color_range.load(Ordering::Relaxed);
        Some(Arc::new(RawFrame {
            captured_at: crate::replay::now_us(),
            rate: self.replay_rate,
            width: packed.width,
            height: packed.height,
            data: packed.data,
            format: packed.format,
            color_range: crate::video::types::ColorRange::from_u8(range_val),
        }))
    }
}

pub(crate) struct VideoDecodePipeline {
    decoder: VideoDecoderSession,
    packer: VideoFramePacker,
    decoded: ffmpeg_next::frame::Video,
    time_base: ffmpeg_next::Rational,
    frame_interval_us: i64,
    fallback_pts_us: i64,
    pending_seek_target_us: Option<i64>,
    last_preroll_frame: Option<(i64, ffmpeg_next::frame::Video)>,
    video_queue: VideoFrameQueue,
}

impl VideoDecodePipeline {
    pub(crate) fn new(
        decoder: VideoDecoderSession,
        video_queue: VideoFrameQueue,
        config: VideoDecodeConfig,
    ) -> Self {
        Self {
            decoder,
            packer: VideoFramePacker {
                normalizer: VideoFrameNormalizer::new(config.initial_scaler_filter),
                color_range: config.color_range,
                replay_rate: config.replay_rate,
            },
            decoded: ffmpeg_next::frame::Video::empty(),
            time_base: config.time_base,
            frame_interval_us: config.frame_interval_us,
            fallback_pts_us: 0,
            pending_seek_target_us: None,
            last_preroll_frame: None,
            video_queue,
        }
    }

    pub(crate) fn send_packet(
        &mut self,
        packet: &ffmpeg_next::Packet,
    ) -> Result<(), ffmpeg_next::Error> {
        self.decoder.send_packet(packet)
    }

    fn flush_decoder(&mut self) {
        self.decoder.flush();
    }

    fn resolve_frame_pts(&mut self) -> i64 {
        let frame_pts = self
            .decoded
            .pts()
            .map(|pts| unsafe {
                ffmpeg_next::sys::av_rescale_q(
                    pts,
                    self.time_base.into(),
                    ffmpeg_next::Rational(1, 1_000_000).into(),
                )
            })
            .unwrap_or_else(|| {
                self.fallback_pts_us += self.frame_interval_us;
                self.fallback_pts_us
            });
        self.fallback_pts_us = frame_pts;
        frame_pts
    }

    fn stash_preroll_frame(&mut self, frame_pts: i64) {
        // Preroll: move frame buffer ref in O(1) without cloning/copying pixel planes
        if let Some((ref mut prev_pts, ref mut prev_frame)) = self.last_preroll_frame {
            unsafe {
                ffmpeg_next::sys::av_frame_unref(prev_frame.as_mut_ptr());
                ffmpeg_next::sys::av_frame_move_ref(
                    prev_frame.as_mut_ptr(),
                    self.decoded.as_mut_ptr(),
                );
            }
            *prev_pts = frame_pts;
            return;
        }
        let mut slot = ffmpeg_next::frame::Video::empty();
        unsafe {
            ffmpeg_next::sys::av_frame_move_ref(slot.as_mut_ptr(), self.decoded.as_mut_ptr());
        }
        self.last_preroll_frame = Some((frame_pts, slot));
    }

    fn should_skip_for_seek_preroll(&mut self, frame_pts: i64) -> bool {
        let Some(target) = self.pending_seek_target_us else {
            return false;
        };
        if frame_pts < target {
            self.stash_preroll_frame(frame_pts);
            return true;
        }
        self.pending_seek_target_us = None;
        self.last_preroll_frame = None;
        false
    }

    fn enqueue_packed_frame(&self, pts: i64, raw_frame: Arc<RawFrame>, gen: SeekGeneration) {
        if let Ok(mut vq) = self.video_queue.lock() {
            vq.push_back((pts, raw_frame, gen.0));
        }
    }

    pub(crate) fn receive_and_enqueue(&mut self, desired_scaler_filter: u8, gen: SeekGeneration) {
        while matches!(
            self.decoder.receive_decoded_frame(&mut self.decoded),
            Ok(true)
        ) {
            let frame_pts = self.resolve_frame_pts();
            if self.should_skip_for_seek_preroll(frame_pts) {
                continue;
            }
            if let Some(raw_frame) = self.packer.pack(&self.decoded, desired_scaler_filter) {
                self.enqueue_packed_frame(frame_pts, raw_frame, gen);
            }
        }
    }

    /// Drains delayed frames on EOF and flushes any held preroll frame.
    /// Returns `true` if a held preroll frame was flushed.
    pub(crate) fn drain_eof(&mut self, desired_scaler_filter: u8, gen: SeekGeneration) -> bool {
        let _ = self.decoder.send_eof();
        self.receive_and_enqueue(desired_scaler_filter, gen);
        let Some((pts, frame)) = self.last_preroll_frame.take() else {
            return false;
        };
        self.pending_seek_target_us = None;
        if let Some(raw_frame) = self.packer.pack(&frame, desired_scaler_filter) {
            self.enqueue_packed_frame(pts, raw_frame, gen);
        }
        true
    }
}

struct AudioFrameSpan {
    pts_us: i64,
    end_us: i64,
}

struct AudioEnqueueState {
    fallback_pts_us: i64,
    pending_seek_target_us: Option<i64>,
    audio_queue: Arc<Mutex<SharedAudioQueue>>,
}

impl AudioEnqueueState {
    fn push_samples_to_queue(&self, samples: &[f32], head_pts_us: i64, gen: SeekGeneration) {
        if samples.is_empty() {
            return;
        }
        let Ok(mut q) = self.audio_queue.lock() else {
            return;
        };
        if q.generation != gen.0 {
            return;
        }
        if q.samples.is_empty() {
            q.head_pts_us = head_pts_us;
            q.samples_consumed = 0;
        }
        q.samples.extend(samples);
    }

    fn trim_audio_for_seek<'a>(
        &mut self,
        slice: &'a [f32],
        span: AudioFrameSpan,
    ) -> Option<(&'a [f32], i64)> {
        let Some(target) = self.pending_seek_target_us else {
            return Some((slice, span.pts_us));
        };
        if span.end_us <= target {
            return None;
        }
        self.pending_seek_target_us = None;
        if span.pts_us < target {
            let skip_us = target - span.pts_us;
            let skip_frames =
                (skip_us as f64 / 1_000_000.0 * AUDIO_OUTPUT_RATE as f64).round() as usize;
            let skip_samples = (skip_frames * AUDIO_OUTPUT_CHANNELS as usize).min(slice.len());
            return Some((&slice[skip_samples..], target));
        }
        Some((slice, span.pts_us))
    }

    fn enqueue_resampled(
        &mut self,
        resampled_frame: &ffmpeg_next::frame::Audio,
        pts_us: Option<i64>,
        gen: SeekGeneration,
    ) {
        let samples_count = resampled_frame.samples();
        if samples_count == 0 {
            return;
        }
        let slice = resampled_frame.plane::<f32>(0);
        let pts_us = pts_us.unwrap_or(self.fallback_pts_us);
        let duration_us = (samples_count as f64 / AUDIO_OUTPUT_RATE as f64 * 1_000_000.0) as i64;
        let end_us = pts_us + duration_us;
        self.fallback_pts_us = end_us;

        if let Some((samples, head_pts_us)) =
            self.trim_audio_for_seek(slice, AudioFrameSpan { pts_us, end_us })
        {
            self.push_samples_to_queue(samples, head_pts_us, gen);
        }
    }
}

struct AudioDecodePipeline {
    stream_index: usize,
    decoder: ffmpeg_next::decoder::Audio,
    resampler: ffmpeg_next::software::resampling::context::Context,
    decoded: ffmpeg_next::frame::Audio,
    resampled: ffmpeg_next::frame::Audio,
    resampled_capacity: usize,
    time_base: ffmpeg_next::Rational,
    resampler_needs_reset: bool,
    enqueue: AudioEnqueueState,
}

impl AudioDecodePipeline {
    fn open_from_input(
        ictx: &ffmpeg_next::format::context::Input,
        audio_queue: Arc<Mutex<SharedAudioQueue>>,
    ) -> Option<Self> {
        let stream = ictx.streams().best(ffmpeg_next::media::Type::Audio)?;
        let stream_index = stream.index();
        let time_base = stream.time_base();
        let decoder =
            match ffmpeg_next::codec::context::Context::from_parameters(stream.parameters())
                .and_then(|c| c.decoder().audio())
            {
                Ok(decoder) => decoder,
                Err(e) => {
                    tracing::warn!("Failed to open audio stream: {}", e);
                    return None;
                }
            };
        let ch_layout = if decoder.channel_layout().is_empty() {
            ffmpeg_next::ChannelLayout::default(decoder.channels().max(1) as i32)
        } else {
            decoder.channel_layout()
        };
        let resampler = create_audio_resampler(decoder.format(), ch_layout, decoder.rate())?;
        Some(Self {
            stream_index,
            decoder,
            resampler,
            decoded: ffmpeg_next::frame::Audio::empty(),
            resampled: ffmpeg_next::frame::Audio::empty(),
            resampled_capacity: 0,
            time_base,
            resampler_needs_reset: false,
            enqueue: AudioEnqueueState {
                fallback_pts_us: 0,
                pending_seek_target_us: None,
                audio_queue,
            },
        })
    }

    fn flush_decoder(&mut self) {
        self.decoder.flush();
        self.resampler_needs_reset = true;
    }

    fn reset_resampler_if_needed(&mut self) {
        if !self.resampler_needs_reset {
            return;
        }
        self.resampler_needs_reset = false;
        let layout = if self.decoded.channel_layout().is_empty() {
            ffmpeg_next::ChannelLayout::default(self.decoded.channels().max(1) as i32)
        } else {
            self.decoded.channel_layout()
        };
        let rate = if self.decoded.rate() > 0 {
            self.decoded.rate()
        } else {
            self.resampler.input().rate
        };
        if let Some(fresh) = create_audio_resampler(self.decoded.format(), layout, rate) {
            self.resampler = fresh;
        }
    }

    fn receive_and_enqueue(&mut self, gen: SeekGeneration) {
        while self.decoder.receive_frame(&mut self.decoded).is_ok() {
            self.reset_resampler_if_needed();
            let resampled_ok = resample_audio_frame_into(
                &mut self.resampler,
                &self.decoded,
                &mut self.resampled,
                &mut self.resampled_capacity,
            );
            if !resampled_ok {
                continue;
            }
            let pts_us = self.decoded.pts().map(|pts| unsafe {
                ffmpeg_next::sys::av_rescale_q(
                    pts,
                    self.time_base.into(),
                    ffmpeg_next::Rational(1, 1_000_000).into(),
                )
            });
            self.enqueue.enqueue_resampled(&self.resampled, pts_us, gen);
        }
    }

    fn drain_eof(&mut self, gen: SeekGeneration) {
        let _ = self.decoder.send_eof();
        self.receive_and_enqueue(gen);
        while let Some(flushed_frame) = flush_audio_resampler(&mut self.resampler) {
            self.enqueue.enqueue_resampled(&flushed_frame, None, gen);
        }
    }
}

struct AudioSourceShared {
    queue: Arc<Mutex<SharedAudioQueue>>,
    current_pts_shared: Arc<AtomicI64>,
    seek_generation: Arc<AtomicU64>,
    peak_amplitude: Arc<AtomicU64>,
    audio_latency_ms: Arc<AtomicU64>,
    replay_audio: Arc<crate::replay::AudioTap>,
}

struct VideoFileAudioSource {
    shared: AudioSourceShared,
    local_batch: Vec<f32>,
    read_buf: VecDeque<f32>,
    local_gen: u64,
    gen_check_countdown: u32,
    buf_head_pts_us: i64,
    buf_base_consumed_samples: u64,
    buf_samples_popped: u64,
    buf_is_real_audio: bool,
}

impl VideoFileAudioSource {
    fn new(shared: AudioSourceShared) -> Self {
        Self {
            shared,
            local_batch: Vec::with_capacity(512),
            read_buf: VecDeque::with_capacity(
                AUDIO_REFILL_MAX_FRAMES * AUDIO_OUTPUT_CHANNELS as usize,
            ),
            local_gen: 0,
            gen_check_countdown: 0,
            buf_head_pts_us: 0,
            buf_base_consumed_samples: 0,
            buf_samples_popped: 0,
            buf_is_real_audio: false,
        }
    }

    fn sync_generation_if_due(&mut self) {
        if self.read_buf.is_empty() || self.gen_check_countdown == 0 {
            self.gen_check_countdown = AUDIO_GEN_CHECK_INTERVAL_SAMPLES;
            let current_gen = self.shared.seek_generation.load(Ordering::Acquire);
            if self.local_gen != current_gen {
                self.read_buf.clear();
                self.buf_samples_popped = 0;
                self.buf_is_real_audio = false;
                self.local_gen = current_gen;
            }
        }
        self.gen_check_countdown = self.gen_check_countdown.saturating_sub(1);
    }

    fn drain_queue_into_read_buf(&mut self, q: &mut SharedAudioQueue) {
        if q.generation < self.local_gen {
            q.samples.clear();
            q.generation = self.local_gen;
        } else if q.generation > self.local_gen {
            self.local_gen = q.generation;
        }

        let channels = AUDIO_OUTPUT_CHANNELS as usize;
        let count = (q.samples.len() / channels).min(AUDIO_REFILL_MAX_FRAMES) * channels;
        if q.generation == self.local_gen && count > 0 {
            self.buf_head_pts_us = q.head_pts_us;
            self.buf_base_consumed_samples = q.samples_consumed;
            self.read_buf.extend(q.samples.drain(..count));
            q.samples_consumed += count as u64;
            self.buf_is_real_audio = true;
        }
    }

    fn ensure_read_buf_populated(&mut self) {
        if !self.read_buf.is_empty() {
            return;
        }
        self.buf_samples_popped = 0;
        self.buf_is_real_audio = false;
        let queue = Arc::clone(&self.shared.queue);
        if let Ok(mut q) = queue.try_lock() {
            self.drain_queue_into_read_buf(&mut q);
        }
        if self.read_buf.is_empty() {
            self.read_buf
                .extend(std::iter::repeat_n(0.0f32, AUDIO_OUTPUT_CHANNELS as usize));
        }
    }

    fn update_playback_pts(&mut self) {
        if !self.buf_is_real_audio {
            return;
        }
        self.buf_samples_popped += 1;
        if !self
            .buf_samples_popped
            .is_multiple_of(AUDIO_PTS_UPDATE_SAMPLES)
            && !self.read_buf.is_empty()
        {
            return;
        }
        let played_samples = self.buf_base_consumed_samples + self.buf_samples_popped;
        let played_frames = played_samples / AUDIO_OUTPUT_CHANNELS as u64;
        let elapsed_us = (played_frames as f64 / AUDIO_OUTPUT_RATE as f64 * 1_000_000.0) as i64;
        let current_pts = self.buf_head_pts_us + elapsed_us;
        self.shared
            .current_pts_shared
            .store(current_pts, Ordering::Relaxed);
    }

    fn flush_meter_and_replay_batch(&mut self) {
        let max_abs = self
            .local_batch
            .iter()
            .fold(0.0f32, |acc, &sample| acc.max(sample.abs()));
        let peak_bits = (max_abs * 1000.0) as u64;
        self.shared
            .peak_amplitude
            .fetch_max(peak_bits, Ordering::Relaxed);
        self.shared.audio_latency_ms.store(25, Ordering::Relaxed);

        let audio_fmt = crate::replay::AudioFormat {
            rate: AUDIO_OUTPUT_RATE,
            channels: AUDIO_OUTPUT_CHANNELS,
        };
        self.shared
            .replay_audio
            .observe_reactive(&self.local_batch, audio_fmt);
        if self.shared.replay_audio.is_enabled() {
            self.shared
                .replay_audio
                .submit(&self.local_batch, audio_fmt, crate::replay::now_us());
        }
        self.local_batch.clear();
    }
}

impl Iterator for VideoFileAudioSource {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        self.sync_generation_if_due();
        self.ensure_read_buf_populated();

        let sample = self.read_buf.pop_front().unwrap_or(0.0);
        self.update_playback_pts();
        self.local_batch.push(sample);
        if self.local_batch.len() >= 512 {
            self.flush_meter_and_replay_batch();
        }
        Some(sample)
    }
}

impl Source for VideoFileAudioSource {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> u16 {
        AUDIO_OUTPUT_CHANNELS
    }

    fn sample_rate(&self) -> u32 {
        AUDIO_OUTPUT_RATE
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

struct MonotonicClock {
    base_pts_us: i64,
    start_instant: Option<Instant>,
}

impl MonotonicClock {
    fn new(base_pts_us: i64) -> Self {
        Self {
            base_pts_us,
            start_instant: Some(Instant::now()),
        }
    }

    fn now_pts_us(&self) -> i64 {
        if let Some(start) = self.start_instant {
            self.base_pts_us + start.elapsed().as_micros() as i64
        } else {
            self.base_pts_us
        }
    }

    fn pause(&mut self) {
        self.base_pts_us = self.now_pts_us();
        self.start_instant = None;
    }

    fn resume(&mut self) {
        if self.start_instant.is_none() {
            self.start_instant = Some(Instant::now());
        }
    }

    fn seek(&mut self, target_us: i64) {
        self.base_pts_us = target_us;
        if self.start_instant.is_some() {
            self.start_instant = Some(Instant::now());
        }
    }
}

struct StreamDurationInfo {
    container_duration: i64,
    stream_duration: i64,
    time_base: ffmpeg_next::Rational,
}

fn compute_duration_secs(info: StreamDurationInfo) -> f64 {
    let duration_us = if info.container_duration > 0 {
        info.container_duration
    } else if info.stream_duration > 0 {
        unsafe {
            ffmpeg_next::sys::av_rescale_q(
                info.stream_duration,
                info.time_base.into(),
                ffmpeg_next::Rational(1, 1_000_000).into(),
            )
        }
    } else {
        0
    };
    duration_us as f64 / 1_000_000.0
}

fn stream_framerate(stream: &ffmpeg_next::Stream<'_>) -> f64 {
    let raw_rate = stream.avg_frame_rate();
    if raw_rate.numerator() > 0 && raw_rate.denominator() > 0 {
        raw_rate.numerator() as f64 / raw_rate.denominator() as f64
    } else {
        30.0
    }
}

/// Metadata extracted from a video file without starting full playback.
#[derive(Debug, Clone)]
pub struct VideoFileInfo {
    pub duration_secs: f64,
}

/// Probes a video file container and decoder parameters to determine duration and decodability.
pub fn probe_video_file(path: &Path) -> Result<VideoFileInfo> {
    ffmpeg_next::init().context("Failed to initialize FFmpeg")?;
    let ictx = ffmpeg_next::format::input(path)
        .with_context(|| format!("Failed to open video file at {:?}", path))?;
    let video_stream = ictx
        .streams()
        .best(ffmpeg_next::media::Type::Video)
        .context("Could not find video stream in file")?;
    let duration_secs = compute_duration_secs(StreamDurationInfo {
        container_duration: ictx.duration(),
        stream_duration: video_stream.duration(),
        time_base: video_stream.time_base(),
    });
    let _video_decoder =
        ffmpeg_next::codec::context::Context::from_parameters(video_stream.parameters())?
            .decoder()
            .video()
            .context("Failed to create video decoder")?;
    Ok(VideoFileInfo { duration_secs })
}

/// IPC channels and shared playback state handles passed to the video file player thread.
pub struct VideoFilePlaybackHandles {
    pub frame_sender: crossbeam_channel::Sender<Arc<RawFrame>>,
    pub status_sender: crossbeam_channel::Sender<PlayerEvent>,
    pub command_receiver: crossbeam_channel::Receiver<PlayerCommand>,
    pub position_us: Arc<AtomicI64>,
    pub is_paused_shared: Arc<AtomicBool>,
    pub is_eof_shared: Arc<AtomicBool>,
}

struct AudioOutputHandle {
    _guard: crate::devices::audio::SharedPlaybackGuard,
    sink: Sink,
}

fn initialize_audio_output(
    shared: AudioSourceShared,
    master_volume: f32,
) -> Option<AudioOutputHandle> {
    let (guard, stream_handle) = match crate::devices::audio::initialize_rodio_playback() {
        Ok(pair) => pair,
        Err(e) => {
            tracing::warn!("Failed to initialize audio playback: {}", e);
            return None;
        }
    };
    let sink = match Sink::try_new(&stream_handle) {
        Ok(sink) => sink,
        Err(e) => {
            tracing::warn!("Failed to create audio sink: {}", e);
            return None;
        }
    };
    sink.append(VideoFileAudioSource::new(shared));
    sink.set_volume(master_volume);
    sink.play();
    Some(AudioOutputHandle {
        _guard: guard,
        sink,
    })
}

struct OpenedMedia {
    ictx: ffmpeg_next::format::context::Input,
    video_stream_index: usize,
    video_time_base: ffmpeg_next::Rational,
    framerate: f64,
    replay_rate: crate::replay::config::Rate,
    duration_secs: f64,
    width: u32,
    height: u32,
    video_decoder: VideoDecoderSession,
}

fn open_media_for_playback(file_path: &Path, allow_hwdec: bool) -> Result<OpenedMedia> {
    let ictx = ffmpeg_next::format::input(file_path)
        .with_context(|| format!("Failed to open video file at {:?}", file_path))?;
    let video_stream = ictx
        .streams()
        .best(ffmpeg_next::media::Type::Video)
        .context("Could not find video stream in file")?;
    let video_stream_index = video_stream.index();
    let video_time_base = video_stream.time_base();
    let framerate = stream_framerate(&video_stream);
    let replay_rate = crate::replay::config::Rate::from_fps((framerate.round() as u32).max(1));
    let duration_secs = compute_duration_secs(StreamDurationInfo {
        container_duration: ictx.duration(),
        stream_duration: video_stream.duration(),
        time_base: video_time_base,
    });
    let video_decoder = VideoDecoderSession::open(video_stream.parameters(), allow_hwdec)
        .context("Failed to create video decoder")?;
    let width = video_decoder.width();
    let height = video_decoder.height();

    Ok(OpenedMedia {
        ictx,
        video_stream_index,
        video_time_base,
        framerate,
        replay_rate,
        duration_secs,
        width,
        height,
        video_decoder,
    })
}

enum DemuxControl {
    Continue,
    Stop,
}

struct DemuxerLoop {
    ictx: ffmpeg_next::format::context::Input,
    video_stream_index: usize,
    video: VideoDecodePipeline,
    audio: Option<AudioDecodePipeline>,
    audio_queue: Arc<Mutex<SharedAudioQueue>>,
    audio_clock_pts_us: Arc<AtomicI64>,
    is_demux_eof: Arc<AtomicBool>,
    demux_stop_flag: Arc<AtomicBool>,
    seek_generation: Arc<AtomicU64>,
    scaler_filter: Arc<AtomicU8>,
    is_paused_shared: Arc<AtomicBool>,
    demux_cmd_rx: crossbeam_channel::Receiver<DemuxCommand>,
    demux_eof: bool,
    consecutive_read_errors: u32,
}

impl DemuxerLoop {
    fn run(mut self) {
        while !self.demux_stop_flag.load(Ordering::Relaxed) {
            if matches!(self.drain_commands(), DemuxControl::Stop) {
                return;
            }
            if self.demux_stop_flag.load(Ordering::Relaxed) {
                break;
            }
            if self.should_throttle() || self.demux_eof {
                thread::sleep(Duration::from_millis(2));
                continue;
            }
            self.read_and_dispatch_packet();
        }
    }

    fn coalesce_seek_command(
        &self,
        mut target_us: i64,
        mut ack: crossbeam_channel::Sender<bool>,
    ) -> Option<(i64, crossbeam_channel::Sender<bool>)> {
        while let Ok(next) = self.demux_cmd_rx.try_recv() {
            match next {
                DemuxCommand::Seek {
                    target_us: newer_us,
                    ack: newer_ack,
                } => {
                    let _ = ack.send(false);
                    target_us = newer_us;
                    ack = newer_ack;
                }
                DemuxCommand::Stop => {
                    let _ = ack.send(false);
                    return None;
                }
            }
        }
        Some((target_us, ack))
    }

    fn try_seek_in_video_queue(&self, target_us: i64) -> bool {
        let Ok(mut vq) = self.video.video_queue.lock() else {
            return false;
        };
        let (Some((front_pts, _, _)), Some((back_pts, _, _))) = (vq.front(), vq.back()) else {
            return false;
        };
        if target_us < *front_pts || target_us > *back_pts {
            return false;
        }
        while vq.len() > 1
            && vq
                .front()
                .is_some_and(|(pts, _, _)| *pts + self.video.frame_interval_us <= target_us)
        {
            vq.pop_front();
        }
        true
    }

    fn complete_in_queue_seek(&mut self, target_us: i64) {
        let gen = SeekGeneration(self.seek_generation.fetch_add(1, Ordering::SeqCst) + 1);
        if let Ok(mut vq) = self.video.video_queue.lock() {
            for item in vq.iter_mut() {
                item.2 = gen.0;
            }
        }
        if let Ok(mut q) = self.audio_queue.lock() {
            q.clear(target_us, gen);
        }
        self.audio_clock_pts_us.store(target_us, Ordering::Relaxed);
        self.video.pending_seek_target_us = None;
        if let Some(ref mut audio) = self.audio {
            audio.enqueue.pending_seek_target_us = Some(target_us);
        }
    }

    fn seek_container_and_flush(&mut self, target_us: i64) -> bool {
        let target = SeekTarget {
            target_us,
            stream_index: self.video_stream_index as i32,
            time_base: self.video.time_base,
        };
        let seek_succeeded = apply_seek_if_supported(target, |stream_idx, ts| unsafe {
            ffmpeg_next::sys::av_seek_frame(
                self.ictx.as_mut_ptr(),
                stream_idx,
                ts,
                ffmpeg_next::sys::AVSEEK_FLAG_BACKWARD,
            )
        });
        if !seek_succeeded {
            tracing::warn!(
                "Failed to seek video container to {}us; preserving current playback state",
                target_us
            );
            return false;
        }
        self.video.flush_decoder();
        if let Some(ref mut audio) = self.audio {
            audio.flush_decoder();
        }
        true
    }

    fn apply_post_seek_state(&mut self, target_us: i64, keep_video_fallback_pts: bool) {
        let gen = SeekGeneration(self.seek_generation.fetch_add(1, Ordering::SeqCst) + 1);
        if let Ok(mut q) = self.audio_queue.lock() {
            q.clear(target_us, gen);
        }
        self.audio_clock_pts_us.store(target_us, Ordering::Relaxed);
        if let Some(ref mut audio) = self.audio {
            audio.enqueue.fallback_pts_us = target_us;
            audio.enqueue.pending_seek_target_us = Some(target_us);
        }
        if !keep_video_fallback_pts {
            self.video.fallback_pts_us = target_us;
        }
        if let Ok(mut vq) = self.video.video_queue.lock() {
            vq.clear();
        }
        self.video.pending_seek_target_us = Some(target_us);
        self.video.last_preroll_frame = None;
        self.consecutive_read_errors = 0;
        self.demux_eof = false;
        self.is_demux_eof.store(false, Ordering::Release);
    }

    fn execute_seek(&mut self, target_us: i64, ack: crossbeam_channel::Sender<bool>) {
        // Fast path 1: target frame is already decoded in video_queue
        if self.try_seek_in_video_queue(target_us) {
            self.complete_in_queue_seek(target_us);
            let _ = ack.send(true);
            return;
        }

        // Fast path 2: forward seek within 500ms of current decoder position
        let can_decode_forward = !self.demux_eof
            && self.video.fallback_pts_us > 0
            && target_us >= self.video.fallback_pts_us
            && target_us - self.video.fallback_pts_us <= 500_000;

        if !can_decode_forward && !self.seek_container_and_flush(target_us) {
            let _ = ack.send(false);
            return;
        }

        self.apply_post_seek_state(target_us, can_decode_forward);
        let _ = ack.send(true);
    }

    fn drain_commands(&mut self) -> DemuxControl {
        // Handle demuxer commands once any in-flight seek preroll frame is produced
        if self.video.pending_seek_target_us.is_some() && !self.demux_eof {
            return DemuxControl::Continue;
        }
        while let Ok(cmd) = self.demux_cmd_rx.try_recv() {
            match cmd {
                DemuxCommand::Seek { target_us, ack } => {
                    let Some((target_us, ack)) = self.coalesce_seek_command(target_us, ack) else {
                        return DemuxControl::Stop;
                    };
                    self.execute_seek(target_us, ack);
                }
                DemuxCommand::Stop => return DemuxControl::Stop,
            }
        }
        DemuxControl::Continue
    }

    fn should_throttle(&self) -> bool {
        let v_len = self.video.video_queue.lock().map(|q| q.len()).unwrap_or(0);
        let a_len = self
            .audio_queue
            .lock()
            .map(|q| q.samples.len())
            .unwrap_or(0);
        let video_ample = v_len >= 24;
        let audio_ample = self.audio.is_none() || a_len >= AUDIO_OUTPUT_RATE as usize;
        (video_ample && audio_ample) || v_len >= MAX_VIDEO_BUFFER_FRAMES
    }

    fn drain_and_mark_eof(&mut self, desired_scaler_val: u8) {
        let gen = SeekGeneration(self.seek_generation.load(Ordering::SeqCst));
        let flushed_preroll = self.video.drain_eof(desired_scaler_val, gen);
        if let Some(ref mut audio) = self.audio {
            if flushed_preroll {
                audio.enqueue.pending_seek_target_us = None;
            }
            audio.drain_eof(gen);
        }
        self.demux_eof = true;
        self.is_demux_eof.store(true, Ordering::Release);
    }

    fn handle_packet_read_error(&mut self, err: &ffmpeg_next::Error, desired_scaler_val: u8) {
        match classify_packet_read_error(err, &mut self.consecutive_read_errors) {
            PacketReadErrorAction::RetryTransient => {
                thread::sleep(Duration::from_millis(2));
            }
            PacketReadErrorAction::AbortDemux => {
                tracing::warn!(
                    "Stopping demux after {} consecutive packet read errors (last: {})",
                    self.consecutive_read_errors,
                    err
                );
                self.drain_and_mark_eof(desired_scaler_val);
            }
            PacketReadErrorAction::DrainAndEof => {
                self.drain_and_mark_eof(desired_scaler_val);
            }
        }
    }

    fn dispatch_packet(&mut self, packet: &ffmpeg_next::Packet, desired_scaler_val: u8) {
        let stream_idx = packet.stream();
        let gen = SeekGeneration(self.seek_generation.load(Ordering::SeqCst));

        if stream_idx == self.video_stream_index {
            if self.video.send_packet(packet).is_ok() {
                self.video.receive_and_enqueue(desired_scaler_val, gen);
            }
            return;
        }

        let skip_paused_seek_audio = self.video.pending_seek_target_us.is_some()
            && self.is_paused_shared.load(Ordering::Relaxed);
        if skip_paused_seek_audio {
            return;
        }
        let Some(ref mut audio) = self.audio else {
            return;
        };
        if stream_idx == audio.stream_index && audio.decoder.send_packet(packet).is_ok() {
            audio.receive_and_enqueue(gen);
        }
    }

    fn read_and_dispatch_packet(&mut self) {
        let desired_scaler_val = self.scaler_filter.load(Ordering::Relaxed);
        let mut packet = ffmpeg_next::Packet::empty();
        match packet.read(&mut self.ictx) {
            Ok(()) => {
                self.consecutive_read_errors = 0;
                self.dispatch_packet(&packet, desired_scaler_val);
            }
            Err(err) => self.handle_packet_read_error(&err, desired_scaler_val),
        }
    }
}

struct FrameTiming {
    frame_pts_us: i64,
    clock_us: i64,
}

struct MasterClockSnapshot {
    clock_us: i64,
    audio_stalled: bool,
}

struct VideoPlayerLoop {
    handles: VideoFilePlaybackHandles,
    stop_requested: Arc<AtomicBool>,
    request_repaint: Arc<dyn Fn() + Send + Sync>,
    has_audio: bool,
    audio_output: Option<AudioOutputHandle>,
    audio_queue: Arc<Mutex<SharedAudioQueue>>,
    audio_clock_pts_us: Arc<AtomicI64>,
    video_queue: VideoFrameQueue,
    seek_generation: Arc<AtomicU64>,
    is_demux_eof: Arc<AtomicBool>,
    demux_stop_flag: Arc<AtomicBool>,
    demux_cmd_tx: crossbeam_channel::Sender<DemuxCommand>,
    demux_handle: Option<thread::JoinHandle<()>>,
    mono_clock: MonotonicClock,
    last_audio_clock: i64,
    last_audio_adv_time: Instant,
    first_frame_after_seek: bool,
    seek_frame_deadline: Instant,
    seek_stabilize_until: Instant,
}

impl VideoPlayerLoop {
    fn request_demux_seek(&self, target_us: i64) -> bool {
        let (ack_tx, ack_rx) = crossbeam_channel::bounded(1);
        if self
            .demux_cmd_tx
            .send(DemuxCommand::Seek {
                target_us,
                ack: ack_tx,
            })
            .is_err()
        {
            return false;
        }
        ack_rx.recv_timeout(Duration::from_secs(2)).unwrap_or(false)
    }

    fn reset_clock_after_seek(&mut self, target_us: i64) {
        let now = Instant::now();
        self.first_frame_after_seek = true;
        self.seek_frame_deadline = now + Duration::from_millis(200);
        self.mono_clock.seek(target_us);
        self.handles.position_us.store(target_us, Ordering::Relaxed);
        self.last_audio_clock = target_us;
        self.last_audio_adv_time = now;
        self.seek_stabilize_until = now + Duration::from_millis(300);
        self.handles.is_eof_shared.store(false, Ordering::Relaxed);
    }

    fn resume_playback(&mut self) {
        if self.handles.is_eof_shared.load(Ordering::Relaxed) && self.request_demux_seek(0) {
            self.reset_clock_after_seek(0);
        }
        self.handles
            .is_paused_shared
            .store(false, Ordering::Relaxed);
        if let Some(ref output) = self.audio_output {
            output.sink.play();
        }
        self.mono_clock.resume();
        self.last_audio_adv_time = Instant::now();
    }

    fn pause_playback(&mut self) {
        self.handles.is_paused_shared.store(true, Ordering::Relaxed);
        if let Some(ref output) = self.audio_output {
            output.sink.pause();
        }
        self.mono_clock.pause();
    }

    fn handle_seek_command(&mut self, mut target_secs: f64) -> Option<PlayerCommand> {
        let mut next_cmd = None;
        while let Ok(peeked) = self.handles.command_receiver.try_recv() {
            match peeked {
                PlayerCommand::Seek(newer_secs) => target_secs = newer_secs,
                other => {
                    next_cmd = Some(other);
                    break;
                }
            }
        }
        let target_us = (target_secs * 1_000_000.0).max(0.0) as i64;
        if self.request_demux_seek(target_us) {
            self.reset_clock_after_seek(target_us);
            (self.request_repaint)();
        }
        next_cmd
    }

    fn toggle_pause(&mut self) {
        if self.handles.is_paused_shared.load(Ordering::Relaxed) {
            self.resume_playback();
        } else {
            self.pause_playback();
        }
    }

    fn stop_and_rewind(&mut self) {
        if self.request_demux_seek(0) {
            self.reset_clock_after_seek(0);
        }
        self.pause_playback();
    }

    fn apply_command(&mut self, cmd: PlayerCommand) -> (Option<PlayerCommand>, bool) {
        match cmd {
            PlayerCommand::Play => {
                self.resume_playback();
                (self.request_repaint)();
            }
            PlayerCommand::Pause => {
                self.pause_playback();
                (self.request_repaint)();
            }
            PlayerCommand::TogglePause => {
                self.toggle_pause();
                (self.request_repaint)();
            }
            PlayerCommand::Stop => {
                self.stop_and_rewind();
                (self.request_repaint)();
            }
            PlayerCommand::SetVolume(vol) => {
                if let Some(ref output) = self.audio_output {
                    output.sink.set_volume(vol);
                }
            }
            PlayerCommand::Seek(target_secs) => {
                let next_cmd = self.handle_seek_command(target_secs);
                let break_after = next_cmd.is_none();
                return (next_cmd, break_after);
            }
        }
        (None, false)
    }

    fn process_commands(&mut self) {
        // Wait briefly for an in-flight seek's preview frame to be presented before
        // starting the next seek so continuous dragging updates the preview in real time.
        let waiting_for_seek_frame = self.first_frame_after_seek
            && !self.is_demux_eof.load(Ordering::Acquire)
            && Instant::now() < self.seek_frame_deadline;
        if waiting_for_seek_frame {
            return;
        }

        let mut next_cmd = self.handles.command_receiver.try_recv().ok();
        while let Some(cmd) = next_cmd.take() {
            let (queued_cmd, break_after) = self.apply_command(cmd);
            if break_after {
                break;
            }
            next_cmd = queued_cmd.or_else(|| self.handles.command_receiver.try_recv().ok());
        }
    }

    fn peek_next_frame_pts(&self, current_gen: SeekGeneration) -> Option<i64> {
        let mut guard = self.video_queue.lock().ok()?;
        while guard
            .front()
            .is_some_and(|(_, _, frame_gen)| *frame_gen < current_gen.0)
        {
            guard.pop_front();
        }
        guard.front().map(|(pts, _, _)| *pts)
    }

    fn present_first_frame_after_seek(&mut self) {
        self.first_frame_after_seek = false;
        let popped = self.video_queue.lock().ok().and_then(|mut q| q.pop_front());
        let Some((pts, frame, _)) = popped else {
            return;
        };
        if !self.handles.is_paused_shared.load(Ordering::Relaxed) {
            self.handles.position_us.store(pts, Ordering::Relaxed);
        }
        self.mono_clock.seek(pts);
        let _ = self.handles.frame_sender.try_send(frame);
        (self.request_repaint)();
    }

    fn sample_master_clock(&mut self) -> MasterClockSnapshot {
        let audio_clock_val = self.audio_clock_pts_us.load(Ordering::Relaxed);
        if audio_clock_val != self.last_audio_clock {
            self.last_audio_clock = audio_clock_val;
            self.last_audio_adv_time = Instant::now();
        }
        let audio_stalled =
            self.has_audio && self.last_audio_adv_time.elapsed() > Duration::from_millis(200);
        let clock_us = if self.has_audio && !audio_stalled {
            audio_clock_val
        } else {
            self.mono_clock.now_pts_us()
        };
        MasterClockSnapshot {
            clock_us,
            audio_stalled,
        }
    }

    fn sync_position_to_audio_end(&self) {
        if !self.has_audio {
            return;
        }
        let Ok(q) = self.audio_queue.lock() else {
            return;
        };
        let end_pts = q.end_pts_us();
        if end_pts > self.handles.position_us.load(Ordering::Relaxed) {
            self.handles.position_us.store(end_pts, Ordering::Relaxed);
        }
    }

    fn finalize_eof(&mut self) {
        if self.handles.is_eof_shared.load(Ordering::Relaxed) {
            return;
        }
        self.sync_position_to_audio_end();
        self.handles.is_eof_shared.store(true, Ordering::Relaxed);
        self.pause_playback();
        let _ = self.handles.status_sender.send(PlayerEvent::Eof);
        (self.request_repaint)();
    }

    fn handle_eof_state(
        &mut self,
        current_gen: SeekGeneration,
        clock: MasterClockSnapshot,
    ) -> bool {
        let demux_is_eof = self.is_demux_eof.load(Ordering::Acquire);
        let queue_is_empty = self
            .video_queue
            .lock()
            .map(|q| q.is_empty())
            .unwrap_or(true);
        if !demux_is_eof || !queue_is_empty {
            return false;
        }

        let query = AudioDrainQuery {
            generation: current_gen,
            sink_active: self.audio_output.is_some() && !clock.audio_stalled,
            fallback_clock_us: clock.clock_us,
        };
        let audio_remaining = self.has_audio
            && self
                .audio_queue
                .lock()
                .map(|mut q| q.has_unplayed_audio(query))
                .unwrap_or(false);
        if audio_remaining {
            self.handles
                .position_us
                .store(clock.clock_us, Ordering::Relaxed);
            (self.request_repaint)();
            thread::sleep(Duration::from_millis(2));
            return true;
        }

        self.finalize_eof();
        thread::sleep(Duration::from_millis(15));
        true
    }

    fn present_scheduled_frame(&mut self, timing: FrameTiming) {
        let diff_us = timing.frame_pts_us - timing.clock_us;
        if diff_us > 1_500 {
            let sleep_us = (diff_us - 1_000).min(5_000);
            thread::sleep(Duration::from_micros(sleep_us as u64));
            return;
        }

        let popped = self.video_queue.lock().ok().and_then(|mut q| q.pop_front());
        let Some((pts, frame, _)) = popped else {
            return;
        };

        // Drop severely late frames (>100ms behind clock) if queue has newer frames,
        // but suppress drops during the first 300ms after a seek while pipeline stabilizes.
        let is_severely_late =
            Instant::now() > self.seek_stabilize_until && timing.clock_us - pts > 100_000;
        let has_more = self
            .video_queue
            .lock()
            .map(|q| !q.is_empty())
            .unwrap_or(false);
        if is_severely_late && has_more {
            return;
        }

        self.handles.position_us.store(pts, Ordering::Relaxed);
        let _ = self.handles.frame_sender.try_send(frame);
        (self.request_repaint)();
    }

    fn step(&mut self) {
        self.process_commands();
        if self.stop_requested.load(Ordering::Relaxed) {
            return;
        }

        let current_gen = SeekGeneration(self.seek_generation.load(Ordering::SeqCst));
        let peek_result = self.peek_next_frame_pts(current_gen);
        // If this is the first frame after a seek, present immediately (even if paused)!
        if self.first_frame_after_seek && peek_result.is_some() {
            self.present_first_frame_after_seek();
        }

        if self.handles.is_paused_shared.load(Ordering::Relaxed) {
            let sleep_ms = if self.first_frame_after_seek { 1 } else { 4 };
            thread::sleep(Duration::from_millis(sleep_ms));
            return;
        }

        let clock = self.sample_master_clock();
        let clock_us = clock.clock_us;
        if peek_result.is_none() && self.handle_eof_state(current_gen, clock) {
            return;
        }

        let Some(frame_pts_us) = peek_result else {
            thread::sleep(Duration::from_millis(2));
            return;
        };
        self.present_scheduled_frame(FrameTiming {
            frame_pts_us,
            clock_us,
        });
    }

    fn run(mut self) {
        while !self.stop_requested.load(Ordering::Relaxed) {
            self.step();
        }
        self.demux_stop_flag.store(true, Ordering::Relaxed);
        let _ = self.demux_cmd_tx.send(DemuxCommand::Stop);
        if let Some(handle) = self.demux_handle.take() {
            let _ = handle.join();
        }
        let _ = self.handles.status_sender.send(PlayerEvent::Stopped);
    }
}

pub fn video_file_thread_main(
    handles: VideoFilePlaybackHandles,
    config: VideoFileConfig,
) -> Result<()> {
    video_file_thread_main_with_hwdec(handles, config, default_video_hwdec())
}

struct SharedPlaybackSync {
    audio_queue: Arc<Mutex<SharedAudioQueue>>,
    audio_clock_pts_us: Arc<AtomicI64>,
    video_queue: VideoFrameQueue,
    seek_generation: Arc<AtomicU64>,
    is_demux_eof: Arc<AtomicBool>,
    demux_stop_flag: Arc<AtomicBool>,
}

impl SharedPlaybackSync {
    fn new() -> Self {
        Self {
            audio_queue: Arc::new(Mutex::new(SharedAudioQueue::new())),
            audio_clock_pts_us: Arc::new(AtomicI64::new(0)),
            video_queue: Arc::new(Mutex::new(VecDeque::with_capacity(32))),
            seek_generation: Arc::new(AtomicU64::new(0)),
            is_demux_eof: Arc::new(AtomicBool::new(false)),
            demux_stop_flag: Arc::new(AtomicBool::new(false)),
        }
    }
}

fn build_audio_output(
    has_audio: bool,
    sync: &SharedPlaybackSync,
    config: &VideoFileConfig,
) -> Option<AudioOutputHandle> {
    if !has_audio {
        return None;
    }
    initialize_audio_output(
        AudioSourceShared {
            queue: Arc::clone(&sync.audio_queue),
            current_pts_shared: Arc::clone(&sync.audio_clock_pts_us),
            seek_generation: Arc::clone(&sync.seek_generation),
            peak_amplitude: Arc::clone(&config.peak_amplitude),
            audio_latency_ms: Arc::clone(&config.audio_latency_ms),
            replay_audio: Arc::clone(&config.replay_audio),
        },
        config.master_volume,
    )
}

fn build_demuxer_loop(
    media: OpenedMedia,
    audio_pipeline: Option<AudioDecodePipeline>,
    sync: SharedPlaybackSync,
    params: DemuxSpawnParams,
) -> DemuxerLoop {
    let video = VideoDecodePipeline::new(
        media.video_decoder,
        sync.video_queue,
        VideoDecodeConfig {
            time_base: media.video_time_base,
            frame_interval_us: (1_000_000.0 / media.framerate.max(1.0)) as i64,
            color_range: params.color_range,
            replay_rate: media.replay_rate,
            initial_scaler_filter: params.scaler_filter.load(Ordering::Relaxed),
        },
    );
    DemuxerLoop {
        ictx: media.ictx,
        video_stream_index: media.video_stream_index,
        video,
        audio: audio_pipeline,
        audio_queue: sync.audio_queue,
        audio_clock_pts_us: sync.audio_clock_pts_us,
        is_demux_eof: sync.is_demux_eof,
        demux_stop_flag: sync.demux_stop_flag,
        seek_generation: sync.seek_generation,
        scaler_filter: params.scaler_filter,
        is_paused_shared: params.is_paused_shared,
        demux_cmd_rx: params.demux_cmd_rx,
        demux_eof: false,
        consecutive_read_errors: 0,
    }
}

fn spawn_demuxer_thread(
    media: OpenedMedia,
    audio_pipeline: Option<AudioDecodePipeline>,
    sync: &SharedPlaybackSync,
    params: DemuxSpawnParams,
) -> thread::JoinHandle<()> {
    let sync_clones = SharedPlaybackSync {
        video_queue: Arc::clone(&sync.video_queue),
        audio_queue: Arc::clone(&sync.audio_queue),
        audio_clock_pts_us: Arc::clone(&sync.audio_clock_pts_us),
        is_demux_eof: Arc::clone(&sync.is_demux_eof),
        demux_stop_flag: Arc::clone(&sync.demux_stop_flag),
        seek_generation: Arc::clone(&sync.seek_generation),
    };
    thread::spawn(move || build_demuxer_loop(media, audio_pipeline, sync_clones, params).run())
}

struct DemuxSpawnParams {
    color_range: Arc<AtomicU8>,
    scaler_filter: Arc<AtomicU8>,
    is_paused_shared: Arc<AtomicBool>,
    demux_cmd_rx: crossbeam_channel::Receiver<DemuxCommand>,
}

struct PlayerRuntimeParts {
    stop_requested: Arc<AtomicBool>,
    request_repaint: Arc<dyn Fn() + Send + Sync>,
    has_audio: bool,
    audio_output: Option<AudioOutputHandle>,
    demux_cmd_tx: crossbeam_channel::Sender<DemuxCommand>,
    demux_handle: thread::JoinHandle<()>,
}

impl VideoPlayerLoop {
    fn new(
        handles: VideoFilePlaybackHandles,
        sync: SharedPlaybackSync,
        parts: PlayerRuntimeParts,
    ) -> Self {
        let now = Instant::now();
        Self {
            handles,
            stop_requested: parts.stop_requested,
            request_repaint: parts.request_repaint,
            has_audio: parts.has_audio,
            audio_output: parts.audio_output,
            audio_queue: sync.audio_queue,
            audio_clock_pts_us: sync.audio_clock_pts_us,
            video_queue: sync.video_queue,
            seek_generation: sync.seek_generation,
            is_demux_eof: sync.is_demux_eof,
            demux_stop_flag: sync.demux_stop_flag,
            demux_cmd_tx: parts.demux_cmd_tx,
            demux_handle: Some(parts.demux_handle),
            mono_clock: MonotonicClock::new(0),
            last_audio_clock: 0,
            last_audio_adv_time: now,
            first_frame_after_seek: true,
            seek_frame_deadline: now + Duration::from_millis(200),
            seek_stabilize_until: now,
        }
    }
}

fn spawn_player_session(
    media: OpenedMedia,
    handles: VideoFilePlaybackHandles,
    config: VideoFileConfig,
) -> VideoPlayerLoop {
    let sync = SharedPlaybackSync::new();
    let audio_pipeline =
        AudioDecodePipeline::open_from_input(&media.ictx, Arc::clone(&sync.audio_queue));
    let has_audio = audio_pipeline.is_some();
    let audio_output = build_audio_output(has_audio, &sync, &config);
    let (demux_cmd_tx, demux_cmd_rx) = crossbeam_channel::unbounded::<DemuxCommand>();
    let demux_handle = spawn_demuxer_thread(
        media,
        audio_pipeline,
        &sync,
        DemuxSpawnParams {
            color_range: config.color_range,
            scaler_filter: config.scaler_filter,
            is_paused_shared: Arc::clone(&handles.is_paused_shared),
            demux_cmd_rx,
        },
    );
    VideoPlayerLoop::new(
        handles,
        sync,
        PlayerRuntimeParts {
            stop_requested: config.stop_requested,
            request_repaint: config.request_repaint,
            has_audio,
            audio_output,
            demux_cmd_tx,
            demux_handle,
        },
    )
}

pub fn video_file_thread_main_with_hwdec(
    handles: VideoFilePlaybackHandles,
    config: VideoFileConfig,
    allow_hwdec: bool,
) -> Result<()> {
    ffmpeg_next::init().context("Failed to initialize FFmpeg")?;
    let media = open_media_for_playback(&config.file_path, allow_hwdec)?;
    let _ = handles.status_sender.send(PlayerEvent::Started {
        width: media.width,
        height: media.height,
        duration_secs: media.duration_secs,
        framerate: media.framerate,
    });
    (config.request_repaint)();

    let player_loop = spawn_player_session(media, handles, config);
    player_loop.run();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_resampler_44k() -> ffmpeg_next::software::resampling::context::Context {
        ffmpeg_next::init().unwrap();
        ffmpeg_next::software::resampling::context::Context::get(
            ffmpeg_next::format::Sample::F32(ffmpeg_next::format::sample::Type::Planar),
            ffmpeg_next::ChannelLayout::STEREO,
            44100,
            ffmpeg_next::format::Sample::F32(ffmpeg_next::format::sample::Type::Packed),
            ffmpeg_next::ChannelLayout::STEREO,
            AUDIO_OUTPUT_RATE,
        )
        .unwrap()
    }

    fn make_test_aac_like_frame(index: usize) -> ffmpeg_next::frame::Audio {
        let mut f = ffmpeg_next::frame::Audio::new(
            ffmpeg_next::format::Sample::F32(ffmpeg_next::format::sample::Type::Planar),
            1024,
            ffmpeg_next::ChannelLayout::STEREO,
        );
        f.set_rate(44100);
        for ch in 0..2 {
            for (i, s) in f.plane_mut::<f32>(ch).iter_mut().enumerate() {
                *s = (((index * 1024 + i) as f32) * 0.01).sin() * 0.5;
            }
        }
        f
    }

    #[test]
    fn test_resampler_44k_to_48k_does_not_accumulate_backlog() {
        let mut rsm = make_test_resampler_44k();
        let mut total = 0usize;
        // 10 seconds of 44.1 kHz AAC-sized (1024-sample) frames
        let frames = 431usize;
        for i in 0..frames {
            let out = resample_audio_frame(&mut rsm, &make_test_aac_like_frame(i)).unwrap();
            total += out.samples();
        }
        let expected = frames * 1024 * 48000 / 44100;
        // Output must track the input duration to within a few ms (filter delay only)
        assert!(
            expected - total < 480,
            "resampler fell behind: got {} frames, expected ~{}",
            total,
            expected
        );
        let backlog = rsm.delay().map(|d| d.output).unwrap_or(0);
        assert!(
            backlog < 480,
            "swr is holding {} frames of stale audio",
            backlog
        );
    }

    #[test]
    fn test_fresh_resampler_after_seek_has_no_stale_audio() {
        let mut rsm = make_test_resampler_44k();
        for i in 0..200 {
            let _ = resample_audio_frame(&mut rsm, &make_test_aac_like_frame(i));
        }
        rsm = create_audio_resampler(
            ffmpeg_next::format::Sample::F32(ffmpeg_next::format::sample::Type::Planar),
            ffmpeg_next::ChannelLayout::STEREO,
            44100,
        )
        .unwrap();
        assert_eq!(rsm.delay().map(|d| d.output).unwrap_or(0), 0);
    }
    #[test]
    fn test_format_time_values() {
        assert_eq!(format_time(0.0), "00:00");
        assert_eq!(format_time(-10.0), "00:00");
        assert_eq!(format_time(f64::NAN), "00:00");
        assert_eq!(format_time(5.0), "00:05");
        assert_eq!(format_time(59.0), "00:59");
        assert_eq!(format_time(60.0), "01:00");
        assert_eq!(format_time(65.0), "01:05");
        assert_eq!(format_time(3599.0), "59:59");
        assert_eq!(format_time(3600.0), "01:00:00");
        assert_eq!(format_time(3665.0), "01:01:05");
        assert_eq!(format_time(7325.0), "02:02:05");
        assert_eq!(format_time(37304.0), "10:21:44");
    }

    #[test]
    fn test_format_time_with_duration() {
        assert_eq!(format_time_with_duration(0.0, 37304.0), "00:00:00");
        assert_eq!(format_time_with_duration(15.0, 37304.0), "00:00:15");
        assert_eq!(format_time_with_duration(3665.0, 37304.0), "01:01:05");
        assert_eq!(format_time_with_duration(15.0, 600.0), "00:15");
        assert_eq!(format_time_with_duration(599.0, 600.0), "09:59");
    }

    #[test]
    fn test_monotonic_clock_pause_resume_seek() {
        let mut clock = MonotonicClock::new(1_000_000);
        thread::sleep(Duration::from_millis(10));
        let pts1 = clock.now_pts_us();
        assert!(pts1 >= 1_000_000);

        clock.pause();
        let pts_paused = clock.now_pts_us();
        thread::sleep(Duration::from_millis(10));
        assert_eq!(clock.now_pts_us(), pts_paused);

        clock.resume();
        thread::sleep(Duration::from_millis(10));
        assert!(clock.now_pts_us() >= pts_paused);

        clock.seek(5_000_000);
        let pts_seeked = clock.now_pts_us();
        assert!((pts_seeked - 5_000_000).abs() < 50_000);
    }

    #[test]
    fn test_shared_audio_queue_silence_does_not_corrupt_consumed_count() {
        let queue = Arc::new(Mutex::new(SharedAudioQueue::new()));
        let pts_shared = Arc::new(AtomicI64::new(10_000_000));
        let seek_generation = Arc::new(AtomicU64::new(0));
        let peak_amplitude = Arc::new(AtomicU64::new(0));
        let audio_latency_ms = Arc::new(AtomicU64::new(0));
        let replay_audio = Arc::new(crate::replay::AudioTap::default());

        let mut source = VideoFileAudioSource::new(AudioSourceShared {
            queue: Arc::clone(&queue),
            current_pts_shared: Arc::clone(&pts_shared),
            seek_generation,
            peak_amplitude,
            audio_latency_ms,
            replay_audio,
        });

        // Initialize queue to 10.0s at generation 0 (as on a seek)
        queue.lock().unwrap().clear(10_000_000, SeekGeneration(0));

        // Pull 100 samples while queue is empty (underrun silence)
        for _ in 0..100 {
            let sample = source.next().unwrap();
            assert_eq!(sample, 0.0);
        }

        // Verify that silence did NOT corrupt samples_consumed or drift pts_shared
        {
            let q = queue.lock().unwrap();
            assert_eq!(q.samples_consumed, 0);
            assert_eq!(q.head_pts_us, 10_000_000);
        }
        assert_eq!(pts_shared.load(Ordering::Relaxed), 10_000_000);

        // Now push real samples (e.g. 480 stereo samples = 960 floats = 10ms of audio)
        {
            let mut q = queue.lock().unwrap();
            q.samples.extend((0..960).map(|i| (i as f32) / 1000.0));
        }

        // Pull 480 samples (240 stereo frames = 5ms)
        for _ in 0..480 {
            let _ = source.next().unwrap();
        }

        // PTS should have advanced by exactly 5000us (5ms) from 10_000_000 to 10_005_000
        let current_pts = pts_shared.load(Ordering::Relaxed);
        assert_eq!(current_pts, 10_005_000);
    }

    #[test]
    fn test_video_file_audio_source_discards_stale_generation_samples() {
        let queue = Arc::new(Mutex::new(SharedAudioQueue::new()));
        let pts_shared = Arc::new(AtomicI64::new(5_000_000));
        let seek_generation = Arc::new(AtomicU64::new(0));
        let peak_amplitude = Arc::new(AtomicU64::new(0));
        let audio_latency_ms = Arc::new(AtomicU64::new(0));
        let replay_audio = Arc::new(crate::replay::AudioTap::default());

        let mut source = VideoFileAudioSource::new(AudioSourceShared {
            queue: Arc::clone(&queue),
            current_pts_shared: Arc::clone(&pts_shared),
            seek_generation: Arc::clone(&seek_generation),
            peak_amplitude,
            audio_latency_ms,
            replay_audio,
        });

        // Queue contains samples from generation 0
        {
            let mut q = queue.lock().unwrap();
            q.clear(5_000_000, SeekGeneration(0));
            q.samples.extend((0..480).map(|_| 0.5f32));
        }

        // Bump seek_generation to simulate a seek/stop
        seek_generation.store(1, Ordering::SeqCst);

        // First sample read should detect generation mismatch, discard stale samples, and return silence
        let sample = source.next().unwrap();
        assert_eq!(sample, 0.0);

        // Verify remaining stale samples were cleared
        assert!(queue.lock().unwrap().samples.is_empty());
    }

    #[test]
    fn test_audio_trim_at_seek_boundary() {
        let target_us = 10_000_000i64; // 10.0s
        let pts_us = 9_990_000i64; // 9.99s (10ms before target)
        let samples_count = 960usize; // 20ms of audio (48kHz stereo = 1920 floats)
        let slice: Vec<f32> = (0..(samples_count * 2)).map(|i| i as f32).collect();

        let duration_us = (samples_count as f64 / AUDIO_OUTPUT_RATE as f64 * 1_000_000.0) as i64;
        let frame_end_us = pts_us + duration_us; // 10.01s (spans across target)

        assert!(pts_us < target_us && frame_end_us > target_us);

        let skip_us = target_us - pts_us;
        let skip_frames =
            (skip_us as f64 / 1_000_000.0 * AUDIO_OUTPUT_RATE as f64).round() as usize;
        let skip_samples = (skip_frames * 2).min(slice.len());
        let trimmed_slice = &slice[skip_samples..];

        // 10ms at 48kHz = 480 frames = 960 samples skipped
        assert_eq!(trimmed_slice.len(), 960);
    }

    #[test]
    fn test_flush_audio_resampler_drains_buffered_tail_samples() {
        let mut rsm = make_test_resampler_44k();
        let mut produced_before_flush = 0usize;
        for i in 0..10 {
            let out = resample_audio_frame(&mut rsm, &make_test_aac_like_frame(i)).unwrap();
            produced_before_flush += out.samples();
        }
        let pending_before = rsm.delay().map(|d| d.output).unwrap_or(0);
        assert!(pending_before > 0, "expected swr filter delay before flush");

        let mut flushed_total = 0usize;
        while let Some(flushed) = flush_audio_resampler(&mut rsm) {
            flushed_total += flushed.samples();
        }
        assert!(
            flushed_total > 0,
            "flush_audio_resampler should recover delayed samples from swr"
        );
        let expected_total = (10 * 1024 * AUDIO_OUTPUT_RATE as usize) / 44100;
        assert!(
            (produced_before_flush + flushed_total).abs_diff(expected_total) <= 2,
            "total samples after flush ({}) should match expected ({})",
            produced_before_flush + flushed_total,
            expected_total
        );
    }

    #[test]
    fn test_video_eof_drain_recovers_b_frame_reordered_tail() {
        ffmpeg_next::init().unwrap();
        let codec = ffmpeg_next::encoder::find(ffmpeg_next::codec::Id::MPEG4)
            .or_else(|| ffmpeg_next::encoder::find(ffmpeg_next::codec::Id::H264))
            .expect("MPEG4 or H264 encoder must be available");
        let time_base = ffmpeg_next::Rational(1, 30);

        let mut enc_ctx = ffmpeg_next::codec::context::Context::new_with_codec(codec)
            .encoder()
            .video()
            .unwrap();
        enc_ctx.set_width(64);
        enc_ctx.set_height(64);
        enc_ctx.set_format(ffmpeg_next::format::Pixel::YUV420P);
        enc_ctx.set_time_base(time_base);
        enc_ctx.set_max_b_frames(2);
        enc_ctx.set_bit_rate(200_000);
        let mut encoder = enc_ctx.open_as(codec).unwrap();

        let total_input_frames = 6i64;
        let mut packets = Vec::new();
        for i in 0..total_input_frames {
            let mut frame =
                ffmpeg_next::frame::Video::new(ffmpeg_next::format::Pixel::YUV420P, 64, 64);
            frame.set_pts(Some(i));
            frame.data_mut(0).fill((i as u8) * 30 + 16);
            frame.data_mut(1).fill(128);
            frame.data_mut(2).fill(128);
            encoder.send_frame(&frame).unwrap();
            let mut pkt = ffmpeg_next::Packet::empty();
            while encoder.receive_packet(&mut pkt).is_ok() {
                packets.push(pkt.clone());
            }
        }
        encoder.send_eof().unwrap();
        let mut pkt = ffmpeg_next::Packet::empty();
        while encoder.receive_packet(&mut pkt).is_ok() {
            packets.push(pkt.clone());
        }

        let params = ffmpeg_next::codec::Parameters::from(encoder);
        let decoder = VideoDecoderSession::open(params, false).unwrap();
        let video_queue = Arc::new(Mutex::new(VecDeque::new()));
        let mut pipeline = VideoDecodePipeline::new(
            decoder,
            Arc::clone(&video_queue),
            VideoDecodeConfig {
                time_base,
                frame_interval_us: 33_333,
                color_range: Arc::new(AtomicU8::new(0)),
                replay_rate: crate::replay::config::Rate::from_fps(30),
                initial_scaler_filter: 1,
            },
        );

        for packet in &packets {
            pipeline.send_packet(packet).unwrap();
            pipeline.receive_and_enqueue(1, SeekGeneration(0));
        }

        let count_before_eof = video_queue.lock().unwrap().len();
        assert!(
            count_before_eof < total_input_frames as usize,
            "B-frame decoder should hold at least one delayed frame before send_eof (got {})",
            count_before_eof
        );

        pipeline.drain_eof(1, SeekGeneration(0));

        assert_eq!(
            video_queue.lock().unwrap().len(),
            total_input_frames as usize,
            "EOF drain must recover all delayed B-frames"
        );
    }

    #[test]
    fn test_resample_audio_frame_into_reuses_single_buffer_without_reallocation() {
        let mut rsm = make_test_resampler_44k();
        let mut reusable = ffmpeg_next::frame::Audio::empty();
        let mut cap = 0usize;

        assert!(resample_audio_frame_into(
            &mut rsm,
            &make_test_aac_like_frame(0),
            &mut reusable,
            &mut cap
        ));
        let first_ptr = unsafe { (*reusable.as_ptr()).data[0] };
        let first_cap = cap;
        assert!(!first_ptr.is_null());

        for i in 1..64 {
            assert!(resample_audio_frame_into(
                &mut rsm,
                &make_test_aac_like_frame(i),
                &mut reusable,
                &mut cap
            ));
            assert_eq!(unsafe { (*reusable.as_ptr()).data[0] }, first_ptr);
            assert_eq!(cap, first_cap);
            assert!(reusable.samples() > 0);
        }
    }

    #[test]
    fn test_longer_audio_tail_delays_eof_until_drained() {
        let mut q = SharedAudioQueue::new();
        q.clear(0, SeekGeneration(1));
        // Push 1.0s of stereo 48kHz audio (48_000 frames * 2 channels = 96_000 samples)
        q.samples.resize(96_000, 0.25);
        assert_eq!(q.end_pts_us(), 1_000_000);

        // Video ended at 800ms; with active audio sink, audio is still unplayed while samples remain
        assert!(q.has_unplayed_audio(AudioDrainQuery {
            generation: SeekGeneration(1),
            sink_active: true,
            fallback_clock_us: 800_000,
        }));

        // Even without an active sink (headless fallback), audio remains unplayed while clock < 1.0s
        assert!(q.has_unplayed_audio(AudioDrainQuery {
            generation: SeekGeneration(1),
            sink_active: false,
            fallback_clock_us: 850_000,
        }));
        assert!(!q.samples.is_empty());

        // Once fallback clock reaches 1.0s (or sink drains all samples), EOF can proceed
        assert!(!q.has_unplayed_audio(AudioDrainQuery {
            generation: SeekGeneration(1),
            sink_active: false,
            fallback_clock_us: 1_000_000,
        }));
        assert!(q.samples.is_empty());
    }

    #[test]
    fn test_apply_seek_if_supported_checks_fallback_and_reports_failure() {
        let tb = ffmpeg_next::Rational(1, 1000);
        let target = SeekTarget {
            target_us: 5_000_000,
            stream_index: 2,
            time_base: tb,
        };
        // Both seeks fail -> returns false so caller preserves queues/clocks
        assert!(!apply_seek_if_supported(target, |stream_idx, ts| {
            if stream_idx == -1 {
                assert_eq!(ts, 5_000_000);
                -1
            } else {
                assert_eq!(stream_idx, 2);
                assert_eq!(ts, 5_000);
                -22
            }
        }));

        // Default seek fails, stream seek succeeds -> returns true
        assert!(apply_seek_if_supported(target, |stream_idx, _| {
            if stream_idx == -1 {
                -1
            } else {
                0
            }
        }));

        // Default seek succeeds -> stream seek not even needed
        let mut fallback_called = false;
        assert!(apply_seek_if_supported(target, |stream_idx, _| {
            if stream_idx == -1 {
                0
            } else {
                fallback_called = true;
                -1
            }
        }));
        assert!(!fallback_called);
    }

    #[test]
    fn test_classify_packet_read_error_distinguishes_eagain_and_bounds_permanent_errors() {
        let mut consecutive = 0;
        let eagain = ffmpeg_next::Error::Other {
            errno: libc::EAGAIN,
        };
        for _ in 0..32 {
            assert_eq!(
                classify_packet_read_error(&eagain, &mut consecutive),
                PacketReadErrorAction::RetryTransient
            );
        }
        assert_eq!(consecutive, 0, "EAGAIN must not count as a permanent error");

        assert_eq!(
            classify_packet_read_error(&ffmpeg_next::Error::Eof, &mut consecutive),
            PacketReadErrorAction::DrainAndEof
        );

        let perm_err = ffmpeg_next::Error::InvalidData;
        for i in 1..MAX_CONSECUTIVE_PACKET_READ_ERRORS {
            assert_eq!(
                classify_packet_read_error(&perm_err, &mut consecutive),
                PacketReadErrorAction::RetryTransient,
                "iteration {i} should retry briefly before threshold"
            );
        }
        assert_eq!(
            classify_packet_read_error(&perm_err, &mut consecutive),
            PacketReadErrorAction::AbortDemux
        );
    }
}
