use super::models::*;
use prost::Message;
use rand::RngCore;
use std::io::Read;
use std::ops::Range;
use std::time::Duration;

const LENS_ENDPOINT: &str = "https://lensfrontend-pa.googleapis.com/v1/crupload";
const LENS_API_KEY: &str = "AIzaSyDr2UxVnv_U85AbhhY8XSHSIavUW0DC-sY";
const CHROME_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/133.0.0.0 Safari/537.36";

/// Normalized `[min, max]` interval along a line's reading axis.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpanRange {
    pub min: f32,
    pub max: f32,
}

/// Normalized axis-aligned bounding box in `[0.0, 1.0]` image coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct NormalizedBox {
    pub center_x: f32,
    pub center_y: f32,
    pub width: f32,
    pub height: f32,
}

/// Geometry parameters needed to estimate `1 em` along a line's reading axis.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LineEmSpec {
    pub line_w: f32,
    pub line_h: f32,
    pub img_size: ImageSize,
    pub is_vertical: bool,
    pub is_rotated_vert: bool,
}

/// Geometry and typography parameters for building normalized per-character spans for a line.
#[derive(Clone, Copy, Debug)]
pub(crate) struct LineSpanSpec {
    pub range: SpanRange,
    pub char_em: f32,
    pub is_vertical: bool,
    pub is_rotated_vert: bool,
}

#[derive(Clone, Copy)]
struct ResolvedLineBox {
    center_x: f32,
    center_y: f32,
    width: f32,
    height: f32,
    rotation_z: f32,
}

struct WordPiece {
    text: String,
    sep: String,
    span: Option<(f32, f32)>,
}

#[derive(Clone, Copy)]
struct FragmentMatch {
    idx: usize,
    is_prev_first: bool,
    gap: f32,
    avg_char_size: f32,
}

#[derive(Clone, Copy)]
struct SpanMergeSpec {
    first_keep: usize,
    second_keep: usize,
    space_count: usize,
    is_vertical: bool,
}

#[derive(Clone, Copy)]
struct LineBounds {
    min_x: f32,
    max_x: f32,
    min_y: f32,
    max_y: f32,
}

impl LineBounds {
    fn from_lines(lines: &[ParsedLine]) -> Self {
        let mut bounds = Self {
            min_x: f32::MAX,
            max_x: f32::MIN,
            min_y: f32::MAX,
            max_y: f32::MIN,
        };
        for l in lines {
            bounds.min_x = bounds.min_x.min(l.center_x - l.width / 2.0);
            bounds.max_x = bounds.max_x.max(l.center_x + l.width / 2.0);
            bounds.min_y = bounds.min_y.min(l.center_y - l.height / 2.0);
            bounds.max_y = bounds.max_y.max(l.center_y + l.height / 2.0);
        }
        bounds
    }

    fn width(self) -> f32 {
        self.max_x - self.min_x
    }

    fn height(self) -> f32 {
        self.max_y - self.min_y
    }
}

#[derive(Clone, Copy)]
struct BilinearXSample {
    sx0: u32,
    sx1: u32,
    wx_q8: u32,
}

#[derive(Clone, Copy)]
struct BilinearRowContext {
    row0_offset: usize,
    row1_offset: usize,
    wy_q8: u32,
}

pub fn create_lens_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout_read(Duration::from_secs(15))
        .timeout_write(Duration::from_secs(15))
        .max_idle_connections(5)
        .max_idle_connections_per_host(2)
        .build()
}

pub fn ping_warmup(agent: &ureq::Agent) {
    match agent
        .request("HEAD", LENS_ENDPOINT)
        .set("User-Agent", CHROME_USER_AGENT)
        .call()
    {
        Ok(resp) => {
            let _ = resp.into_string();
        }
        Err(ureq::Error::Status(_, resp)) => {
            let _ = resp.into_string();
        }
        Err(_) => {}
    }
}

pub fn encode_jpeg_for_ocr(rgb: &[u8], size: ImageSize, out: &mut Vec<u8>) -> Result<(), String> {
    use image::ImageEncoder;
    out.clear();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut *out, 80);
    encoder
        .write_image(rgb, size.width, size.height, image::ExtendedColorType::Rgb8)
        .map_err(|e| format!("Failed to encode JPEG for OCR: {e}"))
}

fn build_lens_request(image_bytes: Vec<u8>, size: ImageSize) -> LensOverlayServerRequest {
    let mut rng = rand::thread_rng();
    let mut analytics_id = [0u8; 16];
    rng.fill_bytes(&mut analytics_id);
    LensOverlayServerRequest {
        objects_request: Some(LensOverlayObjectsRequest {
            request_context: Some(LensOverlayRequestContext {
                request_id: Some(LensOverlayRequestId {
                    uuid: rng.next_u64(),
                    sequence_id: 0,
                    image_sequence_id: 0,
                    analytics_id: analytics_id.to_vec(),
                }),
                client_context: Some(LensOverlayClientContext {
                    platform: 3, // PLATFORM_WEB
                    surface: 4,  // SURFACE_CHROMIUM
                    locale_context: Some(LocaleContext {
                        language: "ja".to_string(),
                        region: "JP".to_string(),
                        time_zone: "Asia/Tokyo".to_string(),
                    }),
                    app_id: String::new(),
                    client_filters: Some(AppliedFilters {
                        filter: vec![AppliedFilter { filter_type: 7 }], // AUTO_FILTER
                    }),
                }),
            }),
            image_data: Some(ImageData {
                payload: Some(ImagePayload { image_bytes }),
                image_metadata: Some(ImageMetadata {
                    width: size.width as i32,
                    height: size.height as i32,
                }),
            }),
        }),
    }
}

fn send_lens_request(agent: &ureq::Agent, payload: &[u8]) -> Result<Vec<u8>, String> {
    let response = agent
        .post(LENS_ENDPOINT)
        .set("Content-Type", "application/x-protobuf")
        .set("X-Goog-Api-Key", LENS_API_KEY)
        .set("Sec-Fetch-Mode", "no-cors")
        .set("Sec-Fetch-Dest", "empty")
        .set("User-Agent", CHROME_USER_AGENT)
        .timeout(Duration::from_secs(20))
        .send_bytes(payload)
        .map_err(|e| format!("Google Lens request failed: {e}"))?;
    if response.status() != 200 {
        return Err(format!(
            "Google Lens returned non-200 HTTP status: {}",
            response.status()
        ));
    }
    let mut resp_bytes = Vec::new();
    response
        .into_reader()
        .read_to_end(&mut resp_bytes)
        .map_err(|e| format!("Failed to read response body: {e}"))?;
    Ok(resp_bytes)
}

fn geometry_to_resolved_box(geom: Option<&Geometry>) -> Option<ResolvedLineBox> {
    let b = geom?.bounding_box.as_ref()?;
    Some(ResolvedLineBox {
        center_x: b.center_x,
        center_y: b.center_y,
        width: b.width,
        height: b.height,
        rotation_z: b.rotation_z,
    })
}

fn union_word_bounding_boxes(words: &[TextLayoutWord]) -> Option<ResolvedLineBox> {
    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;
    let mut avg_rotation = 0.0f32;
    let mut rot_count = 0usize;
    for bbox in words
        .iter()
        .filter_map(|w| w.geometry.as_ref()?.bounding_box.as_ref())
    {
        min_x = min_x.min(bbox.center_x - bbox.width / 2.0);
        max_x = max_x.max(bbox.center_x + bbox.width / 2.0);
        min_y = min_y.min(bbox.center_y - bbox.height / 2.0);
        max_y = max_y.max(bbox.center_y + bbox.height / 2.0);
        avg_rotation += bbox.rotation_z;
        rot_count += 1;
    }
    if rot_count == 0 || max_x <= min_x || max_y <= min_y {
        return None;
    }
    let width = max_x - min_x;
    let height = max_y - min_y;
    Some(ResolvedLineBox {
        center_x: min_x + width / 2.0,
        center_y: min_y + height / 2.0,
        width,
        height,
        rotation_z: avg_rotation / rot_count as f32,
    })
}

fn resolve_line_bounding_box(
    line: &TextLayoutLine,
    paragraph: &TextLayoutParagraph,
) -> Option<ResolvedLineBox> {
    geometry_to_resolved_box(line.geometry.as_ref())
        .or_else(|| union_word_bounding_boxes(&line.words))
        .or_else(|| geometry_to_resolved_box(paragraph.geometry.as_ref()))
}

pub(crate) fn line_axis_range(bounds: NormalizedBox, is_vertical: bool) -> SpanRange {
    let (center, extent) = if is_vertical {
        (bounds.center_y, bounds.height)
    } else {
        (bounds.center_x, bounds.width)
    };
    SpanRange {
        min: (center - extent * 0.5).clamp(0.0, 1.0),
        max: (center + extent * 0.5).clamp(0.0, 1.0),
    }
}

