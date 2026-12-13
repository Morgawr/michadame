use super::database::DictDatabase;
use super::deinflect::Deinflector;
use super::elongation::elongation_variants;
use super::long_vowel::long_vowel_variants;
use super::models::{DeinflectionCandidate, DictPopupState, TermEntry};
use super::particles::ParticleIndex;
use crate::bank::database::CustomNameEntry;
use crate::ocr::{OcrBox, ParsedLine};
use eframe::egui::{self, Rect};

/// Borrowed dictionary databases, deinflector, and custom-name configuration needed for
/// hot-path lookup without cloning SQLite connections.
pub struct LookupContext<'a> {
    pub db: Option<&'a DictDatabase>,
    pub freq_db: Option<&'a super::frequency::FreqDatabase>,
    pub pitch_db: Option<&'a super::pitch::PitchDatabase>,
    pub deinflector: &'a Deinflector,
    pub custom_names: &'a [CustomNameEntry],
    pub current_tag: Option<&'a str>,
    pub custom_names_gen: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CharSpan {
    start: usize,
    end: usize,
}

impl CharSpan {
    fn len(self) -> usize {
        self.end - self.start
    }
}

struct ResolvedBoxChar {
    box_rect: Rect,
    segments: Vec<LineSegment>,
    chars: Vec<char>,
    target_idx: usize,
    char_idx: usize,
}

struct FinishedScan {
    span: CharSpan,
    entries: Vec<TermEntry>,
    groups: Vec<usize>,
}

struct SpanLookupInput {
    sub_str: String,
    first_char: char,
    span: CharSpan,
}

struct SpanLookupEnv<'a> {
    ctx: &'a LookupContext<'a>,
    particle_index: Option<&'a ParticleIndex>,
    custom_name_index: Option<&'a CustomNameIndex>,
}

/// Scans OCR boxes under the mouse pointer and performs Yomitan-style Japanese word recognition.
pub fn lookup_word_at_pointer(
    pointer_pos: egui::Pos2,
    ocr_boxes: &[OcrBox],
    video_rect: egui::Rect,
    ctx: &LookupContext<'_>,
) -> Option<DictPopupState> {
    let ctx_no_pitch = LookupContext {
        pitch_db: None,
        ..*ctx
    };
    lookup_word_at_pointer_with_pitch(pointer_pos, ocr_boxes, video_rect, &ctx_no_pitch)
}

/// Scans OCR boxes under the mouse pointer and performs Yomitan-style Japanese word recognition,
/// enriching matched entries with pitch accent contours when `ctx.pitch_db` is provided.
pub fn lookup_word_at_pointer_with_pitch(
    pointer_pos: egui::Pos2,
    ocr_boxes: &[OcrBox],
    video_rect: egui::Rect,
    ctx: &LookupContext<'_>,
) -> Option<DictPopupState> {
    lookup_word_at_pointer_with_pitch_and_char(pointer_pos, ocr_boxes, video_rect, ctx)
        .map(|(_, _, popup)| popup)
}

fn line_char_spans_px(line: &ParsedLine, video_rect: Rect, is_vert: bool) -> Vec<(f32, f32)> {
    if line.char_spans.len() != line.text.chars().count() {
        return Vec::new();
    }
    line.char_spans
        .iter()
        .map(|&(s0, s1)| {
            if is_vert {
                (
                    video_rect.min.y + s0 * video_rect.height(),
                    video_rect.min.y + s1 * video_rect.height(),
                )
            } else {
                (
                    video_rect.min.x + s0 * video_rect.width(),
                    video_rect.min.x + s1 * video_rect.width(),
                )
            }
        })
        .collect()
}

fn build_line_segment(line: &ParsedLine, video_rect: Rect, span: CharSpan) -> LineSegment {
    let is_vertical = line.writing_direction.is_vertical();
    LineSegment {
        min_x: video_rect.min.x + (line.center_x - line.width / 2.0) * video_rect.width(),
        max_x: video_rect.min.x + (line.center_x + line.width / 2.0) * video_rect.width(),
        min_y: video_rect.min.y + (line.center_y - line.height / 2.0) * video_rect.height(),
        max_y: video_rect.min.y + (line.center_y + line.height / 2.0) * video_rect.height(),
        char_start: span.start,
        char_len: span.len(),
        is_vertical,
        char_spans_px: line_char_spans_px(line, video_rect, is_vertical),
    }
}

fn build_box_segments_and_chars(
    ocr_box: &OcrBox,
    box_rect: Rect,
    video_rect: Rect,
) -> (Vec<LineSegment>, Vec<char>) {
    let mut chars: Vec<char> = Vec::new();
    if ocr_box.lines.is_empty() {
        chars.extend(ocr_box.text.chars());
        let seg = LineSegment {
            min_x: box_rect.min.x,
            max_x: box_rect.max.x,
            min_y: box_rect.min.y,
            max_y: box_rect.max.y,
            char_start: 0,
            char_len: chars.len(),
            is_vertical: ocr_box.writing_direction.is_vertical(),
            char_spans_px: Vec::new(),
        };
        return (vec![seg], chars);
    }

    let segments = ocr_box
        .lines
        .iter()
        .map(|line| {
            let start = chars.len();
            chars.extend(line.text.chars());
            let end = chars.len();
            build_line_segment(line, video_rect, CharSpan { start, end })
        })
        .collect();
    (segments, chars)
}

fn axis_distance_to_segment(seg: &LineSegment, pointer_pos: egui::Pos2, is_vertical: bool) -> f32 {
    let (coord, lo, hi) = if is_vertical {
        (pointer_pos.x, seg.min_x, seg.max_x)
    } else {
        (pointer_pos.y, seg.min_y, seg.max_y)
    };
    if coord < lo {
        lo - coord
    } else if coord > hi {
        coord - hi
    } else {
        0.0
    }
}

fn find_closest_segment_idx(
    segments: &[LineSegment],
    pointer_pos: egui::Pos2,
    is_box_vertical: bool,
) -> Option<usize> {
    let mut best: Option<(usize, f32)> = None;
    for (i, seg) in segments.iter().enumerate() {
        if seg.char_len == 0 {
            continue;
        }
        let dist = axis_distance_to_segment(seg, pointer_pos, is_box_vertical);
        if dist == 0.0 {
            return Some(i);
        }
        if best.is_none_or(|(_, min_dist)| dist < min_dist) {
            best = Some((i, dist));
        }
    }
    best.map(|(idx, _)| idx)
}

fn resolve_box_segments_and_char(
    ocr_box: &OcrBox,
    pointer_pos: egui::Pos2,
    video_rect: egui::Rect,
) -> Option<ResolvedBoxChar> {
    let min_x = video_rect.min.x + (ocr_box.center_x - ocr_box.width / 2.0) * video_rect.width();
    let max_x = video_rect.min.x + (ocr_box.center_x + ocr_box.width / 2.0) * video_rect.width();
    let min_y = video_rect.min.y + (ocr_box.center_y - ocr_box.height / 2.0) * video_rect.height();
    let max_y = video_rect.min.y + (ocr_box.center_y + ocr_box.height / 2.0) * video_rect.height();
    let box_rect = Rect::from_min_max(egui::pos2(min_x, min_y), egui::pos2(max_x, max_y));
    if !box_rect.contains(pointer_pos) {
        return None;
    }

    let (segments, chars) = build_box_segments_and_chars(ocr_box, box_rect, video_rect);
    if chars.is_empty() {
        return None;
    }
    let target_idx = find_closest_segment_idx(
        &segments,
        pointer_pos,
        ocr_box.writing_direction.is_vertical(),
    )?;
    let target = &segments[target_idx];
    let char_start = target.char_start;
    let local_idx = target.char_index_at(
        pointer_pos,
        &chars[char_start..char_start + target.char_len],
    );
    Some(ResolvedBoxChar {
        box_rect,
        segments,
        chars,
        target_idx,
        char_idx: char_start + local_idx,
    })
}

/// Resolves `pointer_pos` to the first hit `(box_idx, char_idx)` in `ocr_boxes` using exact
/// line/column and `char_spans` geometry without touching SQLite or running substring scans.
pub fn resolve_ocr_hover_char(
    pointer_pos: egui::Pos2,
    ocr_boxes: &[OcrBox],
    video_rect: egui::Rect,
) -> Option<(usize, usize)> {
    if video_rect.width() <= 10.0 || video_rect.height() <= 10.0 || ocr_boxes.is_empty() {
        return None;
    }
    ocr_boxes.iter().enumerate().find_map(|(box_idx, ocr_box)| {
        resolve_box_segments_and_char(ocr_box, pointer_pos, video_rect)
            .map(|resolved| (box_idx, resolved.char_idx))
    })
}

fn compute_word_rects(
    segments: &[LineSegment],
    target_idx: usize,
    span: CharSpan,
) -> Option<(Rect, Vec<Rect>)> {
    let mut word_rect = None;
    let mut extra_word_rects = Vec::new();
    for (i, seg) in segments.iter().enumerate() {
        let Some(rect) = seg.sub_rect(span) else {
            continue;
        };
        if i == target_idx {
            word_rect = Some(rect);
        } else {
            extra_word_rects.push(rect);
        }
    }
    let primary = word_rect.or_else(|| extra_word_rects.first().copied())?;
    Some((primary, extra_word_rects))
}

fn build_popup_from_match(
    resolved: &ResolvedBoxChar,
    full_text: String,
    span: CharSpan,
    entries_arc: std::sync::Arc<[TermEntry]>,
) -> Option<DictPopupState> {
    let (word_rect, extra_word_rects) =
        compute_word_rects(&resolved.segments, resolved.target_idx, span)?;
    let entries = entries_arc.to_vec();
    let now = std::time::Instant::now();
    Some(DictPopupState {
        matched_term: entries[0].term.clone(),
        source_text: full_text,
        char_range: (span.start, span.end),
        word_rect,
        extra_word_rects,
        box_rect: resolved.box_rect,
        entries,
        is_popup_hovered: false,
        popup_rect: None,
        last_hover_time: now,
        last_word_hover_time: now,
        child: None,
    })
}

/// Like [`lookup_word_at_pointer_with_pitch`], also returning `(box_idx, hovered_char_idx)` for
/// stationary hover short-circuiting on subsequent frames.
pub fn lookup_word_at_pointer_with_pitch_and_char(
    pointer_pos: egui::Pos2,
    ocr_boxes: &[OcrBox],
    video_rect: egui::Rect,
    ctx: &LookupContext<'_>,
) -> Option<(usize, usize, DictPopupState)> {
    if video_rect.width() <= 10.0 || video_rect.height() <= 10.0 || ocr_boxes.is_empty() {
        return None;
    }

    for (box_idx, ocr_box) in ocr_boxes.iter().enumerate() {
        let Some(resolved) = resolve_box_segments_and_char(ocr_box, pointer_pos, video_rect) else {
            continue;
        };
        let full_text: String = resolved.chars.iter().collect();
        let Some((start, end, entries_arc)) =
            scan_chars_at_index_shared(&full_text, &resolved.chars, resolved.char_idx, ctx)
        else {
            continue;
        };
        let span = CharSpan { start, end };
        if let Some(popup) = build_popup_from_match(&resolved, full_text, span, entries_arc) {
            return Some((box_idx, resolved.char_idx, popup));
        }
    }
    None
}

/// Scans `text` at character index `char_idx` (Yomitan-style longest-prefix match with
/// fallback lookbehind, deinflection, long-vowel/elongation normalization, particle swap,
/// custom names, frequency sorting, and pitch accent enrichment), returning shared `Arc` entries.
pub fn scan_text_at_char_shared(
    text: &str,
    char_idx: usize,
    ctx: &LookupContext<'_>,
) -> SharedScanResult {
    let chars: Vec<char> = text.chars().collect();
    if char_idx >= chars.len() {
        return None;
    }
    scan_chars_at_index_shared(text, &chars, char_idx, ctx)
}

/// Scans `text` at character index `char_idx` (Yomitan-style longest-prefix match with
/// fallback lookbehind, deinflection, long-vowel/elongation normalization, particle swap,
/// custom names, frequency sorting, and pitch accent enrichment).
///
/// Returns `Some((start_char_idx, end_char_idx, entries))` if a match is found.
pub fn scan_text_at_char(
    text: &str,
    char_idx: usize,
    ctx: &LookupContext<'_>,
) -> Option<(usize, usize, Vec<TermEntry>)> {
    scan_text_at_char_shared(text, char_idx, ctx).map(|(s, e, arc)| (s, e, arc.to_vec()))
}

fn lookup_cached_scan(
    full_text: &str,
    char_idx: usize,
    ctx: &LookupContext<'_>,
    particle_index_ready: bool,
) -> Option<SharedScanResult> {
    let db_gen = ctx.db.map_or(0, |d| d.generation);
    let freq_gen = ctx.freq_db.map_or(0, |f| f.generation);
    let pitch_gen = ctx.pitch_db.map_or(0, |p| p.generation);
    SCAN_CACHE.with(|c| {
        c.borrow()
            .as_ref()
            .filter(|(k, _)| {
                k.char_idx == char_idx
                    && k.db_generation == db_gen
                    && k.particle_index_ready == particle_index_ready
                    && k.freq_db_generation == freq_gen
                    && k.pitch_db_generation == pitch_gen
                    && k.custom_names_gen == ctx.custom_names_gen
                    && k.current_tag.as_deref() == ctx.current_tag
                    && k.line_text == full_text
            })
            .map(|(_, v)| v.clone())
    })
}

