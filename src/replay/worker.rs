use super::{
    clipboard::ReserveRequest,
    config::FrameSize,
    encoder::{AudioEncoder, AudioExportSource, AudioWindow, ClipPayload, VideoEncoder},
    ring::{AudioClip, AudioClipRequest, ClipWindow, History},
    *,
};
use anyhow::{ensure, Result};
use std::{
    collections::VecDeque,
    path::Path,
    time::{Duration, Instant},
};

pub(super) struct AudioChannelPair {
    pub ready: Receiver<AudioBlock>,
    pub free: Sender<AudioBlock>,
}

pub(super) struct WorkerChannels {
    pub video: Arc<queue::WorkQueue>,
    pub game_audio: AudioChannelPair,
    pub mic_audio: AudioChannelPair,
    pub saves: Receiver<Save>,
}

struct Session {
    video: VideoEncoder,
    audio: AudioEncoder,
    width: u32,
    height: u32,
    epoch: i64,
    schedule: VideoSchedule,
    audio_clock: AudioClock,
    mic_clock: AudioClock,
    mixer: TimelineMixer,
    generation: u64,
}

/// Preserve every increasing capture timestamp. Rounding to nominal FPS ticks
/// can merge distinct pictures when timestamps jitter or the actual capture
/// rate differs slightly from its advertised rate. Queue processing time never
/// changes playback timing; keyframes follow elapsed capture time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ScheduleOutput {
    pub repeats: Vec<(i64, bool)>,
    pub pts: i64,
    pub key: bool,
}

#[cfg(test)]
impl ScheduleOutput {
    pub fn all_frames(self) -> impl Iterator<Item = (i64, bool)> {
        self.repeats
            .into_iter()
            .chain(std::iter::once((self.pts, self.key)))
    }
}

pub(super) struct VideoSchedule {
    epoch: i64,
    last_tick: Option<i64>,
    last_key_tick: Option<i64>,
}
impl VideoSchedule {
    pub(super) fn new(epoch: i64) -> Self {
        Self {
            epoch,
            last_tick: None,
            last_key_tick: None,
        }
    }
    pub(super) fn accept(&mut self, at: i64) -> Option<ScheduleOutput> {
        if at < self.epoch {
            return None;
        }
        let tick =
            ((at - self.epoch) as f64 * config::OUTPUT_FPS as f64 / 1_000_000.0).round() as i64;
        if self.last_tick.is_some_and(|last| tick <= last) {
            return None;
        }
        let rate = config::Rate::from_fps(config::OUTPUT_FPS);
        let pts = self.epoch + rate.us(tick);
        let key = self.last_key_tick.is_none_or(|k| tick - k >= 60);
        if key {
            self.last_key_tick = Some(tick);
        }
        self.last_tick = Some(tick);
        Some(ScheduleOutput {
            repeats: Vec::new(),
            pts,
            key,
        })
    }
}

struct BlockTiming {
    start: f64,
    step: f64,
}

/// Maps timestamped capture samples to a fixed 48 kHz timeline. Resampling and gap
/// repair affect only the recording, never the playback source.
pub(crate) struct AudioClock {
    pending: VecDeque<[f32; 2]>,
    next: i64,
    frame_start: i64,
    previous: Option<(f64, [f32; 2])>,
    clock_error: f64,
}
impl AudioClock {
    pub(crate) fn new() -> Self {
        Self {
            pending: VecDeque::new(),
            next: 0,
            frame_start: 0,
            previous: None,
            clock_error: 0.,
        }
    }

    fn resolve_block_timing(&mut self, block: &AudioBlock, epoch: i64) -> BlockTiming {
        let channels = block.channels as usize;
        let observed_start = (block.at - epoch) as f64 * 48000. / 1e6;
        let nominal_step = 48000. / block.rate as f64;
        let mut start = observed_start;
        let mut step = nominal_step;
        if let Some((previous, _)) = self.previous {
            let expected_start = previous + nominal_step;
            // ALSA read timestamps can jump while the PCM samples are perfectly
            // continuous. Only explicit capture/queue loss may insert silence or
            // discard overlapping samples. Smooth clock drift without splicing
            // the waveform at each read boundary.
            if block.continuous {
                start = expected_start;
                self.clock_error += (observed_start - expected_start - self.clock_error) * 0.02;
                let count = (block.len / channels).max(1) as f64;
                step *= 1. + (self.clock_error / count * 0.02).clamp(-0.001, 0.001);
            } else {
                self.clock_error = 0.;
            }
        }
        // The first block may arrive after video starts. Leave the real startup offset intact.
        if self.previous.is_none() && start > self.next as f64 {
            let first = start.round() as i64;
            self.next = first;
            self.frame_start = first;
        }
        BlockTiming { start, step }
    }

    fn interpolate_to(&mut self, at: f64, sample: [f32; 2], step: f64) -> Result<()> {
        if let Some((previous_at, previous)) = self.previous {
            if at <= previous_at {
                return Ok(());
            }
            ensure!(at - previous_at < 12000., "Audio capture gap");
            while (self.next as f64) <= at {
                let fraction =
                    ((self.next as f64 - previous_at) / (at - previous_at)).clamp(0., 1.) as f32;
                // Missing blocks become silence, not time compression or a long held sample.
                let output = if at - previous_at > step * 4. {
                    [0.; 2]
                } else {
                    [
                        previous[0] + fraction * (sample[0] - previous[0]),
                        previous[1] + fraction * (sample[1] - previous[1]),
                    ]
                };
                self.pending.push_back(output);
                self.next += 1;
            }
        }
        self.previous = Some((at, sample));
        Ok(())
    }

    pub(crate) fn append(&mut self, block: &AudioBlock, epoch: i64) -> Result<()> {
        ensure!(block.rate > 0 && block.channels > 0, "Invalid audio format");
        let channels = block.channels as usize;
        let timing = self.resolve_block_timing(block, epoch);
        for (i, input) in block.samples[..block.len]
            .chunks_exact(channels)
            .enumerate()
        {
            let at = timing.start + i as f64 * timing.step;
            if at < 0. {
                continue;
            }
            let sample = [input[0], input[usize::from(channels > 1)]];
            self.interpolate_to(at, sample, timing.step)?;
        }
        Ok(())
    }

    pub(crate) fn append_recovering(&mut self, block: &AudioBlock, epoch: i64) -> Result<bool> {
        if self.append(block, epoch).is_ok() {
            return Ok(false);
        }
        // Re-anchor only the recording resampler. The existing encoder and A/V
        // history remain valid; PTS preserves the gap instead of moving audio early.
        *self = Self::new();
        self.append(block, epoch)?;
        Ok(true)
    }

    pub(crate) fn take_into(&mut self, out: &mut Vec<[f32; 2]>) -> Option<i64> {
        if self.pending.len() < config::AUDIO_FRAME_SIZE {
            return None;
        }
        let at = self.frame_start;
        self.frame_start += config::AUDIO_FRAME_SIZE as i64;
        out.clear();
        out.extend(self.pending.drain(..config::AUDIO_FRAME_SIZE));
        Some(at)
    }

    #[cfg(test)]
    pub(crate) fn take(&mut self) -> Option<(i64, Vec<[f32; 2]>)> {
        let mut out = Vec::with_capacity(config::AUDIO_FRAME_SIZE);
        self.take_into(&mut out).map(|at| (at, out))
    }
}

/// Audio sources mixed into the replay track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MixSource {
    Game = 0,
    Mic = 1,
}
const MIX_SOURCES: usize = 2;

/// A source that falls this far (in 48 kHz samples) behind the furthest source
/// is treated as silent so a stopped/unplugged input cannot stall the recording.
const MIX_MAX_LAG: i64 = 48_000;
/// Forward jumps larger than this (10 s) restart the mix timeline.
const MIX_MAX_GAP: i64 = 10 * 48_000;

/// Sums independently clocked sources onto one 48 kHz timeline.
///
/// A frame is only encoded once every *live* source has delivered audio for
/// that whole span. Emitting as soon as one source is ready (the previous
/// behavior) dropped the other source's late samples, so game and microphone
/// audio alternately cut each other out.
pub(crate) struct TimelineMixer {
    /// Unlimited sums, starting at `next_out`.
    pending: VecDeque<[f32; 2]>,
    next_out: i64,
    started: bool,
    emitted: bool,
    /// Absolute end (exclusive) of the samples each source has delivered.
    ends: [Option<i64>; MIX_SOURCES],
}