fn resolve_lens_line_geometry(
    resolved: ResolvedLineBox,
    paragraph: &TextLayoutParagraph,
    words: &[TextLayoutWord],
) -> (NormalizedBox, WritingDirection, bool) {
    let p_dir = WritingDirection::from_i32(paragraph.writing_direction);
    let r = resolved.rotation_z.abs();
    let is_rotated_vert = r > 0.785 && r < 2.356;
    let (w, h) = if is_rotated_vert && resolved.width > resolved.height {
        (resolved.height, resolved.width)
    } else {
        (resolved.width, resolved.height)
    };
    let raw_char_count: usize = words
        .iter()
        .map(|word| word.plain_text.chars().count())
        .sum();
    let writing_direction =
        if p_dir.is_vertical() || is_rotated_vert || (h > 1.8 * w && raw_char_count >= 2) {
            WritingDirection::TopToBottom
        } else {
            p_dir
        };
    let bounds = NormalizedBox {
        center_x: resolved.center_x.clamp(0.0, 1.0),
        center_y: resolved.center_y.clamp(0.0, 1.0),
        width: w.clamp(0.001, 1.0),
        height: h.clamp(0.001, 1.0),
    };
    (bounds, writing_direction, is_rotated_vert)
}

fn parse_lens_line(
    line: &TextLayoutLine,
    paragraph: &TextLayoutParagraph,
    p_idx: usize,
    size: ImageSize,
) -> Option<ParsedLine> {
    let resolved = resolve_line_bounding_box(line, paragraph)?;
    let (bounds, writing_direction, is_rotated_vert) =
        resolve_lens_line_geometry(resolved, paragraph, &line.words);
    let is_vertical = writing_direction.is_vertical();
    let em_spec = LineEmSpec {
        line_w: bounds.width,
        line_h: bounds.height,
        img_size: size,
        is_vertical,
        is_rotated_vert,
    };
    let char_em = estimate_line_char_em(&line.words, &em_spec);
    let span_spec = LineSpanSpec {
        range: line_axis_range(bounds, is_vertical),
        char_em,
        is_vertical,
        is_rotated_vert,
    };
    let (text, char_spans) = build_line_text_and_spans(&line.words, &span_spec);
    if text.is_empty() {
        return None;
    }
    Some(ParsedLine {
        text,
        center_x: bounds.center_x,
        center_y: bounds.center_y,
        width: bounds.width,
        height: bounds.height,
        paragraph_idx: p_idx,
        writing_direction,
        char_spans,
    })
}

fn parse_lens_response(resp_bytes: &[u8], size: ImageSize) -> Result<Vec<ParsedLine>, String> {
    if resp_bytes.is_empty() {
        return Ok(Vec::new());
    }
    let parsed = LensOverlayServerResponse::decode(resp_bytes)
        .map_err(|e| format!("Failed to decode Lens protobuf response: {e}"))?;
    let Some(layout) = parsed
        .objects_response
        .and_then(|o| o.text)
        .and_then(|t| t.text_layout)
    else {
        return Ok(Vec::new());
    };
    let lines = layout
        .paragraphs
        .iter()
        .enumerate()
        .flat_map(|(p_idx, paragraph)| {
            paragraph
                .lines
                .iter()
                .filter_map(move |line| parse_lens_line(line, paragraph, p_idx, size))
        })
        .collect();
    Ok(lines)
}

pub fn execute_lens_ocr_with_agent(
    agent: &ureq::Agent,
    image_bytes: Vec<u8>,
    size: ImageSize,
) -> Result<Vec<ParsedLine>, String> {
    if image_bytes.is_empty() || size.is_empty() {
        return Err("Invalid image data provided for OCR".to_string());
    }
    let request = build_lens_request(image_bytes, size);
    let mut payload = Vec::new();
    request
        .encode(&mut payload)
        .map_err(|e| format!("Failed to encode Lens protobuf request: {e}"))?;
    let resp_bytes = send_lens_request(agent, &payload)?;
    parse_lens_response(&resp_bytes, size)
}

/// Checks if a character is a fullwidth CJK ideograph or kana (excluding punctuation/symbols).
fn is_cjk_ideograph_or_kana(c: char) -> bool {
    matches!(c,
        '\u{3040}'..='\u{309F}' // Hiragana
        | '\u{30A1}'..='\u{30FA}' | '\u{30FD}'..='\u{30FF}' // Katakana (excluding ・ and ー)
        | '\u{31F0}'..='\u{31FF}' // Katakana Phonetic Extensions
        | '\u{3400}'..='\u{4DBF}' // CJK Unified Ideographs Extension A
        | '\u{4E00}'..='\u{9FFF}' // CJK Unified Ideographs
    )
}

/// Returns the natural relative width/span weight of a character when subdividing a multi-character
/// word bounding box into individual character spans.
pub fn char_natural_weight(c: char) -> f32 {
    match c {
        '、' | '。' | '，' | '．' | '「' | '」' | '『' | '』' | '（' | '）' | '【' | '】'
        | '〈' | '〉' | '《' | '》' | '〔' | '〕' | '［' | '］' | '｛' | '｝' | '・' | '“'
        | '”' | '‘' | '’' => 0.4,
        '.' | ',' | ':' | ';' | '\'' | '"' | '!' | '|' | '/' | '\\' | '(' | ')' | '[' | ']'
        | '{' | '}' => 0.35,
        '\u{FF61}'..='\u{FF9F}' => 0.5,
        c if c.is_ascii() => 0.55,
        _ => 1.0,
    }
}

/// Subdivides `range` across `text.chars()` weighted by [`char_natural_weight`].
pub fn subdivide_span_weighted(text: &str, range: SpanRange) -> Vec<(f32, f32)> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    let span = (range.max - range.min).max(0.0);
    let weights: Vec<f32> = chars.iter().map(|&c| char_natural_weight(c)).collect();
    let total_w: f32 = weights.iter().sum::<f32>().max(1e-6);
    let mut out = Vec::with_capacity(chars.len());
    let mut cur = range.min;
    for (i, w) in weights.iter().enumerate() {
        let next = if i + 1 == chars.len() {
            range.max.max(cur)
        } else {
            cur + span * (w / total_w)
        };
        out.push((cur, next));
        cur = next;
    }
    out
}

pub(crate) fn is_dot_leader_char(c: char) -> bool {
    matches!(c, '…' | '‥' | '⋮' | '︙' | '･' | '・' | '.' | '．' | '·')
}

fn estimate_dot_run_span(
    chars: &[char],
    run_range: Range<usize>,
    word_span: Option<f32>,
    char_em: f32,
) -> Option<f32> {
    let ws = word_span?;
    if ws <= 0.0 || char_em <= 0.0 {
        return None;
    }
    let non_run_weight: f32 = chars[..run_range.start]
        .iter()
        .chain(chars[run_range.end..].iter())
        .map(|&c| char_natural_weight(c))
        .sum();
    Some((ws - non_run_weight * char_em).max(char_em * 0.5))
}

fn normalize_dot_leader_run(run: &[char], run_span: Option<f32>, char_em: f32, out: &mut String) {
    let run_len = run.len();
    let has_ellipsis = run.iter().any(|&c| matches!(c, '…' | '‥' | '⋮' | '︙'));
    let has_hw_dot = run.contains(&'･');
    let collapsed_cells = match run_span {
        Some(r_span) => {
            let is_packed_dots = run_len >= 3 && (r_span / run_len as f32) < 0.65 * char_em;
            (has_ellipsis || (has_hw_dot && run_len >= 2) || is_packed_dots)
                .then(|| (r_span / char_em).round().clamp(1.0, 16.0) as usize)
        }
        None if has_hw_dot && run_len >= 2 => {
            Some((run_len as f32 / 3.0).round().clamp(1.0, 16.0) as usize)
        }
        None if has_ellipsis && run_len >= 4 => Some((run_len / 2).clamp(1, 16)),
        None => None,
    };
    if let Some(cells) = collapsed_cells {
        for _ in 0..cells {
            out.push('…');
        }
    } else {
        out.extend(run.iter().copied());
    }
}

