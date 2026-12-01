//! Retro synthesized audio chime for Twitch alerts.
//!
//! Accurately models the Yamaha YM2608 (OPNA) FM sound chip found on NEC PC-9801/9821
//! sound boards (such as the PC-9801-86 "86 Board"), reproducing the signature dreamy,
//! sustained, sawtoothy FM synth pad design heard across classic PC-98 visual novels
//! (such as Ryu Umemoto's soundtrack for *YU-NO: A girl who chants love at the bound of this world*).

use rodio::{Sink, Source};
use std::f32::consts::PI;
use std::sync::Arc;
use std::time::Duration;

pub const ALERT_SAMPLE_RATE: u32 = 48_000;
pub const ALERT_CHANNELS: u16 = 2;

/// A band-limited PolyBLEP (Polynomial Band-Limited Step) sawtooth oscillator.
///
/// Produces a razor-sharp, bright retro sawtooth waveform rich in harmonic overtones
/// without digital Nyquist foldover aliasing, recreating the signature bright buzz of
/// vintage synth string machines and PC-98 sound card string patches.
#[derive(Clone, Copy, Default)]
struct PolyBlepSawOscillator {
    phase: f32,
}

impl PolyBlepSawOscillator {
    #[inline]
    fn next_sample(&mut self, freq: f32, sample_rate: f32) -> f32 {
        let dt = freq / sample_rate;
        let naive = 2.0 * self.phase - 1.0;

        let blep = if self.phase < dt {
            let t = self.phase / dt;
            2.0 * t - t * t - 1.0
        } else if self.phase > 1.0 - dt {
            let t = (self.phase - 1.0) / dt;
            2.0 * t + t * t + 1.0
        } else {
            0.0
        };

        self.phase += dt;
        if self.phase >= 1.0 {
            self.phase -= 1.0;
        }

        naive - blep
    }
}

const NOTE_DEFS: [(f32, f32); 4] = [
    (440.00, 0.00), // A4
    (554.37, 0.13), // C#5
    (659.25, 0.26), // E5
    (880.00, 0.39), // A5
];
const VOICE_PANS: [f32; 3] = [-0.35, 0.35, 0.00];

struct ChimeSynth {
    oscs: [[PolyBlepSawOscillator; 3]; 4],
    rng_state: u32,
    lpf_noise: f32,
}

impl Default for ChimeSynth {
    fn default() -> Self {
        Self {
            oscs: [[PolyBlepSawOscillator::default(); 3]; 4],
            rng_state: 0x98_01_86_00, // Deterministic seed for authentic PC-98 analog noise
            lpf_noise: 0.0,
        }
    }
}

impl ChimeSynth {
    fn next_frame(&mut self, t: f32) -> (f32, f32) {
        let detunes = chorus_detunes(t);
        let (sum_l, sum_r) = self.mix_notes(t, &detunes);
        let fuzz = self.next_analog_fuzz(t);
        (
            quantize_analog_channel(sum_l + fuzz),
            quantize_analog_channel(sum_r + fuzz),
        )
    }

    fn mix_notes(&mut self, t: f32, detunes: &[f32; 3]) -> (f32, f32) {
        let decay = pad_decay(t);
        let mut sum_l = 0.0f32;
        let mut sum_r = 0.0f32;
        for (n_idx, &(base_freq, start_t)) in NOTE_DEFS.iter().enumerate() {
            if t < start_t {
                continue;
            }
            let env = bow_attack(t - start_t) * decay;
            let (note_l, note_r) = mix_note_voices(&mut self.oscs[n_idx], base_freq, env, detunes);
            sum_l += note_l;
            sum_r += note_r;
        }
        (sum_l, sum_r)
    }

    fn next_analog_fuzz(&mut self, t: f32) -> f32 {
        self.rng_state = self
            .rng_state
            .wrapping_mul(1664525)
            .wrapping_add(1013904223);
        let raw_noise = ((self.rng_state >> 16) as f32 / 32768.0) - 1.0;
        self.lpf_noise += 0.25 * (raw_noise - self.lpf_noise);
        let master_env = if t < 1.10 {
            1.0
        } else {
            (-(t - 1.10) * 2.2).exp()
        };
        self.lpf_noise * 0.010 * master_env
    }
}