impl TimelineMixer {
    pub(crate) fn new() -> Self {
        Self {
            pending: VecDeque::new(),
            next_out: 0,
            started: false,
            emitted: false,
            ends: [None; MIX_SOURCES],
        }
    }

    fn align_timeline(&mut self, start_sample: i64) -> bool {
        if !self.started {
            self.next_out = start_sample;
            self.started = true;
            return true;
        }
        if start_sample - self.next_out > MIX_MAX_GAP {
            // A long pause/re-anchor: don't buffer seconds of silence. The encoder
            // PTS carries the gap, exactly like an AudioClock re-anchor.
            self.pending.clear();
            self.next_out = start_sample;
            return true;
        }
        if start_sample < self.next_out && !self.emitted {
            // Nothing encoded yet: extend the timeline back so a source that
            // started slightly earlier is not truncated.
            let back_gap = self.next_out - start_sample;
            if back_gap > MIX_MAX_GAP {
                return false;
            }
            for _ in 0..back_gap {
                self.pending.push_front([0.0; 2]);
            }
            self.next_out = start_sample;
        }
        true
    }

    pub(crate) fn push(
        &mut self,
        source: MixSource,
        start_sample: i64,
        samples: &[[f32; 2]],
        volume: f32,
    ) {
        if samples.is_empty() {
            return;
        }
        let end = start_sample + samples.len() as i64;
        let slot = &mut self.ends[source as usize];
        *slot = Some(slot.map_or(end, |e| e.max(end)));
        if !self.align_timeline(start_sample) {
            return;
        }
        // Samples for already-encoded time cannot be mixed in anymore.
        let skip = (self.next_out - start_sample).max(0) as usize;
        if skip >= samples.len() {
            return;
        }
        let offset = (start_sample + skip as i64 - self.next_out) as usize;
        let valid = &samples[skip..];
        if self.pending.len() < offset + valid.len() {
            self.pending.resize(offset + valid.len(), [0.0; 2]);
        }
        for (i, s) in valid.iter().enumerate() {
            let out = &mut self.pending[offset + i];
            out[0] += s[0] * volume;
            out[1] += s[1] * volume;
        }
    }

    /// End of the span for which every live source has delivered audio.
    fn ready_end(&self) -> Option<i64> {
        let leader = self.ends.iter().flatten().copied().max()?;
        self.ends
            .iter()
            .flatten()
            .copied()
            .filter(|&end| leader - end <= MIX_MAX_LAG)
            .min()
    }

    pub(crate) fn take_into(&mut self, out: &mut Vec<[f32; 2]>) -> Option<i64> {
        let frame = config::AUDIO_FRAME_SIZE;
        if self.pending.len() < frame || self.next_out + frame as i64 > self.ready_end()? {
            return None;
        }
        let at = self.next_out;
        self.next_out += frame as i64;
        self.emitted = true;
        out.clear();
        out.extend(
            self.pending
                .drain(..frame)
                .map(|[l, r]| [soft_limit(l), soft_limit(r)]),
        );
        Some(at)
    }

    #[cfg(test)]
    pub(crate) fn take(&mut self) -> Option<(i64, Vec<[f32; 2]>)> {
        let mut out = Vec::with_capacity(config::AUDIO_FRAME_SIZE);
        self.take_into(&mut out).map(|at| (at, out))
    }
}

/// Transparent below -0.9 dBFS; above it, smoothly saturates towards ±1.0
/// instead of hard clipping when game and microphone peaks coincide.
#[inline]
fn soft_limit(x: f32) -> f32 {
    const KNEE: f32 = 0.9;
    let a = x.abs();
    if a <= KNEE {
        x
    } else {
        let over = (a - KNEE) / (1.0 - KNEE);
        (KNEE + (1.0 - KNEE) * over.tanh()).copysign(x)
    }
}

struct WorkerLoop {
    config: ReplayConfig,
    channels: WorkerChannels,
    shared: Arc<Shared>,
    session: Option<Session>,
    history: History,
    pending_save: Option<(Save, Instant)>,
    export_thread: Option<std::thread::JoinHandle<()>>,
    monitor: Instant,
    last_input: Instant,
    waiting_for_video: bool,
    pending_audio: Option<AudioBlock>,
    pending_mic: Option<AudioBlock>,
    audio_scratch: Vec<[f32; 2]>,
    prepared_generation: Option<u64>,
    previous_drops: u64,
}

impl WorkerLoop {
    fn new(config: ReplayConfig, channels: WorkerChannels, shared: Arc<Shared>) -> Self {
        let history = History::new(config.history_seconds);
        let now = Instant::now();
        Self {
            config,
            channels,
            shared,
            session: None,
            history,
            pending_save: None,
            export_thread: None,
            monitor: now,
            last_input: now,
            waiting_for_video: false,
            pending_audio: None,
            pending_mic: None,
            audio_scratch: Vec::with_capacity(config::AUDIO_FRAME_SIZE),
            prepared_generation: None,
            previous_drops: 0,
        }
    }

    fn invalidate_changed_surface(&mut self) {
        let current_gen = self.shared.generation.load(Ordering::Acquire);
        let Some(s) = self
            .session
            .as_ref()
            .filter(|s| s.generation != current_gen)
        else {
            return;
        };
        self.shared.record_reset(format!(
            "Rendered image dimensions changed (previously {} × {})",
            s.width, s.height
        ));
        self.session = None;
        self.history.clear();
        self.pending_save = None;
    }

    fn reap_finished_export(&mut self) {
        if self
            .export_thread
            .as_ref()
            .is_some_and(std::thread::JoinHandle::is_finished)
        {
            let _ = self.export_thread.take().unwrap().join();
        }
    }

    fn service_pool_allocation(&mut self) -> Result<()> {
        let Some(request) = self.channels.video.allocation_request() else {
            return Ok(());
        };
        let is_current = request.generation == self.shared.generation.load(Ordering::Acquire);
        if !is_current || self.prepared_generation == Some(request.generation) {
            return Ok(());
        }
        // Pool allocation is not a recording discontinuity. Only the
        // committed surface generation above can invalidate history.
        if self
            .channels
            .video
            .prepare(request, &self.shared.generation, &self.shared.stop)?
        {
            self.prepared_generation = Some(request.generation);
            self.shared
                .staging_bytes
                .store(request.plan.overhead, Ordering::Release);
            self.shared.processed_at.store(0, Ordering::Relaxed);
        }
        Ok(())
    }

    fn history_limit(&self, surface_overhead: usize) -> usize {
        self.config
            .budget()
            .saturating_sub(surface_overhead)
            .saturating_sub(self.shared.saving_bytes.load(Ordering::Acquire))
            .saturating_sub(self.shared.clipboard.bytes())
    }

    fn ensure_session(&mut self, frame: &VideoFrame) -> Result<bool> {
        let matches = self
            .session
            .as_ref()
            .is_some_and(|s| (s.width, s.height) == (frame.width, frame.height));
        if matches {
            return Ok(false);
        }
        if let Some(s) = &self.session {
            self.shared.record_reset(format!(
                "Video format changed: {} × {} → {} × {}",
                s.width, s.height, frame.width, frame.height,
            ));
        }
        self.history.clear();
        self.pending_save = None;
        self.shared.message("Starting hardware replay encoder…");
        let size = FrameSize {
            width: frame.width,
            height: frame.height,
        };
        let video = VideoEncoder::new(&self.config, size)?;
        let audio = AudioEncoder::new()?;
        self.session = Some(Session {
            video,
            audio,
            width: frame.width,
            height: frame.height,
            epoch: frame.at,
            schedule: VideoSchedule::new(frame.at),
            audio_clock: AudioClock::new(),
            mic_clock: AudioClock::new(),
            mixer: TimelineMixer::new(),
            generation: frame.generation,
        });
        self.shared.message("Buffering replay");
        Ok(true)
    }

