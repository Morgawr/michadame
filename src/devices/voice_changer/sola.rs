use std::borrow::Cow;
use std::f32::consts::PI;

/// Configuration for the Synchronous Overlap-Add (SOLA) phase-aligned stitcher.
#[derive(Clone, Copy, Debug)]
pub struct SolaConfig {
    pub sample_rate_hz: u32,
    pub overlap_ms: f32,
    pub search_ms: f32,
}

impl SolaConfig {
    pub fn overlap_frames(self) -> usize {
        ((self.sample_rate_hz as f32 * self.overlap_ms / 1000.0).round() as usize).max(32)
    }

    pub fn search_frames(self) -> usize {
        ((self.sample_rate_hz as f32 * self.search_ms / 1000.0).round() as usize).max(16)
    }

    /// Nominal lookahead delay introduced by SOLA (`overlap + search / 2`).
    pub fn algorithmic_delay_frames(self) -> usize {
        self.overlap_frames() + self.search_frames() / 2
    }
}

struct CorrelationCandidate {
    prev_energy: f64,
    seg_energy: f64,
    offset: usize,
}

/// Synchronous Overlap-Add (SOLA) phase-aligned streaming stitcher.
///
/// Each synthesis step passes the tail segment of length `hop + overlap + search`
/// at output sample rate. `SolaStitcher` searches `0..=search` for the offset
/// maximizing normalized cross-correlation with `prev_tail`, crossfades over
/// `overlap` samples with raised-cosine weights, emits `hop` click-free samples,
/// and updates `prev_tail`.
pub struct SolaStitcher {
    overlap: usize,
    search: usize,
    prev_tail: Vec<f32>,
    fade_in: Vec<f32>,
    fade_out: Vec<f32>,
    primed: bool,
}

impl SolaStitcher {
    pub fn new(config: SolaConfig) -> Self {
        let overlap = config.overlap_frames();
        let search = config.search_frames();
        let (fade_in, fade_out) = build_hann_crossfade(overlap);

        Self {
            overlap,
            search,
            prev_tail: vec![0.0; overlap],
            fade_in,
            fade_out,
            primed: false,
        }
    }

    /// Required tail segment length for a given `hop` size: `hop + overlap + search`.
    pub fn required_segment_len(&self, hop: usize) -> usize {
        hop + self.overlap + self.search
    }

    pub fn reset(&mut self) {
        self.prev_tail.fill(0.0);
        self.primed = false;
    }

    /// Stitches a synthesized tail into `out` (producing exactly `hop` samples).
    /// If `segment` is shorter than `hop + overlap + search`, left-pads with zeros safely.
    pub fn process(&mut self, segment: &[f32], hop: usize, out: &mut Vec<f32>) {
        if hop == 0 {
            return;
        }
        let seg = slice_or_left_pad(segment, self.required_segment_len(hop));
        let best_offset = self.choose_offset(&seg);
        let aligned = &seg[best_offset..];

        out.reserve(hop);
        let fade_len = self.overlap.min(hop);
        out.extend(
            (0..fade_len)
                .map(|i| self.prev_tail[i] * self.fade_out[i] + aligned[i] * self.fade_in[i]),
        );

        self.advance_tail(aligned, hop, out);
    }

    /// Smoothly fades `prev_tail` to silence when voice gate closes, avoiding abrupt cutoffs.
    pub fn process_silence(&mut self, hop: usize, out: &mut Vec<f32>) {
        if hop == 0 {
            return;
        }
        out.reserve(hop);
        let fade_len = self.overlap.min(hop);
        out.extend((0..fade_len).map(|i| self.prev_tail[i] * self.fade_out[i]));
        out.resize(out.len() + hop - fade_len, 0.0);
        self.prev_tail.fill(0.0);
        self.primed = false;
    }

    fn choose_offset(&mut self, seg: &[f32]) -> usize {
        if !self.primed {
            self.primed = true;
            return self.search / 2;
        }
        self.find_best_offset(seg)
    }

    fn advance_tail(&mut self, aligned: &[f32], hop: usize, out: &mut Vec<f32>) {
        if hop > self.overlap {
            out.extend_from_slice(&aligned[self.overlap..hop]);
            self.prev_tail
                .copy_from_slice(&aligned[hop..hop + self.overlap]);
            return;
        }
        // Very small hop (< overlap): advance remaining crossfaded tail smoothly
        let rem = self.overlap - hop;
        for i in 0..rem {
            let src = hop + i;
            self.prev_tail[i] =
                self.prev_tail[src] * self.fade_out[src] + aligned[src] * self.fade_in[src];
        }
        self.prev_tail[rem..].copy_from_slice(&aligned[self.overlap..self.overlap + hop]);
    }

