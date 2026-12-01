//! Background pre-roll video player for Twitch streaming.
//!
//! Plays a user-selected video file before going live on Twitch:
//! - Decodes video frames to `RawFrame` timed to presentation clock
//! - Decodes audio to 48kHz stereo and submits to the broadcast audio route
//! - Mutes streamer's mic and game capture to the livestream during pre-roll
//! - Provides fade out / fade in transition parameters to seamlessly transition to the live feed

use crate::replay::{AudioFormat, AudioTap};
use crate::video::decoder::{normalize_decoded_video_frame, VideoFrameNormalizer};
use crate::video::player::{create_audio_resampler, probe_video_file, resample_audio_frame_into};
use crate::video::types::{ColorRange, RawFrame};
use anyhow::{Context, Result};
use crossbeam_channel::{Receiver, Sender};
use rodio::{buffer::SamplesBuffer, Sink};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_TRANSITION_SECS: f64 = 1.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RollMode {
    Preroll,
    Outro,
}

pub struct PrerollPlayer {
    pub mode: RollMode,
    pub duration_secs: f64,
    pub position_us: Arc<AtomicI64>,
    pub is_finished: Arc<AtomicBool>,
    pub stop_requested: Arc<AtomicBool>,
    pub frame_rx: Receiver<Arc<RawFrame>>,
    pub latest_frame: Option<Arc<RawFrame>>,
    pub thread_handle: Option<thread::JoinHandle<()>>,
    pub audio_tap: Arc<AudioTap>,
    pub transition_duration_secs: f64,
}

fn probe_roll_durations(file_path: &std::path::Path, mode: RollMode) -> Result<(f64, f64)> {
    let label = match mode {
        RollMode::Preroll => "pre-roll",
        RollMode::Outro => "outro",
    };
    let probe = probe_video_file(file_path)
        .with_context(|| format!("Failed to probe {label} video file {:?}", file_path))?;
    let duration_secs = probe.duration_secs.max(0.5);
    let transition_secs = if duration_secs < 2.0 {
        (duration_secs * 0.4).max(0.2)
    } else {
        DEFAULT_TRANSITION_SECS
    };
    Ok((duration_secs, transition_secs))
}

impl PrerollPlayer {
    pub fn start(
        file_path: PathBuf,
        audio_tap: Arc<AudioTap>,
        repaint: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        Self::start_with_mode(file_path, audio_tap, repaint, RollMode::Preroll)
    }

    pub fn start_outro(
        file_path: PathBuf,
        audio_tap: Arc<AudioTap>,
        repaint: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        Self::start_with_mode(file_path, audio_tap, repaint, RollMode::Outro)
    }

    pub fn start_with_mode(
        file_path: PathBuf,
        audio_tap: Arc<AudioTap>,
        repaint: Arc<dyn Fn() + Send + Sync>,
        mode: RollMode,
    ) -> Result<Self> {
        let (duration_secs, transition_duration_secs) = probe_roll_durations(&file_path, mode)?;
        let position_us = Arc::new(AtomicI64::new(0));
        let is_finished = Arc::new(AtomicBool::new(false));
        let stop_requested = Arc::new(AtomicBool::new(false));
        let (frame_tx, frame_rx) = crossbeam_channel::bounded::<Arc<RawFrame>>(4);
        audio_tap.set_broadcast_preroll_active(true);

        let handle = spawn_roll_worker(PrerollWorkerConfig {
            path: file_path,
            audio_tap: audio_tap.clone(),
            frame_tx,
            position_us: position_us.clone(),
            is_finished: is_finished.clone(),
            stop_requested: stop_requested.clone(),
            duration_secs,
            transition_secs: transition_duration_secs,
            mode,
            repaint,
        })?;
        Ok(Self {
            mode,
            duration_secs,
            position_us,
            is_finished,
            stop_requested,
            frame_rx,
            latest_frame: None,
            thread_handle: Some(handle),
            audio_tap,
            transition_duration_secs,
        })
    }

    pub fn elapsed_secs(&self) -> f64 {
        self.position_us.load(Ordering::Relaxed) as f64 / 1_000_000.0
    }