    fn encode_video_frame(&mut self, frame: &VideoFrame, limit: usize) -> Result<()> {
        let s = self.session.as_mut().unwrap();
        let Some(output) = s.schedule.accept(frame.at) else {
            self.shared.video_dropped.fetch_add(1, Ordering::Relaxed);
            return Ok(());
        };
        for (repeat_pts, repeat_key) in output.repeats {
            for packet in s.video.repeat(repeat_pts, repeat_key)? {
                if packet.start >= s.epoch {
                    self.history.push(packet, limit);
                }
            }
        }
        for packet in s.video.encode(&frame.rgba, output.pts, output.key)? {
            if packet.start >= s.epoch {
                self.history.push(packet, limit);
            }
        }
        self.last_input = Instant::now();
        if self.waiting_for_video {
            self.shared
                .message("Replay resumed; earlier history preserved");
            self.waiting_for_video = false;
        }
        Ok(())
    }

    fn process_next_video_frame(
        &mut self,
        surface_overhead: usize,
        limit: &mut usize,
    ) -> Result<()> {
        // FIFO: temporary encoder delays must not throw away queued pictures.
        let Some(frame) = self.channels.video.receive(Duration::from_millis(5)) else {
            return Ok(());
        };
        if frame.generation != self.shared.generation.load(Ordering::Acquire) {
            self.channels.video.recycle(frame.generation, frame.rgba);
            return Ok(());
        }
        if self.ensure_session(&frame)? {
            *limit = self.history_limit(surface_overhead);
        }
        self.encode_video_frame(&frame, *limit)?;
        self.shared.processed_at.store(frame.at, Ordering::Release);
        self.channels.video.recycle(frame.generation, frame.rgba);
        Ok(())
    }

    fn drain_audio_source(&mut self, source: MixSource) -> Result<()> {
        for _ in 0..32 {
            if self.session.is_none() {
                break;
            }
            let video_at = self.shared.processed_at.load(Ordering::Acquire);
            let backlogged = self.channels.video.len() > 0
                || self.shared.gpu_pending.load(Ordering::Relaxed) > 0;
            let (pending, channel) = match source {
                MixSource::Game => (&mut self.pending_audio, &self.channels.game_audio),
                MixSource::Mic => (&mut self.pending_mic, &self.channels.mic_audio),
            };
            let Some(block) = next_audio_block(pending, &channel.ready, video_at, backlogged)
            else {
                break;
            };
            self.ingest_audio_block(source, &block)?;
            let channel = match source {
                MixSource::Game => &self.channels.game_audio,
                MixSource::Mic => &self.channels.mic_audio,
            };
            let _ = channel.free.try_send(block);
        }
        Ok(())
    }

    fn ingest_audio_block(&mut self, source: MixSource, block: &AudioBlock) -> Result<()> {
        let Some(session) = self.session.as_mut() else {
            return Ok(());
        };
        if block.at < session.epoch - 200_000 || block.at > now_us() {
            return Ok(());
        }
        match source {
            MixSource::Game => {
                if session
                    .audio_clock
                    .append_recovering(block, session.epoch)?
                {
                    self.shared
                        .message("Audio capture gap; continuing with earlier history preserved");
                }
                while let Some(at) = session.audio_clock.take_into(&mut self.audio_scratch) {
                    let vol = f32::from_bits(self.shared.game_volume.load(Ordering::Relaxed));
                    session
                        .mixer
                        .push(MixSource::Game, at, &self.audio_scratch, vol);
                }
            }
            MixSource::Mic => {
                let _ = session.mic_clock.append_recovering(block, session.epoch)?;
                while let Some(at) = session.mic_clock.take_into(&mut self.audio_scratch) {
                    session
                        .mixer
                        .push(MixSource::Mic, at, &self.audio_scratch, 1.0);
                }
            }
        }
        Ok(())
    }

    fn encode_mixed_audio(&mut self, limit: usize) -> Result<()> {
        let Some(s) = self.session.as_mut() else {
            return Ok(());
        };
        while let Some(at) = s.mixer.take_into(&mut self.audio_scratch) {
            for mut packet in s.audio.encode(&self.audio_scratch, at)? {
                // Preserve the encoder's AAC priming offset.
                packet
                    .packet
                    .set_pts(packet.packet.pts().map(|t| t + s.epoch));
                packet
                    .packet
                    .set_dts(packet.packet.dts().map(|t| t + s.epoch));
                packet.start += s.epoch;
                packet.end += s.epoch;
                if packet.end >= s.epoch {
                    self.history.push(packet, limit);
                }
            }
        }
        Ok(())
    }

    fn check_video_idle(&mut self) {
        if self.last_input.elapsed() > Duration::from_secs(1)
            && self.session.is_some()
            && !self.waiting_for_video
        {
            // No new frames is a pause, not a new recording epoch. Saved history
            // and pending requests remain usable, within normal age/byte limits.
            self.waiting_for_video = true;
            self.shared
                .message("Waiting for rendered frames; earlier replay history preserved");
        }
    }

    fn poll_save_request(&mut self) {
        let Ok(save) = self.channels.saves.try_recv() else {
            return;
        };
        if self.export_thread.is_some() || self.pending_save.is_some() {
            if save.destination != Destination::ScrubPreview {
                self.shared.message("A replay save is already pending");
            }
            return;
        }
        if save.destination != Destination::ScrubPreview {
            self.shared
                .message("Waiting for queued frames before saving replay…");
        }
        self.pending_save = Some((save, Instant::now()));
    }

    fn process_pending_save(&mut self, surface_overhead: usize) -> Result<()> {
        let Some((save, requested)) = &self.pending_save else {
            return Ok(());
        };
        let wait_state = SaveWaitState {
            elapsed: requested.elapsed(),
            requested_at: save.at,
            processed_at: self.shared.processed_at.load(Ordering::Acquire),
            cpu_pending: self.channels.video.len(),
            gpu_pending: self.shared.gpu_pending.load(Ordering::Relaxed),
        };
        // Wait for asynchronously read-back/encoded packets through the keypress. A
        // stalled source gets a bounded timeout and a truthful shorter clip.
        let ready =
            self.history.end().is_some_and(|end| end >= save.at) || save_wait_expired(wait_state);
        if !ready {
            return Ok(());
        }
        let (save, _) = self.pending_save.take().unwrap();
        match save.destination {
            Destination::AudioClipboard => {
                self.dispatch_audio_clipboard_save(save, surface_overhead)
            }
            Destination::ScrubPreview => self.dispatch_scrub_preview(save, surface_overhead),
            Destination::File | Destination::Clipboard => {
                self.dispatch_video_save(save, surface_overhead)
            }
        }
    }

    fn dispatch_audio_clipboard_save(&mut self, save: Save, surface_overhead: usize) -> Result<()> {
        let clip = self.history.audio_clip(AudioClipRequest {
            window: ClipWindow {
                seconds: save.seconds,
                requested_end: save.at,
            },
            preroll_us: AUDIO_PREROLL_US,
        });
        match (clip, self.session.as_ref()) {
            (
                Some(AudioClip {
                    packets,
                    start,
                    end,
                }),
                Some(s),
            ) => {
                let source = AudioExportSource {
                    codec: s.audio.parameters(),
                    packets,
                    window: AudioWindow { start, end },
                };
                self.export_thread = spawn_audio_export(
                    &self.shared,
                    self.config.budget().saturating_sub(surface_overhead),
                    source,
                )?;
            }
            _ => self
                .shared
                .message("Audio copy failed: not enough replay audio yet"),
        }
        Ok(())
    }

    fn trim_for_pinned(&mut self, budget: ClipboardBudget) {
        self.shared
            .saving_bytes
            .store(budget.pinned, Ordering::Release);
        self.history.trim(
            budget
                .total_budget
                .saturating_sub(budget.surface_overhead)
                .saturating_sub(budget.pinned)
                .saturating_sub(self.shared.clipboard.bytes()),
        );
    }

    fn dispatch_scrub_preview(&mut self, save: Save, surface_overhead: usize) -> Result<()> {
        let Some((packets, s)) = self.history.snapshot(save.at).zip(self.session.as_ref()) else {
            *self.shared.scrub_snapshot.lock().unwrap() = Some(Err("insufficient_history".into()));
            return Ok(());
        };
        let pinned: usize = packets.iter().map(|p| p.bytes).sum();
        let request = ScrubPreviewRequest {
            preview_payload: ClipPayload {
                video: s.video.parameters()?,
                audio: s.audio.parameters(),
                packets: packets.clone(),
            },
            save_payload: ClipPayload {
                video: s.video.parameters()?,
                audio: s.audio.parameters(),
                packets,
            },
            directory: self.config.directory.clone(),
            size: FrameSize {
                width: s.width,
                height: s.height,
            },
        };
        self.trim_for_pinned(ClipboardBudget {
            total_budget: self.config.budget(),
            surface_overhead,
            pinned,
        });
        self.export_thread = Some(spawn_scrub_preview_thread(&self.shared, request)?);
        Ok(())
    }