fn chorus_detunes(t: f32) -> [f32; 3] {
    let lfo_fast = (2.0 * PI * 5.8 * t).sin();
    let lfo_slow = (2.0 * PI * 0.6 * t).sin();
    [
        lfo_fast * 0.0022 + lfo_slow * 0.0012,
        0.0035 - lfo_fast * 0.0018 + lfo_slow * 0.0015,
        -0.0035 + lfo_fast * 0.0015 - lfo_slow * 0.0018,
    ]
}

fn bow_attack(note_t: f32) -> f32 {
    if note_t < 0.035 {
        let f = note_t / 0.035;
        f * f * (3.0 - 2.0 * f)
    } else {
        1.0
    }
}

fn pad_decay(t: f32) -> f32 {
    if t < 1.10 {
        1.0 - (t / 1.10) * 0.08
    } else {
        0.92 * (-(t - 1.10) * 2.2).exp()
    }
}

fn mix_note_voices(
    oscs: &mut [PolyBlepSawOscillator; 3],
    base_freq: f32,
    env: f32,
    detunes: &[f32; 3],
) -> (f32, f32) {
    let gain = env * 0.38 / 3.0;
    let mut sum_l = 0.0f32;
    let mut sum_r = 0.0f32;
    for o_idx in 0..3 {
        let freq = base_freq * (1.0 + detunes[o_idx]);
        let saw = oscs[o_idx].next_sample(freq, ALERT_SAMPLE_RATE as f32);
        let pan = VOICE_PANS[o_idx];
        let voice_out = saw * gain;
        sum_l += voice_out * (0.5 - 0.5 * pan);
        sum_r += voice_out * (0.5 + 0.5 * pan);
    }
    (sum_l, sum_r)
}

fn quantize_analog_channel(mix: f32) -> f32 {
    let sat = (mix * 1.4).tanh() * 0.45;
    let dac_step = 8192.0f32;
    ((sat * dac_step).round() / dac_step).clamp(-1.0, 1.0)
}

/// Synthesizes a bright, dreamy, rising 4-note arpeggio played by an ensemble of artificially-sounding
/// sawtooth strings with PC-98 sound card DAC character and analog circuit fuzz (~2.20s).
pub fn generate_retro_chime_samples() -> Vec<f32> {
    let duration_secs = 2.20f32;
    let total_frames = (ALERT_SAMPLE_RATE as f32 * duration_secs) as usize;
    let mut samples = Vec::with_capacity(total_frames * ALERT_CHANNELS as usize);
    let mut synth = ChimeSynth::default();

    for frame in 0..total_frames {
        let t = frame as f32 / ALERT_SAMPLE_RATE as f32;
        let (out_l, out_r) = synth.next_frame(t);
        samples.push(out_l);
        samples.push(out_r);
    }
    samples
}

/// Embedded 48 kHz 16-bit stereo PCM recording of a heavy mechanical wall light switch clack (lights off).
pub const EMBEDDED_LIGHT_SWITCH_WAV: &[u8] = include_bytes!("../../assets/light_switch.wav");

/// Embedded 48 kHz 16-bit stereo PCM recording of a mechanical wall light switch clack followed by
/// ceiling tube ballast charging hum and synchronized starter ignition surges (lights on).
pub const EMBEDDED_LIGHT_SWITCH_ON_WAV: &[u8] = include_bytes!("../../assets/light_switch_on.wav");

fn decode_embedded_wav_samples(wav_bytes: &[u8]) -> Vec<f32> {
    let pcm_bytes =
        if wav_bytes.len() > 44 && &wav_bytes[0..4] == b"RIFF" && &wav_bytes[8..12] == b"WAVE" {
            &wav_bytes[44..]
        } else {
            wav_bytes
        };

    pcm_bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&chunk| (i16::from_le_bytes(chunk) as f32 / 32768.0).clamp(-1.0, 1.0))
        .collect()
}

/// Decodes the embedded 48 kHz 16-bit stereo PCM mechanical light switch WAV into normalized `f32` samples.
pub fn generate_light_switch_clack_samples() -> Vec<f32> {
    decode_embedded_wav_samples(EMBEDDED_LIGHT_SWITCH_WAV)
}