    pub fn remaining_secs(&self) -> f64 {
        (self.duration_secs - self.elapsed_secs()).max(0.0)
    }

    /// Computes the black fade overlay alpha (0.0 = completely transparent, 1.0 = completely black).
    ///
    /// For `RollMode::Preroll` (at the end of the pre-roll video):
    /// - First half: pre-roll fades to black (0.0 -> 1.0)
    /// - Midpoint: completely black (1.0), live feed takes over
    /// - Second half: live feed fades in from black (1.0 -> 0.0)
    ///
    /// For `RollMode::Outro` (at the beginning of the outro video):
    /// - First half: live feed fades to black (0.0 -> 1.0)
    /// - Midpoint: completely black (1.0), outro video takes over
    /// - Second half: outro video fades in from black (1.0 -> 0.0)
    pub fn fade_alpha(&self) -> f32 {
        let d = self.duration_secs;
        let t = self.elapsed_secs();
        let trans = self.transition_duration_secs;
        let half = (trans / 2.0).max(0.001);

        match self.mode {
            RollMode::Preroll => {
                let t_start = (d - trans).max(0.0);
                let t_mid = t_start + trans / 2.0;

                if t < t_start {
                    0.0
                } else if t < t_mid {
                    ((t - t_start) / half).clamp(0.0, 1.0) as f32
                } else if t < d {
                    ((d - t) / half).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                }
            }
            RollMode::Outro => {
                let t_mid = trans / 2.0;
                let t_end = trans.min(d);

                if t <= 0.0 {
                    0.0
                } else if t < t_mid {
                    (t / half).clamp(0.0, 1.0) as f32
                } else if t < t_end {
                    ((t_end - t) / half).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                }
            }
        }
    }

    /// True if the pre-roll transition has reached or passed the midpoint where the live capture
    /// feed should replace the pre-roll video under the black overlay.
    pub fn is_in_fade_in_phase(&self) -> bool {
        let d = self.duration_secs;
        let t = self.elapsed_secs();
        let trans = self.transition_duration_secs;
        let t_mid = (d - trans).max(0.0) + trans / 2.0;
        if t >= t_mid {
            if self.mode == RollMode::Preroll {
                self.audio_tap.set_broadcast_preroll_active(false);
            }
            true
        } else {
            false
        }
    }

    /// For `RollMode::Outro`, returns true during the first half of the entry transition
    /// while the live capture feed is fading out to black before the outro video takes over.
    pub fn is_in_fade_out_phase(&self) -> bool {
        let t = self.elapsed_secs();
        let t_mid = self.transition_duration_secs / 2.0;
        t < t_mid
    }

    /// Drains any newly decoded frames from the worker thread, updating `self.latest_frame`
    /// and returning `Some` only when at least one new frame arrived since the last poll.
    pub fn try_recv_latest_frame(&mut self) -> Option<Arc<RawFrame>> {
        let mut got_new = false;
        while let Ok(frame) = self.frame_rx.try_recv() {
            self.latest_frame = Some(frame);
            got_new = true;
        }
        if got_new {
            self.latest_frame.clone()
        } else {
            None
        }
    }

    pub fn is_completed(&self) -> bool {
        self.is_finished.load(Ordering::Relaxed) || self.elapsed_secs() >= self.duration_secs
    }

    pub fn stop(&mut self) {
        self.stop_requested.store(true, Ordering::Relaxed);
        self.audio_tap.set_broadcast_preroll_active(false);
        if let Some(handle) = self.thread_handle.take() {
            let _ = handle.join();
        }
        self.latest_frame = None;
        while self.frame_rx.try_recv().is_ok() {}
    }
}

impl Drop for PrerollPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

const SILENT_CHUNK_US: i64 = 20_000;
const SILENT_CHUNK_SAMPLES: usize = 960 * 2; // 20ms at 48kHz stereo
const SILENT_CHUNK: [f32; SILENT_CHUNK_SAMPLES] = [0.0f32; SILENT_CHUNK_SAMPLES];

