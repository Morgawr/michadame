use ffmpeg_next::Packet;
use std::{collections::VecDeque, sync::Arc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClipWindow {
    pub seconds: u32,
    pub requested_end: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioClipRequest {
    pub window: ClipWindow,
    pub preroll_us: i64,
}

pub struct AudioClip {
    pub packets: Vec<Arc<Encoded>>,
    pub start: i64,
    pub end: i64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrimRange {
    pub start_secs: f64,
    pub end_secs: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TimeWindow {
    start: i64,
    end: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct KeyframeAnchor {
    index: usize,
    start: i64,
}

#[derive(Clone)]
pub struct Encoded {
    pub packet: Packet,
    pub video: bool,
    pub start: i64,
    pub end: i64,
    pub key: bool,
    pub bytes: usize,
}
impl Encoded {
    pub fn new(packet: Packet, video: bool) -> Self {
        let start = packet.pts().unwrap_or(0);
        let end = start + packet.duration().max(1);
        let key = video && packet.is_key();
        // Includes a conservative allowance for packet objects, references and side data.
        let bytes = packet.size() + packet.side_data().map(|s| s.data().len()).sum::<usize>() + 256;
        Self {
            packet,
            video,
            start,
            end,
            key,
            bytes,
        }
    }
}
pub struct History {
    packets: VecDeque<Arc<Encoded>>,
    pub bytes: usize,
    seconds: i64,
    video_end: i64,
    audio_end: i64,
    video_count: usize,
    audio_count: usize,
    pub exhaustions: u64,
    pub last_exhaustion: &'static str,
}
impl History {
    pub fn new(seconds: u32) -> Self {
        Self {
            packets: VecDeque::new(),
            bytes: 0,
            seconds: seconds as i64,
            video_end: 0,
            audio_end: 0,
            video_count: 0,
            audio_count: 0,
            exhaustions: 0,
            last_exhaustion: "",
        }
    }
    pub fn push(&mut self, packet: Encoded, limit: usize) {
        if packet.video {
            self.extend_previous_video_duration(packet.start);
            self.video_end = self.video_end.max(packet.end);
            self.video_count += 1;
        } else {
            self.audio_end = self.audio_end.max(packet.end);
            self.audio_count += 1;
        }
        self.bytes += packet.bytes;
        self.packets.push_back(Arc::new(packet));
        self.trim(limit);
    }

    fn extend_previous_video_duration(&mut self, next_start: i64) {
        // With B-frames disabled, packets arrive in presentation order. Hold
        // the previous picture until this one, without re-encoding duplicates.
        // Copy-on-write leaves snapshots already owned by a save unchanged.
        let Some(previous) = self.packets.iter_mut().rev().find(|p| p.video) else {
            return;
        };
        if next_start <= previous.start {
            return;
        }
        let previous = Arc::make_mut(previous);
        previous.end = next_start;
        previous.packet.set_duration(previous.end - previous.start);
    }
    pub fn clear(&mut self) {
        self.packets.clear();
        self.bytes = 0;
        self.video_end = 0;
        self.audio_end = 0;
        self.video_count = 0;
        self.audio_count = 0;
    }
    pub fn trim(&mut self, limit: usize) {
        let newest = self.video_end.max(self.audio_end);
        let mut eviction_reason = None;
        // Drop entire dependency groups; an oversized group leaves no savable history.
        loop {
            let first_key = self.packets.iter().position(|p| p.key);
            let Some(first) = first_key else {
                if let Some(reason) = eviction_reason {
                    self.exhaustions += 1;
                    self.last_exhaustion = reason;
                }
                self.clear();
                break;
            };
            for _ in 0..first {
                self.pop();
            }
            let too_old = newest - self.packets[0].start > self.seconds * 1_000_000;
            if self.bytes <= limit && !too_old {
                break;
            }
            eviction_reason = Some(if self.bytes > limit {
                "Encoded packet RAM limit (including active saves)"
            } else {
                "Maximum history age reached without a newer video keyframe"
            });
            self.pop();
        }
    }
    fn pop(&mut self) {
        if let Some(p) = self.packets.pop_front() {
            self.bytes -= p.bytes;
            if p.video {
                self.video_count -= 1;
            } else {
                self.audio_count -= 1;
            }
        }
    }
    pub fn end(&self) -> Option<i64> {
        if self.video_count == 0 || self.audio_count == 0 {
            return None;
        }
        Some(self.video_end.min(self.audio_end))
    }

    pub fn duration(&self) -> f64 {
        self.end()
            .zip(self.packets.front())
            .map(|(end, p)| (end - p.start).max(0) as f64 / 1e6)
            .unwrap_or(0.)
    }
    pub fn clip(&self, window: ClipWindow) -> Option<Vec<Arc<Encoded>>> {
        let end = self.end()?.min(window.requested_end);
        let target = end - window.seconds as i64 * 1_000_000;
        let anchor = self.earliest_keyframe_in_window(TimeWindow { start: target, end })?;
        let scan_start_idx = self.audio_backscan_start(anchor);
        let packets = collect_window_packets(
            self.packets.range(scan_start_idx..),
            TimeWindow {
                start: anchor.start,
                end,
            },
        );
        has_decodable_tracks(&packets).then_some(packets)
    }

    fn earliest_keyframe_in_window(&self, window: TimeWindow) -> Option<KeyframeAnchor> {
        // Reverse-scan from the tail to locate the earliest keyframe in `[start, end)`
        // without traversing minutes of older GOP packets at the front of the ring.
        let mut earliest: Option<KeyframeAnchor> = None;
        for (index, packet) in self.packets.iter().enumerate().rev() {
            if !packet.key {
                continue;
            }
            if packet.start < window.start {
                break;
            }
            if packet.start < window.end {
                earliest = Some(KeyframeAnchor {
                    index,
                    start: packet.start,
                });
            }
        }
        earliest
    }

    fn audio_backscan_start(&self, anchor: KeyframeAnchor) -> usize {
        // Audio and video packets are appended independently, so a few audio packets with
        // `p.start >= anchor.start` may reside just before `anchor.index`. Step back only
        // until both tracks are safely earlier than `anchor.start`.
        let mut scan_start_idx = anchor.index;
        let mut seen_video_before = false;
        let mut seen_audio_before = false;
        for idx in (0..anchor.index).rev() {
            let p = &self.packets[idx];
            if p.start >= anchor.start {
                scan_start_idx = idx;
            } else if p.video {
                seen_video_before = true;
            } else if p.start + 1_000_000 < anchor.start {
                seen_audio_before = true;
            }
            if seen_video_before && seen_audio_before {
                break;
            }
        }
        scan_start_idx
    }

    /// Minimum buffered replay duration (5 seconds) required to open the scrub player.
    pub const MIN_SCRUB_DURATION_US: i64 = 5_000_000;

    /// Returns a snapshot copy of the entire decodable replay buffer up to `requested_end`
    /// without mutating or stopping the ongoing background `History`.
    /// Requires at least 5 seconds (`MIN_SCRUB_DURATION_US`) of decodable history.
    pub fn snapshot(&self, requested_end: i64) -> Option<Vec<Arc<Encoded>>> {
        let end = self.end()?.min(requested_end);
        let start = self.packets.iter().find(|p| p.key && p.start < end)?.start;
        if end - start < Self::MIN_SCRUB_DURATION_US {
            return None;
        }
        let packets = collect_window_packets(self.packets.iter(), TimeWindow { start, end });
        has_decodable_tracks(&packets).then_some(packets)
    }

    /// Audio packets covering `[end - seconds, end]`, plus `preroll_us` of earlier
    /// packets so a decoder can settle before the requested start.
    pub fn audio_clip(&self, request: AudioClipRequest) -> Option<AudioClip> {
        if self.audio_count == 0 {
            return None;
        }
        let end = self.audio_end.min(request.window.requested_end);
        let start = end - request.window.seconds as i64 * 1_000_000;
        let packets: Vec<_> = self
            .packets
            .iter()
            .filter(|p| !p.video && p.end > start - request.preroll_us && p.start < end)
            .cloned()
            .collect();
        packets.iter().any(|p| p.end > start).then_some(AudioClip {
            packets,
            start,
            end,
        })
    }
}

fn clamp_packet_end(packet: &Arc<Encoded>, end: i64) -> Arc<Encoded> {
    if packet.video && packet.end > end {
        // A keypress can occur within a held picture. Retain its
        // dependencies and shorten only this export's last duration.
        let mut clipped = packet.as_ref().clone();
        clipped.end = end;
        clipped.packet.set_duration(end - clipped.start);
        Arc::new(clipped)
    } else {
        packet.clone()
    }
}

fn collect_window_packets<'a>(
    packets: impl Iterator<Item = &'a Arc<Encoded>>,
    window: TimeWindow,
) -> Vec<Arc<Encoded>> {
    packets
        .filter(|p| {
            p.start >= window.start && p.start < window.end && (p.video || p.end <= window.end)
        })
        .map(|p| clamp_packet_end(p, window.end))
        .collect()
}

fn has_decodable_tracks(packets: &[Arc<Encoded>]) -> bool {
    packets.iter().any(|p| !p.video) && packets.iter().any(|p| p.key)
}

fn resolve_trim_window(packets: &[Arc<Encoded>], range: TrimRange) -> Option<TimeWindow> {
    let base_start = packets.iter().filter(|p| p.key).map(|p| p.start).min()?;
    let snapshot_end = packets.iter().map(|p| p.end).max()?;
    if snapshot_end <= base_start {
        return None;
    }
    let lo_secs = range.start_secs.min(range.end_secs).max(0.0);
    let hi_secs = range.end_secs.max(range.start_secs).max(0.0);
    let target_start = base_start + (lo_secs * 1_000_000.0).round() as i64;
    let raw_end =
        (base_start + (hi_secs * 1_000_000.0).round() as i64).clamp(base_start + 1, snapshot_end);
    let start = packets
        .iter()
        .rev()
        .find(|p| p.key && p.start <= target_start && p.start < raw_end)
        .or_else(|| packets.iter().find(|p| p.key && p.start < raw_end))?
        .start;
    let end = raw_end.max(start + 50_000).min(snapshot_end);
    Some(TimeWindow { start, end })
}

/// Trims a snapshot of encoded packets to `[start_secs, end_secs]` relative to the
/// snapshot's initial keyframe timestamp. Starts at the latest keyframe at or before
/// `start_secs` so the trimmed clip is immediately decodable without re-encoding.
pub fn trim_packets(packets: &[Arc<Encoded>], range: TrimRange) -> Option<Vec<Arc<Encoded>>> {
    let window = resolve_trim_window(packets, range)?;
    let mut trimmed = collect_window_packets(packets.iter(), window);
    if !trimmed.iter().any(|p| !p.video) {
        if let Some(audio_pkt) = packets
            .iter()
            .find(|p| !p.video && p.end > window.start && p.start < window.end)
        {
            trimmed.push(audio_pkt.clone());
        }
    }
    has_decodable_tracks(&trimmed).then_some(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn packet(t: i64, key: bool, video: bool, size: usize) -> Encoded {
        let mut p = Packet::copy(&vec![0; size]);
        p.set_pts(Some(t * 1_000_000));
        p.set_dts(p.pts());
        p.set_duration(1_000_000);
        if key {
            p.set_flags(ffmpeg_next::packet::Flags::KEY);
        }
        Encoded::new(p, video)
    }
    #[test]
    fn eviction_never_leaves_dependent_frames_at_start() {
        let mut h = History::new(3);
        for t in 0..8 {
            h.push(packet(t, t % 2 == 0, true, 10), 100000);
            h.push(packet(t, false, false, 10), 100000);
        }
        assert!(h.packets.front().unwrap().key);
        assert!(h.duration() <= 3.);
        assert_eq!(h.exhaustions, 0, "Normal rolling eviction is not a reset");
    }
    #[test]
    fn byte_limit_includes_overhead_and_discards_oversized_gop() {
        let mut h = History::new(600);
        h.push(packet(0, true, true, 1024), 100);
        assert_eq!(h.bytes, 0);
        assert_eq!(h.exhaustions, 1);
        assert!(h.last_exhaustion.contains("RAM limit"));
        h.push(packet(1, false, true, 10), 10000);
        assert_eq!(h.bytes, 0);
        assert_eq!(
            h.exhaustions, 1,
            "Dependent frames must not inflate the counter"
        );
    }
    #[test]
    fn clip_is_decodable_and_does_not_exceed_requested_interval() {
        let mut h = History::new(600);
        for t in 0..10 {
            h.push(packet(t, t % 2 == 0, true, 10), 100000);
            h.push(packet(t, false, false, 10), 100000);
        }
        let clip = h
            .clip(ClipWindow {
                seconds: 5,
                requested_end: 10_000_000,
            })
            .unwrap();
        assert!(clip[0].key);
        assert_eq!(clip[0].start, 6_000_000);
        assert!(clip.iter().all(|p| p.end <= 10_000_000));
    }
    #[test]
    fn audio_clip_contains_only_audio_with_preroll_and_ignores_keyframes() {
        let mut h = History::new(600);
        h.push(packet(0, true, true, 10), 100000);
        for t in 0..20 {
            h.push(packet(t, false, false, 10), 100000);
        }
        let AudioClip {
            packets: clip,
            start,
            end,
        } = h
            .audio_clip(AudioClipRequest {
                window: ClipWindow {
                    seconds: 5,
                    requested_end: 20_000_000,
                },
                preroll_us: 1_000_000,
            })
            .unwrap();
        assert_eq!((start, end), (15_000_000, 20_000_000));
        assert!(clip.iter().all(|p| !p.video));
        // One preroll packet ending exactly at the start, then five within the range.
        assert_eq!(clip.first().unwrap().start, 14_000_000);
        assert_eq!(clip.last().unwrap().start, 19_000_000);
        assert_eq!(clip.len(), 6);
        assert!(History::new(10)
            .audio_clip(AudioClipRequest {
                window: ClipWindow {
                    seconds: 5,
                    requested_end: 1,
                },
                preroll_us: 0,
            })
            .is_none());
    }
    #[test]
    fn audio_absence_cannot_produce_successful_clip() {
        let mut h = History::new(10);
        h.push(packet(0, true, true, 10), 10000);
        assert!(h
            .clip(ClipWindow {
                seconds: 10,
                requested_end: 1_000_000,
            })
            .is_none());
    }
    #[test]
    fn gap_holds_previous_picture_and_preserves_history_and_existing_save() {
        let mut history = History::new(30);
        history.push(packet(0, true, true, 10), 100000);
        history.push(packet(0, false, false, 10), 100000);
        let prior_save = history
            .clip(ClipWindow {
                seconds: 10,
                requested_end: 1_000_000,
            })
            .unwrap();
        for t in 1..5 {
            history.push(packet(t, false, false, 10), 100000);
        }
        // No video at t=1..3, much longer than both former reset thresholds.
        history.push(packet(4, true, true, 10), 100000);
        let recovered = history
            .clip(ClipWindow {
                seconds: 10,
                requested_end: 5_000_000,
            })
            .unwrap();
        assert_eq!(recovered[0].start, 0, "Pre-gap history was lost");
        assert_eq!(recovered[0].end, 4_000_000);
        assert_eq!(recovered[0].packet.duration(), 4_000_000);
        assert_eq!(
            recovered.iter().filter(|p| p.video).count(),
            2,
            "Recovery must not synthesize encoded frames"
        );
        assert_eq!(
            prior_save[0].packet.duration(),
            1_000_000,
            "An in-flight save was mutated"
        );
        // Save request made inside the missing interval still produces a valid clip.
        let during_gap = history
            .clip(ClipWindow {
                seconds: 10,
                requested_end: 2_500_000,
            })
            .unwrap();
        assert!(during_gap[0].key);
        assert_eq!(during_gap[0].packet.duration(), 2_500_000);
        assert!(during_gap.iter().all(|p| p.end <= 2_500_000));
        assert_eq!(history.duration(), 5.);
    }
    #[test]
    fn snapshot_and_trim_packets_preserve_background_history() {
        let mut h = History::new(600);
        for t in 0..4 {
            h.push(packet(t, t % 2 == 0, true, 10), 100000);
            h.push(packet(t, false, false, 10), 100000);
        }
        // Fewer than 5 seconds of buffered video must not produce a scrub snapshot
        assert!(h.snapshot(4_000_000).is_none());

        for t in 4..10 {
            h.push(packet(t, t % 2 == 0, true, 10), 100000);
            h.push(packet(t, false, false, 10), 100000);
        }
        let snap = h.snapshot(10_000_000).unwrap();
        assert!(snap[0].key);
        assert_eq!(snap[0].start, 0);
        assert_eq!(snap.iter().map(|p| p.end).max().unwrap(), 10_000_000);

        // Background history keeps working after snapshot
        for t in 10..14 {
            h.push(packet(t, t % 2 == 0, true, 10), 100000);
            h.push(packet(t, false, false, 10), 100000);
        }
        assert_eq!(h.duration(), 14.0);
        assert_eq!(snap.iter().map(|p| p.end).max().unwrap(), 10_000_000);

        // Default full duration trim [0..10]
        let full = trim_packets(
            &snap,
            TrimRange {
                start_secs: 0.0,
                end_secs: 10.0,
            },
        )
        .unwrap();
        assert_eq!(full[0].start, 0);
        assert_eq!(full.iter().map(|p| p.end).max().unwrap(), 10_000_000);

        // Custom markers [4.5..8.0] snaps start back to keyframe at 4s and ends at 8s
        let cut = trim_packets(
            &snap,
            TrimRange {
                start_secs: 4.5,
                end_secs: 8.0,
            },
        )
        .unwrap();
        assert!(cut[0].key);
        assert_eq!(cut[0].start, 4_000_000);
        assert_eq!(cut.iter().map(|p| p.end).max().unwrap(), 8_000_000);
    }

    fn forward_clip_reference(
        history: &History,
        seconds: u32,
        requested_end: i64,
    ) -> Option<Vec<Arc<Encoded>>> {
        let end = history.end()?.min(requested_end);
        let target = end - seconds as i64 * 1_000_000;
        let start = history
            .packets
            .iter()
            .find(|p| p.key && p.start >= target && p.start < end)?
            .start;
        let packets: Vec<_> = history
            .packets
            .iter()
            .filter(|p| p.start >= start && p.start < end && (p.video || p.end <= end))
            .map(|p| {
                if p.video && p.end > end {
                    let mut clipped = p.as_ref().clone();
                    clipped.end = end;
                    clipped.packet.set_duration(end - clipped.start);
                    Arc::new(clipped)
                } else {
                    p.clone()
                }
            })
            .collect();
        if !packets.iter().any(|p| !p.video) || !packets.iter().any(|p| p.key) {
            return None;
        }
        Some(packets)
    }

    #[test]
    fn reverse_scan_clip_matches_forward_reference_across_multi_gop_rings() {
        let mut h = History::new(600);
        let epoch = 10_000_000i64;
        // Build a 120-second multi-GOP ring at 60fps with:
        // - irregular GOP intervals (every ~1s and ~2s)
        // - a 2-second video stall around t=70..72s where audio continues ahead of video
        // - audio packets pushed slightly ahead of video keyframes at GOP boundaries
        let mut audio_us = epoch;
        for frame_idx in 0..(120 * 60) {
            let video_us = epoch + (frame_idx as i64 * 1_000_000) / 60;
            // Push audio up to 60ms ahead of video so audio with `start >= key.start`
            // precedes `key` in `h.packets`.
            while audio_us <= video_us + 60_000 {
                let mut ap = Packet::copy(&[1u8; 8]);
                ap.set_pts(Some(audio_us));
                ap.set_dts(Some(audio_us));
                ap.set_duration(21_333);
                h.push(Encoded::new(ap, false), usize::MAX);
                audio_us += 21_333;
            }

            // Simulate a 2-second video stall between 70s and 72s
            if (70 * 60..72 * 60).contains(&frame_idx) {
                continue;
            }
            let is_key = frame_idx == 0
                || frame_idx == 72 * 60
                || frame_idx % 60 == 0
                || frame_idx % 95 == 0;
            let mut vp = Packet::copy(&[2u8; 16]);
            vp.set_pts(Some(video_us));
            vp.set_dts(Some(video_us));
            vp.set_duration(16_666);
            if is_key {
                vp.set_flags(ffmpeg_next::packet::Flags::KEY);
            }
            h.push(Encoded::new(vp, true), usize::MAX);
        }

        let ring_end = h.end().unwrap();
        for &(secs, req_end) in &[
            (1u32, ring_end),
            (5, ring_end),
            (15, ring_end),
            (30, ring_end),
            (60, ring_end),
            (600, ring_end),
            (10, epoch + 71_250_000), // Requested end inside held-picture video stall
            (25, epoch + 90_500_000), // Mid-ring clip
            (1, epoch + 10_100_000),  // Too short / edge clip
        ] {
            let actual = h.clip(ClipWindow {
                seconds: secs,
                requested_end: req_end,
            });
            let expected = forward_clip_reference(&h, secs, req_end);
            assert_eq!(
                actual.is_some(),
                expected.is_some(),
                "Mismatch for secs={secs}, req_end={req_end}"
            );
            if let (Some(act), Some(exp)) = (actual, expected) {
                assert_eq!(act.len(), exp.len(), "Length mismatch for secs={secs}");
                for (i, (a, e)) in act.iter().zip(exp.iter()).enumerate() {
                    assert_eq!(
                        (
                            a.video,
                            a.key,
                            a.start,
                            a.end,
                            a.packet.pts(),
                            a.packet.dts(),
                            a.packet.duration()
                        ),
                        (
                            e.video,
                            e.key,
                            e.start,
                            e.end,
                            e.packet.pts(),
                            e.packet.dts(),
                            e.packet.duration()
                        ),
                        "Packet {i} mismatch for secs={secs}, req_end={req_end}"
                    );
                }
            }
        }
    }
}
