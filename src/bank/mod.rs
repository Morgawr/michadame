//! Mining bank: a persistent collection of words mined from the dictionary popup, each with
//! its definition, source sentence and a screenshot of the rendered video surface.

pub mod database;
pub mod sentence;
pub mod tags;

pub use database::{BankDatabase, BankEntryMeta, CustomNameEntry, NewBankEntry, NewCustomName};

use crate::dict::TermEntry;
use crossbeam_channel::{Receiver, Sender};
use database::BankMetaKey;
use eframe::egui;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicI64, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

/// Maximum dimensions of list thumbnails.
const THUMB_MAX: (u32, u32) = (320, 180);
/// If the video paint callback hasn't picked up a mining request within this time (e.g. no
/// video is being rendered), the entry is saved without a screenshot.
const CAPTURE_TIMEOUT: Duration = Duration::from_millis(1500);
/// Maximum time an unattached pending Twitch clip URL is retained before expiring.
const PENDING_CLIP_TTL: Duration = Duration::from_secs(120);
/// Maximum number of pending unattached Twitch clips retained in memory.
const MAX_PENDING_CLIPS: usize = 128;
/// Maximum number of recent request_id -> row_id mappings cached in memory.
const MAX_TRACKED_REQUEST_IDS: usize = 512;

static NEXT_MINE_REQUEST_ID: AtomicI64 = AtomicI64::new(1);

/// Allocates a unique, monotonically increasing request ID for correlating a mined word
/// with asynchronous screenshot capture, database insertion, and Twitch clip attachment.
pub fn next_mine_request_id() -> i64 {
    NEXT_MINE_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Debug)]
struct PendingClip {
    url: String,
    queued_at: Instant,
}

/// Raw top-left-origin RGBA screenshot buffer ready for JPEG encoding.
#[derive(Clone, Debug)]
pub struct RawScreenshot {
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

#[derive(Default)]
struct EncodedScreenshot {
    screenshot: Option<Vec<u8>>,
    thumbnail: Option<Vec<u8>>,
}

/// User-supplied fields for creating a new custom name entry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CustomNameInput {
    pub kanji: String,
    pub furigana: String,
    pub source_tag: Option<String>,
    pub notes: Option<String>,
}

/// Entry identifier and creation timestamp used to look up or cache a friendly date string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryDateKey {
    pub entry_id: i64,
    pub created_at: i64,
}

trait HeadwordLookup {
    fn term(&self) -> &str;
    fn reading(&self) -> &str;
}

impl HeadwordLookup for TermEntry {
    fn term(&self) -> &str {
        &self.term
    }

    fn reading(&self) -> &str {
        &self.reading
    }
}

impl HeadwordLookup for MineRequest {
    fn term(&self) -> &str {
        &self.term
    }

    fn reading(&self) -> &str {
        &self.reading
    }
}

#[derive(Clone, Copy, Debug)]
struct RequestEntryLink {
    request_id: i64,
    entry_id: i64,
}

#[derive(Clone, Copy, Debug)]
struct LocalDateTime {
    year: i32,
    month: i32,
    day: i32,
    yday: i32,
    hour: i32,
    minute: i32,
}

/// Identifies a mined word in a specific sentence, used to avoid duplicates and to show the
/// "already mined" state in the dictionary popup: (term, reading, sentence).
pub type MineKey = (String, String, String);

/// A request to mine a word, waiting for its screenshot to be captured.
#[derive(Clone, Debug)]
pub struct MineRequest {
    pub request_id: i64,
    pub created_at: i64,
    pub term: String,
    pub reading: String,
    pub definition_text: String,
    pub definition_json: String,
    pub sentence: String,
    pub word_range: (usize, usize),
    pub source_text: String,
    /// Tag to store with the entry (already normalized/canonicalized).
    pub tag: Option<String>,
    pub requested_at: Instant,
}

impl MineRequest {
    /// Builds a request for `entry`, matched at `char_range` within the OCR box `source_text`.
    pub fn from_lookup(
        entry: &TermEntry,
        source_text: &str,
        char_range: (usize, usize),
        tag: Option<String>,
    ) -> Self {
        let (sentence, word_range) = sentence::extract_sentence(source_text, char_range);
        Self {
            request_id: next_mine_request_id(),
            created_at: unix_millis(),
            term: entry.term.clone(),
            reading: entry.reading.clone(),
            definition_text: crate::dict::render::glossary_plain_text(entry),
            definition_json: entry_to_json(entry),
            sentence,
            word_range,
            source_text: source_text.to_string(),
            tag,
            requested_at: Instant::now(),
        }
    }

    pub fn key(&self) -> MineKey {
        (
            self.term.clone(),
            self.reading.clone(),
            self.sentence.clone(),
        )
    }
}

/// Recursively removes Jitendex example-sentence nodes from structured glossary content.
pub fn strip_example_sentences(value: &mut serde_json::Value) {
    strip_example_sentences_depth(value, 0);
}

fn is_example_sentence(v: &serde_json::Value) -> bool {
    v.get("data")
        .and_then(|d| d.get("content"))
        .and_then(|c| c.as_str())
        == Some("example-sentence")
}

fn strip_example_content(map: &mut serde_json::Map<String, serde_json::Value>, depth: usize) {
    let Some(content) = map.get_mut("content") else {
        return;
    };
    if is_example_sentence(content) {
        *content = serde_json::Value::Array(Vec::new());
    } else {
        strip_example_sentences_depth(content, depth + 1);
    }
}

fn strip_example_sentences_depth(value: &mut serde_json::Value, depth: usize) {
    if depth > 64 {
        return;
    }
    match value {
        serde_json::Value::Array(items) => {
            items.retain(|item| !is_example_sentence(item));
            for item in items.iter_mut() {
                strip_example_sentences_depth(item, depth + 1);
            }
        }
        serde_json::Value::Object(map) => strip_example_content(map, depth),
        _ => {}
    }
}

/// Serializes the dictionary entry as shown in the popup (headword, reading, tags,
/// frequency, deinflection trail and senses), without example sentences.
fn entry_to_json(entry: &TermEntry) -> String {
    let glossary: Vec<serde_json::Value> = entry
        .glossary
        .iter()
        .map(|g| match g {
            crate::dict::GlossaryEntry::Text(s) => serde_json::Value::String(s.clone()),
            crate::dict::GlossaryEntry::Structured(v) => {
                let mut v = v.clone();
                strip_example_sentences(&mut v);
                v
            }
        })
        .collect();
    serde_json::json!({
        "term": entry.term,
        "reading": entry.reading,
        "definition_tags": entry.definition_tags,
        "rules": entry.rules,
        "score": entry.score,
        "sequence": entry.sequence,
        "term_tags": entry.term_tags,
        "inflection_reasons": entry.inflection_reasons,
        "frequency": entry.frequency.as_ref().map(|f| serde_json::json!({
            "dictionary": f.dictionary,
            "rank": f.rank,
            "display_value": f.display_value,
        })),
        "pitches": entry.pitches,
        "glossary": glossary,
    })
    .to_string()
}

/// Extracts the sequence number from a stored `definition_json`, or 0 if missing.
pub fn extract_sequence_from_json(json: &str) -> i64 {
    #[derive(serde::Deserialize)]
    struct SequenceOnly {
        sequence: Option<i64>,
    }
    serde_json::from_str::<SequenceOnly>(json)
        .ok()
        .and_then(|s| s.sequence)
        .unwrap_or(0)
}