struct PrerollWorkerConfig {
    path: PathBuf,
    audio_tap: Arc<AudioTap>,
    frame_tx: Sender<Arc<RawFrame>>,
    position_us: Arc<AtomicI64>,
    is_finished: Arc<AtomicBool>,
    stop_requested: Arc<AtomicBool>,
    duration_secs: f64,
    transition_secs: f64,
    mode: RollMode,
    repaint: Arc<dyn Fn() + Send + Sync>,
}

fn spawn_roll_worker(config: PrerollWorkerConfig) -> Result<thread::JoinHandle<()>> {
    let thread_name = match config.mode {
        RollMode::Preroll => "preroll-player",
        RollMode::Outro => "outro-player",
    };
    let mode = config.mode;
    let audio_tap = config.audio_tap.clone();
    let stop_requested = config.stop_requested.clone();
    let is_finished = config.is_finished.clone();
    let repaint = config.repaint.clone();

    let handle = thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || {
            if let Err(e) = run_preroll_worker(config) {
                tracing::warn!("Roll video player ({mode:?}) stopped with error: {e:#}");
            }
            if mode == RollMode::Preroll || stop_requested.load(Ordering::Relaxed) {
                audio_tap.set_broadcast_preroll_active(false);
            }
            is_finished.store(true, Ordering::Release);
            repaint();
        })?;
    Ok(handle)
}

struct RollTiming {
    start_time: Instant,
    start_epoch_us: i64,
    total_us: i64,
    t_start: f64,
    t_mid: f64,
    t_mid_us: i64,
    audio_cutoff_us: i64,
    duration_secs: f64,
    transition_secs: f64,
    mode: RollMode,
}

impl RollTiming {
    fn new(config: &PrerollWorkerConfig) -> Self {
        let total_us = (config.duration_secs * 1_000_000.0) as i64;
        let t_start = (config.duration_secs - config.transition_secs).max(0.0);
        let t_mid = t_start + config.transition_secs / 2.0;
        let t_mid_us = (t_mid * 1_000_000.0) as i64;
        let audio_cutoff_us = match config.mode {
            RollMode::Preroll => t_mid_us,
            RollMode::Outro => total_us,
        };
        Self {
            start_time: Instant::now(),
            start_epoch_us: crate::replay::now_us(),
            total_us,
            t_start,
            t_mid,
            t_mid_us,
            audio_cutoff_us,
            duration_secs: config.duration_secs,
            transition_secs: config.transition_secs,
            mode: config.mode,
        }
    }

    fn audio_fade_volume(&self, pts_sec: f64) -> f32 {
        match self.mode {
            RollMode::Preroll if pts_sec > self.t_start => ((self.t_mid - pts_sec)
                / (self.t_mid - self.t_start).max(0.001))
            .clamp(0.0, 1.0) as f32,
            RollMode::Outro => {
                let t_end = self.transition_secs.min(self.duration_secs);
                if pts_sec < t_end {
                    (pts_sec / t_end.max(0.001)).clamp(0.0, 1.0) as f32
                } else {
                    1.0
                }
            }
            RollMode::Preroll => 1.0,
        }
    }
}

struct RollVideoPipeline {
    stream_idx: usize,
    time_base: ffmpeg_next::Rational,
    decoder: ffmpeg_next::decoder::Video,
    normalizer: VideoFrameNormalizer,
    decoded_frame: ffmpeg_next::frame::Video,
}

struct RollAudioPipeline {
    stream_idx: usize,
    time_base: ffmpeg_next::Rational,
    decoder: ffmpeg_next::decoder::Audio,
    resampler: ffmpeg_next::software::resampling::Context,
    decoded_frame: ffmpeg_next::frame::Audio,
    resampled_frame: ffmpeg_next::frame::Audio,
    resampled_capacity: usize,
    frames_emitted: u64,
}

