use super::database::{contains_kanji, hiragana_to_katakana, katakana_to_hiragana};
use super::models::{DictEvent, DictMetadata, PitchAccent, PitchPattern, TermKey};
use anyhow::{Context, Result};
use crossbeam_channel::Sender;
use rusqlite::{params, Connection};
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

static PITCH_DB_GENERATION: AtomicU64 = AtomicU64::new(1);

const KANA_DAKUTEN_PAIRS: &[(char, char)] = &[
    ('ゔ', 'う'),
    ('が', 'か'),
    ('ぎ', 'き'),
    ('ぐ', 'く'),
    ('げ', 'け'),
    ('ご', 'こ'),
    ('ざ', 'さ'),
    ('じ', 'し'),
    ('ず', 'す'),
    ('ぜ', 'せ'),
    ('ぞ', 'そ'),
    ('だ', 'た'),
    ('ぢ', 'ち'),
    ('づ', 'つ'),
    ('で', 'て'),
    ('ど', 'と'),
    ('ば', 'は'),
    ('び', 'ひ'),
    ('ぶ', 'ふ'),
    ('べ', 'へ'),
    ('ぼ', 'ほ'),
    ('ヴ', 'ウ'),
    ('ガ', 'カ'),
    ('ギ', 'キ'),
    ('グ', 'ク'),
    ('ゲ', 'ケ'),
    ('ゴ', 'コ'),
    ('ザ', 'サ'),
    ('ジ', 'シ'),
    ('ズ', 'ス'),
    ('ゼ', 'セ'),
    ('ゾ', 'ソ'),
    ('ダ', 'タ'),
    ('ヂ', 'チ'),
    ('ヅ', 'ツ'),
    ('デ', 'テ'),
    ('ド', 'ト'),
    ('バ', 'ハ'),
    ('ビ', 'ヒ'),
    ('ブ', 'フ'),
    ('ベ', 'ヘ'),
    ('ボ', 'ホ'),
    ('ヷ', 'ワ'),
    ('ヸ', 'ヰ'),
    ('ヹ', 'ヱ'),
    ('ヺ', 'ヲ'),
];

struct PitchQuery {
    term: String,
    preferred_reading: String,
    reading_hira: String,
}

struct PitchRow {
    term: String,
    reading: String,
    reading_hira: String,
    pitches_json: String,
}

struct PitchRowLocation {
    bank_name: String,
    row_idx: usize,
}

struct ValidatedPitchIndex {
    title: String,
    value: serde_json::Value,
}

struct PitchImportPaths {
    tmp: PathBuf,
    target: PathBuf,
}

struct PitchImportInputs {
    index: ValidatedPitchIndex,
    bank_names: Vec<String>,
    paths: PitchImportPaths,
}

/// Small combiner kana that attach to the preceding character to form a single mora (yōon /外来語).
/// Note: small `っ`/`ッ` (sokuon) and `ー` (chōonpu) are full morae and are NOT in this set.
fn is_small_combining_kana(c: char) -> bool {
    matches!(
        c,
        'ぁ' | 'ぃ'
            | 'ぅ'
            | 'ぇ'
            | 'ぉ'
            | 'ゃ'
            | 'ゅ'
            | 'ょ'
            | 'ゎ'
            | 'ァ'
            | 'ィ'
            | 'ゥ'
            | 'ェ'
            | 'ォ'
            | 'ャ'
            | 'ュ'
            | 'ョ'
            | 'ヮ'
    )
}

/// Splits a kana reading into individual morae following Yomitan's `getKanaMorae` rules.
pub fn split_kana_morae(text: &str) -> Vec<String> {
    let mut morae: Vec<String> = Vec::new();
    for c in text.chars() {
        if is_small_combining_kana(c) {
            if let Some(last) = morae.last_mut() {
                last.push(c);
                continue;
            }
        }
        morae.push(c.to_string());
    }
    morae
}

/// Determines whether the mora at `mora_index` (0-based; `morae.len()` represents the following
/// particle) has a high pitch for the given `PitchPattern`, matching Yomitan's `isMoraPitchHigh`.
pub fn is_mora_pitch_high(mora_index: usize, pattern: &PitchPattern) -> bool {
    match pattern {
        PitchPattern::Contours(s) => {
            let bytes = s.as_bytes();
            if bytes.is_empty() {
                return false;
            }
            if mora_index < bytes.len() {
                bytes[mora_index] == b'H'
            } else {
                bytes[bytes.len() - 1] == b'H'
            }
        }
        PitchPattern::Downstep(0) => mora_index > 0,
        PitchPattern::Downstep(1) => mora_index < 1,
        PitchPattern::Downstep(pos) => mora_index > 0 && mora_index < (*pos as usize),
    }
}

/// If `c` is a kana character with a dakuten (`゛`), returns the base character without dakuten.
/// Used when rendering nasalized morae (e.g. `が` -> `か` + nasal ring `゜` = `か゚`).
pub fn strip_kana_dakuten(c: char) -> Option<char> {
    KANA_DAKUTEN_PAIRS
        .iter()
        .find_map(|&(voiced, base)| (voiced == c).then_some(base))
}

/// SQLite-backed Yomitan pitch accent dictionary database.
pub struct PitchDatabase {
    pub conn: Connection,
    /// Unique generation id per opened database instance (used to invalidate lookup caches when a
    /// new pitch dictionary is imported).
    pub generation: u64,
}

impl PitchDatabase {
    fn from_conn(conn: Connection) -> Self {
        Self {
            conn,
            generation: PITCH_DB_GENERATION.fetch_add(1, Ordering::Relaxed),
        }
    }

    /// Opens an existing pitch accent SQLite database in read-only mode for lookups.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_URI
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .context("Failed to open pitch accent database")?;