    fn dispatch_video_save(&mut self, save: Save, surface_overhead: usize) -> Result<()> {
        let clip = self.history.clip(ClipWindow {
            seconds: save.seconds,
            requested_end: save.at,
        });
        let Some((packets, s)) = clip.zip(self.session.as_ref()) else {
            self.shared
                .message("Not enough decodable video and audio to save yet");
            return Ok(());
        };
        let budget = ClipboardBudget {
            total_budget: self.config.budget(),
            surface_overhead,
            pinned: packets.iter().map(|p| p.bytes).sum(),
        };
        let reservation = match reserve_clipboard_for_save(&self.shared, save.destination, budget) {
            Ok(reservation) => reservation,
            Err(error) => {
                self.shared.message(format!("Replay copy failed: {error}"));
                return Ok(());
            }
        };
        let request = VideoSaveRequest {
            payload: ClipPayload {
                video: s.video.parameters()?,
                audio: s.audio.parameters(),
                packets,
            },
            directory: self.config.directory.clone(),
            destination: save.destination,
            reservation,
        };
        self.trim_for_pinned(budget);
        self.export_thread = Some(spawn_video_save_thread(&self.shared, request)?);
        Ok(())
    }

    fn refresh_status_if_due(&mut self) -> Result<()> {
        if self.monitor.elapsed() <= Duration::from_millis(500) {
            return Ok(());
        }
        let available = config::available_memory();
        if available.is_some_and(|n| n < config::SAFETY_RESERVE) {
            anyhow::bail!("Low available RAM; replay released to protect playback");
        }
        let mut status = self.shared.status.lock().unwrap();
        status.seconds = self.history.duration();
        status.history_exhaustions = self.history.exhaustions;
        status.last_exhaustion = self.history.last_exhaustion.into();
        status.bytes = self.history.bytes + self.shared.saving_bytes.load(Ordering::Acquire);
        status.overhead = self.shared.staging_bytes.load(Ordering::Acquire);
        status.available = available;
        status.surface = self.session.as_ref().map(|s| (s.width, s.height));
        status.codec = config::VIDEO_ENCODER.into();
        status.video_dropped = self.shared.video_dropped.load(Ordering::Relaxed);
        status.recent_video_drops = status.video_dropped.saturating_sub(self.previous_drops);
        self.previous_drops = status.video_dropped;
        status.audio_dropped = self.shared.audio_dropped.load(Ordering::Relaxed);
        update_session_timings(&mut status, self.session.as_mut());
        self.monitor = Instant::now();
        Ok(())
    }

    fn step(&mut self) -> Result<()> {
        self.invalidate_changed_surface();
        self.reap_finished_export();
        self.service_pool_allocation()?;
        let surface_overhead = self.shared.staging_bytes.load(Ordering::Acquire);
        let mut limit = self.history_limit(surface_overhead);
        self.history.trim(limit);
        self.process_next_video_frame(surface_overhead, &mut limit)?;
        self.drain_audio_source(MixSource::Game)?;
        self.drain_audio_source(MixSource::Mic)?;
        self.encode_mixed_audio(limit)?;
        self.check_video_idle();
        self.invalidate_changed_surface();
        self.poll_save_request();
        self.process_pending_save(surface_overhead)?;
        self.refresh_status_if_due()
    }

    fn finish(mut self) {
        // Dropping a JoinHandle detaches an active save. It owns only encoded packets,
        // and its retained memory remains visible through Shared until it finishes.
        drop(self.export_thread);
        self.history.clear();
        drop(self.session);
        let mut status = self.shared.status.lock().unwrap();
        status.seconds = 0.;
        status.bytes = self.shared.saving_bytes.load(Ordering::Acquire);
        status.overhead = 0;
    }
}

fn update_session_timings(status: &mut Status, session: Option<&mut Session>) {
    let Some(s) = session else {
        return;
    };
    let timings = s.video.take_timings();
    if timings.frames > 0 {
        status.conversion_ms = timings.conversion_ms / timings.frames as f64;
        status.hardware_ms = timings.hardware_ms / timings.frames as f64;
    } else {
        status.conversion_ms = 0.;
        status.hardware_ms = 0.;
    }
    status.conversion_threads = s.video.conversion_threads();
    status.frame_interval_ms = 1000.0 / config::OUTPUT_FPS as f64;
}

struct ScrubPreviewRequest {
    preview_payload: ClipPayload,
    save_payload: ClipPayload,
    directory: String,
    size: FrameSize,
}

fn build_scrub_snapshot(request: ScrubPreviewRequest) -> Result<super::ScrubSnapshot> {
    let duration = (request
        .save_payload
        .packets
        .iter()
        .map(|p| p.end)
        .max()
        .unwrap()
        - request.save_payload.packets[0].start) as f64
        / 1e6;
    let preview_file = tempfile::Builder::new()
        .prefix("michadame-replay-scrub-")
        .suffix(".mp4")
        .tempfile()?;
    encoder::remux_mp4(preview_file.path(), request.preview_payload, false)?;
    Ok(super::ScrubSnapshot {
        packets: request.save_payload.packets,
        video: request.save_payload.video,
        audio: request.save_payload.audio,
        directory: request.directory,
        preview_file: Arc::new(preview_file),
        duration_secs: duration,
        width: request.size.width,
        height: request.size.height,
    })
}

fn spawn_scrub_preview_thread(
    shared: &Arc<Shared>,
    request: ScrubPreviewRequest,
) -> Result<std::thread::JoinHandle<()>> {
    let export_shared = shared.clone();
    shared.status.lock().unwrap().saving = true;
    let spawned = std::thread::Builder::new()
        .name("replay-scrub-preview".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                build_scrub_snapshot(request)
            }))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Replay preview writer panicked")));
            export_shared.saving_bytes.store(0, Ordering::Release);
            export_shared.status.lock().unwrap().saving = false;
            let mapped = result.map_err(|e| format!("Replay preview failed: {e:#}"));
            *export_shared.scrub_snapshot.lock().unwrap() = Some(mapped);
        });
    match spawned {
        Ok(thread) => Ok(thread),
        Err(e) => {
            shared.saving_bytes.store(0, Ordering::Release);
            shared.status.lock().unwrap().saving = false;
            Err(e.into())
        }
    }
}

#[derive(Clone, Copy)]
struct ClipboardBudget {
    total_budget: usize,
    surface_overhead: usize,
    pinned: usize,
}

fn reserve_clipboard_for_save(
    shared: &Shared,
    destination: Destination,
    budget: ClipboardBudget,
) -> Result<Option<clipboard::Reservation>> {
    if destination != Destination::Clipboard {
        return Ok(None);
    }
    // Encoded packet accounting includes 256 bytes per packet; add
    // room for MP4 tables. The writer enforces this upper bound.
    let limit = budget.pinned.saturating_add(1024 * 1024);
    let available_budget = budget
        .total_budget
        .saturating_sub(budget.surface_overhead)
        .saturating_sub(budget.pinned);
    shared
        .clipboard
        .reserve(ReserveRequest {
            limit,
            budget: available_budget,
        })
        .map(Some)
}

struct VideoSaveRequest {
    payload: ClipPayload,
    directory: String,
    destination: Destination,
    reservation: Option<clipboard::Reservation>,
}

fn execute_video_save(shared: &Shared, request: VideoSaveRequest) -> Result<String> {
    let duration = (request.payload.packets.iter().map(|p| p.end).max().unwrap()
        - request.payload.packets[0].start) as f64
        / 1e6;
    let Some(reservation) = request.reservation else {
        let path = save_file(&request.directory, request.payload)?;
        return Ok(format!("Saved {duration:.1}s: {}", path.display()));
    };
    ensure!(
        config::available_memory().is_some_and(
            |available| available > reservation.limit.saturating_add(config::SAFETY_RESERVE)
        ),
        "Not enough available RAM for the clipboard clip"
    );
    let file = shared.clipboard.file(".mp4")?;
    encoder::export_clipboard(file.path(), reservation.limit, request.payload)?;
    let size = shared.clipboard.publish(file, reservation)?;
    Ok(format!(
        "Copied {duration:.1}s to clipboard ({:.1} MiB)",
        size as f64 / 1_048_576.0
    ))
}