fn parse_glossary_json(v: &serde_json::Value) -> Vec<crate::dict::GlossaryEntry> {
    v.get("glossary")
        .and_then(|g| g.as_array())
        .map(|items| {
            items
                .iter()
                .map(|item| match item {
                    serde_json::Value::String(s) => crate::dict::GlossaryEntry::Text(s.clone()),
                    other => {
                        let mut other = other.clone();
                        strip_example_sentences(&mut other);
                        crate::dict::GlossaryEntry::Structured(other)
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_frequency_json(v: &serde_json::Value) -> Option<crate::dict::TermFrequency> {
    let f = v.get("frequency").filter(|f| !f.is_null())?;
    Some(crate::dict::TermFrequency {
        dictionary: f.get("dictionary")?.as_str()?.to_string(),
        rank: f.get("rank")?.as_i64()?,
        display_value: f
            .get("display_value")
            .and_then(|d| d.as_str())
            .map(str::to_string),
    })
}

fn parse_string_array(v: &serde_json::Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|r| r.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Reconstructs a renderable dictionary entry from a stored `BankEntryMeta`.
/// Missing fields (e.g. entries mined by older versions) fall back to defaults.
pub fn entry_from_meta(entry: &BankEntryMeta) -> Option<TermEntry> {
    let v: serde_json::Value = serde_json::from_str(&entry.definition_json).ok()?;
    let str_field = |k: &str| v.get(k).and_then(|x| x.as_str()).map(str::to_string);
    let pitches: Vec<crate::dict::PitchAccent> = v
        .get("pitches")
        .and_then(|p| serde_json::from_value(p.clone()).ok())
        .unwrap_or_default();
    Some(TermEntry {
        term: str_field("term").unwrap_or_else(|| entry.term.clone()),
        reading: str_field("reading").unwrap_or_else(|| entry.reading.clone()),
        definition_tags: str_field("definition_tags"),
        rules: str_field("rules").unwrap_or_default(),
        score: v.get("score").and_then(|x| x.as_f64()).unwrap_or(0.0),
        glossary: parse_glossary_json(&v),
        sequence: v.get("sequence").and_then(|x| x.as_i64()).unwrap_or(0),
        term_tags: str_field("term_tags"),
        inflection_reasons: parse_string_array(&v, "inflection_reasons"),
        frequency: parse_frequency_json(&v),
        pitches,
        custom_name_id: None,
        custom_tag: None,
    })
}

/// Result of a background save, delivered to the UI thread.
pub enum BankEvent {
    Saved {
        meta: BankEntryMeta,
        request_id: i64,
    },
    Failed {
        key: MineKey,
        request_id: i64,
        created_at: i64,
        error: String,
    },
    ClipboardCopied,
    ClipboardFailed(String),
}

/// Cloneable handle passed into the video paint callback, which captures the screenshot
/// right after the video (with shaders) is drawn and before any egui overlay is painted.
#[derive(Clone)]
pub struct BankCaptureHandle {
    pending: Arc<Mutex<Option<MineRequest>>>,
    db: Arc<Mutex<Option<BankDatabase>>>,
    tx: Sender<BankEvent>,
}

impl BankCaptureHandle {
    /// Returns true if there is a pending mining request waiting for a screenshot capture.
    pub fn has_pending(&self) -> bool {
        self.pending.lock().map(|p| p.is_some()).unwrap_or(false)
    }

    /// Takes the pending mining request, if any.
    pub fn take_pending(&self) -> Option<MineRequest> {
        self.pending.lock().ok()?.take()
    }

    /// Saves `request` in a background thread. `shot` is the raw RGBA rendered area
    /// (top-left origin) as `(pixels, width, height)`.
    pub fn save(&self, mut request: MineRequest, shot: Option<(Vec<u8>, u32, u32)>) {
        if request.request_id == 0 {
            request.request_id = next_mine_request_id();
        }
        let db = self.db.clone();
        let tx = self.tx.clone();
        let fail_key = request.key();
        let request_id = request.request_id;
        let created_at = request.created_at;
        if let Err(e) = std::thread::Builder::new()
            .name("mining-bank-save".into())
            .spawn(move || {
                let key = request.key();
                let event = match save_entry(&db, request, shot) {
                    Ok(meta) => BankEvent::Saved { meta, request_id },
                    Err(e) => BankEvent::Failed {
                        key,
                        request_id,
                        created_at,
                        error: e.to_string(),
                    },
                };
                let _ = tx.send(event);
            })
        {
            let _ = self.tx.send(BankEvent::Failed {
                key: fail_key,
                request_id,
                created_at,
                error: format!("Failed to spawn bank save thread: {e}"),
            });
        }
    }
}

fn encode_optional_screenshot(shot: Option<(Vec<u8>, u32, u32)>) -> EncodedScreenshot {
    let Some((pixels, width, height)) = shot else {
        return EncodedScreenshot::default();
    };
    match encode_screenshot(RawScreenshot {
        pixels,
        width,
        height,
    }) {
        Ok((s, t)) => EncodedScreenshot {
            screenshot: Some(s),
            thumbnail: Some(t),
        },
        Err(e) => {
            tracing::warn!("Mining bank: failed to encode screenshot: {e}");
            EncodedScreenshot::default()
        }
    }
}

fn build_new_bank_entry(request: MineRequest, media: EncodedScreenshot) -> NewBankEntry {
    NewBankEntry {
        request_id: Some(request.request_id),
        created_at: request.created_at,
        term: request.term,
        reading: request.reading,
        definition_text: request.definition_text,
        definition_json: request.definition_json,
        sentence: request.sentence,
        word_range: request.word_range,
        source_text: request.source_text,
        screenshot: media.screenshot,
        thumbnail: media.thumbnail,
        tag: request.tag,
        twitch_clip_url: None,
    }
}

fn save_entry(
    db: &Mutex<Option<BankDatabase>>,
    request: MineRequest,
    shot: Option<(Vec<u8>, u32, u32)>,
) -> anyhow::Result<BankEntryMeta> {
    let entry = build_new_bank_entry(request, encode_optional_screenshot(shot));
    let guard = db
        .lock()
        .map_err(|_| anyhow::anyhow!("bank database lock poisoned"))?;
    let db = guard
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("mining bank database is not available"))?;
    db.insert(&entry)
}

/// Scales `max` to fit inside `bound` while preserving aspect ratio (never upscales).
fn fit_within(size: (u32, u32), bound: (u32, u32)) -> (u32, u32) {
    if size.0 == 0 || size.1 == 0 {
        return size;
    }
    let scale = (bound.0 as f32 / size.0 as f32)
        .min(bound.1 as f32 / size.1 as f32)
        .min(1.0);
    (
        ((size.0 as f32 * scale).round() as u32).max(1),
        ((size.1 as f32 * scale).round() as u32).max(1),
    )
}

fn encode_jpeg(img: &image::RgbImage, quality: u8) -> anyhow::Result<Vec<u8>> {
    use image::ImageEncoder;
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality).write_image(
        img.as_raw(),
        img.width(),
        img.height(),
        image::ExtendedColorType::Rgb8,
    )?;
    Ok(out)
}

/// Downscales the raw rendered-area capture to at most 720p (or the equivalent for its
/// aspect ratio) and encodes it plus a small thumbnail as JPEG.
pub fn encode_screenshot(raw: RawScreenshot) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    use image::imageops::{resize, FilterType};
    let (w, h) = (raw.width, raw.height);
    let rgba = image::RgbaImage::from_raw(w, h, raw.pixels)
        .ok_or_else(|| anyhow::anyhow!("invalid screenshot buffer ({w}x{h})"))?;
    let rgb = image::DynamicImage::ImageRgba8(rgba).to_rgb8();

    let target =
        crate::ocr::lens::calculate_720p_target_dimensions(crate::ocr::models::ImageSize {
            width: w,
            height: h,
        });
    let (tw, th) = (target.width, target.height);
    let full = if (tw, th) != (w, h) {
        resize(&rgb, tw, th, FilterType::CatmullRom)
    } else {
        rgb
    };
    let (thumb_w, thumb_h) = fit_within((tw, th), THUMB_MAX);
    let thumb = resize(&full, thumb_w, thumb_h, FilterType::Triangle);

    Ok((encode_jpeg(&full, 90)?, encode_jpeg(&thumb, 85)?))
}

/// Decodes an encoded image into an egui texture.
pub fn load_texture(
    ctx: &egui::Context,
    name: String,
    bytes: &[u8],
) -> Option<egui::TextureHandle> {
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let size = [img.width() as usize, img.height() as usize];
    let color = egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw());
    Some(ctx.load_texture(name, color, egui::TextureOptions::LINEAR))
}

#[derive(Clone, Debug, Default)]
struct MinedReadingEntry {
    reading: String,
    sequences: Vec<i64>,
    sentences: Vec<String>,
}

fn insert_mined_lookup(
    mined_by_term: &mut HashMap<String, Vec<MinedReadingEntry>>,
    entry: &BankEntryMeta,
    sequence: i64,
) {
    let readings = match mined_by_term.get_mut(&entry.term) {
        Some(r) => r,
        None => mined_by_term.entry(entry.term.clone()).or_default(),
    };
    let bucket = if let Some(pos) = readings.iter().position(|b| b.reading == entry.reading) {
        &mut readings[pos]
    } else {
        readings.push(MinedReadingEntry {
            reading: entry.reading.clone(),
            sequences: Vec::new(),
            sentences: Vec::new(),
        });
        readings.last_mut().unwrap()
    };
    if !bucket.sequences.contains(&sequence) {
        bucket.sequences.push(sequence);
    }
    if !bucket.sentences.iter().any(|s| s == &entry.sentence) {
        bucket.sentences.push(entry.sentence.clone());
    }
}

#[derive(Clone, Debug)]
struct VisibleIndicesCache {
    revision: u64,
    entries_len: usize,
    filter_tag: String,
    indices: Arc<[usize]>,
}

#[derive(Default)]
struct LoadedBankData {
    entries: Vec<BankEntryMeta>,
    entry_sequences: HashMap<i64, i64>,
    entry_tags_lower: HashMap<i64, Option<String>>,
    last_pitch_backfill_revision: Option<String>,
    custom_names: Vec<CustomNameEntry>,
}

struct UnpackedRows {
    entries: Vec<BankEntryMeta>,
    entry_sequences: HashMap<i64, i64>,
    entry_tags_lower: HashMap<i64, Option<String>>,
    missing_seq_updates: Vec<(i64, i64)>,
}

fn unpack_loaded_rows(rows: Vec<(BankEntryMeta, Option<i64>)>) -> UnpackedRows {
    let mut entry_sequences = HashMap::with_capacity(rows.len());
    let mut entry_tags_lower = HashMap::with_capacity(rows.len());
    let mut missing_seq_updates = Vec::new();
    let mut entries = Vec::with_capacity(rows.len());
    for (meta, seq_opt) in rows {
        let seq = match seq_opt {
            Some(s) => s,
            None => {
                let parsed = extract_sequence_from_json(&meta.definition_json);
                missing_seq_updates.push((meta.id, parsed));
                parsed
            }
        };
        entry_sequences.insert(meta.id, seq);
        entry_tags_lower.insert(meta.id, meta.compute_tag_lower());
        entries.push(meta);
    }
    UnpackedRows {
        entries,
        entry_sequences,
        entry_tags_lower,
        missing_seq_updates,
    }
}

fn persist_backfilled_sequences(db: &BankDatabase, updates: &[(i64, i64)]) {
    if updates.is_empty() {
        return;
    }
    if let Err(e) = db.update_sequences(updates) {
        tracing::warn!("Failed to persist backfilled bank sequences: {e}");
    }
}

fn load_bank_data(db: &BankDatabase) -> LoadedBankData {
    let unpacked = db
        .list_meta_with_sequences()
        .map_err(|e| tracing::warn!("Failed to list bank: {e}"))
        .ok()
        .map(unpack_loaded_rows);
    let (entries, entry_sequences, entry_tags_lower) = match unpacked {
        Some(u) => {
            persist_backfilled_sequences(db, &u.missing_seq_updates);
            (u.entries, u.entry_sequences, u.entry_tags_lower)
        }
        None => (Vec::new(), HashMap::new(), HashMap::new()),
    };
    let last_pitch_backfill_revision = db
        .get_meta_value(BankMetaKey::PitchBackfillRevision)
        .ok()
        .flatten();
    let custom_names = db
        .list_custom_names()
        .map_err(|e| tracing::warn!("Failed to list custom names: {e}"))
        .unwrap_or_default();
    LoadedBankData {
        entries,
        entry_sequences,
        entry_tags_lower,
        last_pitch_backfill_revision,
        custom_names,
    }
}

fn collect_known_tags(entries: &[BankEntryMeta], custom_names: &[CustomNameEntry]) -> Vec<String> {
    let mut seen = HashSet::new();
    entries
        .iter()
        .filter_map(|e| e.tag.as_deref())
        .chain(custom_names.iter().filter_map(|n| n.source_tag.as_deref()))
        .filter(|t| seen.insert(*t))
        .map(str::to_string)
        .collect()
}

fn build_new_custom_name(
    input: &CustomNameInput,
    known_tags: &[String],
    created_at: i64,
) -> NewCustomName {
    let source_tag = input
        .source_tag
        .as_deref()
        .and_then(|t| tags::canonicalize_tag(t, known_tags));
    let notes = input
        .notes
        .as_deref()
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty());
    NewCustomName {
        created_at,
        kanji: input.kanji.trim().to_string(),
        furigana: input.furigana.trim().to_string(),
        source_tag,
        notes,
    }
}

#[derive(Default)]
struct ClipTracker {
    /// Pending Twitch clips keyed by unique request ID (or unambiguous legacy timestamp),
    /// for attaching when the entry finishes saving.
    pending_clips: HashMap<i64, PendingClip>,
    /// Bounded mapping from unique `MineRequest.request_id` to persisted SQLite row `id`.
    request_to_entry_id: HashMap<i64, i64>,
    request_id_order: VecDeque<i64>,
}

impl ClipTracker {
    fn entry_id_for_request(&self, request_id: i64) -> Option<i64> {
        self.request_to_entry_id.get(&request_id).copied()
    }

    fn record_request_entry_id(&mut self, link: RequestEntryLink) {
        if link.request_id == 0 {
            return;
        }
        if !self.request_to_entry_id.contains_key(&link.request_id) {
            while self.request_id_order.len() >= MAX_TRACKED_REQUEST_IDS {
                if let Some(oldest) = self.request_id_order.pop_front() {
                    self.request_to_entry_id.remove(&oldest);
                }
            }
            self.request_id_order.push_back(link.request_id);
        }
        self.request_to_entry_id
            .insert(link.request_id, link.entry_id);
    }

    fn prune_pending_clips(&mut self) {
        self.pending_clips
            .retain(|_, clip| clip.queued_at.elapsed() <= PENDING_CLIP_TTL);
        while self.pending_clips.len() > MAX_PENDING_CLIPS {
            let Some((&oldest_key, _)) = self.pending_clips.iter().min_by_key(|(_, c)| c.queued_at)
            else {
                break;
            };
            self.pending_clips.remove(&oldest_key);
        }
    }

    fn insert_pending_clip(&mut self, key: i64, url: String) {
        self.prune_pending_clips();
        self.pending_clips.insert(
            key,
            PendingClip {
                url,
                queued_at: Instant::now(),
            },
        );
    }

    fn remove_pending(&mut self, key: i64) {
        self.pending_clips.remove(&key);
    }

    fn take_pending_for_saved(
        &mut self,
        meta: &BankEntryMeta,
        request_id: i64,
        allow_timestamp_fallback: bool,
    ) -> Option<PendingClip> {
        self.pending_clips.remove(&request_id).or_else(|| {
            allow_timestamp_fallback
                .then(|| self.pending_clips.remove(&meta.created_at))
                .flatten()
        })
    }
}

#[derive(Default)]
struct BankCaches {
    /// Monotonic revision incremented whenever `entries` or any entry's `tag` changes.
    entries_revision: u64,
    /// Pre-lowercased tag per `entry.id` (`Some(None)` = untagged), avoiding `to_lowercase()` per entry per frame.
    entry_tags_lower: HashMap<i64, Option<String>>,
    /// Cached filtered indices keyed by `(entries_revision, entries.len(), filter_tag)`.
    visible_cache: Option<VisibleIndicesCache>,
    #[cfg(test)]
    visible_cache_misses: u64,
    /// Local calendar day `(tm_year, tm_yday)` for which `formatted_dates` strings ("Today"/"Yesterday") are valid.
    formatted_dates_day: Option<(i32, i32)>,
    /// Cached friendly timestamp string per `entry.id`.
    formatted_dates: HashMap<i64, Arc<str>>,
    card_heights_compact_mode: bool,
    card_heights_width_bucket: u32,
    mined_by_term: HashMap<String, Vec<MinedReadingEntry>>,
    entry_sequences: HashMap<i64, i64>,
    last_pitch_backfill_revision: Option<String>,
    /// Parsed dictionary entries by entry id (`None` = could not be parsed).
    dict_entries: HashMap<i64, Option<Arc<TermEntry>>>,
}

impl BankCaches {
    fn from_loaded(
        entry_tags_lower: HashMap<i64, Option<String>>,
        entry_sequences: HashMap<i64, i64>,
        last_pitch_backfill_revision: Option<String>,
    ) -> Self {
        Self {
            entries_revision: 1,
            entry_tags_lower,
            entry_sequences,
            last_pitch_backfill_revision,
            ..Self::default()
        }
    }

    fn bump_revision(&mut self) {
        self.entries_revision = self.entries_revision.wrapping_add(1);
    }

    fn cached_visible_indices(&self, entries_len: usize, filter_tag: &str) -> Option<Arc<[usize]>> {
        self.visible_cache
            .as_ref()
            .filter(|c| {
                c.revision == self.entries_revision
                    && c.entries_len == entries_len
                    && c.filter_tag == filter_tag
            })
            .map(|c| Arc::clone(&c.indices))
    }

    fn store_visible_indices(
        &mut self,
        entries_len: usize,
        filter_tag: &str,
        indices: Arc<[usize]>,
    ) {
        self.visible_cache = Some(VisibleIndicesCache {
            revision: self.entries_revision,
            entries_len,
            filter_tag: filter_tag.to_string(),
            indices,
        });
    }

    fn reading_bucket(&self, target: &impl HeadwordLookup) -> Option<&MinedReadingEntry> {
        self.mined_by_term
            .get(target.term())?
            .iter()
            .find(|b| b.reading == target.reading())
    }

    fn has_mined_sentence(&self, target: &impl HeadwordLookup, sentence: &str) -> bool {
        self.reading_bucket(target)
            .is_some_and(|b| b.sentences.iter().any(|s| s == sentence))
    }

    fn has_mined_sequence(&self, entry: &TermEntry) -> bool {
        self.reading_bucket(entry).is_some_and(|b| {
            entry.sequence == 0 || b.sequences.contains(&entry.sequence) || b.sequences.contains(&0)
        })
    }

    fn rebuild_mined_lookup(&mut self, entries: &[BankEntryMeta]) {
        self.mined_by_term.clear();
        for e in entries {
            let seq = *self
                .entry_sequences
                .entry(e.id)
                .or_insert_with(|| extract_sequence_from_json(&e.definition_json));
            insert_mined_lookup(&mut self.mined_by_term, e, seq);
        }
    }

    fn record_saved_entry(&mut self, meta: &BankEntryMeta) {
        let seq = extract_sequence_from_json(&meta.definition_json);
        self.entry_sequences.insert(meta.id, seq);
        self.entry_tags_lower
            .insert(meta.id, meta.compute_tag_lower());
        insert_mined_lookup(&mut self.mined_by_term, meta, seq);
        self.bump_revision();
    }

    fn remove_entry(&mut self, id: i64) {
        self.bump_revision();
        self.entry_tags_lower.remove(&id);
        self.formatted_dates.remove(&id);
        self.entry_sequences.remove(&id);
        self.dict_entries.remove(&id);
    }
}

struct BankChannels {
    in_flight: HashSet<MineKey>,
    pending: Arc<Mutex<Option<MineRequest>>>,
    event_tx: Sender<BankEvent>,
    event_rx: Receiver<BankEvent>,
}

impl BankChannels {
    fn new() -> Self {
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        Self {
            in_flight: HashSet::new(),
            pending: Arc::new(Mutex::new(None)),
            event_tx,
            event_rx,
        }
    }
}

pub struct BankState {
    pub db: Arc<Mutex<Option<BankDatabase>>>,
    /// All entries, most recent first.
    pub entries: Vec<BankEntryMeta>,
    caches: BankCaches,
    /// Measured card heights (in points, excluding inter-row gap) by `entry.id` for UI row virtualization.
    pub card_heights: HashMap<i64, f32>,
    channels: BankChannels,
    /// Whether the bank window is open.
    pub window_open: bool,
    /// Cached thumbnails by entry id (`None` = no thumbnail available).
    pub thumbnails: HashMap<i64, Option<egui::TextureHandle>>,
    /// Currently enlarged screenshot.
    pub enlarged: Option<(i64, egui::TextureHandle)>,
    /// Entry awaiting delete confirmation.
    pub pending_delete: Option<i64>,
    /// Error opening the database, if any.
    pub load_error: Option<String>,
    /// Tag applied to newly mined words (set in the settings panel, persisted in the config).
    pub current_tag: String,
    /// Last `current_tag` value written to the config, to avoid redundant saves.
    pub saved_current_tag: String,
    /// Tag filter typed at the top of the bank window (empty = show everything).
    pub filter_tag: String,
    /// Distinct tags in use, most recently used first. Used for suggestions.
    pub known_tags: Vec<String>,
    /// Inline tag editor state for a bank row.
    pub editing_tag: Option<TagEdit>,
    /// Entry currently having its screenshot copied to the clipboard.
    pub copying_screenshot: Option<i64>,
    /// Whether compact view is active in the bank window.
    pub compact_mode: bool,
    /// Mined word entry IDs expanded while in compact mode.
    pub expanded_entries: HashSet<i64>,
    /// Custom name dictionary entries, most recent first.
    pub custom_names: Vec<CustomNameEntry>,
    /// Generation counter incremented when custom names are added or deleted (for cache invalidation).
    pub custom_names_generation: u64,
    /// Modal dialog state for adding a custom name in the word bank window.
    pub add_name_dialog: AddNameDialogState,
    /// Entries newly saved in the most recent poll ticks, drained by the app to share with chat.
    pub newly_mined: Vec<BankEntryMeta>,
    clips: ClipTracker,
}

/// Modal dialog state for adding a custom name in the word bank window.
#[derive(Clone, Debug, Default)]
pub struct AddNameDialogState {
    pub open: bool,
    pub kanji: String,
    pub furigana: String,
    pub source_tag: String,
    pub notes: String,
    pub focus: bool,
    pub error_msg: Option<String>,
}

/// In-progress edit of a bank entry's tag.
#[derive(Clone, Debug)]
pub struct TagEdit {
    pub id: i64,
    pub text: String,
    /// Whether keyboard focus has already been requested for the editor.
    pub focused: bool,
}

/// Popup button state for a dictionary entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MineStatus {
    Available,
    Pending,
    Mined,
}

impl BankState {
    pub fn new() -> Self {
        #[cfg(test)]
        let opened = BankDatabase::open_in_memory();
        #[cfg(not(test))]
        let opened = BankDatabase::open(resolve_bank_directory().join("bank.db"));
        match opened {
            Ok(db) => Self::with_database(Some(db), None),
            Err(e) => {
                tracing::warn!("Failed to open mining bank database: {e:#}");
                Self::with_database(None, Some(format!("{e:#}")))
            }
        }
    }

    fn with_database(db: Option<BankDatabase>, load_error: Option<String>) -> Self {
        let loaded = db.as_ref().map(load_bank_data).unwrap_or_default();
        let caches = BankCaches::from_loaded(
            loaded.entry_tags_lower,
            loaded.entry_sequences,
            loaded.last_pitch_backfill_revision,
        );
        let mut state = Self {
            db: Arc::new(Mutex::new(db)),
            entries: loaded.entries,
            caches,
            card_heights: HashMap::new(),
            channels: BankChannels::new(),
            window_open: false,
            thumbnails: HashMap::new(),
            enlarged: None,
            pending_delete: None,
            load_error,
            current_tag: String::new(),
            saved_current_tag: String::new(),
            filter_tag: String::new(),
            known_tags: Vec::new(),
            editing_tag: None,
            copying_screenshot: None,
            compact_mode: false,
            expanded_entries: HashSet::new(),
            custom_names: loaded.custom_names,
            custom_names_generation: 1,
            add_name_dialog: AddNameDialogState::default(),
            newly_mined: Vec::new(),
            clips: ClipTracker::default(),
        };
        state.rebuild_keys();
        state
    }

    fn rebuild_keys(&mut self) {
        self.caches.rebuild_mined_lookup(&self.entries);
        self.rebuild_known_tags();
    }

    /// Recomputes the distinct tags in use, ordered by most recent use (entries are kept
    /// most-recent-first).
    fn rebuild_known_tags(&mut self) {
        self.known_tags = collect_known_tags(&self.entries, &self.custom_names);
    }

    /// Opens the Add Custom Name dialog in the Word Bank window.
    pub fn open_add_name_dialog(&mut self) {
        self.add_name_dialog = AddNameDialogState {
            open: true,
            kanji: String::new(),
            furigana: String::new(),
            source_tag: self
                .mining_tag()
                .unwrap_or_else(|| self.current_tag.clone()),
            notes: String::new(),
            focus: true,
            error_msg: None,
        };
    }

    /// Adds a new custom name entry.
    pub fn add_custom_name(&mut self, input: &CustomNameInput) -> anyhow::Result<CustomNameEntry> {
        let new_entry = build_new_custom_name(input, &self.known_tags, unix_millis());
        let entry = {
            let guard = self
                .db
                .lock()
                .map_err(|_| anyhow::anyhow!("bank database lock poisoned"))?;
            let db = guard
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("mining bank database is not available"))?;
            db.insert_custom_name(&new_entry)?
        };
        self.custom_names.insert(0, entry.clone());
        self.custom_names_generation = self.custom_names_generation.wrapping_add(1);
        self.rebuild_known_tags();
        Ok(entry)
    }

    /// Deletes a custom name entry by id.
    pub fn delete_custom_name(&mut self, id: i64) -> anyhow::Result<()> {
        {
            let guard = self
                .db
                .lock()
                .map_err(|_| anyhow::anyhow!("lock poisoned"))?;
            if let Some(db) = guard.as_ref() {
                db.delete_custom_name(id)?;
            }
        }
        self.custom_names.retain(|e| e.id != id);
        self.custom_names_generation = self.custom_names_generation.wrapping_add(1);
        self.rebuild_known_tags();
        Ok(())
    }

    /// The tag to stamp on a newly mined word: the settings tag, trimmed and matched to an
    /// existing tag's capitalization if one exists.
    pub fn mining_tag(&self) -> Option<String> {
        tags::canonicalize_tag(&self.current_tag, &self.known_tags)
    }

    /// Indices into `entries` of the words matching the bank-window tag filter, most
    /// recent first. Uses pre-lowercased tags to avoid per-entry `String` allocations.
    pub fn visible_indices(&self) -> Vec<usize> {
        let query = self.filter_tag.trim();
        if query.is_empty() {
            return (0..self.entries.len()).collect();
        }
        let query_lower = query.to_lowercase();
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, e)| match self.caches.entry_tags_lower.get(&e.id) {
                Some(Some(tag_lower)) => tag_lower.contains(&query_lower),
                Some(None) => false,
                None => e
                    .tag
                    .as_deref()
                    .is_some_and(|t| t.to_lowercase().contains(&query_lower)),
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// Cached `Arc<[usize]>` of indices into `entries` matching `filter_tag`, recomputed
    /// only when `(entries_revision, entries.len(), filter_tag)` changes.
    pub fn visible_indices_cached(&mut self) -> Arc<[usize]> {
        if let Some(indices) = self
            .caches
            .cached_visible_indices(self.entries.len(), &self.filter_tag)
        {
            return indices;
        }
        #[cfg(test)]
        {
            self.caches.visible_cache_misses += 1;
        }
        let indices: Arc<[usize]> = self.visible_indices().into();
        self.caches.store_visible_indices(
            self.entries.len(),
            &self.filter_tag,
            Arc::clone(&indices),
        );
        indices
    }

    /// Invalidates cached virtualized card heights when `compact_mode` or the scroll area width bucket changes.
    pub fn prepare_card_heights(&mut self, width_bucket: u32) {
        if self.caches.card_heights_compact_mode != self.compact_mode
            || self.caches.card_heights_width_bucket != width_bucket
        {
            self.card_heights.clear();
            self.caches.card_heights_compact_mode = self.compact_mode;
            self.caches.card_heights_width_bucket = width_bucket;
        }
    }

    /// Returns a cached friendly timestamp string (`Today HH:MM`, `Yesterday HH:MM`, or `YYYY-MM-DD HH:MM`),
    /// recomputing only once per entry per local calendar day.
    pub fn formatted_friendly_date(
        &mut self,
        key: EntryDateKey,
        today: Option<(i32, i32)>,
    ) -> Arc<str> {
        if self.caches.formatted_dates_day != today {
            self.caches.formatted_dates.clear();
            self.caches.formatted_dates_day = today;
        }
        if let Some(cached) = self.caches.formatted_dates.get(&key.entry_id) {
            return Arc::clone(cached);
        }
        let formatted: Arc<str> = format_friendly_timestamp_with_day(key.created_at, today).into();
        self.caches
            .formatted_dates
            .insert(key.entry_id, Arc::clone(&formatted));
        formatted
    }

    /// Sets (or removes, if empty) the tag of an entry. The tag is trimmed and matched to an
    /// existing tag's capitalization. Returns the stored tag.
    pub fn set_tag(&mut self, id: i64, tag: &str) -> anyhow::Result<Option<String>> {
        let tag = tags::canonicalize_tag(tag, &self.known_tags);
        if let Some(db) = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("lock poisoned"))?
            .as_ref()
        {
            db.set_tag(id, tag.as_deref())?;
        }
        if let Some(entry) = self.entries.iter_mut().find(|e| e.id == id) {
            entry.tag = tag.clone();
            self.caches
                .entry_tags_lower
                .insert(id, entry.compute_tag_lower());
        } else {
            self.caches
                .entry_tags_lower
                .insert(id, tag.as_deref().map(str::to_lowercase));
        }
        self.caches.bump_revision();
        self.card_heights.remove(&id);
        self.rebuild_known_tags();
        Ok(tag)
    }

    pub fn capture_handle(&self) -> BankCaptureHandle {
        BankCaptureHandle {
            pending: self.channels.pending.clone(),
            db: self.db.clone(),
            tx: self.channels.event_tx.clone(),
        }
    }

    pub fn status(&self, entry: &TermEntry, sentence: &str) -> MineStatus {
        self.status_for_target(entry, sentence)
    }

    fn status_for_target(&self, target: &impl HeadwordLookup, sentence: &str) -> MineStatus {
        if self.caches.has_mined_sentence(target, sentence) {
            return MineStatus::Mined;
        }
        let in_flight = self
            .channels
            .in_flight
            .iter()
            .any(|(t, r, s)| t == target.term() && r == target.reading() && s == sentence);
        if in_flight {
            MineStatus::Pending
        } else {
            MineStatus::Available
        }
    }

    /// Returns true if this specific dictionary entry is already in the mined bank.
    pub fn is_entry_mined(&self, entry: &TermEntry) -> bool {
        self.caches.has_mined_sequence(entry)
            || self
                .channels
                .in_flight
                .iter()
                .any(|(t, r, _)| t == &entry.term && r == &entry.reading)
    }

    /// Queues a mining request. The screenshot is captured by the video paint callback at
    /// the end of the current frame. Returns false if it was rejected (duplicate or busy).
    pub fn request_mine(&mut self, request: MineRequest) -> bool {
        if self.status_for_target(&request, &request.sentence) != MineStatus::Available {
            return false;
        }
        let Ok(mut pending) = self.channels.pending.lock() else {
            return false;
        };
        if pending.is_some() {
            return false;
        }
        let key = request.key();
        *pending = Some(request);
        self.channels.in_flight.insert(key);
        true
    }

    /// Returns true if there is a pending mining request waiting for a screenshot capture.
    pub fn has_pending(&self) -> bool {
        self.channels
            .pending
            .lock()
            .map(|p| p.is_some())
            .unwrap_or(false)
    }

    fn take_timed_out_request(&self) -> Option<MineRequest> {
        self.channels.pending.lock().ok().and_then(|mut p| {
            if p.as_ref()
                .is_some_and(|r| r.requested_at.elapsed() > CAPTURE_TIMEOUT)
            {
                p.take()
            } else {
                None
            }
        })
    }

    fn persist_twitch_clip_url(&self, entry_id: i64, clip_url: &str) -> anyhow::Result<()> {
        let guard = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("bank database lock poisoned"))?;
        let db = guard
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("mining bank database is not available"))?;
        db.set_twitch_clip_url(entry_id, Some(clip_url))
    }

    fn attach_pending_clip_on_save(
        &mut self,
        meta: &mut BankEntryMeta,
        request_id: i64,
        messages: &mut Vec<Result<String, String>>,
    ) {
        let allow_ts_fallback = !self.entries.iter().any(|e| e.created_at == meta.created_at);
        let Some(pending) = self
            .clips
            .take_pending_for_saved(meta, request_id, allow_ts_fallback)
        else {
            return;
        };
        match self.persist_twitch_clip_url(meta.id, &pending.url) {
            Ok(()) => meta.twitch_clip_url = Some(pending.url),
            Err(e) => messages.push(Err(format!("Failed to persist Twitch clip URL: {e}"))),
        }
    }

    fn handle_saved_event(
        &mut self,
        mut meta: BankEntryMeta,
        request_id: i64,
        messages: &mut Vec<Result<String, String>>,
    ) {
        self.clips.record_request_entry_id(RequestEntryLink {
            request_id,
            entry_id: meta.id,
        });
        self.attach_pending_clip_on_save(&mut meta, request_id, messages);
        self.channels
            .in_flight
            .retain(|(t, r, s)| !(t == &meta.term && r == &meta.reading && s == &meta.sentence));
        self.caches.record_saved_entry(&meta);
        messages.push(Ok(format!("Mined: {}", meta.term)));
        let pos = self
            .entries
            .iter()
            .position(|e| e.created_at <= meta.created_at)
            .unwrap_or(self.entries.len());
        self.newly_mined.push(meta.clone());
        self.entries.insert(pos, meta);
        self.rebuild_known_tags();
    }

    fn handle_event(&mut self, event: BankEvent, messages: &mut Vec<Result<String, String>>) {
        match event {
            BankEvent::Saved { meta, request_id } => {
                self.handle_saved_event(meta, request_id, messages);
            }
            BankEvent::Failed {
                key,
                request_id,
                created_at,
                error,
            } => {
                self.channels.in_flight.remove(&key);
                self.clips.remove_pending(request_id);
                self.clips.remove_pending(created_at);
                messages.push(Err(format!("Failed to mine word: {error}")));
            }
            BankEvent::ClipboardCopied => {
                self.copying_screenshot = None;
            }
            BankEvent::ClipboardFailed(error) => {
                self.copying_screenshot = None;
                messages.push(Err(format!("Failed to copy screenshot: {error}")));
            }
        }
    }

    /// Processes finished saves and capture timeouts. Returns toast messages:
    /// `Ok(info)` or `Err(error)`.
    pub fn poll(&mut self) -> Vec<Result<String, String>> {
        // Fallback: save without a screenshot if the paint callback never ran.
        if let Some(request) = self.take_timed_out_request() {
            tracing::warn!("Mining bank: no video frame rendered, saving without screenshot");
            self.capture_handle().save(request, None);
        }

        let mut messages = Vec::new();
        self.clips.prune_pending_clips();
        while let Ok(event) = self.channels.event_rx.try_recv() {
            self.handle_event(event, &mut messages);
        }
        messages
    }

    fn is_pending_request_match(&self, request_or_created_at: i64) -> bool {
        self.channels
            .pending
            .lock()
            .ok()
            .and_then(|p| {
                p.as_ref().map(|r| {
                    r.request_id == request_or_created_at || r.created_at == request_or_created_at
                })
            })
            .unwrap_or(false)
    }

    fn has_unique_saved_timestamp(&self, created_at: i64) -> bool {
        let matching_in_mem = self
            .entries
            .iter()
            .filter(|e| e.created_at == created_at)
            .count();
        matching_in_mem == 1 && !self.is_pending_request_match(created_at)
    }

    fn persist_clip_for_key(
        &self,
        request_or_created_at: i64,
        clip_url: &str,
    ) -> anyhow::Result<Option<i64>> {
        let guard = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("bank database lock poisoned"))?;
        let db = guard
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("mining bank database is not available"))?;
        if let Some(entry_id) = self.clips.entry_id_for_request(request_or_created_at) {
            db.set_twitch_clip_url(entry_id, Some(clip_url))?;
            return Ok(Some(entry_id));
        }
        if let Some(entry_id) =
            db.set_twitch_clip_url_by_request_id(request_or_created_at, clip_url)?
        {
            return Ok(Some(entry_id));
        }
        if self.has_unique_saved_timestamp(request_or_created_at) {
            return db.set_twitch_clip_url_by_created_at(request_or_created_at, clip_url);
        }
        Ok(None)
    }

    /// Attaches a Twitch clip URL to a mined word identified by its unique `request_id`
    /// (or unambiguous `created_at` timestamp).
    /// Updates the persistent SQLite database first and updates in-memory state only after
    /// SQLite persistence succeeds. If the word is still being saved, the clip URL is queued
    /// and attached upon save completion.
    pub fn attach_twitch_clip(
        &mut self,
        request_or_created_at: i64,
        clip_url: &str,
    ) -> anyhow::Result<bool> {
        self.clips.prune_pending_clips();
        if let Some(id) = self.persist_clip_for_key(request_or_created_at, clip_url)? {
            self.clips.record_request_entry_id(RequestEntryLink {
                request_id: request_or_created_at,
                entry_id: id,
            });
            if let Some(entry) = self.entries.iter_mut().find(|e| e.id == id) {
                entry.twitch_clip_url = Some(clip_url.to_string());
            }
            return Ok(true);
        }
        self.clips
            .insert_pending_clip(request_or_created_at, clip_url.to_string());
        Ok(false)
    }

    /// Drains entries that were newly saved during recent `poll` updates.
    pub fn take_newly_mined(&mut self) -> Vec<BankEntryMeta> {
        std::mem::take(&mut self.newly_mined)
    }

    /// True while a mining request is waiting for a capture or being saved, or copying a screenshot.
    pub fn is_busy(&self) -> bool {
        !self.channels.in_flight.is_empty() || self.copying_screenshot.is_some()
    }

    pub fn delete(&mut self, id: i64) -> anyhow::Result<()> {
        if let Some(db) = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("lock poisoned"))?
            .as_ref()
        {
            db.delete(id)?;
        }
        self.entries.retain(|e| e.id != id);
        self.caches.remove_entry(id);
        self.card_heights.remove(&id);
        self.thumbnails.remove(&id);
        if self.enlarged.as_ref().is_some_and(|(eid, _)| *eid == id) {
            self.enlarged = None;
        }
        if self.copying_screenshot == Some(id) {
            self.copying_screenshot = None;
        }
        self.expanded_entries.remove(&id);
        self.rebuild_keys();
        Ok(())
    }

    /// Toggles the expanded state of an entry in compact mode.
    pub fn toggle_entry_expanded(&mut self, id: i64) {
        self.card_heights.remove(&id);
        if !self.expanded_entries.remove(&id) {
            self.expanded_entries.insert(id);
        }
    }

    /// Returns the (cached) renderable dictionary entry stored with a bank entry.
    #[cfg(test)]
    pub fn dict_entry(&mut self, entry: &BankEntryMeta) -> Option<Arc<TermEntry>> {
        self.dict_entry_with_pitch(entry, None)
    }

    /// Returns the (cached) renderable dictionary entry stored with a bank entry,
    /// enriching it with pitch accents from `pitch_db` if none were stored.
    #[cfg(test)]
    pub fn dict_entry_with_pitch(
        &mut self,
        entry: &BankEntryMeta,
        pitch_db: Option<&crate::dict::PitchDatabase>,
    ) -> Option<Arc<TermEntry>> {
        self.caches
            .dict_entries
            .entry(entry.id)
            .or_insert_with(|| parse_entry_with_pitch(entry, pitch_db))
            .clone()
    }

    /// Returns the pitch accent patterns for `entry`, using the stored definition JSON
    /// or falling back to `pitch_db`.
    #[cfg(test)]
    pub fn pitches_for_entry(
        &mut self,
        entry: &BankEntryMeta,
        pitch_db: Option<&crate::dict::PitchDatabase>,
    ) -> Vec<crate::dict::PitchAccent> {
        if let Some(de) = self.dict_entry_with_pitch(entry, pitch_db) {
            return de.pitches.clone();
        }
        let key = crate::dict::models::TermKey::new(&entry.term, &entry.reading);
        pitch_db
            .map(|pdb| pdb.get_pitches(&key))
            .unwrap_or_default()
    }

    fn persist_pitch_backfill(&self, updates: &[(i64, String)], rev: &str) -> bool {
        let Ok(guard) = self.db.lock() else {
            return true;
        };
        let Some(db) = guard.as_ref() else {
            return true;
        };
        if !updates.is_empty() {
            if let Err(e) = db.update_definition_jsons(updates) {
                tracing::warn!("Failed to persist backfilled pitch accents to bank.db: {e}");
                return false;
            }
        }
        if let Err(e) = db.set_meta_value(BankMetaKey::PitchBackfillRevision, rev) {
            tracing::warn!("Failed to persist pitch_backfill_revision to bank.db: {e}");
        }
        true
    }

    /// Backfills pitch accent patterns for all already-mined words in the bank using `pitch_db`,
    /// persisting updated `definition_json` values to SQLite. Returns the number of entries updated.
    pub fn backfill_pitches(&mut self, pitch_db: &crate::dict::PitchDatabase) -> usize {
        if self.entries.is_empty() {
            self.caches.dict_entries.clear();
            return 0;
        }
        let rev = compute_pitch_backfill_revision(&self.entries, pitch_db);
        if self.caches.last_pitch_backfill_revision.as_deref() == Some(rev.as_str()) {
            return 0;
        }
        let updates: Vec<(i64, String)> = self
            .entries
            .iter_mut()
            .filter_map(|entry| apply_pitch_to_entry(entry, pitch_db))
            .collect();
        if self.persist_pitch_backfill(&updates, &rev) {
            self.caches.last_pitch_backfill_revision = Some(rev);
        }
        self.caches.dict_entries.clear();
        self.card_heights.clear();
        updates.len()
    }

    /// Clears cached dictionary entries (e.g. when the pitch dictionary is removed or replaced).
    pub fn invalidate_dict_entries_cache(&mut self) {
        self.caches.dict_entries.clear();
        self.card_heights.clear();
    }

    /// Returns the cached `TermEntry` and fallback pitches for `entries[idx]` without cloning
    /// `BankEntryMeta` or locking `pitch_db_mutex` on steady-state cache hits.
    pub fn dict_entry_and_pitches_at(
        &mut self,
        idx: usize,
        pitch_db_mutex: &Mutex<Option<crate::dict::PitchDatabase>>,
    ) -> (Option<Arc<TermEntry>>, Vec<crate::dict::PitchAccent>) {
        let entry_id = self.entries[idx].id;
        if let Some(Some(cached)) = self.caches.dict_entries.get(&entry_id) {
            return (Some(Arc::clone(cached)), Vec::new());
        }
        let pitch_guard = pitch_db_mutex.lock().ok();
        let pitch_db = pitch_guard.as_ref().and_then(|g| g.as_ref());
        let entry = &self.entries[idx];
        let de = self
            .caches
            .dict_entries
            .entry(entry_id)
            .or_insert_with(|| parse_entry_with_pitch(entry, pitch_db))
            .clone();
        let fallback_pitches = if de.is_none() {
            let key = crate::dict::models::TermKey::new(&entry.term, &entry.reading);
            pitch_db
                .map(|pdb| pdb.get_pitches(&key))
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        (de, fallback_pitches)
    }

    /// Returns the pitch accent patterns for `entries[idx]` without cloning `BankEntryMeta`
    /// or locking `pitch_db_mutex` on steady-state cache hits.
    pub fn compact_pitches_at(
        &mut self,
        idx: usize,
        pitch_db_mutex: &Mutex<Option<crate::dict::PitchDatabase>>,
    ) -> Vec<crate::dict::PitchAccent> {
        let entry_id = self.entries[idx].id;
        if let Some(Some(cached)) = self.caches.dict_entries.get(&entry_id) {
            return cached.pitches.clone();
        }
        let (de, fallback) = self.dict_entry_and_pitches_at(idx, pitch_db_mutex);
        match de {
            Some(d) => d.pitches.clone(),
            None => fallback,
        }
    }

    /// Loads (and caches) the thumbnail texture for an entry by ID without borrowing `BankEntryMeta`.
    pub fn thumbnail_by_id(
        &mut self,
        ctx: &egui::Context,
        id: i64,
        has_screenshot: bool,
    ) -> Option<egui::TextureHandle> {
        if let Some(cached) = self.thumbnails.get(&id) {
            return cached.clone();
        }
        let texture = if has_screenshot {
            let bytes = self
                .db
                .lock()
                .ok()
                .and_then(|g| g.as_ref().and_then(|db| db.thumbnail(id).ok().flatten()));
            bytes.and_then(|b| load_texture(ctx, format!("bank_thumb_{id}"), &b))
        } else {
            None
        };
        self.thumbnails.insert(id, texture.clone());
        texture
    }

    /// Loads the full screenshot of an entry and shows it enlarged.
    pub fn enlarge(&mut self, ctx: &egui::Context, id: i64) {
        let bytes = self
            .db
            .lock()
            .ok()
            .and_then(|g| g.as_ref().and_then(|db| db.screenshot(id).ok().flatten()));
        self.enlarged = bytes
            .and_then(|b| load_texture(ctx, format!("bank_full_{id}"), &b))
            .map(|t| (id, t));
    }

    /// Returns the raw JPEG screenshot bytes for an entry, if available.
    pub fn screenshot_bytes(&self, id: i64) -> Option<Vec<u8>> {
        self.db
            .lock()
            .ok()
            .and_then(|g| g.as_ref().and_then(|db| db.screenshot(id).ok().flatten()))
    }

    /// Clone of the event sender for background tasks.
    pub fn event_sender(&self) -> Sender<BankEvent> {
        self.channels.event_tx.clone()
    }
}