        let _ = conn.execute_batch("PRAGMA query_only = ON; PRAGMA cache_size = -32000;");
        super::lookup::invalidate_scan_cache();
        Ok(Self::from_conn(conn))
    }

    /// Creates or connects to a pitch accent SQLite database for reading/writing.
    pub fn open_or_create<P: AsRef<Path>>(path: P) -> Result<Self> {
        let conn = Connection::open(path).context("Failed to open/create pitch accent database")?;
        Self::init_schema(&conn)?;
        Ok(Self::from_conn(conn))
    }

    fn init_tables(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS metadata (
                key TEXT PRIMARY KEY,
                value TEXT
            );
            CREATE TABLE IF NOT EXISTS pitches (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                term TEXT NOT NULL,
                reading TEXT NOT NULL,
                reading_hira TEXT NOT NULL,
                pitches_json TEXT NOT NULL
            );
            ",
        )?;
        Ok(())
    }

    fn init_indexes(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "
            CREATE INDEX IF NOT EXISTS idx_pitches_term_reading_hira ON pitches(term, reading_hira);
            CREATE INDEX IF NOT EXISTS idx_pitches_term ON pitches(term);
            ",
        )?;
        Ok(())
    }

    fn init_schema(conn: &Connection) -> Result<()> {
        Self::init_tables(conn)?;
        Self::init_indexes(conn)?;
        Ok(())
    }

    fn read_metadata_map(&self) -> Result<HashMap<String, String>> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT key, value FROM metadata")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        Ok(rows.flatten().collect())
    }

    /// Loads the stored dictionary metadata from the `metadata` table.
    pub fn get_metadata(&self) -> Result<DictMetadata> {
        let mut map = self.read_metadata_map()?;
        let total_entries: usize = map
            .remove("total_entries")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or_else(|| {
                self.conn
                    .query_row("SELECT COUNT(*) FROM pitches", [], |r| r.get(0))
                    .unwrap_or(0)
            });

        Ok(DictMetadata {
            title: map
                .remove("title")
                .unwrap_or_else(|| "Pitch Dictionary".to_string()),
            revision: map.remove("revision").unwrap_or_default(),
            author: map.remove("author"),
            description: map.remove("description"),
            download_url: map.remove("downloadUrl"),
            index_url: map.remove("indexUrl"),
            source_language: map.remove("sourceLanguage"),
            target_language: map.remove("targetLanguage"),
            total_entries,
        })
    }

    /// Returns a cheap, deterministic fingerprint of this pitch dictionary's contents
    /// (combining stored metadata with O(1) structural markers) so callers can skip
    /// redundant full-bank pitch backfills across restarts.
    pub fn fingerprint(&self) -> String {
        let mut meta_pairs: Vec<(String, String)> = self
            .conn
            .prepare_cached("SELECT key, value FROM metadata")
            .and_then(|mut stmt| {
                let rows =
                    stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
                Ok(rows.flatten().collect())
            })
            .unwrap_or_default();
        meta_pairs.sort_by(|a, b| a.0.cmp(&b.0));

        let max_id: i64 = self
            .conn
            .query_row("SELECT COALESCE(MAX(id), 0) FROM pitches", [], |r| r.get(0))
            .unwrap_or(0);
        let page_count: i64 = self
            .conn
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .unwrap_or(0);

        let mut out = String::new();
        for (k, v) in meta_pairs {
            out.push_str(&k);
            out.push('=');
            out.push_str(&v);
            out.push(';');
        }
        use std::fmt::Write;
        let _ = write!(out, "max_id={max_id};pages={page_count}");
        out
    }

    fn collect_pitches_for_kana_variants(&self, key: &TermKey, out: &mut Vec<PitchAccent>) {
        let reading_hira = katakana_to_hiragana(&key.reading);
        for t in kana_variants(&key.term) {
            let query = PitchQuery {
                term: t,
                preferred_reading: key.reading.clone(),
                reading_hira: reading_hira.clone(),
            };
            self.collect_pitches_for_term_reading(&query, out);
            if !out.is_empty() {
                break;
            }
        }
    }

    /// Looks up all valid pitch accent patterns for `key` (`(term, reading)`).
    ///
    /// - For kanji terms with a reading, only rows matching `(term, reading)` (normalized to
    ///   Hiragana) are returned; it never falls back to a different reading of the same kanji term.
    /// - For kana-only terms, Hiragana/Katakana variants of `term` are also checked.
    /// - Multiple pitch patterns (whether stored in a single `pitches` array or across multiple
    ///   `term_meta_bank` rows) are merged and deduplicated in insertion order.
    pub fn get_pitches(&self, key: &TermKey) -> Vec<PitchAccent> {
        let clean_term = key.term.trim();
        let clean_reading = key.reading.trim();
        if clean_term.is_empty() {
            return Vec::new();
        }

        let has_kanji = contains_kanji(clean_term);
        let mut out: Vec<PitchAccent> = Vec::new();

        if !clean_reading.is_empty() && has_kanji {
            let query = PitchQuery {
                term: clean_term.to_string(),
                preferred_reading: clean_reading.to_string(),
                reading_hira: katakana_to_hiragana(clean_reading),
            };
            self.collect_pitches_for_term_reading(&query, &mut out);
            return out;
        }
        if !has_kanji {
            let effective_reading = if clean_reading.is_empty() {
                clean_term
            } else {
                clean_reading
            };
            let lookup_key = TermKey::new(clean_term, effective_reading);
            self.collect_pitches_for_kana_variants(&lookup_key, &mut out);
            return out;
        }
        self.collect_pitches_any_reading(clean_term, &mut out);
        out
    }

    fn collect_pitches_for_term_reading(&self, query: &PitchQuery, out: &mut Vec<PitchAccent>) {
        let Ok(mut stmt) = self.conn.prepare_cached(
            "SELECT reading, pitches_json FROM pitches
             WHERE term = ?1 AND (reading_hira = ?2 OR reading = ?3 OR reading = '')
             ORDER BY (CASE WHEN reading = ?3 THEN 0 WHEN reading_hira = ?2 THEN 1 ELSE 2 END), id ASC",
        ) else {
            return;
        };
        let Ok(mut rows) = stmt.query(params![
            query.term,
            query.reading_hira,
            query.preferred_reading
        ]) else {
            return;
        };

        let pref_mora_count = split_kana_morae(&query.preferred_reading).len();
        while let Ok(Some(row)) = rows.next() {
            let row_data = PitchRowData {
                reading: row.get(0).unwrap_or_default(),
                pitches_json: row.get(1).unwrap_or_default(),
            };
            append_parsed_pitches(&row_data, query, pref_mora_count, out);
        }
    }

    fn collect_pitches_any_reading(&self, term: &str, out: &mut Vec<PitchAccent>) {
        let Ok(mut stmt) = self.conn.prepare_cached(
            "SELECT reading, pitches_json FROM pitches WHERE term = ?1 ORDER BY id ASC",
        ) else {
            return;
        };
        let Ok(mut rows) = stmt.query(params![term]) else {
            return;
        };

        while let Ok(Some(row)) = rows.next() {
            let row_reading: String = row.get(0).unwrap_or_default();
            let pitches_json: String = row.get(1).unwrap_or_default();
            let Ok(parsed) = serde_json::from_str::<Vec<PitchAccent>>(&pitches_json) else {
                continue;
            };
            for mut pa in parsed {
                if pa.reading.is_empty() {
                    pa.reading = row_reading.clone();
                }
                push_unique_pitch(out, pa);
            }
        }
    }

    /// Alias for [`Self::build_from_zip`] that validates and imports a Yomitan pitch accent archive.
    pub fn import_zip<P1: AsRef<Path>, P2: AsRef<Path>, F>(
        zip_path: P1,
        db_path: P2,
        progress_cb: F,
    ) -> Result<DictMetadata>
    where
        F: FnMut(&str, f32),
    {
        Self::build_from_zip(zip_path, db_path, progress_cb)
    }

    /// Validates and builds a SQLite database from a local Yomitan pitch accent `.zip` archive.
    pub fn build_from_zip<P1: AsRef<Path>, P2: AsRef<Path>, F>(
        zip_path: P1,
        db_path: P2,
        mut progress_cb: F,
    ) -> Result<DictMetadata>
    where
        F: FnMut(&str, f32),
    {
        progress_cb("Opening pitch dictionary archive...", 0.02);
        let file = File::open(zip_path.as_ref()).with_context(|| {
            format!(
                "Failed to open pitch dictionary archive at {}",
                zip_path.as_ref().display()
            )
        })?;
        let mut archive =
            zip::ZipArchive::new(file).context("Selected file is not a valid .zip archive")?;

        progress_cb("Validating dictionary index.json...", 0.05);
        let index = read_and_validate_pitch_index(&mut archive)?;
        let bank_names = discover_pitch_meta_banks(&mut archive, &index.title)?;
        let paths = prepare_pitch_import_paths(db_path.as_ref())?;
        let tmp_db_path = paths.tmp.clone();

        let inputs = PitchImportInputs {
            index,
            bank_names,
            paths,
        };
        let import_result = build_temp_pitch_db(&mut archive, &inputs, &mut progress_cb);
        if import_result.is_err() && tmp_db_path.exists() {
            let _ = std::fs::remove_file(&tmp_db_path);
        }
        import_result
    }
}