fn spawn_video_save_thread(
    shared: &Arc<Shared>,
    request: VideoSaveRequest,
) -> Result<std::thread::JoinHandle<()>> {
    let destination = request.destination;
    let export_shared = shared.clone();
    shared.status.lock().unwrap().saving = true;
    let spawned = std::thread::Builder::new()
        .name("replay-save".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                execute_video_save(&export_shared, request)
            }))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Replay writer panicked")));
            export_shared.saving_bytes.store(0, Ordering::Release);
            let mut status = export_shared.status.lock().unwrap();
            status.saving = false;
            status.message = match result {
                Ok(message) => message,
                Err(e) if destination == Destination::Clipboard => {
                    format!("Replay copy failed: {e:#}")
                }
                Err(e) => format!("Replay save failed: {e:#}"),
            };
        });
    match spawned {
        Ok(thread) => Ok(thread),
        Err(e) => {
            shared.saving_bytes.store(0, Ordering::Release);
            shared.status.lock().unwrap().saving = false;
            Err(e.into())
        }
    }
}

pub(super) fn run(
    config: ReplayConfig,
    channels: WorkerChannels,
    shared: &Arc<Shared>,
) -> Result<()> {
    // Best effort lower CPU priority for conversion/encoding, without changing app priority.
    unsafe {
        libc::setpriority(
            libc::PRIO_PROCESS,
            libc::syscall(libc::SYS_gettid) as u32,
            10,
        );
    }
    let mut worker = WorkerLoop::new(config, channels, shared.clone());
    while !worker.shared.stop.load(Ordering::Acquire) {
        worker.step()?;
    }
    worker.finish();
    Ok(())
}

fn next_audio_block(
    pending: &mut Option<AudioBlock>,
    audio: &Receiver<AudioBlock>,
    video_at: i64,
    backlogged: bool,
) -> Option<AudioBlock> {
    let block = pending.take().or_else(|| audio.try_recv().ok())?;
    let now = now_us();
    // Keep A/V history near the same media time while video catches up;
    // newer audio must not evict queued older video from short histories.
    // Also hold back near-future audio blocks (such as multi-chunk alert chimes
    // submitted when ALSA capture is idle) until wall-clock time reaches `block.at`.
    if (block.at > now && block.at <= now + 10_000_000)
        || (backlogged && block.at > video_at + 50_000)
    {
        *pending = Some(block);
        None
    } else {
        Some(block)
    }
}

/// Opus needs a few frames to converge when decoding starts mid-stream.
const AUDIO_PREROLL_US: i64 = 120_000;

fn execute_audio_mp3_export(
    shared: &Shared,
    reservation: clipboard::Reservation,
    source: AudioExportSource,
) -> Result<String> {
    ensure!(
        config::available_memory().is_some_and(
            |available| available > reservation.limit.saturating_add(config::SAFETY_RESERVE)
        ),
        "Not enough available RAM for the clipboard clip"
    );
    let file = shared.clipboard.file(".mp3")?;
    let duration =
        encoder::export_audio_mp3(file.as_file().try_clone()?, reservation.limit, source)?;
    let size = shared.clipboard.publish(file, reservation)?;
    Ok(format!(
        "Copied {duration:.1}s audio to clipboard ({:.1} MiB MP3)",
        size as f64 / 1_048_576.0
    ))
}

fn reserve_audio_clipboard(
    shared: &Shared,
    available_budget: usize,
    source: &AudioExportSource,
) -> Option<(usize, clipboard::Reservation)> {
    let pinned: usize = source.packets.iter().map(|p| p.bytes).sum();
    let seconds = (source.window.end - source.window.start).max(0) as usize / 1_000_000 + 1;
    // CBR MP3 plus ID3/Xing headers and slack; the writer enforces this bound.
    let limit = seconds * encoder::MP3_BITRATE / 8 * 11 / 10 + 256 * 1024;
    match shared.clipboard.reserve(ReserveRequest {
        limit,
        budget: available_budget.saturating_sub(pinned),
    }) {
        Ok(reservation) => Some((pinned, reservation)),
        Err(error) => {
            shared.message(format!("Audio copy failed: {error}"));
            None
        }
    }
}

/// Start the Ctrl+Shift+C MP3 export. Returns `Ok(None)` when the request is
/// rejected with a status message, and `Err` only if a thread cannot be spawned.
fn spawn_audio_export(
    shared: &Arc<Shared>,
    available_budget: usize,
    source: AudioExportSource,
) -> Result<Option<std::thread::JoinHandle<()>>> {
    let Some((pinned, reservation)) = reserve_audio_clipboard(shared, available_budget, &source)
    else {
        return Ok(None);
    };
    shared.saving_bytes.store(pinned, Ordering::Release);
    shared.status.lock().unwrap().saving = true;
    let export_shared = shared.clone();
    let spawned = std::thread::Builder::new()
        .name("replay-audio-save".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                execute_audio_mp3_export(&export_shared, reservation, source)
            }))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Audio writer panicked")));
            export_shared.saving_bytes.store(0, Ordering::Release);
            let mut status = export_shared.status.lock().unwrap();
            status.saving = false;
            status.message = match result {
                Ok(message) => message,
                Err(e) => format!("Audio copy failed: {e:#}"),
            };
        });
    match spawned {
        Ok(thread) => Ok(Some(thread)),
        Err(e) => {
            shared.saving_bytes.store(0, Ordering::Release);
            shared.status.lock().unwrap().saving = false;
            Err(e.into())
        }
    }
}

struct SaveWaitState {
    elapsed: Duration,
    requested_at: i64,
    processed_at: i64,
    cpu_pending: usize,
    gpu_pending: usize,
}

fn save_wait_expired(state: SaveWaitState) -> bool {
    // A busy queue may still contain the button-time picture. Allow catch-up,
    // while bounding waits if a driver/stream never makes further progress.
    state.elapsed > Duration::from_secs(30)
        || (state.elapsed > Duration::from_secs(2)
            && (state.processed_at >= state.requested_at
                || (state.cpu_pending == 0 && state.gpu_pending == 0)))
}

pub(crate) fn save_file(directory: &str, payload: ClipPayload) -> Result<std::path::PathBuf> {
    unsafe {
        libc::setpriority(
            libc::PRIO_PROCESS,
            libc::syscall(libc::SYS_gettid) as u32,
            10,
        );
        libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13);
    }
    let dir = Path::new(directory);
    std::fs::create_dir_all(dir)?;
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let path = dir.join(format!("replay-{time}.mp4"));
    let temporary = dir.join(format!(".replay-{time}.partial"));
    // Exclusive reservation; never overwrite an existing recording.
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let result = encoder::export(&temporary, payload);
    if let Err(e) = result {
        let _ = std::fs::remove_file(&temporary);
        return Err(e);
    }
    publish_completed_recording(&temporary, &path)?;
    Ok(path)
}

fn is_rename_noreplace_unsupported(err: &std::io::Error) -> bool {
    matches!(err.kind(), std::io::ErrorKind::Unsupported)
        || matches!(
            err.raw_os_error(),
            Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)
        )
}

fn is_hard_link_unsupported(err: &std::io::Error) -> bool {
    matches!(err.kind(), std::io::ErrorKind::Unsupported)
        || matches!(
            err.raw_os_error(),
            Some(libc::EPERM | libc::EOPNOTSUPP | libc::ENOSYS | libc::EINVAL | libc::EXDEV)
        )
}

fn os_rename_noreplace(temp_path: &Path, final_path: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let temp_c = std::ffi::CString::new(temp_path.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "temporary path contains interior NUL byte",
        )
    })?;
    let final_c = std::ffi::CString::new(final_path.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "destination path contains interior NUL byte",
        )
    })?;
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            temp_c.as_ptr(),
            libc::AT_FDCWD,
            final_c.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn reserve_exclusive_destination(final_path: &Path) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(final_path)
        .map(|_| ())
}

struct PublishOps<Rnr, Hl, Res, Ren, Rem> {
    rename_noreplace: Rnr,
    hard_link: Hl,
    reserve_excl: Res,
    rename: Ren,
    remove: Rem,
}