/// Normalizes OCR dot-leader / ellipsis transcriptions (e.g. `"…………"`, `"………………"`, `"･･････"`,
/// `"・・・・・・"`) so that the number of `'…'` characters matches the underlying glyph grid width
/// (`word_span / char_em`).
pub fn normalize_dot_leader_word(plain_text: &str, word_span: Option<f32>, char_em: f32) -> String {
    if plain_text.is_empty() || !plain_text.chars().any(is_dot_leader_char) {
        return plain_text.to_string();
    }
    let chars: Vec<char> = plain_text.chars().collect();
    let mut out = String::with_capacity(plain_text.len());
    let mut i = 0;
    while i < chars.len() {
        if !is_dot_leader_char(chars[i]) {
            out.push(chars[i]);
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && is_dot_leader_char(chars[i]) {
            i += 1;
        }
        let run_span = estimate_dot_run_span(&chars, start..i, word_span, char_em);
        normalize_dot_leader_run(&chars[start..i], run_span, char_em, &mut out);
    }
    out
}

fn cjk_word_span_and_count(word: &TextLayoutWord, spec: &LineEmSpec) -> Option<(f32, usize)> {
    if word.plain_text.is_empty() || !word.plain_text.chars().all(is_cjk_ideograph_or_kana) {
        return None;
    }
    let bbox = word.geometry.as_ref()?.bounding_box.as_ref()?;
    let (bw, bh) = if spec.is_rotated_vert && bbox.width > bbox.height {
        (bbox.height, bbox.width)
    } else {
        (bbox.width, bbox.height)
    };
    let span = if spec.is_vertical { bh } else { bw };
    (span > 0.0).then(|| (span, word.plain_text.chars().count()))
}

/// Estimates the normalized size of 1 fullwidth CJK character (`1 em`) along the line's reading axis.
pub(crate) fn estimate_line_char_em(words: &[TextLayoutWord], spec: &LineEmSpec) -> f32 {
    let (cjk_span_sum, cjk_char_sum) = words
        .iter()
        .filter_map(|w| cjk_word_span_and_count(w, spec))
        .fold((0.0f32, 0usize), |(sum, cnt), (span, n)| {
            (sum + span, cnt + n)
        });
    if cjk_char_sum > 0 {
        return cjk_span_sum / cjk_char_sum as f32;
    }
    let aspect = if spec.is_vertical {
        spec.img_size.width.max(1) as f32 / spec.img_size.height.max(1) as f32
    } else {
        spec.img_size.height.max(1) as f32 / spec.img_size.width.max(1) as f32
    };
    let cross = if spec.is_vertical {
        spec.line_w
    } else {
        spec.line_h
    };
    (cross * aspect * 0.95).max(0.001)
}

fn word_normalized_span(word: &TextLayoutWord, spec: &LineSpanSpec) -> Option<(f32, f32)> {
    let b = word.geometry.as_ref()?.bounding_box.as_ref()?;
    let (bw, bh) = if spec.is_rotated_vert && b.width > b.height {
        (b.height, b.width)
    } else {
        (b.width, b.height)
    };
    let (center, extent) = if spec.is_vertical {
        (b.center_y, bh)
    } else {
        (b.center_x, bw)
    };
    Some((
        (center - extent * 0.5).clamp(0.0, 1.0),
        (center + extent * 0.5).clamp(0.0, 1.0),
    ))
}

fn build_word_pieces(words: &[TextLayoutWord], spec: &LineSpanSpec) -> (Vec<WordPiece>, bool) {
    let mut all_have_boxes = true;
    let pieces = words
        .iter()
        .map(|w| {
            let span = word_normalized_span(w, spec);
            let span_len = span.map(|(a, b)| (b - a).max(0.0));
            let text = normalize_dot_leader_word(&w.plain_text, span_len, spec.char_em);
            if !text.is_empty() && span.is_none() {
                all_have_boxes = false;
            }
            WordPiece {
                text,
                sep: w.text_separator.clone().unwrap_or_default(),
                span,
            }
        })
        .collect();
    (pieces, all_have_boxes)
}

fn append_piece_char_items(pieces: &[WordPiece], idx: usize, out: &mut Vec<(char, (f32, f32))>) {
    let piece = &pieces[idx];
    let Some((w_min, w_max)) = piece.span else {
        return;
    };
    if !piece.text.is_empty() {
        let sub = subdivide_span_weighted(
            &piece.text,
            SpanRange {
                min: w_min,
                max: w_max,
            },
        );
        out.extend(piece.text.chars().zip(sub));
    }
    if !piece.sep.is_empty() {
        let next_min = pieces[idx + 1..]
            .iter()
            .find_map(|p| p.span.map(|s| s.0))
            .unwrap_or(w_max)
            .max(w_max);
        let sub = subdivide_span_weighted(
            &piece.sep,
            SpanRange {
                min: w_max,
                max: next_min,
            },
        );
        out.extend(piece.sep.chars().zip(sub));
    }
}

fn build_precise_char_spans(pieces: &[WordPiece]) -> (String, Vec<(f32, f32)>) {
    let mut char_items: Vec<(char, (f32, f32))> = Vec::new();
    for idx in 0..pieces.len() {
        append_piece_char_items(pieces, idx, &mut char_items);
    }
    let start_trim = char_items
        .iter()
        .position(|(c, _)| !c.is_whitespace())
        .unwrap_or(char_items.len());
    let end_trim = char_items
        .iter()
        .rposition(|(c, _)| !c.is_whitespace())
        .map(|p| p + 1)
        .unwrap_or(start_trim);
    let trimmed = &char_items[start_trim..end_trim];
    let text: String = trimmed.iter().map(|(c, _)| *c).collect();
    let spans: Vec<(f32, f32)> = trimmed.iter().map(|(_, s)| *s).collect();
    (text, spans)
}

/// Builds the line text and per-character normalized `[start, end]` spans from Lens word boxes.
pub(crate) fn build_line_text_and_spans(
    words: &[TextLayoutWord],
    spec: &LineSpanSpec,
) -> (String, Vec<(f32, f32)>) {
    let (pieces, all_have_boxes) = build_word_pieces(words, spec);
    if all_have_boxes && !pieces.is_empty() {
        return build_precise_char_spans(&pieces);
    }
    let line_text: String = pieces
        .iter()
        .map(|p| format!("{}{}", p.text, p.sep))
        .collect::<String>()
        .trim()
        .to_string();
    let spans = subdivide_span_weighted(&line_text, spec.range);
    (line_text, spans)
}

#[cfg(test)]
pub fn execute_lens_ocr_and_group(
    png_bytes: Vec<u8>,
    size: ImageSize,
    sticky_distance: f32,
) -> Result<Vec<OcrBox>, String> {
    let lines = execute_lens_ocr_with_agent(&ureq::agent(), png_bytes, size)?;
    Ok(group_lines_into_blocks(&lines, sticky_distance))
}

/// Checks whether a character belongs to CJK character sets or Japanese punctuation.
pub fn is_cjk(c: char) -> bool {
    matches!(c,
        '\u{3040}'..='\u{309F}' // Hiragana
        | '\u{30A0}'..='\u{30FF}' // Katakana
        | '\u{4E00}'..='\u{9FFF}' // CJK Unified Ideographs (Kanji)
        | '\u{3400}'..='\u{4DBF}' // CJK Unified Ideographs Extension A
        | '\u{3000}'..='\u{303F}' // CJK Symbols and Punctuation (、, 。, 「, 」, etc.)
        | '\u{FF00}'..='\u{FFEF}' // Halfwidth and Fullwidth Forms
        | '\u{31F0}'..='\u{31FF}' // Katakana Phonetic Extensions
        | '…' | '‥' | '―' | '—' | '“' | '”' | '‘' | '’'
    )
}

/// Joins multi-line text blocks cleanly, omitting whitespace between CJK characters
/// while preserving whitespace between Latin words.
pub fn join_lines_text(lines: &[&str]) -> String {
    let mut result = String::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !result.is_empty() {
            let prev_last = result.chars().last().unwrap();
            let next_first = trimmed.chars().next().unwrap();
            if !is_cjk(prev_last) && !is_cjk(next_first) && prev_last != '-' {
                result.push(' ');
            }
        }
        result.push_str(trimmed);
    }
    result
}

fn compute_fragment_space_count(
    first_box: &ParsedLine,
    second_box: &ParsedLine,
    matched: &FragmentMatch,
) -> usize {
    if matched.gap >= 0.75 * matched.avg_char_size {
        return (matched.gap / matched.avg_char_size).round().max(1.0) as usize;
    }
    let need_space = match (
        first_box.text.chars().last(),
        second_box.text.chars().next(),
    ) {
        (Some(c1), Some(c2)) => !is_cjk(c1) && !is_cjk(c2) && c1 != '-',
        _ => false,
    };
    usize::from(need_space)
}

fn is_same_horizontal_row(prev: &ParsedLine, line: &ParsedLine) -> bool {
    if !(0.65..=1.55).contains(&(line.height / prev.height)) {
        return false;
    }
    let min_h = prev.height.min(line.height);
    let prev_top = prev.center_y - prev.height / 2.0;
    let prev_bot = prev.center_y + prev.height / 2.0;
    let line_top = line.center_y - line.height / 2.0;
    let line_bot = line.center_y + line.height / 2.0;
    let overlap_y = prev_bot.min(line_bot) - prev_top.max(line_top);
    overlap_y >= 0.5 * min_h || (prev.center_y - line.center_y).abs() <= 0.35 * min_h
}