fn open_video_pipeline(ictx: &ffmpeg_next::format::context::Input) -> Result<RollVideoPipeline> {
    let (stream_idx, time_base, params) = ictx
        .streams()
        .best(ffmpeg_next::media::Type::Video)
        .map(|s| (s.index(), s.time_base(), s.parameters()))
        .context("No video stream found in roll file")?;

    let mut decoder = ffmpeg_next::codec::context::Context::from_parameters(params)?
        .decoder()
        .video()
        .context("Failed to create video decoder")?;
    decoder.set_threading(ffmpeg_next::codec::threading::Config::default());

    Ok(RollVideoPipeline {
        stream_idx,
        time_base,
        decoder,
        normalizer: VideoFrameNormalizer::new(0),
        decoded_frame: ffmpeg_next::frame::Video::empty(),
    })
}

fn open_audio_pipeline(ictx: &ffmpeg_next::format::context::Input) -> Option<RollAudioPipeline> {
    let (stream_idx, time_base, params) = ictx
        .streams()
        .best(ffmpeg_next::media::Type::Audio)
        .map(|s| (s.index(), s.time_base(), s.parameters()))?;
    let decoder = match ffmpeg_next::codec::context::Context::from_parameters(params)
        .and_then(|c| c.decoder().audio())
    {
        Ok(dec) => dec,
        Err(e) => {
            tracing::warn!("Could not open roll audio stream: {e}");
            return None;
        }
    };
    let layout = if decoder.channel_layout().is_empty() {
        ffmpeg_next::ChannelLayout::default(decoder.channels().max(1) as i32)
    } else {
        decoder.channel_layout()
    };
    let resampler = create_audio_resampler(decoder.format(), layout, decoder.rate())?;
    Some(RollAudioPipeline {
        stream_idx,
        time_base,
        decoder,
        resampler,
        decoded_frame: ffmpeg_next::frame::Audio::empty(),
        resampled_frame: ffmpeg_next::frame::Audio::empty(),
        resampled_capacity: 0,
        frames_emitted: 0,
    })
}

fn init_local_sink(
    audio_tap: &AudioTap,
) -> (
    Option<crate::devices::audio::SharedPlaybackGuard>,
    Option<Sink>,
) {
    let Ok((guard, handle)) = crate::devices::audio::initialize_rodio_playback() else {
        return (None, None);
    };
    let sink = Sink::try_new(&handle).ok();
    if let Some(ref s) = sink {
        s.set_volume(audio_tap.game_volume().clamp(0.0, 1.0));
    }
    (Some(guard), sink)
}

fn rescale_pts_us(pts: i64, time_base: ffmpeg_next::Rational) -> i64 {
    unsafe {
        ffmpeg_next::sys::av_rescale_q(
            pts,
            time_base.into(),
            ffmpeg_next::Rational(1, 1_000_000).into(),
        )
    }
}

struct RollWorker {
    config: PrerollWorkerConfig,
    timing: RollTiming,
    local_sink: Option<Sink>,
    _rodio_guard: Option<crate::devices::audio::SharedPlaybackGuard>,
    preroll_audio_active: bool,
    silent_audio_emitted_us: i64,
}

impl RollWorker {
    fn new(config: PrerollWorkerConfig) -> Self {
        let timing = RollTiming::new(&config);
        let (rodio_guard, local_sink) = init_local_sink(&config.audio_tap);
        Self {
            config,
            timing,
            local_sink,
            _rodio_guard: rodio_guard,
            preroll_audio_active: true,
            silent_audio_emitted_us: 0,
        }
    }

    fn stopped(&self) -> bool {
        self.config.stop_requested.load(Ordering::Relaxed)
    }

    fn sync_local_volume(&self) {
        if let Some(ref sink) = self.local_sink {
            sink.set_volume(self.config.audio_tap.game_volume().clamp(0.0, 1.0));
        }
    }

    fn wait_until_video_pts(&self, frame_pts_us: i64) {
        let target_time =
            self.timing.start_time + Duration::from_micros(frame_pts_us.max(0) as u64);
        while !self.stopped() {
            let now = Instant::now();
            if target_time <= now {
                break;
            }
            let sleep_dur = target_time - now;
            if sleep_dur <= Duration::from_millis(1) {
                break;
            }
            thread::sleep(sleep_dur.min(Duration::from_millis(50)));
        }
    }