fn scan_forward_spans(
    chars: &[char],
    char_idx: usize,
    env: &SpanLookupEnv<'_>,
    acc: &mut ScanAccumulator,
) {
    let max_len = 16.min(chars.len().saturating_sub(char_idx));
    for len in (1..=max_len).rev() {
        let start = char_idx;
        let end = char_idx + len;
        if is_punct_char(chars[start]) || is_punct_char(chars[end - 1]) {
            continue;
        }
        let sub_str: String = chars[start..end].iter().collect();
        if is_ignorable_token(&sub_str) {
            continue;
        }
        let input = SpanLookupInput {
            sub_str,
            first_char: chars[start],
            span: CharSpan { start, end },
        };
        if find_span_entries(&input, env, acc) {
            break;
        }
    }
}

fn scan_lookbehind_from_start(
    chars: &[char],
    span_bounds: CharSpan,
    env: &SpanLookupEnv<'_>,
    acc: &mut ScanAccumulator,
) -> bool {
    let start = span_bounds.start;
    let char_idx = span_bounds.end;
    let max_end = (start + 16).min(chars.len());
    for end in ((char_idx + 1)..=max_end).rev() {
        if is_punct_char(chars[end - 1]) {
            continue;
        }
        let sub_str: String = chars[start..end].iter().collect();
        if is_ignorable_token(&sub_str) {
            continue;
        }
        let input = SpanLookupInput {
            sub_str,
            first_char: chars[start],
            span: CharSpan { start, end },
        };
        if find_span_entries(&input, env, acc) {
            return true;
        }
    }
    false
}

fn scan_lookbehind_spans(
    chars: &[char],
    char_idx: usize,
    env: &SpanLookupEnv<'_>,
    acc: &mut ScanAccumulator,
) {
    let min_start = char_idx.saturating_sub(6);
    for start in (min_start..char_idx).rev() {
        if is_punct_char(chars[start]) {
            break;
        }
        let full = scan_lookbehind_from_start(
            chars,
            CharSpan {
                start,
                end: char_idx,
            },
            env,
            acc,
        );
        if full || acc.has_any() {
            break;
        }
    }
}

fn compare_entries_by_freq(a: &TermEntry, b: &TermEntry) -> std::cmp::Ordering {
    let a_kana_on_kanji = crate::dict::database::contains_kanji(&a.term)
        && a.frequency.as_ref().is_some_and(|f| f.is_kana_freq());
    let b_kana_on_kanji = crate::dict::database::contains_kanji(&b.term)
        && b.frequency.as_ref().is_some_and(|f| f.is_kana_freq());

    match (a_kana_on_kanji, b_kana_on_kanji) {
        (false, true) if a.frequency.is_some() => std::cmp::Ordering::Less,
        (true, false) if b.frequency.is_some() => std::cmp::Ordering::Greater,
        _ => match (&a.frequency, &b.frequency) {
            (Some(fa), Some(fb)) => fa.rank.cmp(&fb.rank),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => std::cmp::Ordering::Equal,
        },
    }
}