fn row_fragment_match(
    prev: &ParsedLine,
    line: &ParsedLine,
    idx: usize,
    sticky_distance: f32,
) -> Option<FragmentMatch> {
    if !is_same_horizontal_row(prev, line) {
        return None;
    }
    let min_h = prev.height.min(line.height);
    let is_prev_first = (prev.center_x - prev.width / 2.0) <= (line.center_x - line.width / 2.0);
    let (left_box, right_box) = if is_prev_first {
        (prev, line)
    } else {
        (line, prev)
    };
    let left_r = left_box.center_x + left_box.width / 2.0;
    let right_l = right_box.center_x - right_box.width / 2.0;
    if right_l < left_r - 0.25 * min_h {
        return None;
    }
    let chars = left_box.text.chars().count().max(1) + right_box.text.chars().count().max(1);
    let avg_char_size = (left_box.width + right_box.width) / chars as f32;
    let gap = right_l - left_r;
    let max_gap = ((sticky_distance * 15.0).max(8.0) * avg_char_size).min(0.6);
    (gap <= max_gap).then_some(FragmentMatch {
        idx,
        is_prev_first,
        gap,
        avg_char_size,
    })
}

fn merged_horizontal_bounds(left_box: &ParsedLine, right_box: &ParsedLine) -> NormalizedBox {
    let min_x = left_box.center_x - left_box.width / 2.0;
    let max_x = right_box.center_x + right_box.width / 2.0;
    let min_y = (left_box.center_y - left_box.height / 2.0)
        .min(right_box.center_y - right_box.height / 2.0);
    let max_y = (left_box.center_y + left_box.height / 2.0)
        .max(right_box.center_y + right_box.height / 2.0);
    NormalizedBox {
        center_x: (min_x + max_x) / 2.0,
        center_y: (min_y + max_y) / 2.0,
        width: (max_x - min_x).clamp(0.001, 1.0),
        height: (max_y - min_y).clamp(0.001, 1.0),
    }
}

fn combine_row_fragments(
    prev: &ParsedLine,
    line: &ParsedLine,
    matched: &FragmentMatch,
) -> ParsedLine {
    let (left_box, right_box) = if matched.is_prev_first {
        (prev, line)
    } else {
        (line, prev)
    };
    let space_count = compute_fragment_space_count(left_box, right_box, matched);
    let l_trimmed = left_box.text.trim_end();
    let r_trimmed = right_box.text.trim_start();
    let bounds = merged_horizontal_bounds(left_box, right_box);
    let char_spans = merge_line_char_spans(
        left_box,
        right_box,
        SpanMergeSpec {
            first_keep: l_trimmed.chars().count(),
            second_keep: r_trimmed.chars().count(),
            space_count,
            is_vertical: false,
        },
    );
    ParsedLine {
        text: format!("{}{}{}", l_trimmed, " ".repeat(space_count), r_trimmed),
        center_x: bounds.center_x,
        center_y: bounds.center_y,
        width: bounds.width,
        height: bounds.height,
        paragraph_idx: left_box.paragraph_idx.min(right_box.paragraph_idx),
        writing_direction: left_box.writing_direction,
        char_spans,
    }
}

/// Merges horizontally adjacent `ParsedLine` fragments on the same row into unified lines,
/// inserting appropriate whitespace to preserve character offsets and layout.
pub fn merge_row_lines(lines: &[ParsedLine], sticky_distance: f32) -> Vec<ParsedLine> {
    if lines.is_empty() || sticky_distance <= 0.0 {
        return lines.to_vec();
    }
    let mut sorted = lines.to_vec();
    sorted.sort_by(|a, b| {
        a.center_y
            .partial_cmp(&b.center_y)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                a.center_x
                    .partial_cmp(&b.center_x)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    let mut merged: Vec<ParsedLine> = Vec::new();
    for line in sorted {
        let matched = merged
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, prev)| row_fragment_match(prev, &line, i, sticky_distance));
        if let Some(m) = matched {
            merged[m.idx] = combine_row_fragments(&merged[m.idx], &line, &m);
        } else {
            merged.push(line);
        }
    }
    merged
}

fn line_effective_spans(line: &ParsedLine, is_vertical: bool) -> Vec<(f32, f32)> {
    let char_count = line.text.chars().count();
    if line.char_spans.len() == char_count {
        return line.char_spans.clone();
    }
    let range = line_axis_range(
        NormalizedBox {
            center_x: line.center_x,
            center_y: line.center_y,
            width: line.width,
            height: line.height,
        },
        is_vertical,
    );
    if char_count == 0 {
        return Vec::new();
    }
    let step = (range.max - range.min).max(0.0) / char_count as f32;
    (0..char_count)
        .map(|i| {
            (
                range.min + i as f32 * step,
                range.min + (i + 1) as f32 * step,
            )
        })
        .collect()
}

fn box_reading_end(line: &ParsedLine, is_vertical: bool) -> f32 {
    if is_vertical {
        line.center_y + line.height * 0.5
    } else {
        line.center_x + line.width * 0.5
    }
}

fn box_reading_start(line: &ParsedLine, is_vertical: bool) -> f32 {
    if is_vertical {
        line.center_y - line.height * 0.5
    } else {
        line.center_x - line.width * 0.5
    }
}

fn merge_line_char_spans(
    first_box: &ParsedLine,
    second_box: &ParsedLine,
    spec: SpanMergeSpec,
) -> Vec<(f32, f32)> {
    let first_spans = line_effective_spans(first_box, spec.is_vertical);
    let second_spans = line_effective_spans(second_box, spec.is_vertical);
    let first_keep = spec.first_keep.min(first_spans.len());
    let second_keep = spec.second_keep.min(second_spans.len());
    let second_skip = second_box
        .text
        .chars()
        .count()
        .saturating_sub(second_keep)
        .min(second_spans.len());

    let mut out = Vec::with_capacity(first_keep + spec.space_count + second_keep);
    out.extend_from_slice(&first_spans[..first_keep]);
    if spec.space_count > 0 {
        let gap_start = out
            .last()
            .map(|s| s.1)
            .unwrap_or_else(|| box_reading_end(first_box, spec.is_vertical));
        let gap_end = second_spans
            .get(second_skip)
            .map(|s| s.0)
            .unwrap_or_else(|| box_reading_start(second_box, spec.is_vertical))
            .max(gap_start);
        let step = (gap_end - gap_start) / spec.space_count as f32;
        out.extend((0..spec.space_count).map(|i| {
            (
                gap_start + i as f32 * step,
                gap_start + (i + 1) as f32 * step,
            )
        }));
    }
    out.extend_from_slice(&second_spans[second_skip..]);
    out
}

fn is_same_vertical_column(prev: &ParsedLine, line: &ParsedLine) -> bool {
    if !(0.65..=1.55).contains(&(line.width / prev.width)) {
        return false;
    }
    let min_w = prev.width.min(line.width);
    let prev_left = prev.center_x - prev.width / 2.0;
    let prev_right = prev.center_x + prev.width / 2.0;
    let line_left = line.center_x - line.width / 2.0;
    let line_right = line.center_x + line.width / 2.0;
    let overlap_x = prev_right.min(line_right) - prev_left.max(line_left);
    overlap_x >= 0.5 * min_w || (prev.center_x - line.center_x).abs() <= 0.35 * min_w
}

fn column_fragment_match(
    prev: &ParsedLine,
    line: &ParsedLine,
    idx: usize,
    sticky_distance: f32,
) -> Option<FragmentMatch> {
    if !is_same_vertical_column(prev, line) {
        return None;
    }
    let min_w = prev.width.min(line.width);
    let is_prev_first = (prev.center_y - prev.height / 2.0) <= (line.center_y - line.height / 2.0);
    let (top_box, bot_box) = if is_prev_first {
        (prev, line)
    } else {
        (line, prev)
    };
    let top_b = top_box.center_y + top_box.height / 2.0;
    let bot_t = bot_box.center_y - bot_box.height / 2.0;
    if bot_t < top_b - 0.25 * min_w {
        return None;
    }
    let chars = top_box.text.chars().count().max(1) + bot_box.text.chars().count().max(1);
    let avg_char_size = (top_box.height + bot_box.height) / chars as f32;
    let gap = bot_t - top_b;
    let max_gap = ((sticky_distance * 15.0).max(8.0) * avg_char_size).min(0.6);
    (gap <= max_gap).then_some(FragmentMatch {
        idx,
        is_prev_first,
        gap,
        avg_char_size,
    })
}

fn merged_vertical_bounds(top_box: &ParsedLine, bot_box: &ParsedLine) -> NormalizedBox {
    let min_y = top_box.center_y - top_box.height / 2.0;
    let max_y = bot_box.center_y + bot_box.height / 2.0;
    let min_x =
        (top_box.center_x - top_box.width / 2.0).min(bot_box.center_x - bot_box.width / 2.0);
    let max_x =
        (top_box.center_x + top_box.width / 2.0).max(bot_box.center_x + bot_box.width / 2.0);
    NormalizedBox {
        center_x: (min_x + max_x) / 2.0,
        center_y: (min_y + max_y) / 2.0,
        width: (max_x - min_x).clamp(0.001, 1.0),
        height: (max_y - min_y).clamp(0.001, 1.0),
    }
}