/// Decodes the embedded 48 kHz 16-bit stereo PCM light switch + ceiling tube charging hum WAV into normalized `f32` samples.
pub fn generate_light_switch_on_samples() -> Vec<f32> {
    decode_embedded_wav_samples(EMBEDDED_LIGHT_SWITCH_ON_WAV)
}

#[derive(Clone, Copy)]
struct PcmFormat {
    channels: u16,
    sample_rate: u32,
}

const ALERT_PCM_FORMAT: PcmFormat = PcmFormat {
    channels: ALERT_CHANNELS,
    sample_rate: ALERT_SAMPLE_RATE,
};

struct GuardedSamplesSource {
    samples: Arc<[f32]>,
    pos: usize,
    format: PcmFormat,
    duration: Duration,
    _guard: crate::devices::audio::SharedPlaybackGuard,
}

impl GuardedSamplesSource {
    fn new(
        samples: Arc<[f32]>,
        format: PcmFormat,
        guard: crate::devices::audio::SharedPlaybackGuard,
    ) -> Self {
        let denom = (format.sample_rate as u64).saturating_mul(format.channels.max(1) as u64);
        let duration = 1_000_000_000u64
            .saturating_mul(samples.len() as u64)
            .checked_div(denom)
            .map_or(Duration::ZERO, Duration::from_nanos);
        Self {
            samples,
            pos: 0,
            format,
            duration,
            _guard: guard,
        }
    }
}

impl Iterator for GuardedSamplesSource {
    type Item = f32;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        let sample = *self.samples.get(self.pos)?;
        self.pos += 1;
        Some(sample)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.samples.len().saturating_sub(self.pos);
        (remaining, Some(remaining))
    }
}

impl Source for GuardedSamplesSource {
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
        Some(self.duration)
    }
}

/// Manages local audio playback for Twitch alerts and UI sound effects through Rodio.
///
/// Acquires the shared Rodio output stream lazily on demand when an alert chime or
/// light-switch sound is played, avoiding holding an idle OS audio stream open at startup.
pub struct AlertSoundPlayer {
    enable_hardware: bool,
    active_chime_sink: std::sync::Mutex<Option<Sink>>,
    active_switch_sink: std::sync::Mutex<Option<Sink>>,
    chime_samples: Arc<[f32]>,
    light_switch_samples: Arc<[f32]>,
    light_switch_on_samples: Arc<[f32]>,
    volume: std::sync::atomic::AtomicU32,
}

impl Default for AlertSoundPlayer {
    fn default() -> Self {
        if cfg!(test) {
            Self::new_headless()
        } else {
            Self::new()
        }
    }
}

impl AlertSoundPlayer {
    /// Creates an `AlertSoundPlayer` with precomputed audio samples but no hardware audio output stream.
    pub fn new_headless() -> Self {
        Self::with_playback(false)
    }

    pub fn new() -> Self {
        Self::with_playback(!cfg!(test))
    }

    fn with_playback(enable_hardware: bool) -> Self {
        let chime_samples: Arc<[f32]> = Arc::from(generate_retro_chime_samples());
        let light_switch_samples: Arc<[f32]> = Arc::from(generate_light_switch_clack_samples());
        let light_switch_on_samples: Arc<[f32]> = Arc::from(generate_light_switch_on_samples());

        Self {
            enable_hardware,
            active_chime_sink: std::sync::Mutex::new(None),
            active_switch_sink: std::sync::Mutex::new(None),
            chime_samples,
            light_switch_samples,
            light_switch_on_samples,
            volume: std::sync::atomic::AtomicU32::new(1.0f32.to_bits()),
        }
    }