fn parse_entry_with_pitch(
    entry: &BankEntryMeta,
    pitch_db: Option<&crate::dict::PitchDatabase>,
) -> Option<Arc<TermEntry>> {
    let mut parsed = entry_from_meta(entry)?;
    if parsed.pitches.is_empty() {
        if let Some(pdb) = pitch_db {
            let key = crate::dict::models::TermKey::new(&entry.term, &entry.reading);
            parsed.pitches = pdb.get_pitches(&key);
        }
    }
    Some(Arc::new(parsed))
}

fn compute_pitch_backfill_revision(
    entries: &[BankEntryMeta],
    pitch_db: &crate::dict::PitchDatabase,
) -> String {
    let max_id = entries.iter().map(|e| e.id).max().unwrap_or(0);
    format!(
        "{}|len={}|max_id={}",
        pitch_db.fingerprint(),
        entries.len(),
        max_id
    )
}

fn apply_pitch_to_entry(
    entry: &mut BankEntryMeta,
    pitch_db: &crate::dict::PitchDatabase,
) -> Option<(i64, String)> {
    let key = crate::dict::models::TermKey::new(&entry.term, &entry.reading);
    let pitches = pitch_db.get_pitches(&key);
    let mut parsed = entry_from_meta(entry)?;
    if parsed.pitches == pitches {
        return None;
    }
    parsed.pitches = pitches;
    let new_json = entry_to_json(&parsed);
    entry.definition_json = new_json.clone();
    Some((entry.id, new_json))
}