struct PitchRowData {
    reading: String,
    pitches_json: String,
}

fn prepare_pitch_import_paths(db_path: &Path) -> Result<PitchImportPaths> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = db_path.with_extension("tmp.db");
    if tmp.exists() {
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(PitchImportPaths {
        tmp,
        target: db_path.to_path_buf(),
    })
}

fn choose_pitch_reading(query: &PitchQuery, row_reading: &str, pref_mora_count: usize) -> String {
    let preferred = query.preferred_reading.as_str();
    if !preferred.is_empty()
        && (row_reading.is_empty() || split_kana_morae(row_reading).len() == pref_mora_count)
    {
        preferred.to_string()
    } else if !row_reading.is_empty() {
        row_reading.to_string()
    } else {
        preferred.to_string()
    }
}

fn push_unique_pitch(out: &mut Vec<PitchAccent>, pa: PitchAccent) {
    let exists = out.iter().any(|existing| {
        existing.reading == pa.reading
            && existing.pattern == pa.pattern
            && existing.nasal == pa.nasal
            && existing.devoice == pa.devoice
    });
    if !exists {
        out.push(pa);
    }
}

fn append_parsed_pitches(
    row: &PitchRowData,
    query: &PitchQuery,
    pref_mora_count: usize,
    out: &mut Vec<PitchAccent>,
) {
    let Ok(parsed) = serde_json::from_str::<Vec<PitchAccent>>(&row.pitches_json) else {
        return;
    };
    let chosen = choose_pitch_reading(query, &row.reading, pref_mora_count);
    for mut pa in parsed {
        pa.reading = chosen.clone();
        push_unique_pitch(out, pa);
    }
}

fn validate_pitch_index_format(
    index_obj: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let Some(fmt_val) = index_obj.get("format").or_else(|| index_obj.get("version")) else {
        return Ok(());
    };
    let fmt = fmt_val.as_i64().ok_or_else(|| {
        anyhow::anyhow!("Invalid index.json: 'format'/'version' must be an integer")
    })?;
    if !(1..=3).contains(&fmt) {
        anyhow::bail!("Unsupported Yomitan dictionary format version: {fmt}");
    }
    Ok(())
}

fn read_and_validate_pitch_index(
    archive: &mut zip::ZipArchive<File>,
) -> Result<ValidatedPitchIndex> {
    let index_entry_name = (0..archive.len())
        .filter_map(|i| archive.by_index(i).ok().map(|f| f.name().to_string()))
        .find(|name| name == "index.json" || name.ends_with("/index.json"))
        .ok_or_else(|| {
            anyhow::anyhow!("Invalid Yomitan dictionary: missing index.json in archive")
        })?;
    let index_val: serde_json::Value = {
        let mut index_file = archive.by_name(&index_entry_name)?;
        read_zip_entry_json(&mut index_file)
            .with_context(|| format!("Failed to parse JSON in {index_entry_name}"))?
    };
    let index_obj = index_val
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("Invalid index.json: root must be a JSON object"))?;
    let title = index_obj
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("Invalid index.json: missing or empty dictionary 'title'"))?
        .to_string();
    validate_pitch_index_format(index_obj)?;
    Ok(ValidatedPitchIndex {
        title,
        value: index_val,
    })
}

fn discover_pitch_meta_banks(
    archive: &mut zip::ZipArchive<File>,
    title: &str,
) -> Result<Vec<String>> {
    let mut names: Vec<String> = Vec::new();
    for i in 0..archive.len() {
        let name = archive.by_index(i)?.name().to_string();
        if name.ends_with(".json") && name.contains("term_meta_bank_") {
            names.push(name);
        }
    }
    names.sort_by(|a, b| {
        extract_bank_number(a)
            .cmp(&extract_bank_number(b))
            .then_with(|| a.cmp(b))
    });
    if names.is_empty() {
        anyhow::bail!(
            "Invalid pitch accent dictionary '{title}': no term_meta_bank_*.json files found"
        );
    }
    Ok(names)
}