fn combine_column_fragments(
    prev: &ParsedLine,
    line: &ParsedLine,
    matched: &FragmentMatch,
) -> ParsedLine {
    let (top_box, bot_box) = if matched.is_prev_first {
        (prev, line)
    } else {
        (line, prev)
    };
    let space_count = compute_fragment_space_count(top_box, bot_box, matched);
    let t_trimmed = top_box.text.trim_end();
    let b_trimmed = bot_box.text.trim_start();
    let bounds = merged_vertical_bounds(top_box, bot_box);
    let char_spans = merge_line_char_spans(
        top_box,
        bot_box,
        SpanMergeSpec {
            first_keep: t_trimmed.chars().count(),
            second_keep: b_trimmed.chars().count(),
            space_count,
            is_vertical: true,
        },
    );
    ParsedLine {
        text: format!("{}{}{}", t_trimmed, " ".repeat(space_count), b_trimmed),
        center_x: bounds.center_x,
        center_y: bounds.center_y,
        width: bounds.width,
        height: bounds.height,
        paragraph_idx: top_box.paragraph_idx.min(bot_box.paragraph_idx),
        writing_direction: WritingDirection::TopToBottom,
        char_spans,
    }
}

/// Merges vertically adjacent `ParsedLine` fragments on the same vertical column into unified lines,
/// inserting appropriate whitespace to preserve character offsets and layout.
pub fn merge_column_lines(lines: &[ParsedLine], sticky_distance: f32) -> Vec<ParsedLine> {
    if lines.is_empty() || sticky_distance <= 0.0 {
        return lines.to_vec();
    }
    let mut sorted = lines.to_vec();
    sorted.sort_by(|a, b| {
        b.center_x
            .partial_cmp(&a.center_x)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                a.center_y
                    .partial_cmp(&b.center_y)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    let mut merged: Vec<ParsedLine> = Vec::new();
    for line in sorted {
        let matched = merged
            .iter()
            .enumerate()
            .rev()
            .find_map(|(i, prev)| column_fragment_match(prev, &line, i, sticky_distance));
        if let Some(m) = matched {
            merged[m.idx] = combine_column_fragments(&merged[m.idx], &line, &m);
        } else {
            merged.push(line);
        }
    }
    merged
}

fn blocks_overlap(a: LineBounds, b: LineBounds, is_vertical: bool) -> bool {
    let overlap_x = a.max_x.min(b.max_x) - a.min_x.max(b.min_x);
    let overlap_y = a.max_y.min(b.max_y) - a.min_y.max(b.min_y);
    let min_w = a.width().min(b.width());
    let min_h = a.height().min(b.height());
    if is_vertical {
        overlap_y > 0.05 * min_h && overlap_x > 0.1 * min_w
    } else {
        overlap_x > 0.05 * min_w && overlap_y > 0.1 * min_h
    }
}

fn find_overlapping_block_pair(
    blocks: &[Vec<ParsedLine>],
    is_vertical: bool,
) -> Option<(usize, usize)> {
    let bounds: Vec<LineBounds> = blocks.iter().map(|b| LineBounds::from_lines(b)).collect();
    bounds.iter().enumerate().find_map(|(i, &bi)| {
        bounds[i + 1..]
            .iter()
            .enumerate()
            .find(|(_, &bj)| blocks_overlap(bi, bj, is_vertical))
            .map(|(offset, _)| (i, i + 1 + offset))
    })
}

/// Helper to merge blocks that overlap in 2D space.
fn merge_overlapping_blocks(
    mut blocks: Vec<Vec<ParsedLine>>,
    sticky_distance: f32,
    is_vertical: bool,
) -> Vec<Vec<ParsedLine>> {
    while let Some((i, j)) = find_overlapping_block_pair(&blocks, is_vertical) {
        let removed = blocks.remove(j);
        let mut combined = blocks[i].clone();
        combined.extend(removed);
        if is_vertical {
            blocks[i] = merge_column_lines(&combined, sticky_distance);
            blocks[i].sort_by(|a, b| {
                b.center_x
                    .partial_cmp(&a.center_x)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        } else {
            blocks[i] = merge_row_lines(&combined, sticky_distance);
            blocks[i].sort_by(|a, b| {
                a.center_y
                    .partial_cmp(&b.center_y)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }
    }
    blocks
}

fn can_append_horizontal_line(
    block: &[ParsedLine],
    line: &ParsedLine,
    sticky_distance: f32,
) -> bool {
    let last = block.last().unwrap();
    let line_top = line.center_y - line.height / 2.0;
    let line_left = line.center_x - line.width / 2.0;
    let line_right = line.center_x + line.width / 2.0;
    let last_bottom = last.center_y + last.height / 2.0;
    let last_left = last.center_x - last.width / 2.0;
    let last_right = last.center_x + last.width / 2.0;
    let bounds = LineBounds::from_lines(block);
    let min_h = last.height.min(line.height);
    let min_w = last.width.min(line.width).min(bounds.width().max(0.001));
    let vertical_gap = line_top - last_bottom;
    let overlap_x = (last_right.min(line_right) - last_left.max(line_left))
        .max(bounds.max_x.min(line_right) - bounds.min_x.max(line_left));
    let is_below = line.center_y > last.center_y && line_top >= last.center_y;
    let is_tight_v = vertical_gap >= -0.2 * min_h && vertical_gap <= sticky_distance * min_h;
    let is_tight_h = overlap_x >= 0.35 * min_w
        || (overlap_x >= 0.2 * min_w
            && ((last_left - line_left).abs() <= sticky_distance * min_h
                || (bounds.min_x - line_left).abs() <= sticky_distance * min_h));
    let is_similar_h = (0.65..=1.55).contains(&(line.height / last.height));
    is_below && is_tight_v && is_tight_h && is_similar_h
}

fn block_to_ocr_box(block: Vec<ParsedLine>, forced_dir: Option<WritingDirection>) -> OcrBox {
    let text_slices: Vec<&str> = block.iter().map(|l| l.text.as_str()).collect();
    let text = join_lines_text(&text_slices);
    let bounds = LineBounds::from_lines(&block);
    let width = bounds.width().clamp(0.001, 1.0);
    let height = bounds.height().clamp(0.001, 1.0);
    let center_x = (bounds.min_x + width / 2.0).clamp(0.0, 1.0);
    let center_y = (bounds.min_y + height / 2.0).clamp(0.0, 1.0);
    let writing_direction = forced_dir.unwrap_or_else(|| {
        block
            .first()
            .map(|l| l.writing_direction)
            .unwrap_or(WritingDirection::LeftToRight)
    });
    OcrBox {
        text,
        center_x,
        center_y,
        width,
        height,
        lines: block,
        writing_direction,
    }
}

/// Groups horizontal lines into unified text blocks with union bounding boxes.
fn group_horizontal_lines_into_blocks(lines: &[ParsedLine], sticky_distance: f32) -> Vec<OcrBox> {
    if lines.is_empty() {
        return Vec::new();
    }
    let row_lines = merge_row_lines(lines, sticky_distance);
    let mut blocks: Vec<Vec<ParsedLine>> = Vec::new();
    for line in row_lines {
        let target_idx = blocks
            .iter()
            .enumerate()
            .rev()
            .find(|(_, block)| can_append_horizontal_line(block, &line, sticky_distance))
            .map(|(idx, _)| idx);
        if let Some(idx) = target_idx {
            blocks[idx].push(line);
        } else {
            blocks.push(vec![line]);
        }
    }
    merge_overlapping_blocks(blocks, sticky_distance, false)
        .into_iter()
        .map(|block| block_to_ocr_box(block, None))
        .collect()
}

fn can_append_vertical_line(block: &[ParsedLine], line: &ParsedLine, sticky_distance: f32) -> bool {
    let last = block.last().unwrap();
    let line_top = line.center_y - line.height / 2.0;
    let line_bottom = line.center_y + line.height / 2.0;
    let line_right = line.center_x + line.width / 2.0;
    let last_top = last.center_y - last.height / 2.0;
    let last_bottom = last.center_y + last.height / 2.0;
    let last_left = last.center_x - last.width / 2.0;
    let bounds = LineBounds::from_lines(block);
    let min_w = last.width.min(line.width);
    let min_h = last.height.min(line.height).min(bounds.height().max(0.001));
    let horizontal_gap = last_left - line_right;
    let overlap_y = (last_bottom.min(line_bottom) - last_top.max(line_top))
        .max(bounds.max_y.min(line_bottom) - bounds.min_y.max(line_top));
    let is_left = line.center_x < last.center_x;
    let is_tight_h = horizontal_gap >= -0.2 * min_w && horizontal_gap <= sticky_distance * min_w;
    let is_tight_v = overlap_y >= 0.35 * min_h
        || (overlap_y >= 0.2 * min_h
            && ((last_top - line_top).abs() <= sticky_distance * min_w
                || (bounds.min_y - line_top).abs() <= sticky_distance * min_w));
    let is_similar_w = (0.65..=1.55).contains(&(line.width / last.width));
    is_left && is_tight_h && is_tight_v && is_similar_w
}

/// Groups vertical columns into unified text blocks progressing in Japanese Right-to-Left order.
fn group_vertical_lines_into_blocks(lines: &[ParsedLine], sticky_distance: f32) -> Vec<OcrBox> {
    if lines.is_empty() {
        return Vec::new();
    }
    let col_lines = merge_column_lines(lines, sticky_distance);
    let mut blocks: Vec<Vec<ParsedLine>> = Vec::new();
    for line in col_lines {
        let target_idx = blocks
            .iter()
            .enumerate()
            .rev()
            .find(|(_, block)| can_append_vertical_line(block, &line, sticky_distance))
            .map(|(idx, _)| idx);
        if let Some(idx) = target_idx {
            blocks[idx].push(line);
        } else {
            blocks.push(vec![line]);
        }
    }
    merge_overlapping_blocks(blocks, sticky_distance, true)
        .into_iter()
        .map(|block| block_to_ocr_box(block, Some(WritingDirection::TopToBottom)))
        .collect()
}

/// Groups close text lines into unified text blocks with union bounding boxes.
pub fn group_lines_into_blocks(lines: &[ParsedLine], sticky_distance: f32) -> Vec<OcrBox> {
    if lines.is_empty() {
        return Vec::new();
    }
    if sticky_distance <= 0.0 {
        return lines
            .iter()
            .map(|l| OcrBox {
                text: l.text.clone(),
                center_x: l.center_x,
                center_y: l.center_y,
                width: l.width,
                height: l.height,
                lines: vec![l.clone()],
                writing_direction: l.writing_direction,
            })
            .collect();
    }
    let (vert_lines, horiz_lines): (Vec<ParsedLine>, Vec<ParsedLine>) = lines
        .iter()
        .cloned()
        .partition(|l| l.writing_direction.is_vertical());
    let mut boxes = group_horizontal_lines_into_blocks(&horiz_lines, sticky_distance);
    boxes.extend(group_vertical_lines_into_blocks(
        &vert_lines,
        sticky_distance,
    ));
    boxes
}

/// Calculates target dimensions to downscale a captured frame so that it fits
/// within a 720p-equivalent bounding envelope (max 1280 on longer edge, max 720 on shorter edge)
/// while preserving the exact aspect ratio (16:9, 4:3, 5:4, portrait, etc.).
/// If the image is already within 720p, the original dimensions are preserved.
pub fn calculate_720p_target_dimensions(size: ImageSize) -> ImageSize {
    if size.is_empty() {
        return size;
    }
    let (bound_w, bound_h) = if size.width >= size.height {
        (1280.0f32, 720.0f32)
    } else {
        (720.0f32, 1280.0f32)
    };
    let scale = (bound_w / size.width as f32)
        .min(bound_h / size.height as f32)
        .min(1.0);
    ImageSize {
        width: ((size.width as f32 * scale).round() as u32).max(1),
        height: ((size.height as f32 * scale).round() as u32).max(1),
    }
}

fn flip_gl_rgba_to_rgb_same_size(raw_rgba: &[u8], size: ImageSize, out: &mut [u8]) {
    let w = size.width as usize;
    let h = size.height as usize;
    for y in 0..h {
        let src_row = (h - 1 - y) * w * 4;
        let dst_row = y * w * 3;
        let src_slice = &raw_rgba[src_row..src_row + w * 4];
        let dst_slice = &mut out[dst_row..dst_row + w * 3];
        for (p_src, p_dst) in src_slice
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst_slice.as_chunks_mut::<3>().0.iter_mut())
        {
            p_dst[0] = p_src[0];
            p_dst[1] = p_src[1];
            p_dst[2] = p_src[2];
        }
    }
}

fn build_bilinear_x_map(dims: ScaleDimensions) -> Vec<BilinearXSample> {
    let x_scale = dims.src.width as f32 / dims.dst.width as f32;
    (0..dims.dst.width)
        .map(|dx| {
            let sx = (dx as f32 + 0.5) * x_scale - 0.5;
            let sx0 = sx.floor().max(0.0) as u32;
            let sx1 = (sx0 + 1).min(dims.src.width - 1);
            let wx = (sx - sx0 as f32).clamp(0.0, 1.0);
            BilinearXSample {
                sx0,
                sx1,
                wx_q8: (wx * 256.0).round() as u32,
            }
        })
        .collect()
}

fn bilinear_sample_rgb_row(
    raw_rgba: &[u8],
    x_map: &[BilinearXSample],
    row_ctx: BilinearRowContext,
    dst_row: &mut [u8],
) {
    let inv_wy = 256 - row_ctx.wy_q8;
    for (sample, dst_px) in x_map.iter().zip(dst_row.as_chunks_mut::<3>().0.iter_mut()) {
        let p00 = row_ctx.row0_offset + (sample.sx0 * 4) as usize;
        let p10 = row_ctx.row0_offset + (sample.sx1 * 4) as usize;
        let p01 = row_ctx.row1_offset + (sample.sx0 * 4) as usize;
        let p11 = row_ctx.row1_offset + (sample.sx1 * 4) as usize;
        let inv_wx = 256 - sample.wx_q8;
        let w00 = (inv_wx * inv_wy) >> 8;
        let w10 = (sample.wx_q8 * inv_wy) >> 8;
        let w01 = (inv_wx * row_ctx.wy_q8) >> 8;
        let w11 = (sample.wx_q8 * row_ctx.wy_q8) >> 8;
        for c in 0..3 {
            let val = (raw_rgba[p00 + c] as u32 * w00
                + raw_rgba[p10 + c] as u32 * w10
                + raw_rgba[p01 + c] as u32 * w01
                + raw_rgba[p11 + c] as u32 * w11)
                >> 8;
            dst_px[c] = val.min(255) as u8;
        }
    }
}

fn bilinear_scale_gl_rgba_to_rgb(raw_rgba: &[u8], dims: ScaleDimensions, out: &mut [u8]) {
    let x_map = build_bilinear_x_map(dims);
    let y_scale = dims.src.height as f32 / dims.dst.height as f32;
    let src_stride = (dims.src.width as usize) * 4;
    let dst_stride = (dims.dst.width as usize) * 3;
    for dy in 0..dims.dst.height {
        let sy = (dy as f32 + 0.5) * y_scale - 0.5;
        let sy0_top = sy.floor().max(0.0) as u32;
        let sy1_top = (sy0_top + 1).min(dims.src.height - 1);
        let wy_q8 = ((sy - sy0_top as f32).clamp(0.0, 1.0) * 256.0).round() as u32;
        let row_ctx = BilinearRowContext {
            row0_offset: ((dims.src.height - 1 - sy0_top) as usize) * src_stride,
            row1_offset: ((dims.src.height - 1 - sy1_top) as usize) * src_stride,
            wy_q8,
        };
        let dst_off = (dy as usize) * dst_stride;
        bilinear_sample_rgb_row(
            raw_rgba,
            &x_map,
            row_ctx,
            &mut out[dst_off..dst_off + dst_stride],
        );
    }
}

/// Converts OpenGL RGBA pixel buffer (bottom-left origin) to RGB8 (top-left origin),
/// scaling to `dims.dst` in a single pass using bilinear filtering.
///
/// Reuses the provided `out` buffer without reallocating if capacity allows.
pub fn convert_and_scale_gl_rgba_to_rgb(raw_rgba: &[u8], dims: ScaleDimensions, out: &mut Vec<u8>) {
    out.clear();
    if dims.src.is_empty() || dims.dst.is_empty() {
        return;
    }
    let expected_src = (dims.src.width as usize)
        .checked_mul(dims.src.height as usize)
        .and_then(|px| px.checked_mul(4))
        .unwrap_or(0);
    if expected_src == 0 || raw_rgba.len() < expected_src {
        return;
    }
    out.resize(
        (dims.dst.width as usize) * (dims.dst.height as usize) * 3,
        0,
    );
    if dims.src == dims.dst {
        flip_gl_rgba_to_rgb_same_size(raw_rgba, dims.src, out);
    } else {
        bilinear_scale_gl_rgba_to_rgb(raw_rgba, dims, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_calculate_720p_target_dimensions() {
        let size = |width, height| ImageSize { width, height };
        // 1080p 16:9 -> 720p 16:9
        assert_eq!(
            calculate_720p_target_dimensions(size(1920, 1080)),
            size(1280, 720)
        );
        // 1440p 16:9 -> 720p 16:9
        assert_eq!(
            calculate_720p_target_dimensions(size(2560, 1440)),
            size(1280, 720)
        );
        // 4K 16:9 -> 720p 16:9
        assert_eq!(
            calculate_720p_target_dimensions(size(3840, 2160)),
            size(1280, 720)
        );
        // 1080p 4:3 -> 720p 4:3
        assert_eq!(
            calculate_720p_target_dimensions(size(1440, 1080)),
            size(960, 720)
        );
        // 1080p 5:4 -> 720p 5:4
        assert_eq!(
            calculate_720p_target_dimensions(size(1350, 1080)),
            size(900, 720)
        );
        // Already 480p 4:3 -> untouched
        assert_eq!(
            calculate_720p_target_dimensions(size(640, 480)),
            size(640, 480)
        );
        // Already 720p 16:9 -> untouched
        assert_eq!(
            calculate_720p_target_dimensions(size(1280, 720)),
            size(1280, 720)
        );
        // Portrait 9:16 (1080x1920) -> 720x1280
        assert_eq!(
            calculate_720p_target_dimensions(size(1080, 1920)),
            size(720, 1280)
        );
    }

    #[test]
    #[ignore]
    fn test_live_lens_ocr_with_logo() {
        let logo_bytes = include_bytes!("../../assets/logo.png");
        // Decode PNG header or read dimensions
        let img = image::load_from_memory(logo_bytes).expect("Failed to load logo.png");
        let size = ImageSize {
            width: img.width(),
            height: img.height(),
        };

        let result = execute_lens_ocr_and_group(logo_bytes.to_vec(), size, 0.6);
        match result {
            Ok(boxes) => {
                assert!(
                    !boxes.is_empty(),
                    "Expected at least one OCR box for logo.png"
                );
                let found_michadame = boxes.iter().any(|b| b.text.contains("見ちゃダメ"));
                assert!(
                    found_michadame,
                    "Expected OCR to recognize '見ちゃダメ', got: {:?}",
                    boxes
                );
            }
            Err(e) => {
                eprintln!("Warning: Live Google Lens test skipped or network failed: {e}");
            }
        }
    }

    #[test]
    #[ignore]
    fn test_live_lens_ocr_with_jpeg() {
        let logo_bytes = include_bytes!("../../assets/logo.png");
        let img = image::load_from_memory(logo_bytes).expect("Failed to load logo.png");
        let rgb = img.to_rgb8();
        let size = ImageSize {
            width: rgb.width(),
            height: rgb.height(),
        };

        let mut jpg_bytes = Vec::new();
        encode_jpeg_for_ocr(rgb.as_raw(), size, &mut jpg_bytes).expect("Failed to encode JPEG");

        let agent = create_lens_agent();

        // Warm up connection
        let start1 = std::time::Instant::now();
        let _ = execute_lens_ocr_with_agent(&agent, jpg_bytes.clone(), size);
        let elapsed1 = start1.elapsed();
        println!("Lens OCR request 1 (cold): {:?}", elapsed1);

        let start2 = std::time::Instant::now();
        let result2 = execute_lens_ocr_with_agent(&agent, jpg_bytes.clone(), size);
        let elapsed2 = start2.elapsed();
        println!("Lens OCR request 2 (warm): {:?}", elapsed2);

        match result2 {
            Ok(lines) => {
                println!("Got {} lines from JPEG!", lines.len());
                for line in &lines {
                    println!("Line: {}", line.text);
                }
                assert!(!lines.is_empty(), "Expected lines from JPEG");
                let found = lines.iter().any(|l| l.text.contains("見ちゃダメ"));
                assert!(found, "Expected to recognize 見ちゃダメ in JPEG");
            }
            Err(e) => {
                panic!("JPEG OCR failed: {e}");
            }
        }
    }

    #[test]
    #[ignore]
    fn test_jpeg_encoding_and_ocr() {
        let logo_bytes = include_bytes!("../../assets/logo.png");
        let img = image::load_from_memory(logo_bytes).expect("Failed to load logo.png");
        let rgb = img.to_rgb8();
        let size = ImageSize {
            width: rgb.width(),
            height: rgb.height(),
        };

        let mut jpeg_bytes = Vec::new();
        let enc_start = std::time::Instant::now();
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_bytes, 85);
        encoder.encode_image(&rgb).expect("Failed to encode JPEG");
        let enc_elapsed = enc_start.elapsed();
        println!(
            "JPEG encoding (1024x1024) took: {:?}, size: {} bytes",
            enc_elapsed,
            jpeg_bytes.len()
        );

        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(20))
            .build();
        let start = std::time::Instant::now();
        let lines = execute_lens_ocr_with_agent(&agent, jpeg_bytes, size).expect("OCR failed");
        println!("Network OCR took: {:?}", start.elapsed());
        assert!(!lines.is_empty());
        let found = lines.iter().any(|l| l.text.contains("見ちゃダメ"));
        assert!(found);
    }

    #[test]
    #[ignore]
    fn test_lens_warmup() {
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(5))
            .build();

        let start = std::time::Instant::now();
        // Warmup with HEAD
        let _ = agent
            .request("HEAD", LENS_ENDPOINT)
            .set("User-Agent", CHROME_USER_AGENT)
            .call();
        println!("HEAD warmup took: {:?}", start.elapsed());

        let logo_bytes = include_bytes!("../../assets/logo.png");
        let img = image::load_from_memory(logo_bytes).expect("Failed to load logo.png");
        let rgb = img.to_rgb8();
        let size = ImageSize {
            width: rgb.width(),
            height: rgb.height(),
        };

        for quality in [70, 80, 85, 90] {
            let mut jpeg_bytes = Vec::new();
            let mut encoder =
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_bytes, quality);
            encoder.encode_image(&rgb).unwrap();
            let start = std::time::Instant::now();
            let lines = execute_lens_ocr_with_agent(&agent, jpeg_bytes.clone(), size).unwrap();
            let elapsed = start.elapsed();
            println!(
                "Quality {}: size {} bytes, time {:?}, lines: {}",
                quality,
                jpeg_bytes.len(),
                elapsed,
                lines.len()
            );
        }
    }

    #[test]
    fn test_convert_and_scale_gl_rgba_to_rgb() {
        let src_w = 1920;
        let src_h = 1080;
        let dummy_rgba = vec![128u8; (src_w * src_h * 4) as usize];
        let mut out = Vec::new();

        let start = std::time::Instant::now();
        convert_and_scale_gl_rgba_to_rgb(
            &dummy_rgba,
            ScaleDimensions {
                src: ImageSize {
                    width: src_w,
                    height: src_h,
                },
                dst: ImageSize {
                    width: 1280,
                    height: 720,
                },
            },
            &mut out,
        );
        let elapsed = start.elapsed();
        println!(
            "Downscale 1080p -> 720p with flip and RGB conversion took: {:?}",
            elapsed
        );
        assert_eq!(out.len(), (1280 * 720 * 3) as usize);

        // Test identical size (no scale, only flip and strip alpha)
        let start_ident = std::time::Instant::now();
        let hd = ImageSize {
            width: 1280,
            height: 720,
        };
        convert_and_scale_gl_rgba_to_rgb(
            &dummy_rgba,
            ScaleDimensions { src: hd, dst: hd },
            &mut out,
        );
        let elapsed_ident = start_ident.elapsed();
        println!(
            "Direct flip + strip alpha (1280x720) took: {:?}",
            elapsed_ident
        );
        assert_eq!(out.len(), (1280 * 720 * 3) as usize);
    }

    #[test]
    fn test_join_lines_text() {
        // CJK to CJK: no space
        assert_eq!(
            join_lines_text(&[
                "あの朝、無人の駅で『彼女』を見かけたときから、",
                "なにかが変わってしまったような気がしていた。"
            ]),
            "あの朝、無人の駅で『彼女』を見かけたときから、なにかが変わってしまったような気がしていた。"
        );

        // English words: space inserted
        assert_eq!(
            join_lines_text(&["When I saw her at the station,", "something had changed."]),
            "When I saw her at the station, something had changed."
        );

        // Hyphenated English: no space
        assert_eq!(join_lines_text(&["multi-", "line text"]), "multi-line text");
    }

    #[test]
    fn test_group_lines_into_blocks_simple() {
        let lines = vec![
            ParsedLine {
                text: "あの朝、無人の駅で『彼女』を見かけたときから、".to_string(),
                center_x: 0.48,
                center_y: 0.25,
                width: 0.89,
                height: 0.20,
                paragraph_idx: 0,
                writing_direction: WritingDirection::LeftToRight,
                ..Default::default()
            },
            ParsedLine {
                text: "なにかが変わってしまったような気がしていた。".to_string(),
                center_x: 0.46,
                center_y: 0.48,
                width: 0.85,
                height: 0.21,
                paragraph_idx: 0,
                writing_direction: WritingDirection::LeftToRight,
                ..Default::default()
            },
        ];

        // Default sticky distance (0.6x line height) merges tight lines
        let boxes = group_lines_into_blocks(&lines, 0.6);
        assert_eq!(boxes.len(), 1, "Expected 2 lines to be merged into 1 block");
        assert_eq!(
            boxes[0].text,
            "あの朝、無人の駅で『彼女』を見かけたときから、なにかが変わってしまったような気がしていた。"
        );
        assert!((boxes[0].center_y - 0.37).abs() < 0.05);
        assert!((boxes[0].height - 0.435).abs() < 0.05);

        // Zero sticky distance disables merging
        let separated = group_lines_into_blocks(&lines, 0.0);
        assert_eq!(
            separated.len(),
            2,
            "Expected 2 separate boxes when sticky distance is 0"
        );
    }

    #[test]
    fn test_group_lines_rejects_distant_or_mismatched_text() {
        let lines = vec![
            // Main dialogue line
            ParsedLine {
                text: "セリフの一行目".to_string(),
                center_x: 0.5,
                center_y: 0.5,
                width: 0.8,
                height: 0.1,
                paragraph_idx: 0,
                writing_direction: WritingDirection::LeftToRight,
                ..Default::default()
            },
            // Distant line far below (gap = 0.35 - 0.05 = 0.30 >> 0.6 * 0.1 = 0.06)
            ParsedLine {
                text: "離れたボタン".to_string(),
                center_x: 0.5,
                center_y: 0.85,
                width: 0.2,
                height: 0.03, // also very different height
                paragraph_idx: 0,
                writing_direction: WritingDirection::LeftToRight,
                ..Default::default()
            },
        ];

        let boxes = group_lines_into_blocks(&lines, 0.6);
        assert_eq!(
            boxes.len(),
            2,
            "Distant UI text must not be merged with dialogue"
        );
        assert_eq!(boxes[0].text, "セリフの一行目");
        assert_eq!(boxes[1].text, "離れたボタン");
    }

    #[test]
    fn test_merge_horizontal_lines_and_overlapping_blocks() {
        // Reproduces the exact OCR lines from the visual novel screenshot:
        // Speaker name on top-left, dialogue quote on top-right separated by whitespace,
        // and 2nd dialogue line below.
        let lines = vec![
            ParsedLine {
                text: "北条".to_string(),
                center_x: 0.056598295,
                center_y: 0.21901257,
                width: 0.08984375,
                height: 0.31736526,
                paragraph_idx: 0,
                writing_direction: WritingDirection::LeftToRight,
                ..Default::default()
            },
            ParsedLine {
                text: "「その魔性に、我ら柳生一門の多く".to_string(),
                center_x: 0.62397987,
                center_y: 0.21924625,
                width: 0.734375,
                height: 0.3233533,
                paragraph_idx: 1,
                writing_direction: WritingDirection::LeftToRight,
                ..Default::default()
            },
            ParsedLine {
                text: "「が殺されたわけですね」".to_string(),
                center_x: 0.2520905,
                center_y: 0.5174159,
                width: 0.4951172,
                height: 0.2994012,
                paragraph_idx: 2,
                writing_direction: WritingDirection::LeftToRight,
                ..Default::default()
            },
        ];

        let boxes = group_lines_into_blocks(&lines, 0.6);
        assert_eq!(
            boxes.len(),
            1,
            "Expected all 3 lines to be merged into a single OCR box"
        );
        assert_eq!(
            boxes[0].text,
            "北条   「その魔性に、我ら柳生一門の多く「が殺されたわけですね」"
        );
        assert_eq!(boxes[0].lines.len(), 2, "Expected 2 visual rows in the box");
        assert_eq!(
            boxes[0].lines[0].text,
            "北条   「その魔性に、我ら柳生一門の多く"
        );
        assert_eq!(
            boxes[0].lines[0].char_spans.len(),
            boxes[0].lines[0].text.chars().count()
        );
        assert_eq!(boxes[0].lines[1].text, "「が殺されたわけですね」");
        assert_eq!(boxes[0].writing_direction, WritingDirection::LeftToRight);
    }

    #[test]
    fn test_merge_vertical_column_lines() {
        // Vertical column split into top half and bottom half
        let lines = vec![
            ParsedLine {
                text: "東京".to_string(),
                center_x: 0.8,
                center_y: 0.2,
                width: 0.05,
                height: 0.15,
                paragraph_idx: 0,
                writing_direction: WritingDirection::TopToBottom,
                ..Default::default()
            },
            ParsedLine {
                text: "特許許可局".to_string(),
                center_x: 0.8,
                center_y: 0.4,
                width: 0.05,
                height: 0.2,
                paragraph_idx: 0,
                writing_direction: WritingDirection::TopToBottom,
                ..Default::default()
            },
        ];

        let merged = merge_column_lines(&lines, 0.6);
        assert_eq!(
            merged.len(),
            1,
            "Expected top and bottom column fragments to merge"
        );
        assert_eq!(merged[0].text, "東京特許許可局");
        assert_eq!(merged[0].char_spans.len(), merged[0].text.chars().count());
        assert!(merged[0].writing_direction.is_vertical());
        assert!((merged[0].center_x - 0.8).abs() < 1e-4);
    }

    #[test]
    fn test_group_vertical_lines_into_blocks_rtl() {
        // Multi-column Japanese vertical text: read Right-to-Left (Col 1 on right, Col 2 on left)
        let col1 = ParsedLine {
            text: "あの朝、無人の駅で".to_string(),
            center_x: 0.85, // Rightmost column
            center_y: 0.4,
            width: 0.06,
            height: 0.6,
            paragraph_idx: 0,
            writing_direction: WritingDirection::TopToBottom,
            ..Default::default()
        };
        let col2 = ParsedLine {
            text: "彼女を見かけたときから".to_string(),
            center_x: 0.77, // Next column to the left (gap = 0.85 - 0.03 - (0.77 + 0.03) = 0.02)
            center_y: 0.4,
            width: 0.06,
            height: 0.6,
            paragraph_idx: 0,
            writing_direction: WritingDirection::TopToBottom,
            ..Default::default()
        };

        // Pass in arbitrary order
        let lines = vec![col2, col1];
        let boxes = group_lines_into_blocks(&lines, 0.6);
        assert_eq!(
            boxes.len(),
            1,
            "Expected 2 vertical columns to merge into 1 block"
        );
        assert_eq!(boxes[0].writing_direction, WritingDirection::TopToBottom);
        // RTL reading order: col1 text first, then col2 text
        assert_eq!(boxes[0].text, "あの朝、無人の駅で彼女を見かけたときから");
        assert_eq!(boxes[0].lines.len(), 2);
        assert_eq!(boxes[0].lines[0].text, "あの朝、無人の駅で");
        assert_eq!(boxes[0].lines[1].text, "彼女を見かけたときから");
    }

    #[test]
    fn test_horizontal_and_vertical_lines_do_not_cross_merge() {
        let horiz_dialogue = ParsedLine {
            text: "これは横書きのセリフです。".to_string(),
            center_x: 0.5,
            center_y: 0.8,
            width: 0.7,
            height: 0.08,
            paragraph_idx: 0,
            writing_direction: WritingDirection::LeftToRight,
            ..Default::default()
        };
        let vert_sign = ParsedLine {
            text: "立入禁止".to_string(),
            center_x: 0.85,
            center_y: 0.4,
            width: 0.06,
            height: 0.3,
            paragraph_idx: 1,
            writing_direction: WritingDirection::TopToBottom,
            ..Default::default()
        };

        let lines = vec![horiz_dialogue, vert_sign];
        let boxes = group_lines_into_blocks(&lines, 0.6);
        assert_eq!(
            boxes.len(),
            2,
            "Horizontal dialogue and vertical sign must stay separate"
        );

        let h_box = boxes
            .iter()
            .find(|b| !b.writing_direction.is_vertical())
            .unwrap();
        let v_box = boxes
            .iter()
            .find(|b| b.writing_direction.is_vertical())
            .unwrap();
        assert_eq!(h_box.text, "これは横書きのセリフです。");
        assert_eq!(v_box.text, "立入禁止");
    }

    #[test]
    fn test_normalize_dot_leader_word_matches_grid_width() {
        // 4 ellipses "…………" spanning 2 kanji cells (char_em = 0.055, span = 0.118) -> "……" (2 cells)
        assert_eq!(normalize_dot_leader_word("…………", Some(0.118), 0.055), "……");
        // 6 ellipses "………………" spanning 2 kanji cells (char_em = 0.015, span = 0.032) -> "……"
        assert_eq!(
            normalize_dot_leader_word("………………", Some(0.032), 0.015),
            "……"
        );
        // 7 halfwidth middle dots "･･･････" spanning 2 kanji cells -> "……"
        assert_eq!(
            normalize_dot_leader_word("･･･････", Some(0.031), 0.015),
            "……"
        );
        // 6 fullwidth middle dots "・・・・・・" packed into 2 kanji cells -> "……"
        assert_eq!(
            normalize_dot_leader_word("・・・・・・", Some(0.110), 0.055),
            "……"
        );
        // Single katakana middle dot separator "・" is untouched
        assert_eq!(normalize_dot_leader_word("・", Some(0.004), 0.015), "・");
        // Normal word is untouched
        assert_eq!(
            normalize_dot_leader_word("六盟傑", Some(0.165), 0.055),
            "六盟傑"
        );
    }
}