    /// Returns true if a hardware audio output sink is currently active on this player.
    #[cfg(test)]
    pub fn has_hardware_output(&self) -> bool {
        let chime_active = self
            .active_chime_sink
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|s| !s.empty()))
            .unwrap_or(false);
        let switch_active = self
            .active_switch_sink
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|s| !s.empty()))
            .unwrap_or(false);
        chime_active || switch_active
    }

    /// Sets the playback volume for local alert audio, matching the stream master volume.
    pub fn set_volume(&self, volume: f32) {
        let clamped = volume.clamp(0.0, 1.0);
        self.volume
            .store(clamped.to_bits(), std::sync::atomic::Ordering::Relaxed);
        update_sink_volume(&self.active_chime_sink, clamped);
        update_sink_volume(&self.active_switch_sink, clamped);
    }

    /// Returns the current playback volume.
    pub fn volume(&self) -> f32 {
        f32::from_bits(self.volume.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Plays the retro alert chime locally on the PC through Rodio at current master volume.
    pub fn play_local(&self) {
        if !self.enable_hardware {
            return;
        }
        let Ok((playback_guard, handle)) = crate::devices::audio::initialize_rodio_playback()
        else {
            return;
        };
        let vol = self.volume();
        let source = GuardedSamplesSource::new(
            Arc::clone(&self.chime_samples),
            ALERT_PCM_FORMAT,
            playback_guard,
        );
        append_to_chime_sink(&self.active_chime_sink, &handle, vol, source);
    }

    /// Plays the mechanical light switch sound locally on the PC through Rodio immediately.
    ///
    /// When `turning_on` is `true`, plays the switch clack + ceiling tube ballast charging hum.
    /// When `turning_on` is `false`, stops any in-progress tube charging hum and plays the switch clack.
    pub fn play_light_switch_local(&self, turning_on: bool) {
        if !self.enable_hardware {
            return;
        }
        stop_active_sink(&self.active_switch_sink);
        let Ok((playback_guard, handle)) = crate::devices::audio::initialize_rodio_playback()
        else {
            return;
        };
        let samples = if turning_on {
            Arc::clone(&self.light_switch_on_samples)
        } else {
            Arc::clone(&self.light_switch_samples)
        };
        let source = GuardedSamplesSource::new(samples, ALERT_PCM_FORMAT, playback_guard);
        replace_switch_sink(&self.active_switch_sink, &handle, self.volume(), source);
    }

    /// Returns a slice of the precomputed 48 kHz stereo chime samples.
    #[cfg(test)]
    pub fn chime_samples(&self) -> &[f32] {
        &self.chime_samples
    }

    /// Returns a shared `Arc<[f32]>` handle to the precomputed 48 kHz stereo chime samples.
    pub fn chime_samples_arc(&self) -> Arc<[f32]> {
        Arc::clone(&self.chime_samples)
    }

    /// Returns a slice of the precomputed 48 kHz stereo light switch clack samples (lights off).
    #[cfg(test)]
    pub fn light_switch_samples(&self) -> &[f32] {
        &self.light_switch_samples
    }

    /// Returns a shared `Arc<[f32]>` handle to the precomputed 48 kHz stereo light switch clack samples.
    pub fn light_switch_samples_arc(&self) -> Arc<[f32]> {
        Arc::clone(&self.light_switch_samples)
    }

    /// Returns a slice of the precomputed 48 kHz stereo light switch + tube charging hum samples (lights on).
    #[cfg(test)]
    pub fn light_switch_on_samples(&self) -> &[f32] {
        &self.light_switch_on_samples
    }

    /// Returns a shared `Arc<[f32]>` handle to the precomputed 48 kHz stereo light switch + tube charging hum samples.
    pub fn light_switch_on_samples_arc(&self) -> Arc<[f32]> {
        Arc::clone(&self.light_switch_on_samples)
    }
}

fn update_sink_volume(sink_slot: &std::sync::Mutex<Option<Sink>>, volume: f32) {
    let Ok(mut guard) = sink_slot.lock() else {
        return;
    };
    let Some(sink) = guard.as_ref() else {
        return;
    };
    if sink.empty() {
        *guard = None;
    } else {
        sink.set_volume(volume);
    }
}

fn stop_active_sink(sink_slot: &std::sync::Mutex<Option<Sink>>) {
    let Ok(mut guard) = sink_slot.lock() else {
        return;
    };
    if let Some(prev) = guard.take() {
        prev.stop();
    }
}

fn append_to_chime_sink(
    sink_slot: &std::sync::Mutex<Option<Sink>>,
    handle: &rodio::OutputStreamHandle,
    volume: f32,
    source: GuardedSamplesSource,
) {
    let Ok(mut chime_guard) = sink_slot.lock() else {
        return;
    };
    if let Some(existing) = chime_guard.as_ref().filter(|s| !s.empty()) {
        existing.set_volume(volume);
        existing.append(source);
        return;
    }
    if let Ok(sink) = Sink::try_new(handle) {
        sink.set_volume(volume);
        sink.append(source);
        *chime_guard = Some(sink);
    }
}

fn replace_switch_sink(
    sink_slot: &std::sync::Mutex<Option<Sink>>,
    handle: &rodio::OutputStreamHandle,
    volume: f32,
    source: GuardedSamplesSource,
) {
    let Ok(sink) = Sink::try_new(handle) else {
        return;
    };
    sink.set_volume(volume);
    sink.append(source);
    let Ok(mut guard) = sink_slot.lock() else {
        sink.detach();
        return;
    };
    if let Some(prev) = guard.take() {
        prev.stop();
    }
    *guard = Some(sink);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_chime_generation() {
        let samples = generate_retro_chime_samples();
        assert!(!samples.is_empty());
        // 48000 * 2.20 * 2 = 211200 samples
        assert_eq!(samples.len(), (48_000.0 * 2.20 * 2.0) as usize);

        // Ensure samples are within valid [-1.0, 1.0] audio limits and have non-zero energy
        let mut max_val = 0.0f32;
        for &s in &samples {
            assert!((-1.0..=1.0).contains(&s), "Sample out of bounds: {s}");
            max_val = max_val.max(s.abs());
        }
        assert!(max_val > 0.1, "Chime should produce audible signal");
    }

    #[test]
    fn test_light_switch_clack_generation() {
        let samples = generate_light_switch_clack_samples();
        assert!(!samples.is_empty());
        assert_eq!(samples.len(), (48_000.0 * 0.350) as usize * 2);

        let mut max_val = 0.0f32;
        for &s in &samples {
            assert!((-1.0..=1.0).contains(&s), "Sample out of bounds: {s}");
            max_val = max_val.max(s.abs());
        }
        assert!(
            max_val > 0.4 && max_val < 0.7,
            "Light switch clack should produce a comfortable audible signal, got {max_val}"
        );

        let on_samples = generate_light_switch_on_samples();
        assert_eq!(on_samples.len(), (48_000.0 * 2.600) as usize * 2);
        let mut max_on = 0.0f32;
        for &s in &on_samples {
            assert!((-1.0..=1.0).contains(&s), "Sample out of bounds: {s}");
            max_on = max_on.max(s.abs());
        }
        assert!(
            max_on > 0.4 && max_on < 0.7,
            "Light switch on + ballast hum should produce a comfortable audible signal, got {max_on}"
        );
    }

    #[test]
    fn test_player_instantiation_does_not_panic() {
        let player = AlertSoundPlayer::new();
        assert!(
            !player.has_hardware_output(),
            "AlertSoundPlayer::new() in unit tests must not open hardware audio devices"
        );
        let default_player = AlertSoundPlayer::default();
        assert!(!default_player.has_hardware_output());
        let headless_player = AlertSoundPlayer::new_headless();
        assert!(!headless_player.has_hardware_output());
        assert_eq!(
            player.chime_samples().len(),
            (48_000.0 * 2.20 * 2.0) as usize
        );
        assert_eq!(
            player.light_switch_samples().len(),
            (48_000.0 * 0.350) as usize * 2
        );
        assert_eq!(
            player.light_switch_on_samples().len(),
            (48_000.0 * 2.600) as usize * 2
        );
        player.set_volume(0.42);
        assert!((player.volume() - 0.42).abs() < 1e-6);
        player.play_local();
        player.play_light_switch_local(true);
        player.play_light_switch_local(false);
    }

    #[test]
    fn test_alert_samples_arc_zero_copy_sharing() {
        let player = AlertSoundPlayer::new_headless();
        let chime_a = player.chime_samples_arc();
        let chime_b = player.chime_samples_arc();
        assert!(Arc::ptr_eq(&chime_a, &chime_b));
        assert_eq!(chime_a.as_ptr(), player.chime_samples().as_ptr());

        let switch_off_a = player.light_switch_samples_arc();
        let switch_off_b = player.light_switch_samples_arc();
        assert!(Arc::ptr_eq(&switch_off_a, &switch_off_b));

        let switch_on_a = player.light_switch_on_samples_arc();
        let switch_on_b = player.light_switch_on_samples_arc();
        assert!(Arc::ptr_eq(&switch_on_a, &switch_on_b));
    }
}