fn store_pitch_metadata(
    conn: &mut Connection,
    index_obj: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let tx = conn.transaction()?;
    {
        let mut stmt =
            tx.prepare("INSERT OR REPLACE INTO metadata (key, value) VALUES (?1, ?2)")?;
        for (k, v) in index_obj {
            let v_str = v
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| v.to_string());
            stmt.execute(params![k, v_str])?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn require_pitch_row_header<'a>(
    item: &'a serde_json::Value,
    loc: &PitchRowLocation,
) -> Result<(&'a str, &'a str)> {
    let row_arr = item.as_array().ok_or_else(|| {
        anyhow::anyhow!(
            "Invalid pitch row #{} in {}: expected JSON array",
            loc.row_idx,
            loc.bank_name
        )
    })?;
    if row_arr.len() < 3 {
        anyhow::bail!(
            "Invalid pitch row #{} in {}: expected at least 3 elements",
            loc.row_idx,
            loc.bank_name
        );
    }
    let row_term = row_arr[0].as_str().map(str::trim).ok_or_else(|| {
        anyhow::anyhow!(
            "Invalid pitch row #{} in {}: term must be a string",
            loc.row_idx,
            loc.bank_name
        )
    })?;
    let mode = row_arr[1].as_str().ok_or_else(|| {
        anyhow::anyhow!(
            "Invalid pitch row #{} in {}: mode must be a string",
            loc.row_idx,
            loc.bank_name
        )
    })?;
    Ok((row_term, mode))
}

fn parse_validated_pitch_row(
    item: &serde_json::Value,
    loc: &PitchRowLocation,
) -> Result<Option<(PitchRow, usize)>> {
    let (row_term, mode) = require_pitch_row_header(item, loc)?;
    if mode != "pitch" {
        return Ok(None);
    }
    let (term, reading, pitches) = parse_pitch_entry(item).ok_or_else(|| {
        anyhow::anyhow!(
            "Invalid pitch row #{} in {}: malformed pitch payload for term '{row_term}'",
            loc.row_idx,
            loc.bank_name
        )
    })?;
    if pitches.is_empty() {
        anyhow::bail!(
            "Invalid pitch row #{} in {}: empty pitches list for term '{row_term}'",
            loc.row_idx,
            loc.bank_name
        );
    }
    let pattern_count = pitches.len();
    let reading_hira = katakana_to_hiragana(&reading);
    let pitches_json =
        serde_json::to_string(&pitches).context("Failed to serialize validated pitch patterns")?;
    Ok(Some((
        PitchRow {
            term,
            reading,
            reading_hira,
            pitches_json,
        },
        pattern_count,
    )))
}

struct PitchImportCounts {
    rows: usize,
    patterns: usize,
}

fn import_single_pitch_bank(
    archive: &mut zip::ZipArchive<File>,
    conn: &mut Connection,
    bank_name: &str,
    batch: &mut Vec<PitchRow>,
) -> Result<PitchImportCounts> {
    let mut file = archive.by_name(bank_name)?;
    let bank_entries: serde_json::Value = read_zip_entry_json(&mut file)
        .with_context(|| format!("Failed to parse JSON in {bank_name}"))?;
    let arr = bank_entries.as_array().ok_or_else(|| {
        anyhow::anyhow!("Invalid term meta bank {bank_name}: root must be a JSON array")
    })?;
    if arr.is_empty() {
        anyhow::bail!("Invalid term meta bank {bank_name}: array is empty");
    }

    let mut counts = PitchImportCounts {
        rows: 0,
        patterns: 0,
    };
    for (row_idx, item) in arr.iter().enumerate() {
        let loc = PitchRowLocation {
            bank_name: bank_name.to_string(),
            row_idx,
        };
        if let Some((row, pattern_count)) = parse_validated_pitch_row(item, &loc)? {
            batch.push(row);
            counts.rows += 1;
            counts.patterns += pattern_count;
            if batch.len() >= 10_000 {
                flush_pitch_batch(conn, batch)?;
            }
        }
    }
    Ok(counts)
}

fn import_all_pitch_banks(
    archive: &mut zip::ZipArchive<File>,
    conn: &mut Connection,
    bank_names: &[String],
    progress_cb: &mut dyn FnMut(&str, f32),
) -> Result<PitchImportCounts> {
    let mut totals = PitchImportCounts {
        rows: 0,
        patterns: 0,
    };
    let mut batch = Vec::with_capacity(10_000);
    for (idx, name) in bank_names.iter().enumerate() {
        let progress = 0.08 + 0.82 * (idx as f32 / bank_names.len() as f32);
        progress_cb(
            &format!("Importing pitch bank {}/{}...", idx + 1, bank_names.len()),
            progress,
        );
        let bank_counts = import_single_pitch_bank(archive, conn, name, &mut batch)?;
        totals.rows += bank_counts.rows;
        totals.patterns += bank_counts.patterns;
    }
    if !batch.is_empty() {
        flush_pitch_batch(conn, &mut batch)?;
    }
    Ok(totals)
}

fn verify_temp_pitch_db(conn: &Connection, expected_rows: usize) -> Result<()> {
    let row_count: usize = conn
        .query_row("SELECT COUNT(*) FROM pitches", [], |r| r.get(0))
        .context("Failed to verify imported pitch row count")?;
    if row_count == 0 || row_count != expected_rows {
        anyhow::bail!(
            "Imported pitch row count mismatch: expected {expected_rows}, found {row_count}"
        );
    }
    let integrity: String = conn
        .query_row("PRAGMA quick_check", [], |r| r.get(0))
        .context("Failed to run PRAGMA quick_check on temporary pitch database")?;
    if !integrity.eq_ignore_ascii_case("ok") {
        anyhow::bail!("Temporary pitch database failed integrity check: {integrity}");
    }
    Ok(())
}

fn publish_temp_pitch_db(conn: Connection, paths: &PitchImportPaths) -> Result<()> {
    conn.cache_flush()?;
    conn.close()
        .map_err(|(_, e)| e)
        .context("Failed to close temporary pitch database cleanly")?;
    std::fs::rename(&paths.tmp, &paths.target)
        .context("Failed to atomically move imported pitch dictionary database into place")?;

    let verified_db = PitchDatabase::open(&paths.target)
        .context("Failed to reopen newly imported pitch database for verification")?;
    let verified_meta = verified_db
        .get_metadata()
        .context("Failed to read metadata from newly imported pitch database")?;
    if verified_meta.total_entries == 0 {
        anyhow::bail!("Newly imported pitch database reported zero entries after replacement");
    }
    Ok(())
}

fn open_temp_pitch_conn(tmp_path: &Path) -> Result<Connection> {
    let conn =
        Connection::open(tmp_path).context("Failed to create temporary pitch accent database")?;
    conn.execute_batch(
        "PRAGMA synchronous = OFF; PRAGMA journal_mode = MEMORY;
         PRAGMA temp_store = MEMORY; PRAGMA cache_size = -64000;",
    )?;
    PitchDatabase::init_tables(&conn)?;
    Ok(conn)
}

fn build_temp_pitch_db(
    archive: &mut zip::ZipArchive<File>,
    inputs: &PitchImportInputs,
    progress_cb: &mut dyn FnMut(&str, f32),
) -> Result<DictMetadata> {
    let mut conn = open_temp_pitch_conn(&inputs.paths.tmp)?;
    let mut meta: DictMetadata =
        serde_json::from_value(inputs.index.value.clone()).unwrap_or_default();
    if let Some(index_obj) = inputs.index.value.as_object() {
        store_pitch_metadata(&mut conn, index_obj)?;
    }

    let totals = import_all_pitch_banks(archive, &mut conn, &inputs.bank_names, progress_cb)?;
    if totals.rows == 0 {
        anyhow::bail!(
            "Archive '{}' does not contain any supported Yomitan pitch accent ('pitch') entries",
            meta.title
        );
    }

    conn.execute(
        "INSERT OR REPLACE INTO metadata (key, value) VALUES ('total_entries', ?1)",
        params![totals.patterns.to_string()],
    )?;
    progress_cb("Building pitch lookup indexes...", 0.93);
    PitchDatabase::init_indexes(&conn)?;
    verify_temp_pitch_db(&conn, totals.rows)?;

    progress_cb("Finalizing pitch dictionary...", 0.98);
    publish_temp_pitch_db(conn, &inputs.paths)?;

    meta.total_entries = totals.patterns;
    progress_cb("Pitch dictionary ready!", 1.0);
    Ok(meta)
}

fn flush_pitch_batch(conn: &mut Connection, batch: &mut Vec<PitchRow>) -> Result<()> {
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO pitches (term, reading, reading_hira, pitches_json)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for row in batch.drain(..) {
            stmt.execute(params![
                row.term,
                row.reading,
                row.reading_hira,
                row.pitches_json
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn extract_bank_number(name: &str) -> u64 {
    if let Some(pos) = name.find("term_meta_bank_") {
        let rest = &name[pos + "term_meta_bank_".len()..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<u64>() {
            return n;
        }
    }
    u64::MAX
}

fn kana_variants(s: &str) -> Vec<String> {
    let mut v = vec![s.to_string()];
    for alt in [katakana_to_hiragana(s), hiragana_to_katakana(s)] {
        if !v.contains(&alt) {
            v.push(alt);
        }
    }
    v
}

/// Reads and parses a JSON file from a ZIP archive entry, tolerating mismatched CRC-32
/// checksums in the ZIP header (some community Yomitan dictionary generators repack JSON
/// entries without updating the stored CRC-32, which browser JSZip ignores) and UTF-8 BOMs.
fn read_zip_entry_json(file: &mut zip::read::ZipFile<'_>) -> Result<serde_json::Value> {
    let mut buf = Vec::with_capacity(file.size() as usize);
    match file.read_to_end(&mut buf) {
        Ok(_) => {}
        Err(e)
            if e.kind() == std::io::ErrorKind::InvalidData
                && e.to_string() == "Invalid checksum"
                && buf.len() as u64 == file.size() =>
        {
            tracing::warn!(
                "Ignoring ZIP CRC-32 mismatch for '{}' ({} bytes read): {e}",
                file.name(),
                buf.len()
            );
        }
        Err(e) => return Err(e).context("Failed to read entry from zip archive"),
    }
    anyhow::ensure!(
        buf.len() as u64 == file.size(),
        "Incomplete ZIP entry '{}': expected {} bytes, read {}",
        file.name(),
        file.size(),
        buf.len()
    );
    let slice = buf.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&buf);
    serde_json::from_slice(slice).context("Invalid JSON syntax")
}

fn plain_pitch_accent(pattern: PitchPattern) -> PitchAccent {
    PitchAccent {
        reading: String::new(),
        pattern,
        nasal: Vec::new(),
        devoice: Vec::new(),
        tags: Vec::new(),
    }
}

fn parse_pitches_from_object(
    meta: &serde_json::Value,
    obj: &serde_json::Map<String, serde_json::Value>,
) -> Vec<PitchAccent> {
    if let Some(pitches_arr) = obj.get("pitches").and_then(|p| p.as_array()) {
        pitches_arr
            .iter()
            .filter_map(parse_single_pitch_object)
            .collect()
    } else {
        parse_single_pitch_object(meta).into_iter().collect()
    }
}

/// Parses a single entry from a Yomitan `term_meta_bank_*.json` file if it is a `"pitch"` entry.
pub fn parse_pitch_entry(item: &serde_json::Value) -> Option<(String, String, Vec<PitchAccent>)> {
    let arr = item.as_array()?;
    if arr.len() < 3 || arr[1].as_str()? != "pitch" {
        return None;
    }

    let meta = &arr[2];
    let mut term = arr[0].as_str()?.trim().to_string();
    // NHK includes reading-only records with an empty headword.
    if term.is_empty() {
        term = meta.get("reading")?.as_str()?.trim().to_string();
        if term.is_empty() {
            return None;
        }
    }

    if let Some(pattern) = parse_pitch_pattern(meta) {
        return Some((term.clone(), term, vec![plain_pitch_accent(pattern)]));
    }

    let obj = meta.as_object()?;
    let reading = obj
        .get("reading")
        .and_then(|r| r.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&term)
        .to_string();
    let pitches = parse_pitches_from_object(meta, obj);
    (!pitches.is_empty()).then_some((term, reading, pitches))
}

fn parse_pitch_tags(obj: &serde_json::Map<String, serde_json::Value>) -> Vec<String> {
    obj.get("tags")
        .and_then(|t| t.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::trim))
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_single_pitch_object(val: &serde_json::Value) -> Option<PitchAccent> {
    if let Some(pattern) = parse_pitch_pattern(val) {
        return Some(plain_pitch_accent(pattern));
    }
    let obj = val.as_object()?;
    let pattern = parse_pitch_pattern(obj.get("position")?)?;
    Some(PitchAccent {
        reading: String::new(),
        pattern,
        nasal: obj
            .get("nasal")
            .map(parse_mora_positions)
            .unwrap_or_default(),
        devoice: obj
            .get("devoice")
            .map(parse_mora_positions)
            .unwrap_or_default(),
        tags: parse_pitch_tags(obj),
    })
}

fn parse_pitch_pattern(val: &serde_json::Value) -> Option<PitchPattern> {
    if let Some(n) = val.as_u64() {
        return u32::try_from(n).ok().map(PitchPattern::Downstep);
    }
    let trimmed = val.as_str()?.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(n) = trimmed.parse::<u32>() {
        return Some(PitchPattern::Downstep(n));
    }
    trimmed
        .bytes()
        .all(|b| b == b'H' || b == b'L')
        .then(|| PitchPattern::Contours(trimmed.to_string()))
}

fn parse_mora_positions(val: &serde_json::Value) -> Vec<u32> {
    if let Some(u) = val
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&u| u > 0)
    {
        return vec![u];
    }
    let Some(arr) = val.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for n in arr
        .iter()
        .filter_map(|item| item.as_u64().and_then(|v| u32::try_from(v).ok()))
        .filter(|&n| n > 0)
    {
        if !out.contains(&n) {
            out.push(n);
        }
    }
    out
}

/// Spawns a background thread to validate and import a local Yomitan pitch accent `.zip` archive.
pub fn spawn_pitch_import(
    zip_path: PathBuf,
    dict_dir: PathBuf,
    is_importing: Arc<AtomicBool>,
    event_tx: Sender<DictEvent>,
) {
    if is_importing.swap(true, Ordering::AcqRel) {
        return;
    }

    std::thread::Builder::new()
        .name("pitch-dict-import-worker".into())
        .spawn(move || {
            let target_db_path = dict_dir.join("pitch.db");
            let tx_clone = event_tx.clone();
            let result =
                PitchDatabase::build_from_zip(&zip_path, &target_db_path, move |msg, progress| {
                    let _ = tx_clone.send(DictEvent::PitchImportProgress {
                        message: msg.to_string(),
                        progress,
                    });
                })
                .map_err(|e| format!("{e:#}"));

            is_importing.store(false, Ordering::Release);
            let _ = event_tx.send(DictEvent::PitchImportFinished(result));
        })
        .expect("Failed to spawn pitch dictionary import thread");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_split_kana_morae() {
        assert_eq!(split_kana_morae("たべる"), vec!["た", "べ", "る"]);
        assert_eq!(split_kana_morae("きょうと"), vec!["きょ", "う", "と"]);
        assert_eq!(split_kana_morae("きって"), vec!["き", "っ", "て"]);
        assert_eq!(
            split_kana_morae("パーティー"),
            vec!["パ", "ー", "ティ", "ー"]
        );
        assert_eq!(split_kana_morae("しんぶん"), vec!["し", "ん", "ぶ", "ん"]);
        assert_eq!(split_kana_morae(""), Vec::<String>::new());
    }

    #[test]
    fn test_is_mora_pitch_high() {
        // Heiban [0]: low on mora 0, high on all subsequent morae and following particle
        let heiban = PitchPattern::Downstep(0);
        assert!(!is_mora_pitch_high(0, &heiban));
        assert!(is_mora_pitch_high(1, &heiban));
        assert!(is_mora_pitch_high(2, &heiban));
        assert!(is_mora_pitch_high(3, &heiban));

        // Atamadaka [1]: high on mora 0, low on all subsequent morae
        let atamadaka = PitchPattern::Downstep(1);
        assert!(is_mora_pitch_high(0, &atamadaka));
        assert!(!is_mora_pitch_high(1, &atamadaka));
        assert!(!is_mora_pitch_high(2, &atamadaka));

        // Nakadaka / Odaka [2]: low on mora 0, high on mora 1, drops after mora 1
        let down2 = PitchPattern::Downstep(2);
        assert!(!is_mora_pitch_high(0, &down2));
        assert!(is_mora_pitch_high(1, &down2));
        assert!(!is_mora_pitch_high(2, &down2));

        // Contours string "LHHL"
        let contour = PitchPattern::Contours("LHHL".into());
        assert!(!is_mora_pitch_high(0, &contour));
        assert!(is_mora_pitch_high(1, &contour));
        assert!(is_mora_pitch_high(2, &contour));
        assert!(!is_mora_pitch_high(3, &contour));
        assert!(!is_mora_pitch_high(4, &contour));
    }

    #[test]
    fn test_strip_kana_dakuten() {
        assert_eq!(strip_kana_dakuten('が'), Some('か'));
        assert_eq!(strip_kana_dakuten('ぎ'), Some('き'));
        assert_eq!(strip_kana_dakuten('ぐ'), Some('く'));
        assert_eq!(strip_kana_dakuten('げ'), Some('け'));
        assert_eq!(strip_kana_dakuten('ご'), Some('こ'));
        assert_eq!(strip_kana_dakuten('ガ'), Some('カ'));
        assert_eq!(strip_kana_dakuten('か'), None);
        assert_eq!(strip_kana_dakuten('ん'), None);
    }

    #[test]
    fn test_parse_pitch_entry_variants() {
        // 1. Standard Yomitan v3 pitch entry with multiple pitches, nasal, devoice, and tags
        let v1 = serde_json::json!([
            "食べる",
            "pitch",
            {
                "reading": "たべる",
                "pitches": [
                    { "position": 2, "nasal": [2], "devoice": [3], "tags": ["v1"] },
                    { "position": 1, "nasal": 1, "devoice": 2 }
                ]
            }
        ]);
        let (term, reading, pitches) = parse_pitch_entry(&v1).unwrap();
        assert_eq!(term, "食べる");
        assert_eq!(reading, "たべる");
        assert_eq!(pitches.len(), 2);
        assert_eq!(pitches[0].pattern, PitchPattern::Downstep(2));
        assert_eq!(pitches[0].nasal, vec![2]);
        assert_eq!(pitches[0].devoice, vec![3]);
        assert_eq!(pitches[0].tags, vec!["v1"]);
        assert_eq!(pitches[1].pattern, PitchPattern::Downstep(1));
        assert_eq!(pitches[1].nasal, vec![1]);
        assert_eq!(pitches[1].devoice, vec![2]);

        // 2. H/L string contour position
        let v2 = serde_json::json!([
            "橋",
            "pitch",
            {
                "reading": "はし",
                "pitches": [
                    { "position": "LHL" }
                ]
            }
        ]);
        let (_, _, pitches2) = parse_pitch_entry(&v2).unwrap();
        assert_eq!(pitches2[0].pattern, PitchPattern::Contours("LHL".into()));

        // 3. Non-pitch entry (e.g. "freq" or "ipa") is ignored
        let freq_entry = serde_json::json!(["猫", "freq", 500]);
        assert!(parse_pitch_entry(&freq_entry).is_none());
    }

    #[test]
    fn test_build_and_query_pitch_database_from_zip() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("mock_pitch.zip");
        let db_path = dir.path().join("pitch.db");

        {
            let file = File::create(&zip_path).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);

            zip.start_file("index.json", options).unwrap();
            let index_json = serde_json::json!({
                "title": "Test Accent Dict",
                "format": 3,
                "revision": "1.0",
                "author": "Tester"
            });
            zip.write_all(index_json.to_string().as_bytes()).unwrap();

            zip.start_file("term_meta_bank_1.json", options).unwrap();
            let bank_json = serde_json::json!([
                ["箸", "pitch", { "reading": "はし", "pitches": [{ "position": 1 }] }],
                ["橋", "pitch", { "reading": "はし", "pitches": [{ "position": 2 }] }],
                ["端", "pitch", { "reading": "はし", "pitches": [{ "position": 0 }] }],
                // Word with multiple pitch accents inside one `pitches` array
                ["秋刀魚", "pitch", { "reading": "さんま", "pitches": [{ "position": 0 }, { "position": 3 }] }],
                // Word with multiple pitch accents split across two separate rows
                ["其処", "pitch", { "reading": "そこ", "pitches": [{ "position": 0 }] }],
                ["其処", "pitch", { "reading": "そこ", "pitches": [{ "position": 1 }] }],
                // Word with nasal and devoiced morae
                ["鏡", "pitch", { "reading": "かがみ", "pitches": [{ "position": 3, "nasal": [2], "devoice": [1] }] }],
                // Kana-only word
                ["うんざり", "pitch", { "reading": "うんざり", "pitches": [{ "position": 3 }] }]
            ]);
            zip.write_all(bank_json.to_string().as_bytes()).unwrap();
            zip.finish().unwrap();
        }

        let meta = PitchDatabase::build_from_zip(&zip_path, &db_path, |_, _| {}).unwrap();
        assert_eq!(meta.title, "Test Accent Dict");
        assert_eq!(meta.revision, "1.0");
        assert_eq!(meta.total_entries, 9);

        let db = PitchDatabase::open(&db_path).unwrap();
        let loaded_meta = db.get_metadata().unwrap();
        assert_eq!(loaded_meta.title, "Test Accent Dict");
        assert_eq!(loaded_meta.total_entries, 9);

        // Homophones with different kanji must get their own pitch
        let p_chopsticks = db.get_pitches(&TermKey::new("箸", "はし"));
        assert_eq!(p_chopsticks.len(), 1);
        assert_eq!(p_chopsticks[0].pattern, PitchPattern::Downstep(1));

        let p_bridge = db.get_pitches(&TermKey::new("橋", "はし"));
        assert_eq!(p_bridge.len(), 1);
        assert_eq!(p_bridge[0].pattern, PitchPattern::Downstep(2));

        let p_edge = db.get_pitches(&TermKey::new("端", "はし"));
        assert_eq!(p_edge.len(), 1);
        assert_eq!(p_edge[0].pattern, PitchPattern::Downstep(0));

        // Different reading of a kanji word must NOT inherit another reading's pitch
        assert!(db.get_pitches(&TermKey::new("橋", "きょう")).is_empty());

        // Multiple pitches in single array
        let p_sanma = db.get_pitches(&TermKey::new("秋刀魚", "さんま"));
        assert_eq!(p_sanma.len(), 2);
        assert_eq!(p_sanma[0].pattern, PitchPattern::Downstep(0));
        assert_eq!(p_sanma[1].pattern, PitchPattern::Downstep(3));

        // Multiple pitches across multiple rows
        let p_soko = db.get_pitches(&TermKey::new("其処", "そこ"));
        assert_eq!(p_soko.len(), 2);
        assert_eq!(p_soko[0].pattern, PitchPattern::Downstep(0));
        assert_eq!(p_soko[1].pattern, PitchPattern::Downstep(1));

        // Nasal & devoice preservation
        let p_kagami = db.get_pitches(&TermKey::new("鏡", "かがみ"));
        assert_eq!(p_kagami.len(), 1);
        assert_eq!(p_kagami[0].nasal, vec![2]);
        assert_eq!(p_kagami[0].devoice, vec![1]);

        // Kana-only word queried with empty reading or Katakana variant
        let p_unzari = db.get_pitches(&TermKey::new("うんざり", ""));
        assert_eq!(p_unzari.len(), 1);
        assert_eq!(p_unzari[0].pattern, PitchPattern::Downstep(3));
        assert_eq!(p_unzari[0].reading, "うんざり");
    }

    #[test]
    fn test_rejects_invalid_or_non_pitch_zip_archives() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pitch.db");

        // 1. Frequency dictionary (has term_meta_bank_1.json, but only "freq" entries, no "pitch")
        let freq_zip = dir.path().join("freq_only.zip");
        {
            let file = File::create(&freq_zip).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file("index.json", options).unwrap();
            zip.write_all(r#"{"title":"Freq Dict","format":3,"revision":"1"}"#.as_bytes())
                .unwrap();
            zip.start_file("term_meta_bank_1.json", options).unwrap();
            zip.write_all(r#"[["猫","freq",100]]"#.as_bytes()).unwrap();
            zip.finish().unwrap();
        }
        let err = PitchDatabase::build_from_zip(&freq_zip, &db_path, |_, _| {}).unwrap_err();
        assert!(
            err.to_string().contains("pitch"),
            "Expected pitch validation error, got: {err}"
        );
        assert!(!db_path.exists());

        // 2. Archive missing index.json
        let no_index_zip = dir.path().join("no_index.zip");
        {
            let file = File::create(&no_index_zip).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file("term_meta_bank_1.json", options).unwrap();
            zip.write_all(
                r#"[["猫","pitch",{"reading":"ねこ","pitches":[{"position":1}]}]]"#.as_bytes(),
            )
            .unwrap();
            zip.finish().unwrap();
        }
        let err2 = PitchDatabase::build_from_zip(&no_index_zip, &db_path, |_, _| {}).unwrap_err();
        assert!(err2.to_string().contains("index.json"));
        assert!(!db_path.exists());
    }

    #[test]
    fn reading_only_pitch_records_require_a_nonempty_reading() {
        let row = serde_json::json!(["", "pitch", {"reading": " あくらつ ", "pitches": [{"position": 0}]}]);
        let (term, reading, pitches) = parse_pitch_entry(&row).unwrap();
        assert_eq!(term, "あくらつ");
        assert_eq!(reading, "あくらつ");
        assert_eq!(pitches[0].pattern, PitchPattern::Downstep(0));
        for invalid in [
            serde_json::json!(["", "pitch", 0]),
            serde_json::json!(["", "pitch", {"reading": " ", "pitches": [{"position": 0}]}]),
            serde_json::json!([null, "pitch", {"reading": "あくらつ", "pitches": [{"position": 0}]}]),
        ] {
            assert!(parse_pitch_entry(&invalid).is_none());
        }
    }

    #[test]
    fn truncated_zip_entry_with_valid_json_is_rejected() {
        use std::io::{Cursor, Write};
        let payload = br#"{"title":"Incomplete archive"}"#;
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file(
                "index.json",
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated),
            )
            .unwrap();
        writer.write_all(payload).unwrap();
        let mut raw = writer.finish().unwrap().into_inner();
        // Preserve valid JSON and CRC, but declare more uncompressed data than
        // the stream contains. A parsed JSON prefix must not hide truncation.
        for i in 0..raw.len().saturating_sub(28) {
            let offset = if &raw[i..i + 4] == b"PK\x03\x04" {
                Some(i + 22)
            } else if &raw[i..i + 4] == b"PK\x01\x02" {
                Some(i + 24)
            } else {
                None
            };
            if let Some(offset) = offset {
                raw[offset..offset + 4]
                    .copy_from_slice(&((payload.len() + 16) as u32).to_le_bytes());
            }
        }
        let mut archive = zip::ZipArchive::new(Cursor::new(raw)).unwrap();
        let error = read_zip_entry_json(&mut archive.by_index(0).unwrap()).unwrap_err();
        assert!(format!("{error:#}").contains("Incomplete ZIP entry"));
    }

    #[test]
    #[ignore = "requires a local pitch dictionary supplied via MICHADAME_TEST_PITCH_ZIP"]
    fn import_local_pitch_archive() {
        let zip_path = std::env::var_os("MICHADAME_TEST_PITCH_ZIP")
            .expect("Set MICHADAME_TEST_PITCH_ZIP to the archive to validate");
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("pitch.db");
        let meta = PitchDatabase::build_from_zip(Path::new(&zip_path), &db_path, |message, _| {
            eprintln!("{message}");
        })
        .unwrap();
        assert!(meta.total_entries > 0);
        let db = PitchDatabase::open(&db_path).unwrap();
        eprintln!(
            "Imported {} entries from {}",
            meta.total_entries, meta.title
        );
        if meta.title == "NHK" {
            assert_eq!(meta.total_entries, 84_242);
            let rows: usize = db
                .conn
                .query_row("SELECT COUNT(*) FROM pitches", [], |row| row.get(0))
                .unwrap();
            assert_eq!(rows, 73_100);
            assert!(!db.get_pitches(&TermKey::new("ああ", "ああ")).is_empty());
            assert!(!db.get_pitches(&TermKey::new("来世", "らいせ")).is_empty());
            assert!(!db
                .get_pitches(&TermKey::new("あくらつ", "あくらつ"))
                .is_empty());
        }
    }

    #[test]
    fn test_build_pitch_database_tolerates_mismatched_zip_crc32() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("bad_crc_pitch.zip");
        let db_path = dir.path().join("pitch.db");

        {
            let file = File::create(&zip_path).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            zip.start_file("index.json", options).unwrap();
            zip.write_all(r#"{"title":"Repacked Pitch","format":3,"revision":"1.0"}"#.as_bytes())
                .unwrap();
            zip.start_file("term_meta_bank_1.json", options).unwrap();
            zip.write_all(
                r#"[["猫","pitch",{"reading":"ねこ","pitches":[{"position":1}]}],["","pitch",{"reading":"あくらつ","pitches":[{"position":0}]}]]"#.as_bytes(),
            )
            .unwrap();
            zip.finish().unwrap();
        }

        // Corrupt the stored CRC-32 fields in both local file headers (PK\x03\x04 + 14)
        // and central directory headers (PK\x01\x02 + 16) while keeping deflate streams intact.
        let mut raw = std::fs::read(&zip_path).unwrap();
        let mut i = 0;
        while i + 20 <= raw.len() {
            if &raw[i..i + 4] == b"PK\x03\x04" {
                raw[i + 14] ^= 0xFF;
            } else if &raw[i..i + 4] == b"PK\x01\x02" {
                raw[i + 16] ^= 0xFF;
            }
            i += 1;
        }
        std::fs::write(&zip_path, &raw).unwrap();

        let meta = PitchDatabase::build_from_zip(&zip_path, &db_path, |_, _| {}).unwrap();
        assert_eq!(meta.title, "Repacked Pitch");
        assert_eq!(meta.total_entries, 2);

        let db = PitchDatabase::open(&db_path).unwrap();
        let pitches = db.get_pitches(&TermKey::new("猫", "ねこ"));
        assert_eq!(pitches.len(), 1);
        assert_eq!(pitches[0].pattern, PitchPattern::Downstep(1));
        assert_eq!(
            db.get_pitches(&TermKey::new("あくらつ", "あくらつ"))[0].pattern,
            PitchPattern::Downstep(0)
        );
    }
}