    fn wait_until_audio_pts(&self, pts_sec: f64) {
        while !self.stopped() {
            let elapsed_sec = self.timing.start_time.elapsed().as_secs_f64();
            if pts_sec <= elapsed_sec + 0.05 {
                break;
            }
            let sleep_secs = (pts_sec - (elapsed_sec + 0.05)).min(0.05);
            thread::sleep(Duration::from_secs_f64(sleep_secs));
        }
    }

    fn emit_silent_audio_up_to(&mut self, pts_us: i64) {
        if !self.preroll_audio_active {
            return;
        }
        let target_silent_us = pts_us.max(0).min(self.timing.audio_cutoff_us);
        while self.silent_audio_emitted_us + SILENT_CHUNK_US <= target_silent_us {
            self.config.audio_tap.submit_preroll_audio(
                &SILENT_CHUNK,
                AudioFormat {
                    rate: 48000,
                    channels: 2,
                },
                self.timing.start_epoch_us + self.silent_audio_emitted_us,
            );
            self.silent_audio_emitted_us += SILENT_CHUNK_US;
        }
    }

    fn maybe_end_preroll_audio(&mut self, pts_us: i64) {
        if self.timing.mode == RollMode::Preroll
            && self.preroll_audio_active
            && pts_us >= self.timing.t_mid_us
        {
            self.preroll_audio_active = false;
            self.config.audio_tap.set_broadcast_preroll_active(false);
        }
    }

    fn publish_normalized_video_frame(&self, video: &mut RollVideoPipeline) {
        let Ok(Some(frame)) =
            normalize_decoded_video_frame(&video.decoded_frame, &mut video.normalizer, 0)
        else {
            return;
        };
        let color_range = match video.decoded_frame.color_range() {
            ffmpeg_next::color::Range::JPEG => ColorRange::Full,
            _ => ColorRange::Limited,
        };
        let raw_frame = Arc::new(RawFrame {
            captured_at: crate::replay::now_us(),
            rate: crate::replay::config::Rate::from_fps(60),
            width: frame.width,
            height: frame.height,
            data: frame.data,
            format: frame.format,
            color_range,
        });
        let _ = self.config.frame_tx.try_send(raw_frame);
        (self.config.repaint)();
    }

    fn emit_video_frame(&mut self, video: &mut RollVideoPipeline, has_audio: bool) {
        let frame_pts_us = video
            .decoded_frame
            .pts()
            .map(|pts| rescale_pts_us(pts, video.time_base))
            .unwrap_or_else(|| self.timing.start_time.elapsed().as_micros() as i64);

        self.wait_until_video_pts(frame_pts_us);
        if self.stopped() {
            return;
        }

        self.sync_local_volume();
        if !has_audio {
            self.emit_silent_audio_up_to(frame_pts_us);
        }
        self.maybe_end_preroll_audio(frame_pts_us);
        self.publish_normalized_video_frame(video);
        self.config
            .position_us
            .store(frame_pts_us.min(self.timing.total_us), Ordering::Relaxed);
    }

    fn handle_video_packet(
        &mut self,
        video: &mut RollVideoPipeline,
        packet: &ffmpeg_next::Packet,
        has_audio: bool,
    ) {
        if video.decoder.send_packet(packet).is_err() {
            return;
        }
        while video
            .decoder
            .receive_frame(&mut video.decoded_frame)
            .is_ok()
        {
            if self.stopped() {
                break;
            }
            self.emit_video_frame(video, has_audio);
        }
    }

    fn submit_audio_samples(&mut self, samples: &mut [f32], audio_pts_us: i64, vol: f32) {
        if vol < 0.999 {
            for s in samples.iter_mut() {
                *s *= vol;
            }
        }
        if self.preroll_audio_active {
            self.config.audio_tap.submit_preroll_audio(
                samples,
                AudioFormat {
                    rate: 48000,
                    channels: 2,
                },
                self.timing.start_epoch_us + audio_pts_us,
            );
        }
        if let Some(ref sink) = self.local_sink {
            sink.set_volume(self.config.audio_tap.game_volume().clamp(0.0, 1.0));
            if vol > 0.001 {
                sink.append(SamplesBuffer::new(2, 48000, samples.to_vec()));
            }
        }
    }