impl Default for BankState {
    fn default() -> Self {
        Self::new()
    }
}

/// Directory where the bank database is stored (~/.config/michadame/bank).
pub fn resolve_bank_directory() -> PathBuf {
    crate::dict::resolve_dict_directory()
        .parent()
        .map(|p| p.join("bank"))
        .unwrap_or_else(|| PathBuf::from("./bank"))
}

fn unix_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Returns `(tm_year, tm_yday)` in local time for the current instant (called once per UI frame).
pub fn current_local_day() -> Option<(i32, i32)> {
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as libc::time_t)
        .unwrap_or(0);
    let mut now_tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&now_secs, &mut now_tm).is_null() } {
        None
    } else {
        Some((now_tm.tm_year, now_tm.tm_yday))
    }
}

fn local_datetime_from_ms(ms: i64) -> Option<LocalDateTime> {
    let secs = (ms / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&secs, &mut tm).is_null() } {
        return None;
    }
    Some(LocalDateTime {
        year: tm.tm_year,
        month: tm.tm_mon,
        day: tm.tm_mday,
        yday: tm.tm_yday,
        hour: tm.tm_hour,
        minute: tm.tm_min,
    })
}

fn format_friendly_local_datetime(dt: LocalDateTime, today: Option<(i32, i32)>) -> String {
    if let Some((now_year, now_yday)) = today {
        if now_year == dt.year && now_yday == dt.yday {
            return format!("Today {:02}:{:02}", dt.hour, dt.minute);
        }
        if now_year == dt.year && now_yday == dt.yday + 1 {
            return format!("Yesterday {:02}:{:02}", dt.hour, dt.minute);
        }
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        dt.year + 1900,
        dt.month + 1,
        dt.day,
        dt.hour,
        dt.minute
    )
}