    fn find_best_offset(&self, seg: &[f32]) -> usize {
        let prev_energy = energy_sum(&self.prev_tail);
        if prev_energy < 1e-8 {
            return self.search / 2;
        }

        let mut best_offset = self.search / 2;
        let mut best_score = f64::NEG_INFINITY;
        let mut seg_energy = energy_sum(&seg[..self.overlap]);

        for offset in 0..=self.search {
            if offset > 0 {
                let leaving = f64::from(seg[offset - 1]);
                let entering = f64::from(seg[offset + self.overlap - 1]);
                seg_energy = (seg_energy + entering * entering - leaving * leaving).max(0.0);
            }
            let cand = CorrelationCandidate {
                prev_energy,
                seg_energy,
                offset,
            };
            let score = self.score_candidate(&seg[offset..offset + self.overlap], cand);
            if score > best_score {
                best_score = score;
                best_offset = offset;
            }
        }

        best_offset
    }

    fn score_candidate(&self, cand_slice: &[f32], cand: CorrelationCandidate) -> f64 {
        let dot = dot_product(&self.prev_tail, cand_slice);
        let denom = (cand.prev_energy * cand.seg_energy).sqrt() + 1e-9;
        // Mild centering bias (`0.005`) keeps steady silence/noise near nominal offset
        let nominal = self.search / 2;
        let dist_frac = (cand.offset as f64 - nominal as f64).abs() / (self.search.max(1) as f64);
        (dot / denom) - 0.005 * dist_frac
    }
}

fn build_hann_crossfade(overlap: usize) -> (Vec<f32>, Vec<f32>) {
    // Hann half-window complementary crossfade (`fade_in[i] + fade_out[i] == 1.0`)
    let fade_in: Vec<f32> = (0..overlap)
        .map(|i| {
            let t = (i as f32 + 0.5) / overlap as f32;
            0.5 * (1.0 - (PI * t).cos())
        })
        .collect();
    let fade_out: Vec<f32> = fade_in.iter().map(|&w| 1.0 - w).collect();
    (fade_in, fade_out)
}

fn slice_or_left_pad(segment: &[f32], required_len: usize) -> Cow<'_, [f32]> {
    if segment.len() >= required_len {
        return Cow::Borrowed(&segment[segment.len() - required_len..]);
    }
    let mut padded = vec![0.0f32; required_len];
    let offset = required_len - segment.len();
    padded[offset..].copy_from_slice(segment);
    Cow::Owned(padded)
}

fn energy_sum(samples: &[f32]) -> f64 {
    samples.iter().map(|&v| f64::from(v) * f64::from(v)).sum()
}

fn dot_product(lhs: &[f32], rhs: &[f32]) -> f64 {
    lhs.iter()
        .zip(rhs.iter())
        .map(|(&a, &b)| f64::from(a) * f64::from(b))
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sola_eliminates_phase_jump_discontinuity() {
        let sr = 48_000u32;
        let hop = 2880usize; // 60 ms
        let mut sola = SolaStitcher::new(SolaConfig {
            sample_rate_hz: sr,
            overlap_ms: 10.0,
            search_ms: 6.0,
        });
        let req = sola.required_segment_len(hop);

        let freq = 220.0f32; // ~218 samples period (< 288 search window)
        let mut stitched = Vec::new();

        for chunk_idx in 0..8 {
            // Inject deliberate random-like phase jitter (+/- 60 samples) per chunk,
            // simulating independent neural NSF vocoder phase between chunks.
            let phase_jitter_samples = ((chunk_idx * 73) % 120) as f32 - 60.0;
            let seg: Vec<f32> = (0..req)
                .map(|i| {
                    let t = (i as f32 + phase_jitter_samples) / sr as f32;
                    (2.0 * PI * freq * t).sin() * 0.7
                })
                .collect();
            sola.process(&seg, hop, &mut stitched);
        }

        assert_eq!(stitched.len(), 8 * hop);

        // Verify zero boundary clicks: max sample-to-sample delta for 220 Hz @ 48k is
        // `2 * pi * 220 / 48000 * 0.7 ~= 0.0202`. Any unaligned phase jump would spike > 0.4!
        let max_step = stitched[hop..]
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0f32, f32::max);
        assert!(
            max_step < 0.045,
            "SOLA left a phase discontinuity step of {max_step}"
        );
    }

    #[test]
    fn test_sola_12ms_search_aligns_low_fundamental_110hz() {
        let sr = 48_000u32;
        let hop = 2880usize; // 60 ms
        let mut sola = SolaStitcher::new(SolaConfig {
            sample_rate_hz: sr,
            overlap_ms: 28.0,
            search_ms: 12.0,
        });
        let req = sola.required_segment_len(hop);

        let freq = 110.0f32; // ~436 samples period (9.09 ms, requires >9.1 ms search window)
        let mut stitched = Vec::new();

        for chunk_idx in 0..8 {
            // Arbitrary 0..436 sample phase jump per chunk (full 360-degree phase randomization)
            let phase_jitter_samples = ((chunk_idx * 211) % 436) as f32;
            let seg: Vec<f32> = (0..req)
                .map(|i| {
                    let t = (i as f32 + phase_jitter_samples) / sr as f32;
                    (2.0 * PI * freq * t).sin() * 0.7
                })
                .collect();
            sola.process(&seg, hop, &mut stitched);
        }

        assert_eq!(stitched.len(), 8 * hop);
        let max_step = stitched[hop..]
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0f32, f32::max);
        assert!(
            max_step < 0.025,
            "SOLA 12ms search failed to phase-align 110 Hz waveform (max_step={max_step})"
        );
    }
}