    fn process_audio_frame(&mut self, audio: &mut RollAudioPipeline) {
        if !resample_audio_frame_into(
            &mut audio.resampler,
            &audio.decoded_frame,
            &mut audio.resampled_frame,
            &mut audio.resampled_capacity,
        ) {
            return;
        }
        let frames = audio.resampled_frame.samples();
        let samples_count = frames * 2;
        if samples_count == 0 {
            return;
        }
        let fallback_pts_us = ((audio.frames_emitted * 1_000_000) / 48_000) as i64;
        let audio_pts_us = audio
            .decoded_frame
            .pts()
            .map(|pts| rescale_pts_us(pts, audio.time_base))
            .unwrap_or(fallback_pts_us)
            .max(0);
        audio.frames_emitted += frames as u64;

        let pts_sec = audio_pts_us as f64 / 1_000_000.0;
        self.wait_until_audio_pts(pts_sec);
        if self.stopped() {
            return;
        }
        if self.timing.mode == RollMode::Preroll && pts_sec >= self.timing.t_mid {
            self.maybe_end_preroll_audio(self.timing.t_mid_us);
            return;
        }
        let vol = self.timing.audio_fade_volume(pts_sec);
        let plane = audio.resampled_frame.plane_mut::<f32>(0);
        let valid_len = samples_count.min(plane.len());
        self.submit_audio_samples(&mut plane[..valid_len], audio_pts_us, vol);
    }

    fn handle_audio_packet(&mut self, audio: &mut RollAudioPipeline, packet: &ffmpeg_next::Packet) {
        if audio.decoder.send_packet(packet).is_err() {
            return;
        }
        while audio
            .decoder
            .receive_frame(&mut audio.decoded_frame)
            .is_ok()
        {
            if self.stopped() {
                break;
            }
            self.process_audio_frame(audio);
        }
    }

    fn wait_until_roll_complete(&mut self, has_audio: bool) {
        while !self.stopped() {
            self.sync_local_volume();
            let elapsed = self.timing.start_time.elapsed().as_micros() as i64;
            if !has_audio {
                self.emit_silent_audio_up_to(elapsed);
            }
            self.maybe_end_preroll_audio(elapsed);
            self.config
                .position_us
                .store(elapsed.min(self.timing.total_us), Ordering::Relaxed);
            (self.config.repaint)();
            if elapsed >= self.timing.total_us {
                break;
            }
            thread::sleep(Duration::from_millis(16));
        }
    }
}