/// Formats a unix-millisecond timestamp using a single `localtime_r` call, displaying
/// `Today HH:MM` or `Yesterday HH:MM` when matching `today = Some((now_year, now_yday))`.
pub fn format_friendly_timestamp_with_day(ms: i64, today: Option<(i32, i32)>) -> String {
    local_datetime_from_ms(ms)
        .map(|dt| format_friendly_local_datetime(dt, today))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta_with_json(term: &str, reading: &str, definition_json: &str) -> BankEntryMeta {
        BankEntryMeta {
            id: 0,
            created_at: 0,
            term: term.into(),
            reading: reading.into(),
            definition_text: String::new(),
            definition_json: definition_json.into(),
            sentence: String::new(),
            word_range: (0, 0),
            has_screenshot: false,
            tag: None,
            twitch_clip_url: None,
        }
    }

    fn query_entry(term: &str, reading: &str, sequence: i64) -> TermEntry {
        TermEntry {
            term: term.into(),
            reading: reading.into(),
            definition_tags: None,
            rules: String::new(),
            score: 0.0,
            glossary: vec![],
            sequence,
            term_tags: None,
            inflection_reasons: vec![],
            frequency: None,
            pitches: vec![],
            custom_name_id: None,
            custom_tag: None,
        }
    }

    #[test]
    fn screenshot_is_capped_to_720p_with_small_thumbnail() {
        let (width, height) = (1920u32, 1080u32);
        let pixels = vec![128u8; (width * height * 4) as usize];
        let (full, thumb) = encode_screenshot(RawScreenshot {
            pixels,
            width,
            height,
        })
        .unwrap();
        let full = image::load_from_memory(&full).unwrap();
        assert_eq!((full.width(), full.height()), (1280, 720));
        let thumb = image::load_from_memory(&thumb).unwrap();
        assert_eq!((thumb.width(), thumb.height()), (320, 180));
    }

    #[test]
    fn small_screenshots_are_not_upscaled() {
        let (width, height) = (640u32, 480u32);
        let (full, thumb) = encode_screenshot(RawScreenshot {
            pixels: vec![0u8; (width * height * 4) as usize],
            width,
            height,
        })
        .unwrap();
        let full = image::load_from_memory(&full).unwrap();
        assert_eq!((full.width(), full.height()), (640, 480));
        let thumb = image::load_from_memory(&thumb).unwrap();
        assert_eq!((thumb.width(), thumb.height()), (240, 180));
    }

    #[test]
    fn entry_json_round_trip_keeps_tags_and_frequency_but_drops_examples() {
        let sense = serde_json::json!({
            "type": "structured-content",
            "content": [{
                "tag": "li",
                "data": { "content": "sense" },
                "content": [
                    { "tag": "ul", "data": { "content": "glossary" }, "content": [{ "tag": "li", "content": "hot" }] },
                    { "tag": "div", "data": { "content": "extra-info" }, "content": {
                        "tag": "div", "data": { "content": "example-sentence" }, "content": "今日は暑い。"
                    }},
                    { "tag": "div", "data": { "content": "example-sentence" }, "content": "暑いね。" }
                ]
            }]
        });
        let entry = TermEntry {
            term: "暑い".into(),
            reading: "あつい".into(),
            definition_tags: Some("adj-i".into()),
            rules: "adj-i".into(),
            score: 3.0,
            glossary: vec![crate::dict::GlossaryEntry::Structured(sense)],
            sequence: 42,
            term_tags: Some("P".into()),
            inflection_reasons: vec!["past".into()],
            frequency: Some(crate::dict::TermFrequency {
                dictionary: "Jiten".into(),
                rank: 1234,
                display_value: Some("1234㋕".into()),
            }),
            pitches: vec![crate::dict::PitchAccent {
                reading: "あつい".into(),
                pattern: crate::dict::PitchPattern::Downstep(2),
                nasal: vec![],
                devoice: vec![],
                tags: vec![],
            }],
            custom_name_id: None,
            custom_tag: None,
        };
        let json = entry_to_json(&entry);
        assert!(!json.contains("example-sentence"));
        assert!(json.contains("hot"));

        let parsed = entry_from_meta(&meta_with_json("x", "y", &json)).unwrap();
        assert_eq!(parsed.term, "暑い");
        assert_eq!(parsed.reading, "あつい");
        assert_eq!(parsed.definition_tags.as_deref(), Some("adj-i"));
        assert_eq!(parsed.inflection_reasons, vec!["past".to_string()]);
        assert_eq!(parsed.frequency, entry.frequency);
        assert_eq!(parsed.pitches, entry.pitches);
        assert_eq!(crate::dict::render::glossary_plain_text(&parsed), "hot");
    }

    #[test]
    fn entries_from_older_format_still_parse() {
        let old = r#"{"definition_tags":"n","term_tags":null,"inflection_reasons":[],"glossary":["cat"]}"#;
        let parsed = entry_from_meta(&meta_with_json("猫", "ねこ", old)).unwrap();
        assert_eq!(parsed.term, "猫");
        assert_eq!(parsed.reading, "ねこ");
        assert!(parsed.frequency.is_none());
        assert!(parsed.pitches.is_empty());
        assert_eq!(crate::dict::render::glossary_plain_text(&parsed), "cat");
    }

    #[test]
    fn mining_flow_saves_and_marks_entry_as_mined() {
        let mut bank =
            BankState::with_database(Some(BankDatabase::open_in_memory().unwrap()), None);
        let entry = TermEntry {
            term: "暑い".into(),
            reading: "あつい".into(),
            definition_tags: None,
            rules: String::new(),
            score: 0.0,
            glossary: vec![crate::dict::GlossaryEntry::Text("hot".into())],
            sequence: 1,
            term_tags: None,
            inflection_reasons: vec![],
            frequency: None,
            pitches: vec![],
            custom_name_id: None,
            custom_tag: None,
        };
        let text = "おはよう。今日は暑いね。";
        let request = MineRequest::from_lookup(&entry, text, (8, 10), bank.mining_tag());
        assert_eq!(request.sentence, "今日は暑いね。");
        assert!(bank.request_mine(request.clone()));
        assert_eq!(bank.status(&entry, "今日は暑いね。"), MineStatus::Pending);
        assert!(
            !bank.request_mine(request),
            "duplicates are rejected while in flight"
        );

        let handle = bank.capture_handle();
        assert!(handle.has_pending());
        assert!(bank.has_pending());
        let req = handle.take_pending().unwrap();
        assert!(!handle.has_pending());
        assert!(!bank.has_pending());
        handle.save(req, Some((vec![255u8; 64 * 48 * 4], 64, 48)));

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut messages = Vec::new();
        while messages.is_empty() && Instant::now() < deadline {
            messages = bank.poll();
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(messages, vec![Ok("Mined: 暑い".to_string())]);
        assert_eq!(bank.entries.len(), 1);
        assert!(bank.entries[0].has_screenshot);
        assert_eq!(bank.entries[0].definition_text, "hot");
        assert_eq!(bank.status(&entry, "今日は暑いね。"), MineStatus::Mined);
        assert_eq!(bank.entries[0].tag, None);

        let id = bank.entries[0].id;
        bank.delete(id).unwrap();
        assert!(bank.entries.is_empty());
        assert_eq!(bank.status(&entry, "今日は暑いね。"), MineStatus::Available);
    }

    fn mine_and_wait(bank: &mut BankState, term: &str, sentence: &str) -> i64 {
        let entry = TermEntry {
            term: term.into(),
            reading: "よみ".into(),
            definition_tags: None,
            rules: String::new(),
            score: 0.0,
            glossary: vec![crate::dict::GlossaryEntry::Text("meaning".into())],
            sequence: 1,
            term_tags: None,
            inflection_reasons: vec![],
            frequency: None,
            pitches: vec![],
            custom_name_id: None,
            custom_tag: None,
        };
        let len = term.chars().count();
        let request = MineRequest::from_lookup(&entry, sentence, (0, len), bank.mining_tag());
        assert!(bank.request_mine(request));
        let handle = bank.capture_handle();
        handle.save(handle.take_pending().unwrap(), None);
        let deadline = Instant::now() + Duration::from_secs(10);
        while bank.is_busy() && Instant::now() < deadline {
            bank.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        bank.entries.iter().find(|e| e.term == term).unwrap().id
    }

    #[test]
    fn mined_words_get_current_tag_with_canonical_casing() {
        let mut bank =
            BankState::with_database(Some(BankDatabase::open_in_memory().unwrap()), None);
        bank.current_tag = "  Final Fantasy 7 ".into();
        let a = mine_and_wait(&mut bank, "猫", "猫だ。");
        assert_eq!(bank.known_tags, vec!["Final Fantasy 7"]);

        // A differently-capitalized tag reuses the existing spelling.
        bank.current_tag = "final fantasy 7".into();
        let b = mine_and_wait(&mut bank, "犬", "犬だ。");
        // A brand new tag is stored as typed.
        bank.current_tag = "final fantasy 8".into();
        let c = mine_and_wait(&mut bank, "鳥", "鳥だ。");
        bank.current_tag.clear();
        let d = mine_and_wait(&mut bank, "魚", "魚だ。");

        let tag_of = |bank: &BankState, id| {
            bank.entries
                .iter()
                .find(|e| e.id == id)
                .unwrap()
                .tag
                .clone()
        };
        assert_eq!(tag_of(&bank, a).as_deref(), Some("Final Fantasy 7"));
        assert_eq!(tag_of(&bank, b).as_deref(), Some("Final Fantasy 7"));
        assert_eq!(tag_of(&bank, c).as_deref(), Some("final fantasy 8"));
        assert_eq!(tag_of(&bank, d), None);
        assert_eq!(bank.known_tags, vec!["final fantasy 8", "Final Fantasy 7"]);

        // Filtering by a partial tag shows matching words, most recent first.
        bank.filter_tag = "Final Fantasy".into();
        let visible: Vec<i64> = bank
            .visible_indices()
            .iter()
            .map(|&i| bank.entries[i].id)
            .collect();
        assert_eq!(visible, vec![c, b, a]);
        bank.filter_tag = "fantasy 8".into();
        let visible: Vec<i64> = bank
            .visible_indices()
            .iter()
            .map(|&i| bank.entries[i].id)
            .collect();
        assert_eq!(visible, vec![c]);
        bank.filter_tag.clear();
        assert_eq!(bank.visible_indices().len(), 4);

        // Editing tags: canonicalize, add, and remove.
        assert_eq!(
            bank.set_tag(d, "FINAL FANTASY 7").unwrap().as_deref(),
            Some("Final Fantasy 7")
        );
        assert_eq!(bank.set_tag(c, "  ").unwrap(), None);
        assert_eq!(tag_of(&bank, c), None);
        assert_eq!(bank.known_tags, vec!["Final Fantasy 7"]);
        let reloaded = bank
            .db
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .list_meta()
            .unwrap();
        assert_eq!(
            reloaded.iter().find(|e| e.id == d).unwrap().tag.as_deref(),
            Some("Final Fantasy 7")
        );
    }

    #[test]
    fn is_entry_mined_identifies_specific_mined_definitions() {
        let mut bank =
            BankState::with_database(Some(BankDatabase::open_in_memory().unwrap()), None);
        let entry1 = TermEntry {
            term: "熱い".into(),
            reading: "あつい".into(),
            definition_tags: None,
            rules: String::new(),
            score: 0.0,
            glossary: vec![crate::dict::GlossaryEntry::Text("hot to touch".into())],
            sequence: 101,
            term_tags: None,
            inflection_reasons: vec![],
            frequency: None,
            pitches: vec![],
            custom_name_id: None,
            custom_tag: None,
        };
        let request = MineRequest::from_lookup(&entry1, "お茶が熱い。", (3, 5), bank.mining_tag());
        assert!(bank.request_mine(request));
        let handle = bank.capture_handle();
        handle.save(handle.take_pending().unwrap(), None);
        let deadline = Instant::now() + Duration::from_secs(10);
        while bank.is_busy() && Instant::now() < deadline {
            bank.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        let id = bank.entries.iter().find(|e| e.term == "熱い").unwrap().id;

        // Exact match with sequence 101
        assert!(bank.is_entry_mined(&query_entry("熱い", "あつい", 101)));
        // Different sequence (e.g. another definition of the same word) does not match
        assert!(!bank.is_entry_mined(&query_entry("熱い", "あつい", 102)));
        // Different headword does not match
        assert!(!bank.is_entry_mined(&query_entry("厚い", "あつい", 101)));
        assert!(!bank.is_entry_mined(&query_entry("暑い", "あつい", 101)));

        // When looked up in another sentence, status() for the sentence is Available, but is_entry_mined is true!
        assert_eq!(bank.status(&entry1, "別の文。"), MineStatus::Available);
        assert!(bank.is_entry_mined(&query_entry("熱い", "あつい", 101)));

        // Delete entry clears is_entry_mined
        bank.delete(id).unwrap();
        assert!(!bank.is_entry_mined(&query_entry("熱い", "あつい", 101)));

        // Test fallback when sequence is 0
        let entry_zero = TermEntry {
            term: "林檎".into(),
            reading: "りんご".into(),
            definition_tags: None,
            rules: String::new(),
            score: 0.0,
            glossary: vec![crate::dict::GlossaryEntry::Text("apple".into())],
            sequence: 0,
            term_tags: None,
            inflection_reasons: vec![],
            frequency: None,
            pitches: vec![],
            custom_name_id: None,
            custom_tag: None,
        };
        let req = MineRequest::from_lookup(&entry_zero, "林檎を食べた。", (0, 2), None);
        assert!(bank.request_mine(req));
        let handle = bank.capture_handle();
        handle.save(handle.take_pending().unwrap(), None);
        let deadline = Instant::now() + Duration::from_secs(10);
        while bank.is_busy() && Instant::now() < deadline {
            bank.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        // sequence 0 matches when sequence is 0
        assert!(bank.is_entry_mined(&query_entry("林檎", "りんご", 0)));
        // sequence 0 in bank also matches if queried with non-zero sequence as fallback
        assert!(bank.is_entry_mined(&query_entry("林檎", "りんご", 999)));
        // different reading does not match
        assert!(!bank.is_entry_mined(&query_entry("林檎", "みかん", 0)));
    }

    #[test]
    fn test_clipboard_copy_events_and_screenshot_bytes() {
        let mut bank = BankState::new();
        let entry = TermEntry {
            term: "本".into(),
            reading: "ほん".into(),
            definition_tags: None,
            rules: String::new(),
            score: 0.0,
            glossary: vec![crate::dict::GlossaryEntry::Text("book".into())],
            sequence: 42,
            term_tags: None,
            inflection_reasons: vec![],
            frequency: None,
            pitches: vec![],
            custom_name_id: None,
            custom_tag: None,
        };
        let req = MineRequest::from_lookup(&entry, "本を読む。", (0, 1), None);
        assert!(bank.request_mine(req));
        let handle = bank.capture_handle();
        // Save with a fake screenshot (10x10 raw RGBA)
        let pixels = vec![255; 10 * 10 * 4];
        handle.save(handle.take_pending().unwrap(), Some((pixels, 10, 10)));

        let deadline = Instant::now() + Duration::from_secs(10);
        while bank.is_busy() && Instant::now() < deadline {
            bank.poll();
            std::thread::sleep(Duration::from_millis(5));
        }

        let mined = bank.entries.iter().find(|e| e.term == "本").unwrap();
        let id = mined.id;
        assert!(mined.has_screenshot);

        // Verify screenshot_bytes returns Some JPEG data
        let bytes = bank.screenshot_bytes(id).expect("screenshot should exist");
        assert!(!bytes.is_empty());

        // Verify copying_screenshot tracking and is_busy()
        bank.copying_screenshot = Some(id);
        assert!(bank.is_busy());

        // Test BankEvent::ClipboardCopied: silently clears copying_screenshot
        let tx = bank.event_sender();
        tx.send(BankEvent::ClipboardCopied).unwrap();
        let msgs = bank.poll();
        assert_eq!(bank.copying_screenshot, None);
        assert!(msgs.is_empty(), "success should produce no notification");
        assert!(!bank.is_busy());

        // Test BankEvent::ClipboardFailed: clears copying_screenshot and produces error toast
        bank.copying_screenshot = Some(id);
        tx.send(BankEvent::ClipboardFailed("test error".into()))
            .unwrap();
        let msgs = bank.poll();
        assert_eq!(bank.copying_screenshot, None);
        assert_eq!(msgs.len(), 1);
        assert!(msgs[0].is_err());
        assert_eq!(
            msgs[0].as_ref().unwrap_err(),
            "Failed to copy screenshot: test error"
        );

        // Test delete clears copying_screenshot if matching
        bank.copying_screenshot = Some(id);
        bank.delete(id).unwrap();
        assert_eq!(bank.copying_screenshot, None);
    }

    #[test]
    fn test_compact_mode_toggle_and_expansion() {
        let mut bank = BankState::new();
        assert!(!bank.compact_mode);
        assert!(bank.expanded_entries.is_empty());

        // Toggle entry expansion
        bank.toggle_entry_expanded(10);
        assert!(bank.expanded_entries.contains(&10));
        bank.toggle_entry_expanded(20);
        assert!(bank.expanded_entries.contains(&10));
        assert!(bank.expanded_entries.contains(&20));

        // Toggle again collapses
        bank.toggle_entry_expanded(10);
        assert!(!bank.expanded_entries.contains(&10));
        assert!(bank.expanded_entries.contains(&20));

        // Delete cleans up expanded_entries
        bank.delete(20).unwrap();
        assert!(!bank.expanded_entries.contains(&20));
    }

    #[test]
    fn test_attach_twitch_clip_existing_and_pending() {
        let mut bank = BankState::new();

        // 1. Attach to existing entry
        let req1_id = next_mine_request_id();
        let req = MineRequest {
            request_id: req1_id,
            created_at: 10_000,
            term: "猫".into(),
            reading: "ねこ".into(),
            definition_text: "cat".into(),
            definition_json: "[]".into(),
            sentence: "猫がいる".into(),
            word_range: (0, 1),
            source_text: "猫がいる".into(),
            tag: None,
            requested_at: Instant::now(),
        };
        bank.capture_handle().save(req, None);
        while bank.entries.is_empty() {
            let _ = bank.poll();
            std::thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(bank.entries[0].twitch_clip_url, None);
        bank.attach_twitch_clip(req1_id, "https://clips.twitch.tv/NekoClip")
            .unwrap();
        assert_eq!(
            bank.entries[0].twitch_clip_url.as_deref(),
            Some("https://clips.twitch.tv/NekoClip")
        );

        // 2. Attach before save completes (pending queue)
        let req2_id = next_mine_request_id();
        let req2 = MineRequest {
            request_id: req2_id,
            created_at: 20_000,
            term: "犬".into(),
            reading: "いぬ".into(),
            definition_text: "dog".into(),
            definition_json: "[]".into(),
            sentence: "犬がいる".into(),
            word_range: (0, 1),
            source_text: "犬がいる".into(),
            tag: None,
            requested_at: Instant::now(),
        };
        // Queue clip first
        bank.attach_twitch_clip(req2_id, "https://clips.twitch.tv/InuClip")
            .unwrap();
        // Now save entry
        bank.capture_handle().save(req2, None);
        while bank.entries.len() < 2 {
            let _ = bank.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        let inu = bank.entries.iter().find(|e| e.term == "犬").unwrap();
        assert_eq!(
            inu.twitch_clip_url.as_deref(),
            Some("https://clips.twitch.tv/InuClip")
        );
    }

    #[test]
    fn test_f30_identical_timestamp_requests_and_db_failure_handling() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("f30_bank.db");
        let mut bank = BankState::with_database(Some(BankDatabase::open(&db_path).unwrap()), None);

        let same_ts = 50_000;
        let req_a_id = next_mine_request_id();
        let req_b_id = next_mine_request_id();
        let req_c_id = next_mine_request_id();
        let req_d_id = next_mine_request_id();

        let make_req = |request_id: i64, term: &str| MineRequest {
            request_id,
            created_at: same_ts,
            term: term.into(),
            reading: "よみ".into(),
            definition_text: "meaning".into(),
            definition_json: "[]".into(),
            sentence: format!("{term}の文"),
            word_range: (0, term.chars().count()),
            source_text: format!("{term}の文"),
            tag: None,
            requested_at: Instant::now(),
        };

        // Order 1: Save A and B with identical timestamp first, then attach clips in reverse order (B then A)
        bank.capture_handle().save(make_req(req_a_id, "猫"), None);
        bank.capture_handle().save(make_req(req_b_id, "犬"), None);
        while bank.entries.len() < 2 {
            let _ = bank.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(bank
            .attach_twitch_clip(req_b_id, "https://clips.twitch.tv/ClipB")
            .unwrap());
        assert!(bank
            .attach_twitch_clip(req_a_id, "https://clips.twitch.tv/ClipA")
            .unwrap());

        // Order 2: Queue clips for C and D (identical timestamp) first, then complete saves in reverse order (D then C)
        assert!(!bank
            .attach_twitch_clip(req_c_id, "https://clips.twitch.tv/ClipC")
            .unwrap());
        assert!(!bank
            .attach_twitch_clip(req_d_id, "https://clips.twitch.tv/ClipD")
            .unwrap());
        bank.capture_handle().save(make_req(req_d_id, "鳥"), None);
        bank.capture_handle().save(make_req(req_c_id, "魚"), None);
        while bank.entries.len() < 4 {
            let _ = bank.poll();
            std::thread::sleep(Duration::from_millis(5));
        }

        // Verify all 4 entries in memory and after reopening from disk
        let reopened = BankDatabase::open(&db_path).unwrap().list_meta().unwrap();
        for list in [&bank.entries, &reopened] {
            let clip_for = |term: &str| {
                list.iter()
                    .find(|e| e.term == term)
                    .unwrap()
                    .twitch_clip_url
                    .as_deref()
            };
            assert_eq!(clip_for("猫"), Some("https://clips.twitch.tv/ClipA"));
            assert_eq!(clip_for("犬"), Some("https://clips.twitch.tv/ClipB"));
            assert_eq!(clip_for("魚"), Some("https://clips.twitch.tv/ClipC"));
            assert_eq!(clip_for("鳥"), Some("https://clips.twitch.tv/ClipD"));
        }

        // Inject DB failure (drop DB handle) and ensure UI/in-memory state does NOT falsely claim persistence
        let req_e_id = next_mine_request_id();
        bank.capture_handle().save(make_req(req_e_id, "馬"), None);
        while bank.entries.len() < 5 {
            let _ = bank.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        *bank.db.lock().unwrap() = None;
        let err = bank
            .attach_twitch_clip(req_e_id, "https://clips.twitch.tv/ShouldNotPersist")
            .expect_err("attach_twitch_clip must fail when DB persistence fails");
        assert!(err.to_string().contains("not available"));
        let uma = bank.entries.iter().find(|e| e.term == "馬").unwrap();
        assert_eq!(
            uma.twitch_clip_url, None,
            "in-memory entry must not claim persistence when DB update failed"
        );
    }

    #[test]
    fn test_backfill_pitches_updates_existing_mined_words() {
        let mut bank = BankState::new();
        let entry = TermEntry {
            term: "橋".into(),
            reading: "はし".into(),
            definition_tags: Some("n".into()),
            rules: String::new(),
            score: 0.0,
            glossary: vec![crate::dict::GlossaryEntry::Text("bridge".into())],
            sequence: 10,
            term_tags: None,
            inflection_reasons: vec![],
            frequency: None,
            pitches: vec![],
            custom_name_id: None,
            custom_tag: None,
        };
        let req = MineRequest::from_lookup(&entry, "橋を渡る。", (0, 1), None);
        assert!(bank.request_mine(req));
        let handle = bank.capture_handle();
        handle.save(handle.take_pending().unwrap(), None);
        let deadline = Instant::now() + Duration::from_secs(10);
        while bank.is_busy() && Instant::now() < deadline {
            bank.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(bank.entries.len(), 1);
        let before = bank.dict_entry(&bank.entries[0].clone()).unwrap();
        assert!(before.pitches.is_empty());

        let dir = tempfile::tempdir().unwrap();
        let pitch_db_path = dir.path().join("pitch_backfill.db");
        let pitch_db = crate::dict::PitchDatabase::open_or_create(&pitch_db_path).unwrap();
        let pitches_json = serde_json::to_string(&vec![crate::dict::PitchAccent {
            reading: "はし".to_string(),
            pattern: crate::dict::PitchPattern::Downstep(2),
            nasal: vec![],
            devoice: vec![],
            tags: vec![],
        }])
        .unwrap();
        pitch_db
            .conn
            .execute(
                "INSERT INTO pitches (term, reading, reading_hira, pitches_json) VALUES ('橋', 'はし', 'はし', ?1)",
                [pitches_json],
            )
            .unwrap();

        let updated = bank.backfill_pitches(&pitch_db);
        assert_eq!(updated, 1);

        let after = bank.dict_entry(&bank.entries[0].clone()).unwrap();
        assert_eq!(after.pitches.len(), 1);
        assert_eq!(
            after.pitches[0].pattern,
            crate::dict::PitchPattern::Downstep(2)
        );

        // Verify persisted in SQLite database too
        let reloaded = bank
            .db
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .list_meta()
            .unwrap();
        let reloaded_entry = entry_from_meta(&reloaded[0]).unwrap();
        assert_eq!(reloaded_entry.pitches.len(), 1);
        assert_eq!(
            reloaded_entry.pitches[0].pattern,
            crate::dict::PitchPattern::Downstep(2)
        );
    }

    #[test]
    fn test_pitches_for_entry_caches_pitchless_words_without_requerying_sqlite() {
        let mut bank = BankState::new();
        let entry = TermEntry {
            term: "未知語".into(),
            reading: "みちご".into(),
            definition_tags: Some("n".into()),
            rules: String::new(),
            score: 0.0,
            glossary: vec![crate::dict::GlossaryEntry::Text("unknown word".into())],
            sequence: 500,
            term_tags: None,
            inflection_reasons: vec![],
            frequency: None,
            pitches: vec![],
            custom_name_id: None,
            custom_tag: None,
        };
        let req = MineRequest::from_lookup(&entry, "未知語だ。", (0, 3), None);
        assert!(bank.request_mine(req));
        let handle = bank.capture_handle();
        handle.save(handle.take_pending().unwrap(), None);
        let deadline = Instant::now() + Duration::from_secs(10);
        while bank.is_busy() && Instant::now() < deadline {
            bank.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        let mined_meta = bank.entries[0].clone();

        let dir = tempfile::tempdir().unwrap();
        let pitch_db_path = dir.path().join("pitchless_cache.db");
        let pitch_db = crate::dict::PitchDatabase::open_or_create(&pitch_db_path).unwrap();

        // First call caches the pitchless parsed TermEntry (`pitches: vec![]`).
        assert!(bank
            .pitches_for_entry(&mined_meta, Some(&pitch_db))
            .is_empty());

        // Insert a pitch behind BankState's back; without cache invalidation, `pitches_for_entry`
        // must return the cached empty Vec rather than falling through to SQLite every frame.
        let pitches_json = serde_json::to_string(&vec![crate::dict::PitchAccent {
            reading: "みちご".to_string(),
            pattern: crate::dict::PitchPattern::Downstep(0),
            nasal: vec![],
            devoice: vec![],
            tags: vec![],
        }])
        .unwrap();
        pitch_db
            .conn
            .execute(
                "INSERT INTO pitches (term, reading, reading_hira, pitches_json) VALUES ('未知語', 'みちご', 'みちご', ?1)",
                [pitches_json],
            )
            .unwrap();

        assert!(
            bank.pitches_for_entry(&mined_meta, Some(&pitch_db))
                .is_empty(),
            "pitchless cached entry must not re-query SQLite on subsequent frames"
        );

        // Once invalidated, the new pitch is picked up.
        bank.invalidate_dict_entries_cache();
        let refreshed = bank.pitches_for_entry(&mined_meta, Some(&pitch_db));
        assert_eq!(refreshed.len(), 1);
        assert_eq!(refreshed[0].pattern, crate::dict::PitchPattern::Downstep(0));
    }

    #[test]
    fn test_backfill_pitches_skips_when_revision_matches_and_reruns_on_change() {
        let dir = tempfile::tempdir().unwrap();
        let bank_db_path = dir.path().join("bank_rev.db");
        let pitch_db_path = dir.path().join("pitch_rev.db");

        let mut bank =
            BankState::with_database(Some(BankDatabase::open(&bank_db_path).unwrap()), None);
        let id1 = mine_and_wait(&mut bank, "橋", "橋を渡る。");

        let pitch_db = crate::dict::PitchDatabase::open_or_create(&pitch_db_path).unwrap();
        pitch_db
            .conn
            .execute(
                "INSERT INTO metadata (key, value) VALUES ('title', 'Kanjium'), ('revision', 'v1')",
                [],
            )
            .unwrap();
        let bridge_pitch = serde_json::to_string(&vec![crate::dict::PitchAccent {
            reading: "よみ".to_string(),
            pattern: crate::dict::PitchPattern::Downstep(2),
            nasal: vec![],
            devoice: vec![],
            tags: vec![],
        }])
        .unwrap();
        pitch_db
            .conn
            .execute(
                "INSERT INTO pitches (term, reading, reading_hira, pitches_json) VALUES ('橋', 'よみ', 'よみ', ?1)",
                [&bridge_pitch],
            )
            .unwrap();

        assert_eq!(bank.backfill_pitches(&pitch_db), 1);
        // Immediate repeat call is a no-op via revision match.
        assert_eq!(bank.backfill_pitches(&pitch_db), 0);

        // Reload BankState from disk: `pitch_backfill_revision` was persisted in `bank_metadata`.
        drop(bank);
        let mut reloaded =
            BankState::with_database(Some(BankDatabase::open(&bank_db_path).unwrap()), None);
        // Strip pitches in memory only: if `backfill_pitches` short-circuits on the persisted
        // revision, it won't touch `entries[0].definition_json` and will return 0.
        reloaded.entries[0].definition_json =
            r#"{"term":"橋","reading":"よみ","sequence":1,"pitches":[],"glossary":["meaning"]}"#
                .to_string();
        assert_eq!(reloaded.backfill_pitches(&pitch_db), 0);

        // Mining a new word changes (entries.len(), max_id), triggering backfill again.
        let _id2 = mine_and_wait(&mut reloaded, "雨", "雨が降る。");
        let _ = id1;
        assert_eq!(reloaded.backfill_pitches(&pitch_db), 1);

        // Updating the pitch dictionary revision changes `pitch_db.fingerprint()`, triggering backfill.
        pitch_db
            .conn
            .execute(
                "INSERT OR REPLACE INTO metadata (key, value) VALUES ('revision', 'v2')",
                [],
            )
            .unwrap();
        reloaded
            .entries
            .iter_mut()
            .find(|e| e.term == "橋")
            .unwrap()
            .definition_json =
            r#"{"term":"橋","reading":"よみ","sequence":1,"pitches":[],"glossary":["meaning"]}"#
                .to_string();
        assert_eq!(reloaded.backfill_pitches(&pitch_db), 1);
    }

    #[test]
    fn test_entry_sequences_backfilled_on_load_and_used_by_rebuild_keys() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("seq_backfill.db");
        {
            let db = BankDatabase::open(&db_path).unwrap();
            db.insert(&NewBankEntry {
                request_id: Some(1),
                created_at: 1_000,
                term: "猫".into(),
                reading: "ねこ".into(),
                definition_text: "cat".into(),
                definition_json: r#"{"sequence":777,"glossary":["cat"]}"#.into(),
                sentence: "猫がいる。".into(),
                word_range: (0, 1),
                source_text: "猫がいる。".into(),
                screenshot: None,
                thumbnail: None,
                tag: None,
                twitch_clip_url: None,
            })
            .unwrap();
            db.insert(&NewBankEntry {
                request_id: Some(2),
                created_at: 2_000,
                term: "犬".into(),
                reading: "いぬ".into(),
                definition_text: "dog".into(),
                definition_json: r#"{"sequence":888,"glossary":["dog"]}"#.into(),
                sentence: "犬がいる。".into(),
                word_range: (0, 1),
                source_text: "犬がいる。".into(),
                screenshot: None,
                thumbnail: None,
                tag: None,
                twitch_clip_url: None,
            })
            .unwrap();
        }
        // Simulate legacy migrated rows where `sequence` was NULL.
        {
            let raw = rusqlite::Connection::open(&db_path).unwrap();
            raw.execute("UPDATE mined_words SET sequence = NULL", [])
                .unwrap();
        }

        let mut bank = BankState::with_database(Some(BankDatabase::open(&db_path).unwrap()), None);
        assert!(bank.is_entry_mined(&query_entry("猫", "ねこ", 777)));
        assert!(bank.is_entry_mined(&query_entry("犬", "いぬ", 888)));

        // Verify `with_database` persisted the backfilled sequences back into SQLite.
        let persisted_seqs = bank
            .db
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .list_meta_with_sequences()
            .unwrap();
        for (meta, seq) in &persisted_seqs {
            if meta.term == "猫" {
                assert_eq!(*seq, Some(777));
            } else if meta.term == "犬" {
                assert_eq!(*seq, Some(888));
            }
        }

        // Clobber in-memory `definition_json` on 猫, then delete 犬 (which calls `rebuild_keys()`):
        // `rebuild_keys()` must rely on `entry_sequences` rather than re-parsing `definition_json`.
        let neko_id = bank.entries.iter().find(|e| e.term == "猫").unwrap().id;
        let inu_id = bank.entries.iter().find(|e| e.term == "犬").unwrap().id;
        bank.entries
            .iter_mut()
            .find(|e| e.id == neko_id)
            .unwrap()
            .definition_json = "not valid json".into();

        bank.delete(inu_id).unwrap();
        assert!(!bank.is_entry_mined(&query_entry("犬", "いぬ", 888)));
        assert!(bank.is_entry_mined(&query_entry("猫", "ねこ", 777)));
    }

    #[test]
    fn test_visible_indices_cached_prelowercased_tags_and_date_cache() {
        let mut bank =
            BankState::with_database(Some(BankDatabase::open_in_memory().unwrap()), None);
        bank.current_tag = "Xenogears".into();
        let a = mine_and_wait(&mut bank, "機神", "機神だ。");
        bank.current_tag = "Grandia".into();
        let b = mine_and_wait(&mut bank, "冒険", "冒険だ。");

        bank.filter_tag = "xeno".into();
        let first = bank.visible_indices_cached();
        assert_eq!(first.len(), 1);
        assert_eq!(bank.entries[first[0]].id, a);
        assert_eq!(bank.caches.visible_cache_misses, 1);

        // Repeated calls with unchanged revision & filter hit the cache without recomputing.
        let second = bank.visible_indices_cached();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(bank.caches.visible_cache_misses, 1);

        // Updating a tag updates `entry_tags_lower`, invalidates `visible_cache`, and clears `card_heights`.
        bank.prepare_card_heights(200);
        bank.card_heights.insert(a, 180.0);
        bank.card_heights.insert(b, 195.0);
        bank.set_tag(b, "Xenoblade").unwrap();
        assert!(!bank.card_heights.contains_key(&b));
        let third = bank.visible_indices_cached();
        assert_eq!(third.len(), 2);
        assert_eq!(bank.caches.visible_cache_misses, 2);

        // Width bucket or compact_mode change invalidates `card_heights`.
        bank.prepare_card_heights(200);
        assert!(bank.card_heights.contains_key(&a));
        bank.prepare_card_heights(240);
        assert!(bank.card_heights.is_empty());

        // Cached friendly date reuses the same Arc<str> within a calendar day and invalidates on day rollover.
        let day1 = Some((126, 100));
        let date_key = EntryDateKey {
            entry_id: a,
            created_at: 1_700_000_000_000,
        };
        let d1 = bank.formatted_friendly_date(date_key, day1);
        let d2 = bank.formatted_friendly_date(date_key, day1);
        assert!(Arc::ptr_eq(&d1, &d2));
        let day2 = Some((126, 101));
        let d3 = bank.formatted_friendly_date(date_key, day2);
        assert!(!Arc::ptr_eq(&d1, &d3));
        assert_eq!(&*d1, &*d3);
    }

    #[test]
    fn test_format_friendly_local_datetime_today_yesterday_and_older() {
        let dt = LocalDateTime {
            year: 126,
            month: 4,
            day: 15,
            yday: 134,
            hour: 9,
            minute: 5,
        };
        assert_eq!(
            format_friendly_local_datetime(dt, Some((126, 134))),
            "Today 09:05"
        );
        assert_eq!(
            format_friendly_local_datetime(dt, Some((126, 135))),
            "Yesterday 09:05"
        );
        assert_eq!(
            format_friendly_local_datetime(dt, Some((126, 136))),
            "2026-05-15 09:05"
        );
        assert_eq!(format_friendly_local_datetime(dt, None), "2026-05-15 09:05");
    }

    #[test]
    fn test_build_new_custom_name_trims_and_canonicalizes_tag() {
        let known = vec!["Final Fantasy 7".to_string()];
        let input = CustomNameInput {
            kanji: " 田中 ".into(),
            furigana: " たなか ".into(),
            source_tag: Some(" final fantasy 7 ".into()),
            notes: Some("   ".into()),
        };
        let built = build_new_custom_name(&input, &known, 42_000);
        assert_eq!(built.created_at, 42_000);
        assert_eq!(built.kanji, "田中");
        assert_eq!(built.furigana, "たなか");
        assert_eq!(built.source_tag.as_deref(), Some("Final Fantasy 7"));
        assert_eq!(built.notes, None);
    }
}