fn publish_completed_recording(temp_path: &Path, final_path: &Path) -> Result<()> {
    publish_completed_recording_with(
        temp_path,
        final_path,
        PublishOps {
            rename_noreplace: os_rename_noreplace,
            hard_link: |src: &Path, dst: &Path| std::fs::hard_link(src, dst),
            reserve_excl: reserve_exclusive_destination,
            rename: |src: &Path, dst: &Path| std::fs::rename(src, dst),
            remove: |p: &Path| std::fs::remove_file(p),
        },
    )
}

enum PublishStep {
    Done,
    Fallback,
}

fn try_hard_link_publish<Hl, Rem>(
    temp_path: &Path,
    final_path: &Path,
    hard_link: Hl,
    remove: &Rem,
) -> Result<PublishStep>
where
    Hl: FnOnce(&Path, &Path) -> std::io::Result<()>,
    Rem: Fn(&Path) -> std::io::Result<()>,
{
    match hard_link(temp_path, final_path) {
        Ok(()) => {
            if let Err(err) = remove(temp_path) {
                tracing::warn!(
                    "Replay saved to {:?}, but failed to remove temporary file {:?}: {}",
                    final_path,
                    temp_path,
                    err
                );
            }
            Ok(PublishStep::Done)
        }
        Err(err) if is_hard_link_unsupported(&err) => Ok(PublishStep::Fallback),
        Err(err) => {
            let _ = remove(temp_path);
            Err(err.into())
        }
    }
}