fn run_preroll_worker(config: PrerollWorkerConfig) -> Result<()> {
    ffmpeg_next::init().context("Failed to init FFmpeg")?;
    let mut ictx = ffmpeg_next::format::input(&config.path)
        .with_context(|| format!("Failed to open roll video file {:?}", config.path))?;

    let mut video = open_video_pipeline(&ictx)?;
    let mut audio = open_audio_pipeline(&ictx);
    let has_audio = audio.is_some();
    let mut worker = RollWorker::new(config);

    for (stream, packet) in ictx.packets() {
        if worker.stopped() {
            break;
        }
        let stream_idx = stream.index();
        if stream_idx == video.stream_idx {
            worker.handle_video_packet(&mut video, &packet, has_audio);
        } else if let Some(ref mut audio_pipe) = audio {
            if stream_idx == audio_pipe.stream_idx {
                worker.handle_audio_packet(audio_pipe, &packet);
            }
        }
    }

    worker.wait_until_roll_complete(has_audio);
    worker
        .config
        .position_us
        .store(worker.timing.total_us, Ordering::Relaxed);
    worker.config.is_finished.store(true, Ordering::Release);
    (worker.config.repaint)();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fade_alpha_calculations() {
        let player = PrerollPlayer {
            mode: RollMode::Preroll,
            duration_secs: 10.0,
            position_us: Arc::new(AtomicI64::new(0)),
            is_finished: Arc::new(AtomicBool::new(false)),
            stop_requested: Arc::new(AtomicBool::new(false)),
            frame_rx: crossbeam_channel::unbounded().1,
            latest_frame: None,
            thread_handle: None,
            audio_tap: Arc::new(AudioTap::default()),
            transition_duration_secs: 1.0,
        };

        // At t = 0 (start), alpha is 0.0
        assert_eq!(player.fade_alpha(), 0.0);
        assert!(!player.is_in_fade_in_phase());

        // At t = 8.0 (before transition start at 9.0), alpha is 0.0
        player.position_us.store(8_000_000, Ordering::Relaxed);
        assert_eq!(player.fade_alpha(), 0.0);
        assert!(!player.is_in_fade_in_phase());

        // At t = 9.0 (transition start), alpha is 0.0
        player.position_us.store(9_000_000, Ordering::Relaxed);
        assert_eq!(player.fade_alpha(), 0.0);

        // At t = 9.25 (halfway through fade-out), alpha is ~0.5
        player.position_us.store(9_250_000, Ordering::Relaxed);
        let alpha = player.fade_alpha();
        assert!((alpha - 0.5).abs() < 0.01);
        assert!(!player.is_in_fade_in_phase());

        // At t = 9.5 (midpoint, completely black), alpha is 1.0
        player.position_us.store(9_500_000, Ordering::Relaxed);
        assert_eq!(player.fade_alpha(), 1.0);
        assert!(player.is_in_fade_in_phase());

        // At t = 9.75 (halfway through fade-in), alpha is ~0.5
        player.position_us.store(9_750_000, Ordering::Relaxed);
        let alpha = player.fade_alpha();
        assert!((alpha - 0.5).abs() < 0.01);
        assert!(player.is_in_fade_in_phase());

        // At t = 10.0 (end of transition), alpha is 0.0
        player.position_us.store(10_000_000, Ordering::Relaxed);
        assert_eq!(player.fade_alpha(), 0.0);
        assert!(player.is_in_fade_in_phase());
        assert!(player.is_completed());
    }

    #[test]
    fn test_outro_fade_alpha_calculations() {
        let player = PrerollPlayer {
            mode: RollMode::Outro,
            duration_secs: 10.0,
            position_us: Arc::new(AtomicI64::new(0)),
            is_finished: Arc::new(AtomicBool::new(false)),
            stop_requested: Arc::new(AtomicBool::new(false)),
            frame_rx: crossbeam_channel::unbounded().1,
            latest_frame: None,
            thread_handle: None,
            audio_tap: Arc::new(AudioTap::default()),
            transition_duration_secs: 1.0,
        };

        // At t = 0 (start of outro transition), alpha is 0.0, in fade-out phase (live stream visible)
        assert_eq!(player.fade_alpha(), 0.0);
        assert!(player.is_in_fade_out_phase());

        // At t = 0.25 (halfway through fade-out of live stream), alpha is ~0.5
        player.position_us.store(250_000, Ordering::Relaxed);
        let alpha = player.fade_alpha();
        assert!((alpha - 0.5).abs() < 0.01);
        assert!(player.is_in_fade_out_phase());

        // At t = 0.5 (midpoint, completely black, outro video takes over), alpha is 1.0
        player.position_us.store(500_000, Ordering::Relaxed);
        assert_eq!(player.fade_alpha(), 1.0);
        assert!(!player.is_in_fade_out_phase());

        // At t = 0.75 (halfway through fade-in of outro video), alpha is ~0.5
        player.position_us.store(750_000, Ordering::Relaxed);
        let alpha = player.fade_alpha();
        assert!((alpha - 0.5).abs() < 0.01);
        assert!(!player.is_in_fade_out_phase());

        // At t = 1.0 (end of entry transition), alpha is 0.0
        player.position_us.store(1_000_000, Ordering::Relaxed);
        assert_eq!(player.fade_alpha(), 0.0);
        assert!(!player.is_in_fade_out_phase());
        assert!(!player.is_completed());

        // At t = 5.0 (middle of outro playback), alpha is 0.0
        player.position_us.store(5_000_000, Ordering::Relaxed);
        assert_eq!(player.fade_alpha(), 0.0);
        assert!(!player.is_in_fade_out_phase());

        // At t = 10.0 (end of outro video), completed is true
        player.position_us.store(10_000_000, Ordering::Relaxed);
        assert_eq!(player.fade_alpha(), 0.0);
        assert!(player.is_completed());
    }

    #[test]
    fn test_remaining_secs() {
        let player = PrerollPlayer {
            mode: RollMode::Preroll,
            duration_secs: 15.0,
            position_us: Arc::new(AtomicI64::new(5_000_000)),
            is_finished: Arc::new(AtomicBool::new(false)),
            stop_requested: Arc::new(AtomicBool::new(false)),
            frame_rx: crossbeam_channel::unbounded().1,
            latest_frame: None,
            thread_handle: None,
            audio_tap: Arc::new(AudioTap::default()),
            transition_duration_secs: 1.0,
        };

        assert!((player.remaining_secs() - 10.0).abs() < 0.001);
    }

    #[test]
    fn test_preroll_frame_pool_and_audio_resampler_buffer_reuse() {
        ffmpeg_next::init().unwrap();

        // 1. Pooled video frame buffer reuse (>= MIN_POOLED_FRAME_BYTES: 320x240 YUV420P = 115,200 B)
        let mut decoded =
            ffmpeg_next::frame::Video::new(ffmpeg_next::format::Pixel::YUV420P, 320, 240);
        decoded.data_mut(0).fill(0x55);
        decoded.data_mut(1).fill(0x80);
        decoded.data_mut(2).fill(0x80);
        let mut normalizer = VideoFrameNormalizer::new(0);

        let frame1 = normalize_decoded_video_frame(&decoded, &mut normalizer, 0)
            .unwrap()
            .unwrap();
        assert!(
            !normalizer.has_scaler(),
            "Renderable YUV420P preroll frames must bypass swscale"
        );
        let ptr1 = frame1.data.as_ptr();
        let raw1 = RawFrame {
            captured_at: 0,
            rate: crate::replay::config::Rate::from_fps(60),
            width: frame1.width,
            height: frame1.height,
            data: frame1.data,
            format: frame1.format,
            color_range: ColorRange::Limited,
        };
        // Dropping `raw1` returns its backing `Vec<u8>` to the global frame buffer pool.
        drop(raw1);

        let frame2 = normalize_decoded_video_frame(&decoded, &mut normalizer, 0)
            .unwrap()
            .unwrap();
        assert_eq!(
            frame2.data.as_ptr(),
            ptr1,
            "Subsequent preroll frames must reuse the recycled pooled buffer"
        );
        crate::video::types::recycle_frame_buffer(frame2.data);

        // 2. Reusable audio resampler output buffer (`resample_audio_frame_into`)
        let mut rsm = create_audio_resampler(
            ffmpeg_next::format::Sample::F32(ffmpeg_next::format::sample::Type::Planar),
            ffmpeg_next::ChannelLayout::STEREO,
            44_100,
        )
        .expect("create 44.1kHz -> 48kHz resampler");
        let mut in_audio = ffmpeg_next::frame::Audio::new(
            ffmpeg_next::format::Sample::F32(ffmpeg_next::format::sample::Type::Planar),
            1024,
            ffmpeg_next::ChannelLayout::STEREO,
        );
        in_audio.set_rate(44_100);
        in_audio.plane_mut::<f32>(0).fill(0.25);
        in_audio.plane_mut::<f32>(1).fill(-0.25);

        let mut resampled_audio = ffmpeg_next::frame::Audio::empty();
        let mut resampled_capacity = 0usize;
        assert!(resample_audio_frame_into(
            &mut rsm,
            &in_audio,
            &mut resampled_audio,
            &mut resampled_capacity,
        ));
        let audio_ptr = resampled_audio.data(0).as_ptr();
        let audio_cap = resampled_capacity;
        assert!(audio_cap >= 2048);

        for _ in 0..8 {
            assert!(resample_audio_frame_into(
                &mut rsm,
                &in_audio,
                &mut resampled_audio,
                &mut resampled_capacity,
            ));
            assert_eq!(resampled_audio.data(0).as_ptr(), audio_ptr);
            assert_eq!(resampled_capacity, audio_cap);
        }
    }
}