fn enrich_and_sort_by_freq(
    entries: Vec<TermEntry>,
    groups: Vec<usize>,
    fdb: &super::frequency::FreqDatabase,
) -> Vec<TermEntry> {
    let mut entries = entries;
    for i in 0..entries.len() {
        let prev_freq = entries[..i]
            .iter()
            .find(|prev| prev.term == entries[i].term && prev.reading == entries[i].reading)
            .map(|prev| prev.frequency.clone());
        entries[i].frequency = prev_freq.unwrap_or_else(|| fdb.get_frequency(&entries[i].key()));
    }
    let mut tagged: Vec<_> = groups.into_iter().zip(entries).collect();
    tagged.sort_by(|(ga, a), (gb, b)| {
        ga.cmp(gb)
            .then_with(|| super::database::compare_verbatim_priority(a, b))
            .then_with(|| compare_entries_by_freq(a, b))
            .then_with(|| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    tagged.into_iter().map(|(_, e)| e).collect()
}

fn enrich_pitches(entries: &mut [TermEntry], pdb: &super::pitch::PitchDatabase) {
    for i in 0..entries.len() {
        let prev_pitches = entries[..i]
            .iter()
            .find(|prev| prev.term == entries[i].term && prev.reading == entries[i].reading)
            .map(|prev| prev.pitches.clone());
        entries[i].pitches = prev_pitches.unwrap_or_else(|| pdb.get_pitches(&entries[i].key()));
    }
}

fn finalize_scan_result(
    finished: FinishedScan,
    ctx: &LookupContext<'_>,
) -> (usize, usize, std::sync::Arc<[TermEntry]>) {
    let mut entries = match ctx.freq_db {
        Some(fdb) => enrich_and_sort_by_freq(finished.entries, finished.groups, fdb),
        None => finished.entries,
    };
    if let Some(pdb) = ctx.pitch_db {
        enrich_pitches(&mut entries, pdb);
    }
    (
        finished.span.start,
        finished.span.end,
        std::sync::Arc::<[TermEntry]>::from(entries),
    )
}

fn build_scan_cache_key(
    full_text: &str,
    char_idx: usize,
    ctx: &LookupContext<'_>,
    particle_index_ready: bool,
) -> ScanCacheKey {
    ScanCacheKey {
        db_generation: ctx.db.map_or(0, |d| d.generation),
        particle_index_ready,
        freq_db_generation: ctx.freq_db.map_or(0, |f| f.generation),
        pitch_db_generation: ctx.pitch_db.map_or(0, |p| p.generation),
        custom_names_gen: ctx.custom_names_gen,
        current_tag: ctx.current_tag.map(str::to_string),
        line_text: full_text.to_string(),
        char_idx,
    }
}

fn scan_chars_at_index_shared(
    full_text: &str,
    chars: &[char],
    char_idx: usize,
    ctx: &LookupContext<'_>,
) -> SharedScanResult {
    if char_idx >= chars.len() {
        return None;
    }
    let particle_index = ctx.db.and_then(|d| d.particle_index());
    let particle_index_ready = particle_index.is_some();
    if let Some(hit) = lookup_cached_scan(full_text, char_idx, ctx, particle_index_ready) {
        return hit;
    }

    let cache_key = build_scan_cache_key(full_text, char_idx, ctx, particle_index_ready);
    let custom_name_index = (!ctx.custom_names.is_empty())
        .then(|| get_or_build_custom_name_index(ctx.custom_names, ctx.custom_names_gen));
    let env = SpanLookupEnv {
        ctx,
        particle_index: particle_index.as_deref(),
        custom_name_index: custom_name_index.as_deref(),
    };

    let mut acc = ScanAccumulator::default();
    scan_forward_spans(chars, char_idx, &env, &mut acc);
    if !acc.has_any() {
        scan_lookbehind_spans(chars, char_idx, &env, &mut acc);
    }

    let matched_entry = acc
        .finish()
        .map(|finished| finalize_scan_result(finished, ctx));
    SCAN_CACHE.with(|c| *c.borrow_mut() = Some((cache_key, matched_entry.clone())));
    matched_entry
}

/// A single OCR line within a box, with its screen geometry and its character range
/// inside the box's concatenated text.
struct LineSegment {
    min_x: f32,
    max_x: f32,
    min_y: f32,
    max_y: f32,
    char_start: usize,
    char_len: usize,
    is_vertical: bool,
    char_spans_px: Vec<(f32, f32)>,
}

struct GapResolution {
    idx: usize,
    coord: f32,
    s1: f32,
    next_s0: f32,
    cross_size: f32,
}

fn resolve_gap_char_index(gap: &GapResolution, seg_chars: &[char]) -> usize {
    let left_is_punct = is_punct_char(seg_chars.get(gap.idx).copied().unwrap_or(' '));
    let right_is_punct = is_punct_char(seg_chars.get(gap.idx + 1).copied().unwrap_or(' '));
    if left_is_punct && !right_is_punct {
        return if gap.next_s0 - gap.coord <= gap.cross_size * 0.12 {
            gap.idx + 1
        } else {
            gap.idx
        };
    }
    if !left_is_punct && right_is_punct {
        return if gap.coord - gap.s1 <= gap.cross_size * 0.12 {
            gap.idx
        } else {
            gap.idx + 1
        };
    }
    let mid = (gap.s1 + gap.next_s0) * 0.5;
    if gap.coord < mid {
        gap.idx
    } else {
        gap.idx + 1
    }
}

impl LineSegment {
    fn char_index_from_spans(&self, coord: f32, seg_chars: &[char]) -> usize {
        if coord <= self.char_spans_px[0].0 {
            return 0;
        }
        let cross_size = if self.is_vertical {
            (self.max_x - self.min_x).max(1.0)
        } else {
            (self.max_y - self.min_y).max(1.0)
        };
        for i in 0..self.char_len {
            let (s0, s1) = self.char_spans_px[i];
            if coord >= s0 && coord <= s1 {
                return i;
            }
            if let Some(&(next_s0, _)) = self.char_spans_px.get(i + 1) {
                if coord > s1 && coord < next_s0 {
                    let gap = GapResolution {
                        idx: i,
                        coord,
                        s1,
                        next_s0,
                        cross_size,
                    };
                    return resolve_gap_char_index(&gap, seg_chars);
                }
            }
        }
        self.char_len - 1
    }

    /// Resolves a screen pointer position to a local character index `[0, self.char_len)`.
    fn char_index_at(&self, pointer_pos: egui::Pos2, seg_chars: &[char]) -> usize {
        if self.char_len == 0 {
            return 0;
        }
        let coord = if self.is_vertical {
            pointer_pos.y
        } else {
            pointer_pos.x
        };
        if self.char_spans_px.len() == self.char_len {
            return self.char_index_from_spans(coord, seg_chars);
        }
        let (origin, span) = if self.is_vertical {
            (self.min_y, (self.max_y - self.min_y).max(1.0))
        } else {
            (self.min_x, (self.max_x - self.min_x).max(1.0))
        };
        let t = ((coord - origin) / span).clamp(0.0, 0.999);
        ((t * self.char_len as f32).floor() as usize).min(self.char_len - 1)
    }

    fn axis_sub_rect(&self, c0: f32, c1: f32) -> Rect {
        if self.is_vertical {
            Rect::from_min_max(egui::pos2(self.min_x, c0), egui::pos2(self.max_x, c1))
        } else {
            Rect::from_min_max(egui::pos2(c0, self.min_y), egui::pos2(c1, self.max_y))
        }
    }

    /// Screen rect covering the part of global char range `[span.start, span.end)` on this line.
    fn sub_rect(&self, span: CharSpan) -> Option<Rect> {
        let seg_end = self.char_start + self.char_len;
        let s = span.start.max(self.char_start);
        let e = span.end.min(seg_end);
        if s >= e || self.char_len == 0 {
            return None;
        }
        let local_s = s - self.char_start;
        let local_e = e - self.char_start;
        if self.char_spans_px.len() == self.char_len {
            let c0 = self.char_spans_px[local_s].0;
            let c1 = self.char_spans_px[local_e - 1].1;
            return Some(self.axis_sub_rect(c0, c1));
        }
        let n = self.char_len as f32;
        let (origin, total) = if self.is_vertical {
            (self.min_y, self.max_y - self.min_y)
        } else {
            (self.min_x, self.max_x - self.min_x)
        };
        Some(self.axis_sub_rect(
            origin + (local_s as f32 / n) * total,
            origin + (local_e as f32 / n) * total,
        ))
    }
}

/// Cache key for the last word scan. Repeated mouse-move frames over the same character
/// of the same line reuse the previous result instead of re-querying SQLite.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ScanCacheKey {
    db_generation: u64,
    particle_index_ready: bool,
    freq_db_generation: u64,
    pitch_db_generation: u64,
    custom_names_gen: u64,
    current_tag: Option<String>,
    line_text: String,
    char_idx: usize,
}

/// `(start, end, entries)`: the primary span and all collected entries, already enriched
/// with frequency data and sorted by priority group and frequency, shared via `Arc`.
type SharedScanResult = Option<(usize, usize, std::sync::Arc<[super::models::TermEntry]>)>;

#[derive(Clone, Debug, PartialEq, Eq)]
struct CustomNameCacheKey {
    generation: u64,
    len: usize,
    first_id: i64,
    last_id: i64,
    first_kanji: String,
    last_kanji: String,
}

/// Indexes `custom_names` by the first character (and character length) of every surface
/// that can match a custom name (`kanji`, `furigana`, and alternate Hiragana/Katakana
/// first character of `furigana`), turning per-offset matching into O(matches).
#[derive(Default)]
struct CustomNameIndex {
    /// `first_char -> Vec<(char_len, slice_idx)>` in ascending `slice_idx` order.
    by_first_char: std::collections::HashMap<char, Vec<(usize, usize)>>,
}

fn alternate_kana_char(c: char) -> Option<char> {
    let u = c as u32;
    if (0x3041..=0x3096).contains(&u) {
        char::from_u32(u + 0x60)
    } else if (0x30A1..=0x30F6).contains(&u) {
        char::from_u32(u - 0x60)
    } else {
        None
    }
}

impl CustomNameIndex {
    fn register_entry(
        by_first_char: &mut std::collections::HashMap<char, Vec<(usize, usize)>>,
        ch: char,
        entry_slot: (usize, usize),
    ) {
        let bucket = by_first_char.entry(ch).or_default();
        if !bucket.contains(&entry_slot) {
            bucket.push(entry_slot);
        }
    }

    fn build(custom_names: &[CustomNameEntry]) -> Self {
        let mut by_first_char: std::collections::HashMap<char, Vec<(usize, usize)>> =
            std::collections::HashMap::new();

        for (idx, entry) in custom_names.iter().enumerate() {
            if let Some(kc) = entry.kanji.chars().next() {
                Self::register_entry(&mut by_first_char, kc, (entry.kanji.chars().count(), idx));
            }
            let Some(fc) = entry.furigana.chars().next() else {
                continue;
            };
            let flen = entry.furigana.chars().count();
            Self::register_entry(&mut by_first_char, fc, (flen, idx));
            if let Some(alt_c) = alternate_kana_char(fc) {
                Self::register_entry(&mut by_first_char, alt_c, (flen, idx));
            }
        }

        Self { by_first_char }
    }

    #[inline]
    fn candidates_for(&self, first_char: char) -> Option<&[(usize, usize)]> {
        self.by_first_char.get(&first_char).map(Vec::as_slice)
    }
}

thread_local! {
    static SCAN_CACHE: std::cell::RefCell<Option<(ScanCacheKey, SharedScanResult)>> =
        const { std::cell::RefCell::new(None) };
    static CUSTOM_NAME_INDEX_CACHE: std::cell::RefCell<
        Option<(CustomNameCacheKey, std::rc::Rc<CustomNameIndex>)>,
    > = const { std::cell::RefCell::new(None) };
}

fn get_or_build_custom_name_index(
    custom_names: &[CustomNameEntry],
    custom_names_gen: u64,
) -> std::rc::Rc<CustomNameIndex> {
    let first = &custom_names[0];
    let last = &custom_names[custom_names.len() - 1];
    let key = CustomNameCacheKey {
        generation: custom_names_gen,
        len: custom_names.len(),
        first_id: first.id,
        last_id: last.id,
        first_kanji: first.kanji.clone(),
        last_kanji: last.kanji.clone(),
    };
    CUSTOM_NAME_INDEX_CACHE.with(|cache| {
        let hit = cache
            .borrow()
            .as_ref()
            .filter(|(cached_key, _)| *cached_key == key)
            .map(|(_, idx)| idx.clone());
        if let Some(idx) = hit {
            return idx;
        }
        let built = std::rc::Rc::new(CustomNameIndex::build(custom_names));
        *cache.borrow_mut() = Some((key, built.clone()));
        built
    })
}

/// Clears the thread-local scan cache (e.g. after adding or deleting a custom name).
pub fn invalidate_scan_cache() {
    SCAN_CACHE.with(|c| *c.borrow_mut() = None);
    CUSTOM_NAME_INDEX_CACHE.with(|c| *c.borrow_mut() = None);
}

fn custom_name_to_term_entry(name: &CustomNameEntry) -> super::models::TermEntry {
    super::models::TermEntry {
        term: name.kanji.clone(),
        reading: name.furigana.clone(),
        definition_tags: Some("name".to_string()),
        rules: String::new(),
        score: 1000.0,
        glossary: if let Some(notes) = &name.notes {
            if !notes.trim().is_empty() {
                vec![super::models::GlossaryEntry::Text(notes.clone())]
            } else {
                vec![]
            }
        } else {
            vec![]
        },
        sequence: 0,
        term_tags: name.source_tag.clone(),
        inflection_reasons: vec![],
        frequency: None,
        pitches: Vec::new(),
        custom_name_id: Some(name.id),
        custom_tag: name.source_tag.clone(),
    }
}

fn custom_name_matches_tag(name: &CustomNameEntry, current_tag: Option<&str>) -> bool {
    match (current_tag, name.source_tag.as_deref()) {
        (Some(curr), Some(tag)) => {
            !curr.trim().is_empty() && tag.trim().eq_ignore_ascii_case(curr.trim())
        }
        _ => false,
    }
}

fn partition_matching_custom_names(
    candidates_for_char: &[(usize, usize)],
    input: &SpanLookupInput,
    env: &SpanLookupEnv<'_>,
) -> (Vec<TermEntry>, Vec<TermEntry>) {
    let span_len = input.span.len();
    let is_mixed_kana = super::database::has_katakana(&input.sub_str)
        && super::database::has_hiragana(&input.sub_str);
    let alt_kana = (!is_mixed_kana)
        .then(|| crate::dict::database::to_alternate_kana(&input.sub_str))
        .flatten();

    let (mut tagged, mut other) = (Vec::new(), Vec::new());
    for &(clen, idx) in candidates_for_char {
        if clen != span_len {
            continue;
        }
        let n = &env.ctx.custom_names[idx];
        let matched = n.kanji == input.sub_str
            || n.furigana == input.sub_str
            || alt_kana.as_deref() == Some(n.furigana.as_str());
        if !matched {
            continue;
        }
        let entry = custom_name_to_term_entry(n);
        if custom_name_matches_tag(n, env.ctx.current_tag) {
            tagged.push(entry);
        } else {
            other.push(entry);
        }
    }
    (tagged, other)
}

fn match_custom_names_for_span(
    input: &SpanLookupInput,
    env: &SpanLookupEnv<'_>,
    acc: &mut ScanAccumulator,
) -> bool {
    let span_len = input.span.len();
    let Some(candidates_for_char) = env
        .custom_name_index
        .and_then(|idx| idx.candidates_for(input.first_char))
        .filter(|list| list.iter().any(|&(clen, _)| clen == span_len))
    else {
        return false;
    };

    let (tagged_names, other_names) =
        partition_matching_custom_names(candidates_for_char, input, env);
    if !tagged_names.is_empty()
        && acc.absorb(input.span, span_len, MatchTier::CustomTagged, tagged_names)
    {
        return true;
    }
    !other_names.is_empty() && acc.absorb(input.span, span_len, MatchTier::CustomOther, other_names)
}

fn build_exact_deinflection_candidates(
    sub_str: &str,
    deinflector: &Deinflector,
) -> Vec<DeinflectionCandidate> {
    let mut candidates = deinflector.deinflect(sub_str);
    // Only pre-convert Katakana to Hiragana when the span has no Hiragana.
    if super::database::has_hiragana(sub_str) {
        return candidates;
    }
    let hira_str = super::database::katakana_to_hiragana(sub_str);
    if hira_str == sub_str {
        return candidates;
    }
    for cand in deinflector.deinflect(&hira_str) {
        if !candidates
            .iter()
            .any(|c| c.term == cand.term && c.rules == cand.rules)
        {
            candidates.push(cand);
        }
    }
    candidates
}

fn deinflect_normalized_variant(
    variant_pair: &(String, String),
    deinflector: &Deinflector,
) -> Vec<DeinflectionCandidate> {
    let mut cands = deinflector.deinflect(&variant_pair.0);
    for cand in &mut cands {
        cand.reasons.insert(0, variant_pair.1.clone());
    }
    cands
}

#[derive(Default)]
struct VariantTierOutcome {
    full: bool,
    matched_any: bool,
    extra_candidates: Vec<DeinflectionCandidate>,
}

fn search_variant_tier(
    input: &SpanLookupInput,
    variants: &[(String, String)],
    tier: MatchTier,
    env_and_acc: (&SpanLookupEnv<'_>, &mut ScanAccumulator),
) -> VariantTierOutcome {
    let (env, acc) = env_and_acc;
    let Some(db) = env.ctx.db else {
        return VariantTierOutcome::default();
    };
    let mut out = VariantTierOutcome::default();
    for pair in variants {
        let eff_len = if tier == MatchTier::Elongation {
            pair.0.chars().count()
        } else {
            input.span.len()
        };
        let cands = deinflect_normalized_variant(pair, env.ctx.deinflector);
        if let Ok(entries) = db.find_terms(&cands) {
            out.matched_any |= !entries.is_empty();
            if acc.absorb(input.span, eff_len, tier, entries) {
                out.full = true;
                return out;
            }
        }
        out.extra_candidates.extend(cands);
    }
    out
}

fn search_elongation_if_applicable(
    input: &SpanLookupInput,
    matched_exact_or_lv: bool,
    candidates: &mut Vec<DeinflectionCandidate>,
    env_and_acc: (&SpanLookupEnv<'_>, &mut ScanAccumulator),
) -> bool {
    let skip_elongation = matched_exact_or_lv
        && !super::database::has_hiragana(&input.sub_str)
        && super::database::has_katakana(&input.sub_str);
    if skip_elongation {
        return false;
    }
    let el_variants = elongation_variants(&input.sub_str);
    if el_variants.is_empty() {
        return false;
    }
    let out = search_variant_tier(input, &el_variants, MatchTier::Elongation, env_and_acc);
    candidates.extend(out.extra_candidates);
    out.full
}

fn search_particle_swap_tier(
    input: &SpanLookupInput,
    candidates: &[DeinflectionCandidate],
    env: &SpanLookupEnv<'_>,
    acc: &mut ScanAccumulator,
) -> bool {
    let (Some(db), Some(index), false) = (env.ctx.db, env.particle_index, acc.has_any()) else {
        return false;
    };
    let swapped = index.swapped_candidates(candidates);
    if swapped.is_empty() {
        return false;
    }
    let Ok(mut entries) = db.find_terms(&swapped) else {
        return false;
    };
    entries.retain(|e| index.is_allowed(&e.key()));
    acc.absorb(
        input.span,
        input.span.len(),
        MatchTier::ParticleSwap,
        entries,
    )
}

/// Looks up dictionary entries for a single candidate span across all match tiers.
fn find_span_entries(
    input: &SpanLookupInput,
    env: &SpanLookupEnv<'_>,
    acc: &mut ScanAccumulator,
) -> bool {
    if match_custom_names_for_span(input, env, acc) {
        return true;
    }
    let Some(db) = env.ctx.db else {
        return false;
    };

    let mut candidates = build_exact_deinflection_candidates(&input.sub_str, env.ctx.deinflector);
    let mut matched_exact_or_lv = false;
    if let Ok(entries) = db.find_terms(&candidates) {
        matched_exact_or_lv = !entries.is_empty();
        if acc.absorb(input.span, input.span.len(), MatchTier::Exact, entries) {
            return true;
        }
    }

    let lv_variants = long_vowel_variants(&input.sub_str);
    if !lv_variants.is_empty() {
        let out = search_variant_tier(input, &lv_variants, MatchTier::LongVowel, (env, acc));
        matched_exact_or_lv |= out.matched_any;
        candidates.extend(out.extra_candidates);
        if out.full {
            return true;
        }
    }

    if search_elongation_if_applicable(input, matched_exact_or_lv, &mut candidates, (env, acc)) {
        return true;
    }
    search_particle_swap_tier(input, &candidates, env, acc)
}

/// Maximum number of lower-priority alternative entries appended after the primary match.
const MAX_ALTERNATES: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum EntryDedupeKey {
    Custom(i64),
    Dict(String, String, i64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum MatchTier {
    CustomTagged = 0,
    CustomOther = 1,
    Exact = 2,
    LongVowel = 3,
    Elongation = 4,
    ParticleSwap = 5,
}

struct ScanBatch {
    span: CharSpan,
    effective_len: usize,
    tier: MatchTier,
    batch_idx: usize,
    entries: Vec<TermEntry>,
}

#[derive(Default)]
struct ScanAccumulator {
    batches: Vec<ScanBatch>,
}

impl ScanAccumulator {
    fn has_any(&self) -> bool {
        !self.batches.is_empty()
    }

    fn absorb(
        &mut self,
        span: CharSpan,
        effective_len: usize,
        tier: MatchTier,
        found: Vec<TermEntry>,
    ) -> bool {
        let current_span_len = span.len();
        if !found.is_empty() {
            let batch_idx = self.batches.len();
            self.batches.push(ScanBatch {
                span,
                effective_len,
                tier,
                batch_idx,
                entries: found,
            });
        }
        self.can_stop_at_len(current_span_len)
    }

    /// Returns true if we already have enough high-priority entries with `effective_len >= current_span_len`
    /// that no shorter span (`< current_span_len`) could change the primary match or fit in `MAX_ALTERNATES`.
    fn can_stop_at_len(&self, current_span_len: usize) -> bool {
        let max_eff = self
            .batches
            .iter()
            .map(|b| b.effective_len)
            .max()
            .unwrap_or(0);
        if max_eff < current_span_len {
            return false;
        }
        let mut seen = std::collections::HashSet::new();
        let mut primary_len = 0usize;
        let mut total = 0usize;
        let mut qualifying: Vec<&ScanBatch> = self
            .batches
            .iter()
            .filter(|b| b.effective_len >= current_span_len)
            .collect();
        qualifying.sort_by_key(|b| (std::cmp::Reverse(b.effective_len), b.tier, b.batch_idx));
        for (i, batch) in qualifying.iter().enumerate() {
            for e in &batch.entries {
                if seen.insert(Self::dedupe_key(e)) {
                    total += 1;
                }
            }
            if i == 0 {
                primary_len = total;
            }
            if primary_len > 0 && total - primary_len >= MAX_ALTERNATES {
                return true;
            }
        }
        false
    }

    fn dedupe_key(e: &TermEntry) -> EntryDedupeKey {
        if let Some(id) = e.custom_name_id {
            EntryDedupeKey::Custom(id)
        } else {
            EntryDedupeKey::Dict(e.term.clone(), e.reading.clone(), e.sequence)
        }
    }

    fn finish(mut self) -> Option<FinishedScan> {
        if self.batches.is_empty() {
            return None;
        }
        self.batches
            .sort_by_key(|b| (std::cmp::Reverse(b.effective_len), b.tier, b.batch_idx));

        let primary_span = self.batches[0].span;
        let mut state = FinishState::default();
        for batch in self.batches {
            if state.absorb_batch(batch.entries) {
                break;
            }
        }
        Some(FinishedScan {
            span: primary_span,
            entries: state.entries,
            groups: state.groups,
        })
    }
}

#[derive(Default)]
struct FinishState {
    entries: Vec<TermEntry>,
    groups: Vec<usize>,
    seen: std::collections::HashSet<EntryDedupeKey>,
    primary_len: usize,
    next_group: usize,
}

impl FinishState {
    fn absorb_batch(&mut self, batch_entries: Vec<TermEntry>) -> bool {
        let before = self.entries.len();
        for e in batch_entries {
            if self.primary_len > 0 && self.entries.len() - self.primary_len >= MAX_ALTERNATES {
                break;
            }
            if self.seen.insert(ScanAccumulator::dedupe_key(&e)) {
                self.entries.push(e);
                self.groups.push(self.next_group);
            }
        }
        if self.entries.len() > before {
            self.next_group += 1;
        }
        if self.primary_len == 0 {
            self.primary_len = self.entries.len();
        }
        self.primary_len > 0 && self.entries.len() - self.primary_len >= MAX_ALTERNATES
    }
}

/// Returns `true` if `c` is a Japanese character (Hiragana, Katakana, Kanji/CJK ideograph,
/// iteration/prolonged sound mark, or fullwidth alphanumeric) that can trigger a recursive
/// dictionary lookup inside a popup. Halfwidth ASCII (English text) and punctuation return `false`.
pub fn is_japanese_lookup_char(c: char) -> bool {
    if is_punct_char(c) {
        return false;
    }
    matches!(
        c as u32,
        0x3040..=0x309F // Hiragana
        | 0x30A0..=0x30FF // Katakana
        | 0x31F0..=0x31FF // Katakana Phonetic Extensions
        | 0xFF65..=0xFF9F // Halfwidth Katakana
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0x20000..=0x2A6DF // CJK Unified Ideographs Extension B
        | 0x3005..=0x3007 // 々, 〆, 〇
        | 0x303B          // 〻
        | 0xFF10..=0xFF19 // Fullwidth digits
        | 0xFF21..=0xFF3A // Fullwidth uppercase Latin
        | 0xFF41..=0xFF5A // Fullwidth lowercase Latin
    )
}

const PUNCT_CHARS: &[char] = &[
    ' ', '\t', '\n', '\r', '、', '。', '，', '．', '！', '？', '「', '」', '『', '』', '【', '】',
    '（', '）', '(', ')', '[', ']', '{', '}', '・', '：', '；', ':', ';', '—', '→', '⟶', '←', '-',
    '…', '~', '～',
];

/// Checks if a character is punctuation or whitespace that cannot start or end a word.
fn is_punct_char(c: char) -> bool {
    PUNCT_CHARS.contains(&c)
}

/// Checks if a string is punctuation or whitespace that shouldn't trigger dictionary lookup.
fn is_ignorable_token(s: &str) -> bool {
    let trimmed = s.trim();
    trimmed.is_empty() || trimmed.chars().all(|c| c == 'ー' || is_punct_char(c))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dict::database::DictDatabase;
    use crate::dict::deinflect::global_deinflector;
    use crate::ocr::{ParsedLine, WritingDirection};
    use tempfile::tempdir;

    fn dict_ctx<'a>(db: Option<&'a DictDatabase>) -> LookupContext<'a> {
        LookupContext {
            db,
            freq_db: None,
            pitch_db: None,
            deinflector: global_deinflector(),
            custom_names: &[],
            current_tag: None,
            custom_names_gen: 0,
        }
    }

    #[test]
    fn test_lookup_word_at_pointer_multi_line() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let db = DictDatabase::open_or_create(&db_path).unwrap();

        db.conn
            .execute(
                "INSERT INTO terms VALUES ('食べる', 'たべる', 'v1', 'v1', 200.0, '[\"to eat\"]', 1, '')",
                [],
            )
            .unwrap();

        db.conn
            .execute(
                "INSERT INTO terms VALUES ('林檎', 'りんご', 'n', '', 150.0, '[\"apple\"]', 2, '')",
                [],
            )
            .unwrap();

        let line1 = ParsedLine {
            text: "林檎を食べた".to_string(),
            center_x: 0.5,
            center_y: 0.45,
            width: 0.6,
            height: 0.05,
            paragraph_idx: 0,
            writing_direction: WritingDirection::LeftToRight,
            ..Default::default()
        };

        let line2 = ParsedLine {
            text: "美味しい林檎".to_string(),
            center_x: 0.5,
            center_y: 0.55,
            width: 0.6,
            height: 0.05,
            paragraph_idx: 0,
            writing_direction: WritingDirection::LeftToRight,
            ..Default::default()
        };

        let ocr_box = OcrBox {
            text: "林檎を食べた 美味しい林檎".to_string(),
            center_x: 0.5,
            center_y: 0.50,
            width: 0.6,
            height: 0.15,
            lines: vec![line1, line2],
            writing_direction: WritingDirection::LeftToRight,
        };

        let video_rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 600.0));

        // Hover over line 1 (y = 270, center_y = 0.45 * 600 = 270)
        // '林檎' at x = 250
        let popup = lookup_word_at_pointer(
            egui::pos2(250.0, 270.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &dict_ctx(Some(&db)),
        );
        assert!(popup.is_some());
        let p = popup.unwrap();
        assert_eq!(p.matched_term, "林檎");
        assert_eq!(p.char_range, (0, 2));
        // Verify word_rect height matches line 1 height (0.05 * 600 = 30px) rather than whole box (90px)
        assert!((p.word_rect.height() - 30.0).abs() < 1.0);

        // Hover over line 1 over '食べた' (x = 550)
        let popup = lookup_word_at_pointer(
            egui::pos2(550.0, 270.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &dict_ctx(Some(&db)),
        );
        assert!(popup.is_some());
        let p = popup.unwrap();
        assert_eq!(p.matched_term, "食べる");
        assert_eq!(p.char_range, (3, 6));
        assert_eq!(p.entries[0].inflection_reasons, vec!["past"]);
        assert!((p.word_rect.height() - 30.0).abs() < 1.0);

        // Hover over line 2 (y = 330, center_y = 0.55 * 600 = 330)
        // '林檎' at x = 600
        let popup = lookup_word_at_pointer(
            egui::pos2(600.0, 330.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &dict_ctx(Some(&db)),
        );
        assert!(popup.is_some());
        let p = popup.unwrap();
        assert_eq!(p.matched_term, "林檎");
        assert!((p.word_rect.height() - 30.0).abs() < 1.0);
    }

    #[test]
    fn test_lookup_word_kana_matching_and_compound_prioritization() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let db = DictDatabase::open_or_create(&db_path).unwrap();

        // Entry with Kanji term and Hiragana reading
        db.conn
            .execute(
                "INSERT INTO terms VALUES ('何か', 'なにか', 'n', '', 200.0, '[\"something\"]', 1, '')",
                [],
            )
            .unwrap();

        // Single character entry 'な' that could shadow "なにか" if prefix length priority was broken
        db.conn
            .execute(
                "INSERT INTO terms VALUES ('な', 'な', 'prt', '', 100.0, '[\"particle na\"]', 2, '')",
                [],
            )
            .unwrap();

        let ocr_box = OcrBox {
            text: "なにか".to_string(),
            center_x: 0.5,
            center_y: 0.5,
            width: 0.3,
            height: 0.1,
            lines: Vec::new(),
            writing_direction: WritingDirection::LeftToRight,
        };

        let video_rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 600.0));
        // Box spans x: 350..650 (width 300, 3 chars -> each char is 100px wide)
        // 'な': 350..450, 'に': 450..550, 'か': 550..650

        // 1. Hover on 'な' (x = 400) -> should match full "何か" (range 0..3) because len 3 beats len 1 'な'
        let popup1 = lookup_word_at_pointer(
            egui::pos2(400.0, 300.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &dict_ctx(Some(&db)),
        );
        assert!(popup1.is_some());
        let p1 = popup1.unwrap();
        assert_eq!(p1.matched_term, "何か");
        assert_eq!(p1.char_range, (0, 3));

        // 2. Hover on 'に' (x = 500) when neither 'に' nor 'にか' is in the DB -> Phase 2 fallback lookbehind matches "何か"
        let popup2 = lookup_word_at_pointer(
            egui::pos2(500.0, 300.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &dict_ctx(Some(&db)),
        );
        assert!(popup2.is_some());
        let p2 = popup2.unwrap();
        assert_eq!(p2.matched_term, "何か");
        assert_eq!(p2.char_range, (0, 3));
    }

    #[test]
    fn test_lookup_subword_hover_prioritization() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_subword.db");
        let db = DictDatabase::open_or_create(&db_path).unwrap();

        // 1. "のような気がする" (long compound phrase)
        db.conn
            .execute(
                "INSERT INTO terms VALUES ('ような気がする', 'ようなきがする', 'exp', '', 250.0, '[\"to have a feeling that\"]', 1, '')",
                [],
            )
            .unwrap();

        // 2. "気がする" (sub-expression starting at '気')
        db.conn
            .execute(
                "INSERT INTO terms VALUES ('気がする', 'きがする', 'exp', '', 200.0, '[\"to have a hunch\"]', 2, '')",
                [],
            )
            .unwrap();

        // 3. "する" (verb starting at 'す')
        db.conn
            .execute(
                "INSERT INTO terms VALUES ('する', 'する', 'vs-i', '', 180.0, '[\"to do\"]', 3, '')",
                [],
            )
            .unwrap();

        // String: "のような気がする" (7 chars: よ=0, う=1, な=2, 気=3, が=4, す=5, る=6)
        let ocr_box = OcrBox {
            text: "ような気がする".to_string(),
            center_x: 0.5,
            center_y: 0.5,
            width: 0.7,
            height: 0.1,
            lines: Vec::new(),
            writing_direction: WritingDirection::LeftToRight,
        };

        let video_rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 600.0));
        // Box spans x: 150..850 (width 700, 7 chars -> each char is 100px wide)
        // 'よ': 150..250, 'う': 250..350, 'な': 350..450, '気': 450..550, 'が': 550..650, 'す': 650..750, 'る': 750..850

        // Hover over 'よ' (x = 200): must match "ような気がする" (range 0..7)
        let popup_yo = lookup_word_at_pointer(
            egui::pos2(200.0, 300.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &dict_ctx(Some(&db)),
        );
        assert!(popup_yo.is_some());
        let p_yo = popup_yo.unwrap();
        assert_eq!(p_yo.matched_term, "ような気がする");
        assert_eq!(p_yo.char_range, (0, 7));

        // Hover over '気' (x = 500): MUST match "気がする" (range 3..7), NOT "ような気がする"!
        let popup_ki = lookup_word_at_pointer(
            egui::pos2(500.0, 300.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &dict_ctx(Some(&db)),
        );
        assert!(popup_ki.is_some());
        let p_ki = popup_ki.unwrap();
        assert_eq!(p_ki.matched_term, "気がする");
        assert_eq!(p_ki.char_range, (3, 7));

        // Hover over 'す' (x = 700): MUST match "する" (range 5..7)
        let popup_su = lookup_word_at_pointer(
            egui::pos2(700.0, 300.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &dict_ctx(Some(&db)),
        );
        assert!(popup_su.is_some());
        let p_su = popup_su.unwrap();
        assert_eq!(p_su.matched_term, "する");
        assert_eq!(p_su.char_range, (5, 7));
    }

    #[test]
    fn test_lookup_sorts_by_frequency() {
        let dir = tempdir().unwrap();
        let dict_path = dir.path().join("test_dict.db");
        let freq_path = dir.path().join("test_freq.db");

        let dict_db = DictDatabase::open_or_create(&dict_path).unwrap();
        // Insert multiple homophones or entries matching 'き'
        dict_db
            .conn
            .execute_batch(
                "
                INSERT INTO terms VALUES ('生', 'き', 'n', '', 100.0, '[\"pure\"]', 1, '');
                INSERT INTO terms VALUES ('気', 'き', 'n', '', 100.0, '[\"spirit\"]', 2, '');
                INSERT INTO terms VALUES ('木', 'き', 'n', '', 100.0, '[\"tree\"]', 3, '');
                INSERT INTO terms VALUES ('奇', 'き', 'n', '', 100.0, '[\"strange\"]', 4, '');
                ",
            )
            .unwrap();

        let freq_db = crate::dict::FreqDatabase::open_or_create(&freq_path).unwrap();
        // Rank '気' as #150, '木' as #800, '生' as #3500. '奇' is unranked.
        freq_db
            .conn
            .execute_batch(
                "
                INSERT INTO frequencies VALUES ('気', 'き', 150, '150㋕');
                INSERT INTO frequencies VALUES ('木', 'き', 800, '800㋕');
                INSERT INTO frequencies VALUES ('生', 'き', 3500, '3500㋕');
                ",
            )
            .unwrap();

        let ocr_box = OcrBox {
            text: "き".to_string(),
            center_x: 0.5,
            center_y: 0.5,
            width: 0.1,
            height: 0.1,
            lines: Vec::new(),
            writing_direction: WritingDirection::LeftToRight,
        };

        let video_rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 600.0));
        let ctx = LookupContext {
            freq_db: Some(&freq_db),
            ..dict_ctx(Some(&dict_db))
        };
        let popup = lookup_word_at_pointer(
            egui::pos2(500.0, 300.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &ctx,
        )
        .unwrap();

        let terms: Vec<&str> = popup.entries.iter().map(|e| e.term.as_str()).collect();
        // Must be sorted in order of frequency: 気 (150) -> 木 (800) -> 生 (3500) -> 奇 (unranked)
        assert_eq!(terms, vec!["気", "木", "生", "奇"]);
        assert_eq!(popup.entries[0].frequency.as_ref().unwrap().rank, 150);
        assert_eq!(popup.entries[1].frequency.as_ref().unwrap().rank, 800);
        assert_eq!(popup.entries[2].frequency.as_ref().unwrap().rank, 3500);
        assert!(popup.entries[3].frequency.is_none());
    }

    #[test]
    fn test_lookup_kanji_reading_priority_over_kana_freq() {
        let dir = tempdir().unwrap();
        let dict_path = dir.path().join("test_dict.db");
        let freq_path = dir.path().join("test_freq.db");

        let dict_db = DictDatabase::open_or_create(&dict_path).unwrap();
        dict_db
            .conn
            .execute_batch(
                "
                INSERT INTO terms VALUES ('秋', 'とき', 'n', '', 98.0, '[\"time\"]', 1, '');
                INSERT INTO terms VALUES ('秋', 'あき', 'n', '', 200.0, '[\"autumn\"]', 2, '');
                ",
            )
            .unwrap();

        let freq_db = crate::dict::FreqDatabase::open_or_create(&freq_path).unwrap();
        freq_db
            .conn
            .execute_batch(
                "
                INSERT INTO frequencies VALUES ('秋', 'あき', 3170, '3170');
                INSERT INTO frequencies VALUES ('秋', 'あき', 16132, '16132㋕');
                INSERT INTO frequencies VALUES ('秋', 'とき', 368, '368㋕');
                INSERT INTO frequencies VALUES ('秋', 'とき', 280329, '280329');
                INSERT INTO frequencies VALUES ('とき', NULL, 368, '368㋕');
                ",
            )
            .unwrap();

        let ocr_box = OcrBox {
            text: "秋".to_string(),
            center_x: 0.5,
            center_y: 0.5,
            width: 0.1,
            height: 0.1,
            lines: Vec::new(),
            writing_direction: WritingDirection::LeftToRight,
        };

        let video_rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 600.0));
        let ctx = LookupContext {
            freq_db: Some(&freq_db),
            ..dict_ctx(Some(&dict_db))
        };
        let popup = lookup_word_at_pointer(
            egui::pos2(500.0, 300.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &ctx,
        )
        .unwrap();

        assert_eq!(popup.matched_term, "秋");
        assert_eq!(popup.entries.len(), 2);
        // 秋(あき) must be prioritized over 秋(とき)
        assert_eq!(popup.entries[0].reading, "あき");
        assert_eq!(popup.entries[0].frequency.as_ref().unwrap().rank, 3170);
        assert_eq!(popup.entries[1].reading, "とき");
        assert_eq!(popup.entries[1].frequency.as_ref().unwrap().rank, 280329);
    }

    /// Hovers over the first character of `text` (single-line box) and returns the popup.
    fn hover_first_char(text: &str, db: &DictDatabase) -> Option<DictPopupState> {
        let n = text.chars().count() as f32;
        let ocr_box = OcrBox {
            text: text.to_string(),
            center_x: 0.5,
            center_y: 0.5,
            width: 0.8,
            height: 0.1,
            lines: Vec::new(),
            writing_direction: WritingDirection::LeftToRight,
        };
        let video_rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 600.0));
        // Box spans x: 100..900; first char center
        let x = 100.0 + (800.0 / n) * 0.5;
        lookup_word_at_pointer(
            egui::pos2(x, 300.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &dict_ctx(Some(db)),
        )
    }

    /// Hovers over the character at `idx` of `text` (single-line box) and returns the popup.
    fn hover_char(text: &str, idx: usize, db: &DictDatabase) -> Option<DictPopupState> {
        let n = text.chars().count() as f32;
        let ocr_box = OcrBox {
            text: text.to_string(),
            center_x: 0.5,
            center_y: 0.5,
            width: 0.8,
            height: 0.1,
            lines: Vec::new(),
            writing_direction: WritingDirection::LeftToRight,
        };
        let video_rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 600.0));
        let x = 100.0 + (800.0 / n) * (idx as f32 + 0.5);
        lookup_word_at_pointer(
            egui::pos2(x, 300.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &dict_ctx(Some(db)),
        )
    }

    #[test]
    fn test_wave_dash_long_vowel_and_alternatives() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_alternatives.db");
        let db = DictDatabase::open_or_create(&db_path).unwrap();
        let plain = r#"["gloss"]"#;
        let rows: &[(&str, &str, &str, i64)] = &[
            ("関係ない", "かんけいない", "adj-i", 1),
            ("全然", "ぜんぜん", "", 2),
            ("ナーイ", "ナーイ", "", 3),
            ("無い", "ない", "adj-i", 4),
        ];
        for (term, reading, rules, seq) in rows {
            db.conn
                .execute(
                    "INSERT INTO terms VALUES (?1, ?2, '', ?3, 100.0, ?4, ?5, '')",
                    rusqlite::params![term, reading, rules, plain, seq],
                )
                .unwrap();
        }

        // 〜 resolved as a long vowel (ケ〜 → ケイ), ー removed, mixed kana normalized.
        let text = "それ、ぜんぜんカンケ〜なーい";
        let p = hover_char(text, 7, &db).unwrap();
        assert_eq!(p.matched_term, "関係ない");
        assert_eq!(p.char_range, (7, 14));

        // Exact match stays primary, elongation-normalized match offered as alternative.
        let p = hover_first_char("なーい", &db).unwrap();
        assert_eq!(p.matched_term, "ナーイ");
        assert_eq!(p.char_range, (0, 3));
        assert!(
            p.entries.iter().any(|e| e.term == "無い"),
            "{:?}",
            p.entries
        );
        assert_eq!(p.entries[0].term, "ナーイ");
    }

    #[test]
    fn test_shorter_span_alternatives() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_shorter_alts.db");
        let db = DictDatabase::open_or_create(&db_path).unwrap();
        let plain = r#"["gloss"]"#;
        let rows: &[(&str, &str, i64)] = &[
            ("然迄", "さまで", 1),
            ("様", "さま", 2),
            ("さ", "さ", 3),
            ("王子様", "おうじさま", 4),
        ];
        for (term, reading, seq) in rows {
            db.conn
                .execute(
                    "INSERT INTO terms VALUES (?1, ?2, '', '', 100.0, ?3, ?4, '')",
                    rusqlite::params![term, reading, plain, seq],
                )
                .unwrap();
        }

        // Hover さ in オージさまで: longest match さまで stays primary (and highlighted),
        // shorter さま and さ follow as alternatives, longest first.
        let p = hover_char("オージさまで", 3, &db).unwrap();
        assert_eq!(p.char_range, (3, 6));
        let terms: Vec<&str> = p.entries.iter().map(|e| e.term.as_str()).collect();
        assert_eq!(terms, vec!["然迄", "様", "さ"]);

        // Hover オ: 王子様 via long-vowel normalization, shorter spans have nothing extra.
        let p = hover_first_char("オージさまで", &db).unwrap();
        assert_eq!(p.matched_term, "王子様");
        assert_eq!(p.char_range, (0, 5));
    }

    #[test]
    fn test_particle_swap_matches_expressions() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_particles.db");
        let db = DictDatabase::open_or_create(&db_path).unwrap();
        let exp = r#"[{"content":"exp","data":{"class":"tag","code":"exp"}},"gloss"]"#;
        let plain = r#"["gloss"]"#;
        let rows: &[(&str, &str, &str, &str, i64)] = &[
            ("突拍子もない", "とっぴょうしもない", "adj-i", exp, 1),
            ("突拍子", "とっぴょうし", "", plain, 2),
            ("気がする", "きがする", "vs", exp, 3),
            ("気もする", "きもする", "vs", exp, 4),
            ("目の無い", "めのない", "adj-i", exp, 5),
            // Not an expression: must never be reached via particle swap
            ("花の木", "はなのき", "", plain, 6),
        ];
        for (term, reading, rules, gloss, seq) in rows {
            db.conn
                .execute(
                    "INSERT INTO terms VALUES (?1, ?2, '', ?3, 100.0, ?4, ?5, '')",
                    rusqlite::params![term, reading, rules, gloss, seq],
                )
                .unwrap();
        }
        db.rebuild_particle_index().unwrap();

        // Kanji text, は→も
        let p = hover_first_char("突拍子はない", &db).unwrap();
        assert_eq!(p.matched_term, "突拍子もない");
        assert_eq!(p.char_range, (0, 6));
        assert_eq!(p.entries[0].inflection_reasons, vec!["は→も"]);

        // Kanji text, が→も
        let p = hover_first_char("突拍子がない", &db).unwrap();
        assert_eq!(p.matched_term, "突拍子もない");

        // Kana-only text must match via the reading
        let p = hover_first_char("とっぴょうしがない", &db).unwrap();
        assert_eq!(p.matched_term, "突拍子もない");
        assert_eq!(p.char_range, (0, 9));
        assert_eq!(p.entries[0].inflection_reasons, vec!["が→も"]);

        // Combined with deinflection
        let p = hover_first_char("突拍子がなかった", &db).unwrap();
        assert_eq!(p.matched_term, "突拍子もない");
        assert_eq!(p.char_range, (0, 8));
        assert_eq!(p.entries[0].inflection_reasons.last().unwrap(), "が→も");

        // の↔が
        let p = hover_first_char("目が無い", &db).unwrap();
        assert_eq!(p.matched_term, "目の無い");

        // Exact match wins at equal length
        let p = hover_first_char("気がする", &db).unwrap();
        assert_eq!(p.matched_term, "気がする");
        assert!(p.entries.iter().all(|e| e.term != "気もする"));

        // Shorter exact match still works on its own
        let p = hover_first_char("突拍子だ", &db).unwrap();
        assert_eq!(p.matched_term, "突拍子");

        // Non-expression entries are never particle-swapped
        assert!(hover_first_char("花が木", &db).is_none());
    }

    #[test]
    fn test_long_vowel_normalization() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_long_vowel.db");
        let db = DictDatabase::open_or_create(&db_path).unwrap();
        let exp = r#"[{"content":"exp","data":{"class":"tag","code":"exp"}},"gloss"]"#;
        let plain = r#"["gloss"]"#;
        let rows: &[(&str, &str, &str, &str, i64)] = &[
            ("どうせ", "どうせ", "", plain, 1),
            ("先生", "せんせい", "", plain, 2),
            ("ねえ", "ねえ", "", plain, 3),
            ("通り", "とおり", "", plain, 4),
            ("突拍子もない", "とっぴょうしもない", "adj-i", exp, 5),
        ];
        for (term, reading, rules, gloss, seq) in rows {
            db.conn
                .execute(
                    "INSERT INTO terms VALUES (?1, ?2, '', ?3, 100.0, ?4, ?5, '')",
                    rusqlite::params![term, reading, rules, gloss, seq],
                )
                .unwrap();
        }
        db.rebuild_particle_index().unwrap();

        let p = hover_first_char("どーせ", &db).unwrap();
        assert_eq!(p.matched_term, "どうせ");
        assert_eq!(p.char_range, (0, 3));
        assert_eq!(p.entries[0].inflection_reasons, vec!["ー→う"]);

        // e-row: い preferred, matched via reading
        let p = hover_first_char("せんせー", &db).unwrap();
        assert_eq!(p.matched_term, "先生");
        assert_eq!(p.char_range, (0, 4));

        // e-row fallback to え
        let p = hover_first_char("ねー", &db).unwrap();
        assert_eq!(p.matched_term, "ねえ");

        // o-row fallback to お
        let p = hover_first_char("とーり", &db).unwrap();
        assert_eq!(p.matched_term, "通り");

        // Combined with particle swap for expressions
        let p = hover_first_char("とっぴょーしがない", &db).unwrap();
        assert_eq!(p.matched_term, "突拍子もない");
        assert_eq!(p.entries[0].inflection_reasons, vec!["ー→う", "が→も"]);
    }

    #[test]
    fn test_elongation_normalization() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_elongation.db");
        let db = DictDatabase::open_or_create(&db_path).unwrap();
        let plain = r#"["gloss"]"#;
        let rows: &[(&str, &str, &str, i64)] = &[
            ("絶対", "ぜったい", "", 1),
            ("全然", "ぜんぜん", "", 2),
            ("一杯", "いっぱい", "", 3),
            ("凄い", "すごい", "adj-i", 4),
        ];
        for (term, reading, rules, seq) in rows {
            db.conn
                .execute(
                    "INSERT INTO terms VALUES (?1, ?2, '', ?3, 100.0, ?4, ?5, '')",
                    rusqlite::params![term, reading, rules, plain, seq],
                )
                .unwrap();
        }

        let p = hover_first_char("ぜっっっっっったい", &db).unwrap();
        assert_eq!(p.matched_term, "絶対");
        assert_eq!(p.char_range, (0, 9));

        let p = hover_first_char("ぜーんぜん", &db).unwrap();
        assert_eq!(p.matched_term, "全然");
        assert_eq!(p.char_range, (0, 5));

        let p = hover_first_char("い〜っぱい", &db).unwrap();
        assert_eq!(p.matched_term, "一杯");
        assert_eq!(p.char_range, (0, 5));

        // Combined with deinflection
        let p = hover_first_char("すっごーかった", &db).unwrap();
        assert_eq!(p.matched_term, "凄い");
        assert_eq!(p.char_range, (0, 7));
    }

    #[test]
    fn test_match_across_line_boundary() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_multiline.db");
        let db = DictDatabase::open_or_create(&db_path).unwrap();
        let exp = r#"[{"content":"exp","data":{"class":"tag","code":"exp"}},"to be out of sorts"]"#;
        db.conn
            .execute(
                "INSERT INTO terms VALUES ('調子が悪い', 'ちょうしがわるい', '', 'adj-i', 100.0, ?1, 1, '')",
                rusqlite::params![exp],
            )
            .unwrap();
        db.rebuild_particle_index().unwrap();

        let l1 = "「マイ、バカじゃないもー。ちみっとちょーしが";
        let l2 = "わるかっただけでもー」";
        let line1 = ParsedLine {
            text: l1.to_string(),
            center_x: 0.5,
            center_y: 0.45,
            width: 0.8,
            height: 0.05,
            paragraph_idx: 0,
            writing_direction: WritingDirection::LeftToRight,
            ..Default::default()
        };
        let line2 = ParsedLine {
            text: l2.to_string(),
            center_x: 0.3,
            center_y: 0.55,
            width: 0.4,
            height: 0.05,
            paragraph_idx: 0,
            writing_direction: WritingDirection::LeftToRight,
            ..Default::default()
        };
        let ocr_box = OcrBox {
            text: format!("{l1}{l2}"),
            center_x: 0.5,
            center_y: 0.5,
            width: 0.8,
            height: 0.15,
            lines: vec![line1, line2],
            writing_direction: WritingDirection::LeftToRight,
        };
        let video_rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 600.0));

        let l1_chars: Vec<char> = l1.chars().collect();
        let n1 = l1_chars.len();
        // Index of "ちょ" (the second ち in the line)
        let cho_idx = (0..n1 - 1)
            .find(|&i| l1_chars[i] == 'ち' && l1_chars[i + 1] == 'ょ')
            .unwrap();

        // Line 1 spans x: 100..900 at y = 270; hover over ち of ちょーしが
        let x = 100.0 + 800.0 * (cho_idx as f32 + 0.5) / n1 as f32;
        let p = lookup_word_at_pointer(
            egui::pos2(x, 270.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &dict_ctx(Some(&db)),
        )
        .expect("should match across the line break");
        assert_eq!(p.matched_term, "調子が悪い");
        // ちょーしが (6, rest of line 1) + わるかった (5, line 2) = 10 chars
        assert_eq!(p.char_range, (cho_idx, cho_idx + 10));
        assert_eq!(p.entries[0].inflection_reasons[0], "ー→う");
        // Highlight split across both lines; anchor on hovered line 1
        assert!((p.word_rect.center().y - 270.0).abs() < 1.0);
        assert_eq!(p.extra_word_rects.len(), 1);
        assert!((p.extra_word_rects[0].center().y - 330.0).abs() < 1.0);

        // Hovering わ on line 2 (x: 100..500, y = 330) finds the expression via lookbehind
        // into line 1, since nothing in the DB starts at わ.
        let n2 = l2.chars().count() as f32;
        let x2 = 100.0 + 400.0 * 0.5 / n2;
        let p = lookup_word_at_pointer(
            egui::pos2(x2, 330.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &dict_ctx(Some(&db)),
        )
        .expect("lookbehind should cross the line break");
        assert_eq!(p.matched_term, "調子が悪い");
        assert!((p.word_rect.center().y - 330.0).abs() < 1.0);
        assert_eq!(p.extra_word_rects.len(), 1);
    }

    #[test]
    fn test_custom_name_lookup_and_tag_priority_sorting() {
        let video_rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 600.0));
        let ocr_box = OcrBox {
            text: "田中さん".to_string(),
            center_x: 0.5,
            center_y: 0.5,
            width: 0.4,
            height: 0.1,
            lines: Vec::new(),
            writing_direction: WritingDirection::LeftToRight,
        };

        let custom_names = vec![
            CustomNameEntry {
                id: 1,
                created_at: 1000,
                kanji: "田中".to_string(),
                furigana: "たなか".to_string(),
                source_tag: Some("Game A".to_string()),
                notes: Some("Protagonist from Game A".to_string()),
            },
            CustomNameEntry {
                id: 2,
                created_at: 2000,
                kanji: "田中".to_string(),
                furigana: "たない".to_string(),
                source_tag: Some("Game B".to_string()),
                notes: Some("Rival in Game B".to_string()),
            },
        ];

        // 1. Hover on '田' (x = 350, within 300..500) with current_tag = "Game B"
        // Should return both custom names, but "Game B" (id: 2) must be prioritized first
        let ctx_b = LookupContext {
            custom_names: &custom_names,
            current_tag: Some("Game B"),
            custom_names_gen: 1,
            ..dict_ctx(None)
        };
        let popup = lookup_word_at_pointer(
            egui::pos2(350.0, 300.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &ctx_b,
        )
        .expect("should find custom names");

        assert_eq!(popup.matched_term, "田中");
        assert_eq!(popup.entries.len(), 2);
        assert_eq!(popup.entries[0].custom_name_id, Some(2));
        assert_eq!(popup.entries[0].reading, "たない");
        assert_eq!(popup.entries[0].custom_tag.as_deref(), Some("Game B"));
        assert_eq!(popup.entries[1].custom_name_id, Some(1));
        assert_eq!(popup.entries[1].reading, "たなか");
        assert_eq!(popup.entries[1].custom_tag.as_deref(), Some("Game A"));

        // 2. Change current_tag to "Game A" -> now id: 1 should appear first
        let ctx_a = LookupContext {
            custom_names: &custom_names,
            current_tag: Some("Game A"),
            custom_names_gen: 1,
            ..dict_ctx(None)
        };
        let popup2 = lookup_word_at_pointer(
            egui::pos2(350.0, 300.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &ctx_a,
        )
        .expect("should find custom names");

        assert_eq!(popup2.entries.len(), 2);
        assert_eq!(popup2.entries[0].custom_name_id, Some(1));
        assert_eq!(popup2.entries[0].reading, "たなか");
        assert_eq!(popup2.entries[1].custom_name_id, Some(2));
        assert_eq!(popup2.entries[1].reading, "たない");
    }

    #[test]
    fn test_custom_name_combined_with_dict_and_reading_lookup() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_names_dict.db");
        let db = DictDatabase::open_or_create(&db_path).unwrap();

        // Add standard dictionary entry for 田中
        db.conn
            .execute(
                "INSERT INTO terms VALUES ('田中', 'たなか', 'n', '', 500.0, '[\"surname\"]', 10, '')",
                [],
            )
            .unwrap();

        let video_rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 600.0));
        let ocr_box = OcrBox {
            text: "田中".to_string(),
            center_x: 0.5,
            center_y: 0.5,
            width: 0.2,
            height: 0.1,
            lines: Vec::new(),
            writing_direction: WritingDirection::LeftToRight,
        };

        let custom_names = vec![
            CustomNameEntry {
                id: 10,
                created_at: 1000,
                kanji: "田中".to_string(),
                furigana: "たなか".to_string(),
                source_tag: Some("Game A".to_string()),
                notes: None,
            },
            CustomNameEntry {
                id: 20,
                created_at: 2000,
                kanji: "田中".to_string(),
                furigana: "たない".to_string(),
                source_tag: Some("Game B".to_string()),
                notes: None,
            },
        ];

        // Hover over 田中 with tag "Game B":
        // Group 0: Custom name with tag "Game B" (id 20)
        // Group 1: Other custom name (id 10)
        // Group 2: Dict entry (sequence 10)
        let ctx_b = LookupContext {
            custom_names: &custom_names,
            current_tag: Some("Game B"),
            custom_names_gen: 1,
            ..dict_ctx(Some(&db))
        };
        let popup = lookup_word_at_pointer(
            egui::pos2(500.0, 300.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &ctx_b,
        )
        .expect("should find custom names and dict entry");

        assert_eq!(popup.entries.len(), 3);
        assert_eq!(popup.entries[0].custom_name_id, Some(20));
        assert_eq!(popup.entries[1].custom_name_id, Some(10));
        assert_eq!(popup.entries[2].custom_name_id, None);
        assert_eq!(popup.entries[2].sequence, 10);

        // Also test matching by furigana reading when text is in Hiragana
        let ocr_kana_box = OcrBox {
            text: "たない".to_string(),
            center_x: 0.5,
            center_y: 0.5,
            width: 0.3,
            height: 0.1,
            lines: Vec::new(),
            writing_direction: WritingDirection::LeftToRight,
        };
        let ctx_no_tag = LookupContext {
            custom_names: &custom_names,
            current_tag: None,
            custom_names_gen: 1,
            ..dict_ctx(Some(&db))
        };
        let popup_kana = lookup_word_at_pointer(
            egui::pos2(500.0, 300.0),
            std::slice::from_ref(&ocr_kana_box),
            video_rect,
            &ctx_no_tag,
        )
        .expect("should find custom name matching reading");
        assert_eq!(popup_kana.entries[0].custom_name_id, Some(20));
        assert_eq!(popup_kana.entries[0].term, "田中");
    }

    #[test]
    fn test_lookup_word_with_merged_whitespace_line() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_ws.db");
        let db = DictDatabase::open_or_create(&db_path).unwrap();

        db.conn
            .execute(
                "INSERT INTO terms VALUES ('魔性', 'ましょう', 'n', '', 200.0, '[\"demonic nature\"]', 1, '')",
                [],
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO terms VALUES ('北条', 'ほうじょう', 'n', '', 150.0, '[\"Houjou\"]', 2, '')",
                [],
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO terms VALUES ('殺す', 'ころす', 'v5s', 'v5s', 180.0, '[\"to kill\"]', 3, '')",
                [],
            )
            .unwrap();

        // 2-row merged box produced from visual novel dialogue
        let row1 = ParsedLine {
            text: "北条   「その魔性に、我ら柳生一門の多く".to_string(),
            center_x: 0.50,
            center_y: 0.25,
            width: 0.98,
            height: 0.10,
            paragraph_idx: 0,
            writing_direction: WritingDirection::LeftToRight,
            ..Default::default()
        };
        let row2 = ParsedLine {
            text: "が殺されたわけですね」".to_string(),
            center_x: 0.25,
            center_y: 0.40,
            width: 0.50,
            height: 0.10,
            paragraph_idx: 1,
            writing_direction: WritingDirection::LeftToRight,
            ..Default::default()
        };

        let ocr_box = OcrBox {
            text: "北条   「その魔性に、我ら柳生一門の多くが殺されたわけですね」".to_string(),
            center_x: 0.50,
            center_y: 0.325,
            width: 0.98,
            height: 0.25,
            lines: vec![row1, row2],
            writing_direction: WritingDirection::LeftToRight,
        };

        let video_rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 600.0));

        // 1. Hover over "北条" on row 1 (x ~ 30px, y = 150px)
        let popup = lookup_word_at_pointer(
            egui::pos2(30.0, 150.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &dict_ctx(Some(&db)),
        );
        assert!(popup.is_some(), "Hovering over 北条 should match");
        let p = popup.unwrap();
        assert_eq!(p.matched_term, "北条");
        assert_eq!(p.char_range, (0, 2));
        assert!((p.word_rect.height() - 60.0).abs() < 1.0); // 0.10 * 600 = 60px

        // 2. Hover over whitespace gap between 北条 and 「 (x ~ 120px, y = 150px)
        let popup_gap = lookup_word_at_pointer(
            egui::pos2(120.0, 150.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &dict_ctx(Some(&db)),
        );
        assert!(
            popup_gap.is_none(),
            "Hovering over whitespace gap should not match any word"
        );

        // 3. Hover over "魔性" on row 1 (row1 spans 10px to 990px, width 980px, 21 chars -> ~46.6px/char)
        // "魔性" is at char indices 8..10 -> approx x = 10 + 8.5 * 46.6 = 406px
        let popup_mashou = lookup_word_at_pointer(
            egui::pos2(406.0, 150.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &dict_ctx(Some(&db)),
        );
        assert!(popup_mashou.is_some(), "Hovering over 魔性 should match");
        let p_m = popup_mashou.unwrap();
        assert_eq!(p_m.matched_term, "魔性");
        assert_eq!(p_m.char_range, (8, 10));
        assert!((p_m.word_rect.center().x - 430.0).abs() < 50.0);
        assert!((p_m.word_rect.height() - 60.0).abs() < 1.0);

        // 4. Hover over "殺された" on row 2 (row2 cx=250, w=500 -> 0..500px, y = 240px)
        // "殺" is 2nd character (after "が") -> x ~ 50..100px
        let popup_korosu = lookup_word_at_pointer(
            egui::pos2(68.0, 240.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &dict_ctx(Some(&db)),
        );
        assert!(
            popup_korosu.is_some(),
            "Hovering over 殺された should match 殺す"
        );
        let p_k = popup_korosu.unwrap();
        assert_eq!(p_k.matched_term, "殺す");
        assert!((p_k.word_rect.center().y - 240.0).abs() < 1.0);
    }

    #[test]
    fn test_lookup_word_vertical_text() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_vert.db");
        let db = DictDatabase::open_or_create(&db_path).unwrap();

        db.conn
            .execute(
                "INSERT INTO terms VALUES ('特許', 'とっきょ', 'n', '', 200.0, '[\"patent\"]', 1, '')",
                [],
            )
            .unwrap();

        db.conn
            .execute(
                "INSERT INTO terms VALUES ('東京', 'とうきょう', 'n', '', 150.0, '[\"Tokyo\"]', 2, '')",
                [],
            )
            .unwrap();

        // Japanese vertical columns: Col 1 on right, Col 2 on left
        // Col 1: "東京特許" (Tokyo patent)
        let col1 = ParsedLine {
            text: "東京特許".to_string(),
            center_x: 0.85,
            center_y: 0.50,
            width: 0.05,
            height: 0.60,
            paragraph_idx: 0,
            writing_direction: WritingDirection::TopToBottom,
            ..Default::default()
        };
        let col2 = ParsedLine {
            text: "許可局".to_string(),
            center_x: 0.75,
            center_y: 0.50,
            width: 0.05,
            height: 0.45,
            paragraph_idx: 0,
            writing_direction: WritingDirection::TopToBottom,
            ..Default::default()
        };

        let ocr_box = OcrBox {
            text: "東京特許許可局".to_string(),
            center_x: 0.80,
            center_y: 0.50,
            width: 0.15,
            height: 0.60,
            lines: vec![col1, col2],
            writing_direction: WritingDirection::TopToBottom,
        };

        let video_rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 600.0));

        // Col 1 spans x: 825..875 (center 850px)
        // Col 1 spans y: 120..480 (center 300px, height 360px -> 4 chars, 90px/char)
        // '東' = 120..210, '京' = 210..300, '特' = 300..390, '許' = 390..480
        // Hover over '特' on Col 1: x = 850, y = 345
        let popup = lookup_word_at_pointer(
            egui::pos2(850.0, 345.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &dict_ctx(Some(&db)),
        );
        assert!(popup.is_some(), "Hovering over vertical '特' should match");
        let p = popup.unwrap();
        assert_eq!(p.matched_term, "特許");
        assert_eq!(p.char_range, (2, 4));
        // Verify word_rect width matches column width (0.05 * 1000 = 50px)
        assert!((p.word_rect.width() - 50.0).abs() < 1.0);
        // Verify word_rect height matches 2 vertical glyphs (2 * 90px = 180px)
        assert!((p.word_rect.height() - 180.0).abs() < 1.0);
        // Verify vertical slice center y is ~390px
        assert!((p.word_rect.center().y - 390.0).abs() < 1.0);

        // Hover over '東' on Col 1: x = 850, y = 165
        let popup_tokyo = lookup_word_at_pointer(
            egui::pos2(850.0, 165.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &dict_ctx(Some(&db)),
        );
        assert!(
            popup_tokyo.is_some(),
            "Hovering over vertical '東' should match"
        );
        let p_t = popup_tokyo.unwrap();
        assert_eq!(p_t.matched_term, "東京");
        assert_eq!(p_t.char_range, (0, 2));
        assert!((p_t.word_rect.width() - 50.0).abs() < 1.0);
        assert!((p_t.word_rect.height() - 180.0).abs() < 1.0);
    }

    #[test]
    fn test_lookup_word_with_char_spans_and_punctuation() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_spans.db");
        let db = DictDatabase::open_or_create(&db_path).unwrap();

        db.conn
            .execute(
                "INSERT INTO terms VALUES ('軍', 'ぐん', 'n', '', 200.0, '[\"army\"]', 1, '')",
                [],
            )
            .unwrap();

        // Simulate "……軍。" where '……' takes 2 em (100..200), '軍' takes 1 em (200..250),
        // and '。' ink box is narrow (250..268) inside [100..268].
        let line = ParsedLine {
            text: "……軍。".to_string(),
            center_x: 0.184,
            center_y: 0.50,
            width: 0.168,
            height: 0.05,
            paragraph_idx: 0,
            writing_direction: WritingDirection::LeftToRight,
            char_spans: vec![
                (0.100, 0.150), // '…'
                (0.150, 0.200), // '…'
                (0.200, 0.250), // '軍'
                (0.250, 0.268), // '。'
            ],
        };
        let ocr_box = OcrBox {
            text: line.text.clone(),
            center_x: line.center_x,
            center_y: line.center_y,
            width: line.width,
            height: line.height,
            lines: vec![line],
            writing_direction: WritingDirection::LeftToRight,
        };
        let video_rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 600.0));

        // Hover over '軍' at x = 225px -> must resolve to char_idx 2 ('軍') and highlight [200..250]
        let popup = lookup_word_at_pointer(
            egui::pos2(225.0, 300.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &dict_ctx(Some(&db)),
        )
        .expect("should match 軍 using exact char_spans");
        assert_eq!(popup.matched_term, "軍");
        assert_eq!(popup.char_range, (2, 3));
        assert!((popup.word_rect.min.x - 200.0).abs() < 0.5);
        assert!((popup.word_rect.max.x - 250.0).abs() < 0.5);

        // Hovering over '……' at x = 160px must not match '軍'
        let popup_ellipsis = lookup_word_at_pointer(
            egui::pos2(160.0, 300.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &dict_ctx(Some(&db)),
        );
        assert!(popup_ellipsis.is_none());
    }

    #[test]
    fn test_lookup_word_enriches_pitches_and_invalidates_cache_on_pitch_db_change() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_pitch_lookup.db");
        let db = DictDatabase::open_or_create(&db_path).unwrap();
        db.conn
            .execute(
                "INSERT INTO terms VALUES ('桜', 'さくら', 'n', '', 200.0, '[\"cherry blossom\"]', 1, '')",
                [],
            )
            .unwrap();

        let ocr_box = OcrBox {
            text: "桜".to_string(),
            center_x: 0.5,
            center_y: 0.5,
            width: 0.2,
            height: 0.1,
            lines: vec![],
            writing_direction: WritingDirection::LeftToRight,
        };
        let video_rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 600.0));

        // 1. Lookup without pitch_db -> pitches is empty
        let popup_no_pitch = lookup_word_at_pointer_with_pitch(
            egui::pos2(500.0, 300.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &dict_ctx(Some(&db)),
        )
        .expect("should match 桜");
        assert!(popup_no_pitch.entries[0].pitches.is_empty());

        // 2. Lookup with pitch_db -> cache invalidates and pitches are populated
        let pitch_db_path = dir.path().join("pitch_lookup.db");
        let pitch_db = super::super::pitch::PitchDatabase::open_or_create(&pitch_db_path).unwrap();
        let pitches_json = serde_json::to_string(&vec![super::super::models::PitchAccent {
            reading: "さくら".to_string(),
            pattern: super::super::models::PitchPattern::Downstep(0),
            nasal: vec![],
            devoice: vec![],
            tags: vec![],
        }])
        .unwrap();
        pitch_db
            .conn
            .execute(
                "INSERT INTO pitches (term, reading, reading_hira, pitches_json) VALUES ('桜', 'さくら', 'さくら', ?1)",
                [pitches_json],
            )
            .unwrap();

        let ctx_pitch = LookupContext {
            pitch_db: Some(&pitch_db),
            ..dict_ctx(Some(&db))
        };
        let popup_with_pitch = lookup_word_at_pointer_with_pitch(
            egui::pos2(500.0, 300.0),
            std::slice::from_ref(&ocr_box),
            video_rect,
            &ctx_pitch,
        )
        .expect("should match 桜 with pitch");
        assert_eq!(popup_with_pitch.entries[0].pitches.len(), 1);
        assert_eq!(
            popup_with_pitch.entries[0].pitches[0].pattern,
            super::super::models::PitchPattern::Downstep(0)
        );
    }

    #[test]
    fn test_lookup_word_invalidates_cache_on_freq_db_replacement() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_freq_replace_dict.db");
        let db = DictDatabase::open_or_create(&db_path).unwrap();
        db.conn
            .execute_batch(
                "
                INSERT INTO terms VALUES ('気', 'き', 'n', '', 100.0, '[\"spirit\"]', 1, '');
                INSERT INTO terms VALUES ('木', 'き', 'n', '', 100.0, '[\"tree\"]', 2, '');
                ",
            )
            .unwrap();

        let freq_db1_path = dir.path().join("freq_db1.db");
        let freq_db1 =
            super::super::frequency::FreqDatabase::open_or_create(&freq_db1_path).unwrap();
        freq_db1
            .conn
            .execute_batch(
                "
                INSERT INTO frequencies (term, reading, rank, display_value) VALUES
                ('気', 'き', 10, '10'),
                ('木', 'き', 5000, '5000');
                ",
            )
            .unwrap();

        let freq_db2_path = dir.path().join("freq_db2.db");
        let freq_db2 =
            super::super::frequency::FreqDatabase::open_or_create(&freq_db2_path).unwrap();
        freq_db2
            .conn
            .execute_batch(
                "
                INSERT INTO frequencies (term, reading, rank, display_value) VALUES
                ('気', 'き', 5000, '5000'),
                ('木', 'き', 10, '10');
                ",
            )
            .unwrap();

        assert_ne!(freq_db1.generation, freq_db2.generation);

        let ocr_box = OcrBox {
            text: "き".to_string(),
            center_x: 0.5,
            center_y: 0.5,
            width: 0.2,
            height: 0.1,
            lines: vec![],
            writing_direction: WritingDirection::LeftToRight,
        };
        let video_rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 600.0));
        let pointer = egui::pos2(500.0, 300.0);

        // 1. Lookup with freq_db1 -> '気' (rank 10) ranks ahead of '木' (rank 5000)
        let ctx1 = LookupContext {
            freq_db: Some(&freq_db1),
            ..dict_ctx(Some(&db))
        };
        let popup1 =
            lookup_word_at_pointer(pointer, std::slice::from_ref(&ocr_box), video_rect, &ctx1)
                .expect("should match き with freq_db1");
        assert_eq!(popup1.entries.len(), 2);
        assert_eq!(popup1.entries[0].term, "気");
        assert_eq!(popup1.entries[0].frequency.as_ref().unwrap().rank, 10);
        assert_eq!(popup1.entries[1].term, "木");
        assert_eq!(popup1.entries[1].frequency.as_ref().unwrap().rank, 5000);

        // 2. Replace freq_db1 with freq_db2 at the exact same pointer and text ->
        // ScanCacheKey's freq_db_generation invalidates the cached result and re-sorts immediately.
        let ctx2 = LookupContext {
            freq_db: Some(&freq_db2),
            ..dict_ctx(Some(&db))
        };
        let popup2 =
            lookup_word_at_pointer(pointer, std::slice::from_ref(&ocr_box), video_rect, &ctx2)
                .expect("should match き with freq_db2");
        assert_eq!(popup2.entries.len(), 2);
        assert_eq!(popup2.entries[0].term, "木");
        assert_eq!(popup2.entries[0].frequency.as_ref().unwrap().rank, 10);
        assert_eq!(popup2.entries[1].term, "気");
        assert_eq!(popup2.entries[1].frequency.as_ref().unwrap().rank, 5000);
    }

    #[test]
    fn test_mixed_kana_and_elongation_prioritization() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test_mixed_kana_priority.db");
        let db = DictDatabase::open_or_create(&db_path).unwrap();
        let plain = r#"["gloss"]"#;
        let rows: &[(&str, &str, &str, i64)] = &[
            ("カード", "カード", "", 1),
            ("門出", "かどで", "", 2),
            ("角", "かど", "", 3),
            ("コート", "コート", "", 4),
            ("事で", "ことで", "", 5),
            ("勘", "かん", "", 6),
            ("噛む", "かむ", "v5m", 7),
            ("貝", "かい", "", 8),
            ("嗅ぐ", "かぐ", "v5g", 9),
            ("食べる", "たべる", "v1", 10),
            ("サボる", "さぼる", "v5r", 11),
            ("凄い", "すごい", "adj-i", 12),
            ("お金", "おかね", "", 13),
        ];
        for (term, reading, rules, seq) in rows {
            db.conn
                .execute(
                    "INSERT INTO terms VALUES (?1, ?2, '', ?3, 100.0, ?4, ?5, '')",
                    rusqlite::params![term, reading, rules, plain, seq],
                )
                .unwrap();
        }

        // 1. "カードで": hovering on "カード" must match "カード" (0..3) and never "門出" (かどで)
        let p = hover_first_char("カードで", &db).unwrap();
        assert_eq!(p.matched_term, "カード");
        assert_eq!(p.char_range, (0, 3));
        assert!(
            p.entries.iter().all(|e| e.term != "門出"),
            "門出 should never match half-Katakana/half-Hiragana カードで: {:?}",
            p.entries
        );
        assert!(
            p.entries.iter().all(|e| e.term != "角"),
            "角 should not be offered by stripping standard Katakana ー from カード: {:?}",
            p.entries
        );

        // 2. "カドで": even without ー, half-Katakana "カド" + Hiragana "で" must match "角", not "門出"
        let p = hover_first_char("カドで", &db).unwrap();
        assert_eq!(p.matched_term, "角");
        assert_eq!(p.char_range, (0, 2));
        assert!(p.entries.iter().all(|e| e.term != "門出"));

        // 3. "コートで": must match "コート" (0..3), not "事で" (ことで)
        let p = hover_first_char("コートで", &db).unwrap();
        assert_eq!(p.matched_term, "コート");
        assert_eq!(p.char_range, (0, 3));
        assert!(p.entries.iter().all(|e| e.term != "事で"));

        // 4. "カンで" / "カイで": must not fuse Katakana stem + Hiragana particle into a verb conjugation
        let p = hover_first_char("カンで", &db).unwrap();
        assert_eq!(p.matched_term, "勘");
        assert_eq!(p.char_range, (0, 2));
        assert!(p.entries.iter().all(|e| e.term != "噛む"));

        let p = hover_first_char("カイで", &db).unwrap();
        assert_eq!(p.matched_term, "貝");
        assert_eq!(p.char_range, (0, 2));
        assert!(p.entries.iter().all(|e| e.term != "嗅ぐ"));

        // 5. All-Hiragana "かーどで": exact 3-char match "カード" (effective_len = 3, Tier 1)
        //    must still prioritize ahead of 4-char elongation-stripped "門出" (effective_len = 3, Tier 2b)
        let p = hover_first_char("かーどで", &db).unwrap();
        assert_eq!(p.matched_term, "カード");
        assert_eq!(p.char_range, (0, 3));
        assert_eq!(p.entries[0].term, "カード");

        // 6. Legitimate mixed Katakana + Hiragana forms still match
        let p = hover_first_char("タベた", &db).unwrap();
        assert_eq!(p.matched_term, "食べる");
        assert_eq!(p.char_range, (0, 3));

        let p = hover_first_char("サボった", &db).unwrap();
        assert_eq!(p.matched_term, "サボる");
        assert_eq!(p.char_range, (0, 4));

        let p = hover_first_char("スゴい", &db).unwrap();
        assert_eq!(p.matched_term, "凄い");
        assert_eq!(p.char_range, (0, 3));

        let p = hover_first_char("おカネ", &db).unwrap();
        assert_eq!(p.matched_term, "お金");
        assert_eq!(p.char_range, (0, 3));
    }

    #[test]
    fn test_custom_name_first_char_index_and_alt_kana_matching() {
        let mut names: Vec<CustomNameEntry> = (0..250)
            .map(|i| CustomNameEntry {
                id: i + 1,
                created_at: 1000 + i,
                kanji: format!("モブ{i}"),
                furigana: format!("もぶ{i}"),
                source_tag: None,
                notes: None,
            })
            .collect();
        names.push(CustomNameEntry {
            id: 1001,
            created_at: 5000,
            kanji: "東雲".into(),
            furigana: "しののめ".into(),
            source_tag: Some("RPG".into()),
            notes: Some("Shinonome".into()),
        });
        names.push(CustomNameEntry {
            id: 1002,
            created_at: 5001,
            kanji: "アルプス".into(),
            furigana: "アルプス".into(),
            source_tag: None,
            notes: Some("Alps".into()),
        });

        let idx = CustomNameIndex::build(&names);
        assert!(
            idx.candidates_for('無').is_none(),
            "unrelated characters must have zero candidate entries"
        );
        // 'シ' (Katakana) must index into `しののめ` (Hiragana furigana) via alternate-kana first char
        assert_eq!(idx.candidates_for('シ'), Some(&[(4, 250)][..]));
        // 'あ' (Hiragana) must index into `アルプス` (Katakana furigana) via alternate-kana first char
        assert_eq!(idx.candidates_for('あ'), Some(&[(4, 251)][..]));

        // End-to-end scan: Katakana text "シノノメだ" matches Hiragana furigana "しののめ"
        let ctx_rpg = LookupContext {
            custom_names: &names,
            current_tag: Some("RPG"),
            custom_names_gen: 42,
            ..dict_ctx(None)
        };
        let res1 = scan_text_at_char("シノノメだ", 0, &ctx_rpg).unwrap();
        assert_eq!((res1.0, res1.1), (0, 4));
        assert_eq!(res1.2[0].term, "東雲");
        assert_eq!(res1.2[0].custom_name_id, Some(1001));

        // End-to-end scan: Hiragana text "あるぷす山" matches Katakana furigana "アルプス"
        let ctx_plain = LookupContext {
            custom_names: &names,
            current_tag: None,
            custom_names_gen: 42,
            ..dict_ctx(None)
        };
        let res2 = scan_text_at_char("あるぷす山", 0, &ctx_plain).unwrap();
        assert_eq!((res2.0, res2.1), (0, 4));
        assert_eq!(res2.2[0].term, "アルプス");
        assert_eq!(res2.2[0].custom_name_id, Some(1002));
    }

    #[test]
    fn test_homograph_senses_reuse_deduplicated_frequency_and_pitch_queries() {
        let dir = tempdir().unwrap();
        let dict_path = dir.path().join("dedupe_dict.db");
        let freq_path = dir.path().join("dedupe_freq.db");
        let pitch_path = dir.path().join("dedupe_pitch.db");

        let db = DictDatabase::open_or_create(&dict_path).unwrap();
        for (seq, gloss) in [
            (10i64, r#"["sense 1"]"#),
            (11, r#"["sense 2"]"#),
            (12, r#"["sense 3"]"#),
        ] {
            db.conn
                .execute(
                    "INSERT INTO terms VALUES ('見る', 'みる', 'v1', 'v1', 100.0, ?1, ?2, '')",
                    rusqlite::params![gloss, seq],
                )
                .unwrap();
        }

        let freq_db = super::super::frequency::FreqDatabase::open_or_create(&freq_path).unwrap();
        freq_db
            .conn
            .execute(
                "INSERT INTO frequencies (term, reading, rank, display_value) VALUES ('見る', 'みる', 45, '45')",
                [],
            )
            .unwrap();

        let pitch_db = super::super::pitch::PitchDatabase::open_or_create(&pitch_path).unwrap();
        let pitches_json = serde_json::to_string(&vec![super::super::models::PitchAccent {
            reading: "みる".into(),
            pattern: super::super::models::PitchPattern::Downstep(1),
            nasal: vec![],
            devoice: vec![],
            tags: vec![],
        }])
        .unwrap();
        pitch_db
            .conn
            .execute(
                "INSERT INTO pitches (term, reading, reading_hira, pitches_json) VALUES ('見る', 'みる', 'みる', ?1)",
                [pitches_json],
            )
            .unwrap();

        let ctx = LookupContext {
            freq_db: Some(&freq_db),
            pitch_db: Some(&pitch_db),
            ..dict_ctx(Some(&db))
        };
        let (_, _, entries) = scan_text_at_char("見る", 0, &ctx).unwrap();
        assert_eq!(entries.len(), 3);
        for e in &entries {
            assert_eq!(e.frequency.as_ref().map(|f| f.rank), Some(45));
            assert_eq!(e.pitches.len(), 1);
            assert_eq!(
                e.pitches[0].pattern,
                super::super::models::PitchPattern::Downstep(1)
            );
        }
    }

    #[test]
    fn test_scan_cache_shares_arc_and_resolve_ocr_hover_char() {
        let dir = tempdir().unwrap();
        let db = DictDatabase::open_or_create(dir.path().join("arc_cache.db")).unwrap();
        db.conn
            .execute(
                "INSERT INTO terms VALUES ('猫', 'ねこ', 'n', '', 100.0, '[\"cat\"]', 1, '')",
                [],
            )
            .unwrap();

        let ctx = dict_ctx(Some(&db));
        let (_, _, first_arc) = scan_text_at_char_shared("黒い猫がいる", 2, &ctx).unwrap();
        let (_, _, second_arc) = scan_text_at_char_shared("黒い猫がいる", 2, &ctx).unwrap();
        assert!(
            std::sync::Arc::ptr_eq(&first_arc, &second_arc),
            "Repeated scan_text_at_char_shared hit must share the exact same Arc<[TermEntry]> allocation"
        );

        let ocr_box = OcrBox {
            text: "黒い猫".to_string(),
            center_x: 0.5,
            center_y: 0.5,
            width: 0.3,
            height: 0.1,
            lines: Vec::new(),
            writing_direction: WritingDirection::LeftToRight,
        };
        let video_rect = Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 600.0));
        // Box spans x: 350..650 (100px per char -> 0: 350..450, 1: 450..550, 2: 550..650)
        assert_eq!(
            resolve_ocr_hover_char(
                egui::pos2(600.0, 300.0),
                std::slice::from_ref(&ocr_box),
                video_rect
            ),
            Some((0, 2))
        );
    }

    #[test]
    fn test_verbatim_entry_prioritized_over_more_frequent_deinflection() {
        let dir = tempdir().unwrap();
        let db = DictDatabase::open_or_create(dir.path().join("verbatim_dict.db")).unwrap();
        db.conn
            .execute_batch(
                "
                INSERT INTO terms VALUES ('追う', 'おう', 'v5u vt', 'v5', 500.0, '[\"to chase\"]', 1, '');
                INSERT INTO terms VALUES ('追って', 'おって', 'adv', '', 100.0, '[\"later on\"]', 2, '');
                INSERT INTO terms VALUES ('敢える', 'あえる', 'v1', 'v1', 300.0, '[\"to dare\"]', 3, '');
                INSERT INTO terms VALUES ('敢えて', 'あえて', 'adv', '', 50.0, '[\"daringly\"]', 4, '');
                ",
            )
            .unwrap();

        let freq_db =
            super::super::frequency::FreqDatabase::open_or_create(dir.path().join("freq.db"))
                .unwrap();
        freq_db
            .conn
            .execute_batch(
                "
                INSERT INTO frequencies (term, reading, rank, display_value) VALUES
                ('追う', 'おう', 764, '764'),
                ('追って', 'おって', 9374, '9374'),
                ('敢える', 'あえる', 1200, '1200');
                ",
            )
            .unwrap();

        let ctx = LookupContext {
            freq_db: Some(&freq_db),
            ..dict_ctx(Some(&db))
        };

        let (start, end, entries) =
            scan_text_at_char("皆へは、追って私から説明します", 4, &ctx).unwrap();
        assert_eq!((start, end), (4, 7));
        assert_eq!(entries[0].term, "追って");
        assert!(entries[0].inflection_reasons.is_empty());
        assert_eq!(entries[1].term, "追う");
        assert_eq!(entries[1].inflection_reasons, vec!["te"]);

        // Verbatim match must still win even when it has no frequency rank
        let (_, _, unranked_entries) = scan_text_at_char("敢えて", 0, &ctx).unwrap();
        assert_eq!(unranked_entries[0].term, "敢えて");
        assert!(unranked_entries[0].inflection_reasons.is_empty());
        assert_eq!(unranked_entries[1].term, "敢える");
        assert_eq!(unranked_entries[1].inflection_reasons, vec!["te"]);
    }
}