fn publish_completed_recording_with<Rnr, Hl, Res, Ren, Rem>(
    temp_path: &Path,
    final_path: &Path,
    ops: PublishOps<Rnr, Hl, Res, Ren, Rem>,
) -> Result<()>
where
    Rnr: FnOnce(&Path, &Path) -> std::io::Result<()>,
    Hl: FnOnce(&Path, &Path) -> std::io::Result<()>,
    Res: FnOnce(&Path) -> std::io::Result<()>,
    Ren: FnOnce(&Path, &Path) -> std::io::Result<()>,
    Rem: Fn(&Path) -> std::io::Result<()>,
{
    match (ops.rename_noreplace)(temp_path, final_path) {
        Ok(()) => return Ok(()),
        Err(err) if is_rename_noreplace_unsupported(&err) => {}
        Err(err) => {
            let _ = (ops.remove)(temp_path);
            return Err(err.into());
        }
    }
    if matches!(
        try_hard_link_publish(temp_path, final_path, ops.hard_link, &ops.remove)?,
        PublishStep::Done
    ) {
        return Ok(());
    }
    if let Err(err) = (ops.reserve_excl)(final_path) {
        let _ = (ops.remove)(temp_path);
        return Err(err.into());
    }
    if let Err(err) = (ops.rename)(temp_path, final_path) {
        let _ = (ops.remove)(final_path);
        let _ = (ops.remove)(temp_path);
        return Err(err.into());
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    fn block(at: i64, rate: u32, frames: usize) -> AudioBlock {
        let mut b = AudioBlock {
            samples: Box::new([0.; AUDIO_SAMPLES]),
            len: frames * 2,
            rate,
            channels: 2,
            at,
            continuous: false,
        };
        b.samples[..b.len].fill(0.5);
        b
    }
    #[test]
    fn audio_retains_start_offset_and_resamples() {
        let mut clock = AudioClock::new();
        clock.append(&block(100_000, 44100, 2205), 0).unwrap();
        let (pts, samples) = clock.take().unwrap();
        assert_eq!(pts, 4800);
        assert_eq!(samples.len(), config::AUDIO_FRAME_SIZE);
        assert!(samples.iter().all(|v| (v[0] - 0.5).abs() < 1e-6));
    }
    #[test]
    fn long_audio_gap_is_not_silently_time_compressed() {
        let mut clock = AudioClock::new();
        clock.append(&block(0, 48000, 960), 0).unwrap();
        assert!(clock.append(&block(1_000_000, 48000, 960), 0).is_err());
    }
    #[test]
    fn short_missing_audio_has_silence_and_preserves_timeline() {
        let mut clock = AudioClock::new();
        for gap_us in [1000, 20_000] {
            clock.append(&block(0, 48000, 960), 0).unwrap();
            clock
                .append(&block(20_000 + gap_us, 48000, 960), 0)
                .unwrap();
            assert!(
                clock.pending.iter().filter(|s| s[0] == 0.).count() >= gap_us as usize * 48 / 1000
            );
            clock = AudioClock::new();
        }
    }
    #[test]
    fn jitter_and_clock_drift_do_not_accumulate_audio_desync() {
        let mut clock = AudioClock::new();
        let actual_rate = 48000. * 1.0001;
        for i in 0..1000 {
            let jitter = if i % 2 == 0 { 100. } else { -100. };
            let at = (i as f64 * 960. / actual_rate * 1e6 + jitter).max(0.) as i64;
            let mut input = block(at, 48000, 960);
            input.continuous = i > 0;
            clock.append(&input, 0).unwrap();
            while clock.take().is_some() {}
        }
        let expected = (960000. / actual_rate * 48000.) as i64;
        assert!(
            (clock.next - expected).abs() < 48,
            "Recording clock drift exceeded 1ms"
        );
    }
    #[test]
    fn short_reads_and_timestamp_jitter_keep_the_recorded_waveform_continuous() {
        use ffmpeg_next as ff;
        ff::init().unwrap();
        let (tap, rx, free, dropped) = super::super::tests::test_tap(32);
        let mut clock = AudioClock::new();
        let mut encoder = AudioEncoder::new().unwrap();
        let mut decoder = ff::codec::context::Context::from_parameters(encoder.parameters())
            .unwrap()
            .decoder()
            .audio()
            .unwrap();
        unsafe {
            (*decoder.as_mut_ptr()).pkt_timebase = ff::Rational(1, 1_000_000).into();
        }
        let mut recorded = Vec::<[f32; 2]>::new();
        let mut decoded = Vec::<[f32; 2]>::new();
        let epoch = 1_000_000;
        let mut next_pts = 0;
        for read in 0..2000 {
            let mut samples = [0.; 96];
            for (i, pair) in samples.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                let time = (read * 48 + i) as f64 / 48000.;
                pair[0] = (time * 440. * std::f64::consts::TAU).sin() as f32 * 0.4;
                pair[1] = (time * 997. * std::f64::consts::TAU).sin() as f32 * 0.3;
            }
            // Delayed/early timestamp observations must never be interpreted as
            // missing PCM. Model video work blocking audio service for 100ms.
            let jitter = if read == 0 {
                0
            } else if read / 40 % 2 == 0 {
                -8000
            } else {
                8000
            };
            tap.submit(
                &samples,
                AudioFormat {
                    rate: 48000,
                    channels: 2,
                },
                epoch + read as i64 * 1000 + jitter,
            );
            if read % 100 != 99 {
                continue;
            }
            while let Ok(input) = rx.try_recv() {
                assert!(!clock.append_recovering(&input, epoch).unwrap());
                while let Some((at, samples)) = clock.take() {
                    assert_eq!(at, next_pts);
                    next_pts += config::AUDIO_FRAME_SIZE as i64;
                    recorded.extend_from_slice(&samples);
                    for packet in encoder.encode(&samples, at).unwrap() {
                        decoder.send_packet(&packet.packet).unwrap();
                        let mut frame = ff::frame::Audio::empty();
                        while decoder.receive_frame(&mut frame).is_ok() {
                            match frame.format() {
                                ff::format::Sample::F32(ff::format::sample::Type::Planar) => {
                                    decoded.extend(
                                        frame
                                            .plane::<f32>(0)
                                            .iter()
                                            .zip(frame.plane::<f32>(1))
                                            .map(|(l, r)| [*l, *r]),
                                    );
                                }
                                ff::format::Sample::F32(ff::format::sample::Type::Packed) => {
                                    decoded.extend(
                                        frame.plane::<(f32, f32)>(0).iter().map(|(l, r)| [*l, *r]),
                                    );
                                }
                                other => panic!("Unexpected decoder format {other:?}"),
                            }
                        }
                    }
                }
                free.send(input).unwrap();
            }
        }
        decoder.send_eof().unwrap();
        let mut frame = ff::frame::Audio::empty();
        while decoder.receive_frame(&mut frame).is_ok() {
            match frame.format() {
                ff::format::Sample::F32(ff::format::sample::Type::Planar) => {
                    decoded.extend(
                        frame
                            .plane::<f32>(0)
                            .iter()
                            .zip(frame.plane::<f32>(1))
                            .map(|(l, r)| [*l, *r]),
                    );
                }
                ff::format::Sample::F32(ff::format::sample::Type::Packed) => {
                    decoded.extend(frame.plane::<(f32, f32)>(0).iter().map(|(l, r)| [*l, *r]));
                }
                other => panic!("Unexpected decoder format {other:?}"),
            }
        }
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
        assert!(decoded.len() > 92000);
        for waveform in [&recorded, &decoded] {
            // Skip AAC startup priming. Check every 5ms for holes and each
            // sample boundary for splices, in both independently generated channels.
            for window in waveform[config::AUDIO_FRAME_SIZE..].as_chunks::<240>().0 {
                for (channel, minimum) in [(0, 0.20), (1, 0.15)] {
                    let rms =
                        (window.iter().map(|v| v[channel].powi(2)).sum::<f32>() / 240.).sqrt();
                    assert!(rms > minimum, "Silent/skipped recording interval: {rms}");
                }
            }
            for pair in waveform[config::AUDIO_FRAME_SIZE..].windows(2) {
                assert!(
                    (pair[1][0] - pair[0][0]).abs() < 0.04,
                    "Left channel splice"
                );
                assert!(
                    (pair[1][1] - pair[0][1]).abs() < 0.06,
                    "Right channel splice"
                );
            }
        }
        assert!((clock.next - 96000).abs() < 48, "Audio drift exceeded 1ms");
    }
    #[test]
    fn first_thirty_seconds_keep_every_frame_despite_timestamp_jitter() {
        let rate = config::Rate::from_fps(60);
        let epoch = 10_000_000;
        let mut schedule = VideoSchedule::new(epoch);
        let timestamps: Vec<_> = (0..1800)
            .map(|tick| epoch + rate.us(tick) - if tick % 2 == 1 { 3_000 } else { 0 })
            .collect();
        assert!(timestamps.windows(2).all(|t| t[1] > t[0]));
        let accepted: Vec<_> = timestamps
            .iter()
            .filter_map(|&at| schedule.accept(at))
            .collect();
        assert_eq!(
            accepted.len(),
            timestamps.len(),
            "Unique frames were silently discarded despite an empty work queue"
        );
        for (i, output) in accepted.iter().enumerate() {
            assert_eq!(
                output.pts,
                epoch + rate.us(i as i64),
                "Frame timing was locked to the 60 FPS grid"
            );
        }
    }

    #[test]
    fn nominal_rate_mismatch_does_not_periodically_drop_or_retime_frames() {
        let epoch = 10_000_000;
        let actual_rate = config::Rate::from_fps(60);
        let mut schedule = VideoSchedule::new(epoch);
        for tick in 0..1800 {
            let at = epoch + actual_rate.us(tick);
            assert_eq!(schedule.accept(at).map(|out| out.pts), Some(at));
        }
    }

    #[test]
    fn dropped_frames_and_long_pauses_do_not_restart_video_time_or_create_catchup_work() {
        let rate = config::Rate::from_fps(60);
        let epoch = 10_000_000;
        let mut schedule = VideoSchedule::new(epoch);
        let ticks = [0, 1, 3, 7, 31, 160, 161]; // isolated, burst, >250ms, >1s
        let accepted: Vec<_> = ticks
            .into_iter()
            .map(|t| schedule.accept(epoch + rate.us(t)).unwrap())
            .collect();
        assert_eq!(accepted.len(), ticks.len());
        for (output, &tick) in accepted.iter().zip(&ticks) {
            assert_eq!(output.pts, epoch + rate.us(tick));
        }
        assert!(accepted.iter().all(|o| o.repeats.is_empty()));
        assert!(
            accepted[5].key,
            "Recovered frame needs a time-based keyframe"
        );
        assert!(!accepted[6].key);
        assert!(
            schedule.accept(epoch + rate.us(160)).is_none(),
            "Late pictures cannot move timestamps backward"
        );
    }
    #[test]
    fn audio_waiting_for_video_catchup_keeps_all_samples_and_the_original_timeline() {
        let (tx, rx) = crossbeam_channel::bounded(128);
        for i in 0..100 {
            let mut input = block(i * 40_000, 48000, 1920);
            input.continuous = i > 0;
            tx.send(input).unwrap();
        }
        let mut pending = None;
        let mut clock = AudioClock::new();
        let mut received = 0;
        for video_tick in 0..240 {
            let video_at = video_tick * 1_000_000 / 60;
            while let Some(input) = next_audio_block(&mut pending, &rx, video_at, true) {
                assert_eq!(input.at, received * 40_000);
                assert!(input.at <= video_at + 50_000);
                assert!(!clock.append_recovering(&input, 0).unwrap());
                while let Some((_, samples)) = clock.take() {
                    assert!(samples.iter().all(|s| *s == [0.5, 0.5]));
                }
                received += 1;
            }
        }
        assert_eq!(received, 100);
        assert!(pending.is_none() && rx.is_empty());
        assert_eq!(clock.next, 4 * 48000);
    }
    #[test]
    fn save_waits_for_queued_button_time_frames_but_cannot_wait_forever() {
        let elapsed = Duration::from_secs(3);
        assert!(!save_wait_expired(SaveWaitState {
            elapsed,
            requested_at: 1000,
            processed_at: 900,
            cpu_pending: 8,
            gpu_pending: 0,
        }));
        assert!(!save_wait_expired(SaveWaitState {
            elapsed,
            requested_at: 1000,
            processed_at: 900,
            cpu_pending: 0,
            gpu_pending: 8,
        }));
        assert!(save_wait_expired(SaveWaitState {
            elapsed,
            requested_at: 1000,
            processed_at: 1001,
            cpu_pending: 8,
            gpu_pending: 8,
        }));
        assert!(save_wait_expired(SaveWaitState {
            elapsed,
            requested_at: 1000,
            processed_at: 900,
            cpu_pending: 0,
            gpu_pending: 0,
        }));
        assert!(save_wait_expired(SaveWaitState {
            elapsed: Duration::from_secs(31),
            requested_at: 1000,
            processed_at: 900,
            cpu_pending: 8,
            gpu_pending: 8,
        }));
    }
    #[test]
    fn audio_recovery_keeps_the_original_epoch_without_allocating_a_long_silence() {
        let mut clock = AudioClock::new();
        assert!(!clock.append_recovering(&block(0, 48000, 1920), 0).unwrap());
        let (before, _) = clock.take().unwrap();
        assert_eq!(before, 0);
        assert!(clock
            .append_recovering(&block(60_000_000, 48000, 1920), 0)
            .unwrap());
        let (after, _) = clock.take().unwrap();
        assert_eq!(after, 60 * 48000);
        assert!(clock.pending.len() < 1920);
    }
    #[test]
    fn timeline_mixer_single_stream_and_mixing() {
        let n = config::AUDIO_FRAME_SIZE;
        let mut mixer = TimelineMixer::new();

        // 1. Single stream
        mixer.push(MixSource::Game, 0, &vec![[0.2, 0.3]; n], 1.0);
        let (at, frame) = mixer.take().expect("Should output one frame");
        assert_eq!(at, 0);
        assert_eq!(frame.len(), n);
        assert_eq!(frame[0], [0.2, 0.3]);
        assert!(mixer.take().is_none());

        // 2. Mixing two streams overlapping at the next frame
        mixer.push(MixSource::Game, n as i64, &vec![[0.4, 0.1]; n], 1.0);
        mixer.push(MixSource::Mic, n as i64, &vec![[0.3, 0.5]; n], 1.0);
        let (at2, frame2) = mixer.take().expect("Should output mixed frame");
        assert_eq!(at2, n as i64);
        assert!((frame2[0][0] - 0.7).abs() < 1e-6);
        assert!((frame2[0][1] - 0.6).abs() < 1e-6);

        // 3. Loud coincident peaks are soft-limited, never exceeding full scale
        mixer.push(MixSource::Game, 2 * n as i64, &vec![[0.8, -0.9]; n], 1.0);
        mixer.push(MixSource::Mic, 2 * n as i64, &vec![[0.6, -0.5]; n], 1.0);
        let (_, frame3) = mixer.take().expect("Should output limited frame");
        assert!(frame3[0][0] > 0.99 && frame3[0][0] <= 1.0);
        assert!(frame3[0][1] < -0.99 && frame3[0][1] >= -1.0);
    }

    #[test]
    fn timeline_mixer_waits_for_the_slower_source_instead_of_dropping_it() {
        let n = config::AUDIO_FRAME_SIZE;
        let mut mixer = TimelineMixer::new();
        mixer.push(MixSource::Mic, 0, &vec![[0.1, 0.1]; n], 1.0);
        mixer.push(MixSource::Game, 0, &vec![[0.2, 0.2]; n], 1.0);
        mixer.take().unwrap();

        // Game runs ahead by several frames; mic is still in flight.
        for i in 1..5 {
            mixer.push(MixSource::Game, (i * n) as i64, &vec![[0.2, 0.2]; n], 1.0);
        }
        assert!(
            mixer.take().is_none(),
            "must not encode before the mic arrives"
        );

        for i in 1..5 {
            mixer.push(MixSource::Mic, (i * n) as i64, &vec![[0.1, 0.1]; n], 1.0);
        }
        for _ in 1..5 {
            let (_, frame) = mixer.take().unwrap();
            assert!(frame.iter().all(|s| (s[0] - 0.3).abs() < 1e-6));
        }
        assert!(mixer.take().is_none());
    }

    #[test]
    fn timeline_mixer_does_not_stall_when_a_source_stops() {
        let n = config::AUDIO_FRAME_SIZE;
        let mut mixer = TimelineMixer::new();
        mixer.push(MixSource::Mic, 0, &vec![[0.1, 0.1]; n], 1.0);
        // Game continues for well over MIX_MAX_LAG while the mic is silent.
        let frames = (MIX_MAX_LAG as usize / n) + 4;
        for i in 0..frames {
            mixer.push(MixSource::Game, (i * n) as i64, &vec![[0.2, 0.2]; n], 1.0);
        }
        let mut emitted = 0;
        while mixer.take().is_some() {
            emitted += 1;
        }
        assert!(emitted >= frames - 1, "emitted {emitted} of {frames}");
    }

    #[test]
    fn timeline_mixer_scales_game_volume_without_affecting_mic() {
        let n = config::AUDIO_FRAME_SIZE;
        let mut mixer = TimelineMixer::new();
        // Game audio at 0.4 scaled by 0.5 = 0.2
        mixer.push(MixSource::Game, 0, &vec![[0.4, 0.4]; n], 0.5);
        // Mic audio at 0.3 with factor 1.0 = 1.0 * 0.3 = 0.3
        mixer.push(MixSource::Mic, 0, &vec![[0.3, 0.3]; n], 1.0);
        let (_, frame) = mixer.take().expect("Should output mixed frame");
        // Sum: 0.2 + 0.3 = 0.5
        assert!((frame[0][0] - 0.5).abs() < 1e-6);
        assert!((frame[0][1] - 0.5).abs() < 1e-6);
    }

    fn unique_test_dir(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "michadame-f29-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn publish_completed_recording_moves_temp_and_never_overwrites_existing_file() {
        let dir = unique_test_dir("normal");
        let temp = dir.join(".replay-1.partial");
        let dst = dir.join("replay-1.mp4");

        std::fs::write(&temp, b"new-recording-bytes").unwrap();
        publish_completed_recording(&temp, &dst).unwrap();
        assert!(!temp.exists());
        assert_eq!(std::fs::read(&dst).unwrap(), b"new-recording-bytes");

        // Second attempt targeting the same destination must fail, preserve existing dst, and clean up temp.
        let temp2 = dir.join(".replay-1-dup.partial");
        std::fs::write(&temp2, b"conflicting-bytes").unwrap();
        assert!(publish_completed_recording(&temp2, &dst).is_err());
        assert!(
            !temp2.exists(),
            "temporary .partial file must be cleaned up when destination already exists"
        );
        assert_eq!(std::fs::read(&dst).unwrap(), b"new-recording-bytes");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn publish_completed_recording_falls_back_when_noreplace_and_hard_link_unsupported() {
        let dir = unique_test_dir("fat32-fallback");
        let temp = dir.join(".replay-2.partial");
        let dst = dir.join("replay-2.mp4");
        std::fs::write(&temp, b"vfat-mp4-payload").unwrap();

        publish_completed_recording_with(
            &temp,
            &dst,
            PublishOps {
                rename_noreplace: |_: &Path, _: &Path| {
                    Err(std::io::Error::from_raw_os_error(libc::EINVAL))
                },
                hard_link: |_: &Path, _: &Path| Err(std::io::Error::from_raw_os_error(libc::EPERM)),
                reserve_excl: reserve_exclusive_destination,
                rename: |src: &Path, dst: &Path| std::fs::rename(src, dst),
                remove: |p: &Path| std::fs::remove_file(p),
            },
        )
        .unwrap();

        assert!(!temp.exists());
        assert_eq!(std::fs::read(&dst).unwrap(), b"vfat-mp4-payload");

        // If destination already exists on the fallback path, O_CREAT | O_EXCL rejects it and cleans up temp.
        let temp_conflict = dir.join(".replay-2-conflict.partial");
        std::fs::write(&temp_conflict, b"should-not-overwrite").unwrap();
        let res = publish_completed_recording_with(
            &temp_conflict,
            &dst,
            PublishOps {
                rename_noreplace: |_: &Path, _: &Path| {
                    Err(std::io::Error::from_raw_os_error(libc::ENOSYS))
                },
                hard_link: |_: &Path, _: &Path| {
                    Err(std::io::Error::from_raw_os_error(libc::EOPNOTSUPP))
                },
                reserve_excl: reserve_exclusive_destination,
                rename: |src: &Path, dst: &Path| std::fs::rename(src, dst),
                remove: |p: &Path| std::fs::remove_file(p),
            },
        );
        assert!(res.is_err());
        assert!(!temp_conflict.exists());
        assert_eq!(std::fs::read(&dst).unwrap(), b"vfat-mp4-payload");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn publish_completed_recording_succeeds_even_if_unlink_after_hard_link_fails() {
        let dir = unique_test_dir("hardlink-unlink-warn");
        let temp = dir.join(".replay-3.partial");
        let dst = dir.join("replay-3.mp4");
        std::fs::write(&temp, b"linked-mp4-payload").unwrap();

        publish_completed_recording_with(
            &temp,
            &dst,
            PublishOps {
                rename_noreplace: |_: &Path, _: &Path| {
                    Err(std::io::Error::from_raw_os_error(libc::EOPNOTSUPP))
                },
                hard_link: |src: &Path, dst: &Path| std::fs::hard_link(src, dst),
                reserve_excl: reserve_exclusive_destination,
                rename: |src: &Path, dst: &Path| std::fs::rename(src, dst),
                remove: |_: &Path| Err(std::io::Error::from_raw_os_error(libc::EACCES)),
            },
        )
        .expect("publication must succeed once hard_link has created the final file");

        assert_eq!(std::fs::read(&dst).unwrap(), b"linked-mp4-payload");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_clock_and_timeline_mixer_take_into_reuse_scratch_capacity() {
        let n = config::AUDIO_FRAME_SIZE;
        let mut clock = AudioClock::new();
        let mut mixer = TimelineMixer::new();
        let mut scratch = Vec::with_capacity(n);
        let initial_ptr = scratch.as_ptr();
        let initial_cap = scratch.capacity();

        for i in 0..6 {
            let mut input = block(i * 40_000, 48000, 1920);
            input.continuous = i > 0;
            clock.append(&input, 0).unwrap();
            while let Some(at) = clock.take_into(&mut scratch) {
                assert_eq!(scratch.len(), n);
                assert_eq!(scratch.as_ptr(), initial_ptr);
                assert_eq!(scratch.capacity(), initial_cap);
                mixer.push(MixSource::Game, at, &scratch, 0.8);
            }
            while let Some(_at) = mixer.take_into(&mut scratch) {
                assert_eq!(scratch.len(), n);
                assert_eq!(scratch.as_ptr(), initial_ptr);
                assert_eq!(scratch.capacity(), initial_cap);
                assert!((scratch[0][0] - 0.4).abs() < 1e-6);
            }
        }
    }
}
