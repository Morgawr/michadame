use super::deinflect::parse_rule_flags;
use super::models::{DeinflectionCandidate, DictMetadata, GlossaryEntry, TermEntry};
use super::particles::ParticleIndex;
use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

static DB_GENERATION: AtomicU64 = AtomicU64::new(1);

struct MetadataEntry {
    key: String,
    value: String,
}

struct ParsedTermRow {
    term: String,
    reading: String,
    definition_tags: String,
    rules: String,
    score: f64,
    glossary: String,
    sequence: i64,
    term_tags: String,
}

/// Entry fields checked when validating a mixed-script Katakana/Hiragana lookup match.
#[derive(Clone, Debug)]
pub struct EntryMatchTarget {
    pub term: String,
    pub reading: String,
    pub rules: String,
}

struct ValidatedIndex {
    title: String,
    value: serde_json::Value,
}

struct TermRowLocation {
    bank_name: String,
    row_idx: usize,
}

pub struct DictDatabase {
    pub conn: Connection,
    /// Unique id per opened database instance (used to invalidate lookup caches when the
    /// dictionary is swapped out, e.g. after a sync).
    pub generation: u64,
    /// Particle-swap index for expressions (built lazily in the background).
    particle_index: Arc<RwLock<Option<Arc<ParticleIndex>>>>,
    db_path: Option<PathBuf>,
}

impl DictDatabase {
    fn from_conn(conn: Connection, db_path: Option<PathBuf>) -> Self {
        Self {
            conn,
            generation: DB_GENERATION.fetch_add(1, Ordering::Relaxed),
            particle_index: Arc::new(RwLock::new(None)),
            db_path,
        }
    }

    /// Opens an existing dictionary SQLite database in read-only mode for lookups.
    /// Also kicks off a background build of the particle-swap index using a separate
    /// read-only connection so the UI thread is never blocked.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path_buf = path.as_ref().to_path_buf();
        let conn = Self::open_read_only_conn(&path_buf)?;
        let db = Self::from_conn(conn, Some(path_buf.clone()));
        super::lookup::invalidate_scan_cache();

        let slot = db.particle_index.clone();
        std::thread::Builder::new()
            .name("dict-particle-index".into())
            .spawn(move || {
                let started = std::time::Instant::now();
                let result = Self::open_read_only_conn(&path_buf)
                    .map(|bg_conn| Self::from_conn(bg_conn, Some(path_buf.clone())))
                    .and_then(|bg_db| ParticleIndex::build(&bg_db));
                match result {
                    Ok(index) => {
                        tracing::info!(
                            "Built particle-swap index with {} expressions in {:?}",
                            index.len(),
                            started.elapsed()
                        );
                        if let Ok(mut lock) = slot.write() {
                            *lock = Some(Arc::new(index));
                        }
                    }
                    Err(e) => tracing::warn!("Failed to build particle-swap index: {e}"),
                }
            })
            .ok();

        Ok(db)
    }

    fn open_read_only_conn(path: &Path) -> Result<Connection> {
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                | rusqlite::OpenFlags::SQLITE_OPEN_URI
                | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .context("Failed to open dictionary database")?;

        // Fast read pragma
        let _ = conn.execute_batch("PRAGMA query_only = ON; PRAGMA cache_size = -64000;");
        Ok(conn)
    }

    /// Creates or connects to a dictionary SQLite database for reading/writing.
    pub fn open_or_create<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path_ref = path.as_ref();
        let conn =
            Connection::open(path_ref).context("Failed to open/create dictionary database")?;
        Self::init_schema(&conn)?;
        let db_path = (path_ref != Path::new(":memory:")).then(|| path_ref.to_path_buf());
        Ok(Self::from_conn(conn, db_path))
    }

    /// Returns the particle-swap index if it has finished building.
    pub fn particle_index(&self) -> Option<Arc<ParticleIndex>> {
        self.particle_index.read().ok().and_then(|g| g.clone())
    }

    /// Synchronously (re)builds the particle-swap index from this connection.
    pub fn rebuild_particle_index(&self) -> Result<()> {
        let index = ParticleIndex::build(self)?;
        if let Ok(mut lock) = self.particle_index.write() {
            *lock = Some(Arc::new(index));
        }
        Ok(())
    }

    fn init_tables(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS metadata (
                key TEXT PRIMARY KEY,
                value TEXT
            );
            CREATE TABLE IF NOT EXISTS terms (
                term TEXT,
                reading TEXT,
                definition_tags TEXT,
                rules TEXT,
                score REAL,
                glossary TEXT,
                sequence INT,
                term_tags TEXT
            );
            CREATE TABLE IF NOT EXISTS particle_expressions (
                term TEXT NOT NULL,
                reading TEXT NOT NULL
            );
            ",
        )?;
        Ok(())
    }

    fn init_indexes(conn: &Connection) -> Result<()> {
        conn.execute_batch(
            "
            CREATE INDEX IF NOT EXISTS idx_terms_term ON terms(term);
            CREATE INDEX IF NOT EXISTS idx_terms_reading ON terms(reading);
            ",
        )?;
        Ok(())
    }

    fn init_schema(conn: &Connection) -> Result<()> {
        Self::init_tables(conn)?;
        Self::init_indexes(conn)?;
        Ok(())
    }

    fn persist_metadata_kv(&self, entry: &MetadataEntry) {
        let sql = "INSERT OR REPLACE INTO metadata (key, value) VALUES (?1, ?2)";
        if self
            .conn
            .execute(sql, params![entry.key, entry.value])
            .is_ok()
        {
            return;
        }
        let Some(rw_conn) = self
            .db_path
            .as_deref()
            .and_then(|p| Connection::open(p).ok())
        else {
            return;
        };
        let _ = rw_conn.busy_timeout(std::time::Duration::from_millis(250));
        let _ = rw_conn.execute(sql, params![entry.key, entry.value]);
    }

    pub(crate) fn persist_particle_expressions(&self, pairs: &[(String, String)]) {
        if write_particle_expressions_tx(&self.conn, pairs).is_ok() {
            return;
        }
        let Some(rw_conn) = self
            .db_path
            .as_deref()
            .and_then(|p| Connection::open(p).ok())
        else {
            return;
        };
        let _ = rw_conn.busy_timeout(std::time::Duration::from_secs(5));
        let _ = write_particle_expressions_tx(&rw_conn, pairs);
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

    fn resolve_total_entries(&self, map: &mut HashMap<String, String>) -> usize {
        if let Some(n) = map
            .remove("total_entries")
            .and_then(|v| v.trim().parse::<usize>().ok())
        {
            return n;
        }
        let count: usize = self
            .conn
            .query_row("SELECT COUNT(*) FROM terms", [], |r| r.get(0))
            .unwrap_or(0);
        if count > 0 {
            self.persist_metadata_kv(&MetadataEntry {
                key: "total_entries".to_string(),
                value: count.to_string(),
            });
        }
        count
    }

    /// Loads the stored dictionary metadata from the `metadata` table.
    pub fn get_metadata(&self) -> Result<DictMetadata> {
        let mut map = self.read_metadata_map()?;
        let total_entries = self.resolve_total_entries(&mut map);

        Ok(DictMetadata {
            title: map
                .remove("title")
                .unwrap_or_else(|| "Unknown Dictionary".to_string()),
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

    /// Looks up terms corresponding to candidate words and deinflections.
    pub fn find_terms(&self, candidates: &[DeinflectionCandidate]) -> Result<Vec<TermEntry>> {
        if candidates.is_empty() {
            return Ok(Vec::new());
        }

        let mut stmt = self.conn.prepare_cached(
            "SELECT term, reading, definition_tags, rules, score, glossary, sequence, term_tags 
             FROM terms 
             WHERE term = ?1 OR reading = ?1 OR term = ?2 OR reading = ?2
             ORDER BY score DESC LIMIT 100",
        )?;

        let mut entries = Vec::new();
        let mut seen_keys = HashSet::new();
        for candidate in candidates {
            collect_candidate_entries(&mut stmt, candidate, &mut seen_keys, &mut entries)?;
        }
        entries.sort_by(compare_term_entries);
        Ok(entries)
    }

    /// Indexes a Yomitan zip archive into an SQLite database file (alias for `build_database_from_zip`).
    pub fn import_zip<F, P1: AsRef<Path>, P2: AsRef<Path>>(
        zip_path: P1,
        db_path: P2,
        progress_cb: F,
    ) -> Result<DictMetadata>
    where
        F: FnMut(&str, f32),
    {
        Self::build_database_from_zip(zip_path, db_path, progress_cb)
    }

    /// Indexes a Yomitan zip archive into an SQLite database file.
    pub fn build_database_from_zip<F, P1: AsRef<Path>, P2: AsRef<Path>>(
        zip_path: P1,
        db_path: P2,
        mut progress_cb: F,
    ) -> Result<DictMetadata>
    where
        F: FnMut(&str, f32),
    {
        let zip_file = File::open(&zip_path).context("Failed to open dictionary zip archive")?;
        let mut archive = zip::ZipArchive::new(zip_file).context("Failed to parse zip archive")?;

        progress_cb("Reading dictionary metadata...", 0.05);
        let validated_index = read_and_validate_index(&mut archive)?;
        let term_bank_names = discover_term_bank_names(&mut archive)?;

        if let Some(parent) = db_path.as_ref().parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp_db_path = db_path.as_ref().with_extension("db.tmp");
        let _ = std::fs::remove_file(&tmp_db_path);

        let inputs = ImportInputs {
            index: validated_index,
            bank_names: term_bank_names,
            paths: TempDbPaths {
                tmp: tmp_db_path.clone(),
                target: db_path.as_ref().to_path_buf(),
            },
        };
        let import_result = build_temp_database(&mut archive, &inputs, &mut progress_cb);
        if import_result.is_err() && tmp_db_path.exists() {
            let _ = std::fs::remove_file(&tmp_db_path);
        }
        import_result
    }
}

struct TempDbPaths {
    tmp: PathBuf,
    target: PathBuf,
}

struct ImportInputs {
    index: ValidatedIndex,
    bank_names: Vec<String>,
    paths: TempDbPaths,
}

fn write_particle_expressions_tx(
    conn: &Connection,
    pairs: &[(String, String)],
) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS metadata (key TEXT PRIMARY KEY, value TEXT);
         CREATE TABLE IF NOT EXISTS particle_expressions (term TEXT NOT NULL, reading TEXT NOT NULL);",
    )?;
    let already_ready: Option<String> = tx
        .query_row(
            "SELECT value FROM metadata WHERE key = 'particle_expressions_ready'",
            [],
            |r| r.get(0),
        )
        .ok();
    if already_ready.as_deref() == Some("1") {
        return Ok(());
    }
    tx.execute("DELETE FROM particle_expressions", [])?;
    {
        let mut stmt =
            tx.prepare("INSERT INTO particle_expressions (term, reading) VALUES (?1, ?2)")?;
        for (term, reading) in pairs {
            stmt.execute(params![term, reading])?;
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO metadata (key, value) VALUES ('particle_expressions_ready', '1')",
        [],
    )?;
    tx.commit()
}

pub(super) fn compare_verbatim_priority(a: &TermEntry, b: &TermEntry) -> std::cmp::Ordering {
    b.inflection_reasons
        .is_empty()
        .cmp(&a.inflection_reasons.is_empty())
}

fn compare_term_entries(a: &TermEntry, b: &TermEntry) -> std::cmp::Ordering {
    compare_verbatim_priority(a, b).then_with(|| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    })
}

fn candidate_matches_row(candidate: &DeinflectionCandidate, target: &EntryMatchTarget) -> bool {
    if candidate.rules != 0 && (parse_rule_flags(&target.rules) & candidate.rules) == 0 {
        return false;
    }
    // Reject false matches where a mixed Katakana+Hiragana candidate only matched by folding
    // Katakana into Hiragana across an unrelated word.
    is_valid_mixed_kana_match(candidate, target)
}

fn row_to_term_entry(
    row: &rusqlite::Row<'_>,
    target: EntryMatchTarget,
    sequence: i64,
    candidate: &DeinflectionCandidate,
) -> rusqlite::Result<TermEntry> {
    let glossary_raw: String = row.get(5)?;
    Ok(TermEntry {
        term: target.term,
        reading: target.reading,
        definition_tags: row.get(2)?,
        rules: target.rules,
        score: row.get(4)?,
        glossary: parse_glossary_json(&glossary_raw),
        sequence,
        term_tags: row.get(7)?,
        inflection_reasons: candidate.reasons.clone(),
        frequency: None,
        pitches: Vec::new(),
        custom_name_id: None,
        custom_tag: None,
    })
}

fn collect_candidate_entries(
    stmt: &mut rusqlite::CachedStatement<'_>,
    candidate: &DeinflectionCandidate,
    seen_keys: &mut HashSet<(String, String, i64)>,
    entries: &mut Vec<TermEntry>,
) -> Result<()> {
    let alt_kana = to_alternate_kana(&candidate.term);
    let alt = alt_kana.as_deref().unwrap_or(&candidate.term);
    let mut rows = stmt.query(params![candidate.term, alt])?;
    let mut matched = 0usize;

    while let Some(row) = rows.next()? {
        let target = EntryMatchTarget {
            term: row.get(0)?,
            reading: row.get(1)?,
            rules: row.get(3)?,
        };
        if !candidate_matches_row(candidate, &target) {
            continue;
        }
        let sequence: i64 = row.get(6)?;
        if !seen_keys.insert((target.term.clone(), target.reading.clone(), sequence)) {
            continue;
        }
        entries.push(row_to_term_entry(row, target, sequence, candidate)?);
        matched += 1;
        if matched >= 20 {
            break;
        }
    }
    Ok(())
}

fn validate_index_format(index_obj: &serde_json::Map<String, serde_json::Value>) -> Result<()> {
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

fn read_and_validate_index(archive: &mut zip::ZipArchive<File>) -> Result<ValidatedIndex> {
    let index_entry_name = (0..archive.len())
        .filter_map(|i| archive.by_index(i).ok().map(|f| f.name().to_string()))
        .find(|name| name == "index.json" || name.ends_with("/index.json"))
        .ok_or_else(|| {
            anyhow::anyhow!("Invalid Yomitan dictionary: missing index.json in archive")
        })?;

    let index_val: serde_json::Value = {
        let mut index_file = archive.by_name(&index_entry_name)?;
        serde_json::from_reader(&mut index_file)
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

    validate_index_format(index_obj)?;
    Ok(ValidatedIndex {
        title,
        value: index_val,
    })
}

fn discover_term_bank_names(archive: &mut zip::ZipArchive<File>) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for i in 0..archive.len() {
        let name = archive.by_index(i)?.name().to_string();
        if name.ends_with(".json")
            && name.contains("term_bank_")
            && !name.contains("term_meta_bank_")
        {
            names.push(name);
        }
    }
    names.sort_by(|a, b| {
        extract_term_bank_number(a)
            .cmp(&extract_term_bank_number(b))
            .then_with(|| a.cmp(b))
    });
    if names.is_empty() {
        anyhow::bail!("No term bank files found in dictionary archive");
    }
    Ok(names)
}

fn write_index_metadata(
    conn: &mut Connection,
    index_obj: &serde_json::Map<String, serde_json::Value>,
) -> Result<()> {
    let tx = conn.transaction()?;
    {
        let mut stmt =
            tx.prepare("INSERT OR REPLACE INTO metadata (key, value) VALUES (?1, ?2)")?;
        for (k, v) in index_obj {
            let val_str = v
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| v.to_string());
            stmt.execute(params![k, val_str])?;
        }
    }
    tx.commit()?;
    Ok(())
}

struct TermImportAccumulator {
    total_inserted: usize,
    batch: Vec<ParsedTermRow>,
    particle_seen: HashSet<(String, String)>,
    particle_pairs: Vec<(String, String)>,
}

impl TermImportAccumulator {
    fn new() -> Self {
        Self {
            total_inserted: 0,
            batch: Vec::with_capacity(5000),
            particle_seen: HashSet::new(),
            particle_pairs: Vec::new(),
        }
    }

    fn record_row(&mut self, conn: &mut Connection, row: ParsedTermRow) -> Result<()> {
        let has_particle = super::particles::has_interior_swappable_particle(&row.term)
            || super::particles::has_interior_swappable_particle(&row.reading);
        if has_particle && row.glossary.contains("\"code\":\"exp\"") {
            let pair = (row.term.clone(), row.reading.clone());
            if self.particle_seen.insert(pair.clone()) {
                self.particle_pairs.push(pair);
            }
        }
        self.batch.push(row);
        self.total_inserted += 1;
        if self.batch.len() >= 5000 {
            flush_term_batch(conn, &mut self.batch)?;
        }
        Ok(())
    }
}

fn import_single_term_bank(
    archive: &mut zip::ZipArchive<File>,
    conn: &mut Connection,
    bank_name: &str,
    acc: &mut TermImportAccumulator,
) -> Result<()> {
    let mut file = archive.by_name(bank_name)?;
    let bank_entries: serde_json::Value = serde_json::from_reader(&mut file)
        .with_context(|| format!("Failed to parse JSON in {bank_name}"))?;
    let arr = bank_entries.as_array().ok_or_else(|| {
        anyhow::anyhow!("Invalid term bank {bank_name}: root must be a JSON array")
    })?;
    if arr.is_empty() {
        anyhow::bail!("Invalid term bank {bank_name}: term bank array is empty");
    }
    for (row_idx, item) in arr.iter().enumerate() {
        let loc = TermRowLocation {
            bank_name: bank_name.to_string(),
            row_idx,
        };
        let row = parse_and_validate_term_row(item, &loc)?;
        acc.record_row(conn, row)?;
    }
    Ok(())
}

fn import_all_term_banks(
    archive: &mut zip::ZipArchive<File>,
    conn: &mut Connection,
    bank_names: &[String],
    progress_cb: &mut dyn FnMut(&str, f32),
) -> Result<TermImportAccumulator> {
    let mut acc = TermImportAccumulator::new();
    let total_banks = bank_names.len();
    for (idx, name) in bank_names.iter().enumerate() {
        let progress = 0.05 + 0.85 * (idx as f32 / total_banks as f32);
        progress_cb(
            &format!("Importing term bank {}/{total_banks}...", idx + 1),
            progress,
        );
        import_single_term_bank(archive, conn, name, &mut acc)?;
    }
    if !acc.batch.is_empty() {
        flush_term_batch(conn, &mut acc.batch)?;
    }
    if acc.total_inserted == 0 {
        anyhow::bail!("Dictionary archive contains zero valid term entries");
    }
    Ok(acc)
}

fn persist_import_summary(
    conn: &mut Connection,
    total_inserted: usize,
    particle_pairs: &[(String, String)],
) -> Result<()> {
    let tx = conn.transaction()?;
    {
        let mut stmt =
            tx.prepare("INSERT INTO particle_expressions (term, reading) VALUES (?1, ?2)")?;
        for (term, reading) in particle_pairs {
            stmt.execute(params![term, reading])?;
        }
    }
    tx.execute(
        "INSERT OR REPLACE INTO metadata (key, value) VALUES ('total_entries', ?1)",
        params![total_inserted.to_string()],
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO metadata (key, value) VALUES ('particle_expressions_ready', '1')",
        [],
    )?;
    tx.commit()?;
    Ok(())
}

fn verify_temp_database(conn: &Connection, expected_count: usize) -> Result<()> {
    let db_count: usize = conn.query_row("SELECT COUNT(*) FROM terms", [], |r| r.get(0))?;
    if db_count != expected_count || db_count == 0 {
        anyhow::bail!(
            "Temporary dictionary verification failed: expected {expected_count} rows, found {db_count}"
        );
    }
    let title_count: usize = conn.query_row(
        "SELECT COUNT(*) FROM metadata WHERE key = 'title' AND length(trim(value)) > 0",
        [],
        |r| r.get(0),
    )?;
    if title_count == 0 {
        anyhow::bail!("Temporary dictionary verification failed: missing title metadata");
    }
    let integrity: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    if !integrity.eq_ignore_ascii_case("ok") {
        anyhow::bail!("Temporary dictionary failed SQLite integrity check: {integrity}");
    }
    Ok(())
}

fn publish_temp_database(conn: Connection, paths: &TempDbPaths) -> Result<()> {
    conn.cache_flush()
        .context("Failed to flush SQLite statement cache")?;
    conn.close()
        .map_err(|(_, e)| e)
        .context("Failed to close temporary SQLite database cleanly")?;
    std::fs::rename(&paths.tmp, &paths.target)
        .context("Failed to atomically move new dictionary database into place")?;

    let verified = DictDatabase::open_read_only_conn(&paths.target)?;
    let verified_count: usize =
        verified.query_row("SELECT COUNT(*) FROM terms", [], |r| r.get(0))?;
    if verified_count == 0 {
        anyhow::bail!("Published dictionary database verification failed: zero entries");
    }
    Ok(())
}

fn build_temp_database(
    archive: &mut zip::ZipArchive<File>,
    inputs: &ImportInputs,
    progress_cb: &mut dyn FnMut(&str, f32),
) -> Result<DictMetadata> {
    let mut conn = Connection::open(&inputs.paths.tmp)
        .context("Failed to create temporary SQLite database")?;
    conn.execute_batch(
        "PRAGMA synchronous = OFF; PRAGMA journal_mode = MEMORY;
         PRAGMA temp_store = MEMORY; PRAGMA cache_size = -128000;",
    )?;
    DictDatabase::init_tables(&conn)?;

    let mut meta: DictMetadata =
        serde_json::from_value(inputs.index.value.clone()).unwrap_or_default();
    meta.title = inputs.index.title.clone();
    if let Some(index_obj) = inputs.index.value.as_object() {
        write_index_metadata(&mut conn, index_obj)?;
    }

    let acc = import_all_term_banks(archive, &mut conn, &inputs.bank_names, progress_cb)?;
    persist_import_summary(&mut conn, acc.total_inserted, &acc.particle_pairs)?;

    progress_cb("Building lookup indexes...", 0.93);
    DictDatabase::init_indexes(&conn)?;
    verify_temp_database(&conn, acc.total_inserted)?;

    progress_cb("Finalizing dictionary...", 0.98);
    publish_temp_database(conn, &inputs.paths)?;

    meta.total_entries = acc.total_inserted;
    progress_cb("Dictionary ready!", 1.0);
    Ok(meta)
}

fn flush_term_batch(conn: &mut Connection, batch: &mut Vec<ParsedTermRow>) -> Result<()> {
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO terms (term, reading, definition_tags, rules, score, glossary, sequence, term_tags)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        for row in batch.drain(..) {
            stmt.execute(params![
                row.term,
                row.reading,
                row.definition_tags,
                row.rules,
                row.score,
                row.glossary,
                row.sequence,
                row.term_tags
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn extract_term_bank_number(name: &str) -> u64 {
    if let Some(pos) = name.find("term_bank_") {
        let rest = &name[pos + "term_bank_".len()..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<u64>() {
            return n;
        }
    }
    u64::MAX
}

fn parse_nullable_string(
    val: Option<&serde_json::Value>,
    field_name: &str,
    loc: &TermRowLocation,
) -> Result<String> {
    match val {
        None | Some(serde_json::Value::Null) => Ok(String::new()),
        Some(serde_json::Value::String(s)) => Ok(s.clone()),
        _ => anyhow::bail!(
            "Invalid term row #{} in {}: {field_name} must be a string or null",
            loc.row_idx,
            loc.bank_name
        ),
    }
}

fn validate_glossary_field(val: &serde_json::Value, loc: &TermRowLocation) -> Result<String> {
    let gloss_arr = val.as_array().ok_or_else(|| {
        anyhow::anyhow!(
            "Invalid term row #{} in {}: glossary must be a JSON array",
            loc.row_idx,
            loc.bank_name
        )
    })?;
    if gloss_arr.is_empty() {
        anyhow::bail!(
            "Invalid term row #{} in {}: glossary array must not be empty",
            loc.row_idx,
            loc.bank_name
        );
    }
    let all_valid = gloss_arr.iter().all(|g_item| match g_item {
        serde_json::Value::String(s) => !s.trim().is_empty(),
        serde_json::Value::Object(o) => !o.is_empty(),
        serde_json::Value::Array(a) => !a.is_empty(),
        _ => false,
    });
    if !all_valid {
        anyhow::bail!(
            "Invalid term row #{} in {}: glossary contains invalid or empty definition",
            loc.row_idx,
            loc.bank_name
        );
    }
    serde_json::to_string(val).context("Failed to serialize validated glossary JSON")
}

fn parse_sequence_field(val: Option<&serde_json::Value>, loc: &TermRowLocation) -> Result<i64> {
    match val {
        None | Some(serde_json::Value::Null) => Ok(0),
        Some(v) => v.as_i64().ok_or_else(|| {
            anyhow::anyhow!(
                "Invalid term row #{} in {}: sequence must be an integer",
                loc.row_idx,
                loc.bank_name
            )
        }),
    }
}

fn require_string_field(
    val: &serde_json::Value,
    field_name: &str,
    loc: &TermRowLocation,
) -> Result<String> {
    val.as_str().map(str::to_string).ok_or_else(|| {
        anyhow::anyhow!(
            "Invalid term row #{} in {}: {field_name} must be a string",
            loc.row_idx,
            loc.bank_name
        )
    })
}

fn require_non_empty_string_field(
    val: &serde_json::Value,
    field_name: &str,
    loc: &TermRowLocation,
) -> Result<String> {
    val.as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Invalid term row #{} in {}: {field_name} must be a non-empty string",
                loc.row_idx,
                loc.bank_name
            )
        })
}

fn require_finite_score(val: &serde_json::Value, loc: &TermRowLocation) -> Result<f64> {
    val.as_f64().filter(|v| v.is_finite()).ok_or_else(|| {
        anyhow::anyhow!(
            "Invalid term row #{} in {}: score must be a finite number",
            loc.row_idx,
            loc.bank_name
        )
    })
}

fn parse_and_validate_term_row(
    item: &serde_json::Value,
    loc: &TermRowLocation,
) -> Result<ParsedTermRow> {
    let fields = item.as_array().ok_or_else(|| {
        anyhow::anyhow!(
            "Invalid term row #{} in {}: row must be a JSON array",
            loc.row_idx,
            loc.bank_name
        )
    })?;
    if fields.len() < 6 {
        anyhow::bail!(
            "Invalid term row #{} in {}: expected at least 6 elements, got {}",
            loc.row_idx,
            loc.bank_name,
            fields.len()
        );
    }
    Ok(ParsedTermRow {
        term: require_non_empty_string_field(&fields[0], "expression", loc)?,
        reading: require_string_field(&fields[1], "reading", loc)?,
        definition_tags: parse_nullable_string(Some(&fields[2]), "definition_tags", loc)?,
        rules: require_string_field(&fields[3], "rules", loc)?,
        score: require_finite_score(&fields[4], loc)?,
        glossary: validate_glossary_field(&fields[5], loc)?,
        sequence: parse_sequence_field(fields.get(6), loc)?,
        term_tags: parse_nullable_string(fields.get(7), "term_tags", loc)?,
    })
}

/// Converts Katakana to Hiragana (e.g. "ラーメン" -> "らーめん", "ダメ" -> "だめ")
pub fn katakana_to_hiragana(s: &str) -> String {
    s.chars()
        .map(|c| {
            let u = c as u32;
            if (0x30A1..=0x30F6).contains(&u) {
                std::char::from_u32(u - 0x60).unwrap_or(c)
            } else {
                c
            }
        })
        .collect()
}

/// Converts Hiragana to Katakana (e.g. "なにか" -> "ナニカ", "だめ" -> "ダメ")
pub fn hiragana_to_katakana(s: &str) -> String {
    s.chars()
        .map(|c| {
            let u = c as u32;
            if (0x3041..=0x3096).contains(&u) {
                std::char::from_u32(u + 0x60).unwrap_or(c)
            } else {
                c
            }
        })
        .collect()
}

/// Returns true if the character is a Hiragana letter (`ぁ`..=`ゖ`).
pub fn is_hiragana(c: char) -> bool {
    (0x3041..=0x3096).contains(&(c as u32))
}

/// Returns true if the character is a Katakana letter (`ァ`..=`ヺ`, excluding `ー`).
pub fn is_katakana(c: char) -> bool {
    (0x30A1..=0x30FA).contains(&(c as u32))
}

/// Returns true if the string contains any Hiragana letter.
pub fn has_hiragana(s: &str) -> bool {
    s.chars().any(is_hiragana)
}

/// Returns true if the string contains any Katakana letter.
pub fn has_katakana(s: &str) -> bool {
    s.chars().any(is_katakana)
}

fn middle_hiragana_runs_present(middle: &[char], entry_term: &str) -> bool {
    if !middle.iter().any(|&c| is_hiragana(c)) {
        return true;
    }
    if !contains_kanji(entry_term) {
        return false;
    }
    let mut idx = 0;
    while idx < middle.len() {
        if !is_hiragana(middle[idx]) {
            idx += 1;
            continue;
        }
        let start = idx;
        while idx < middle.len() && is_hiragana(middle[idx]) {
            idx += 1;
        }
        let run: String = middle[start..idx].iter().collect();
        if !entry_term.contains(&run) {
            return false;
        }
    }
    true
}

fn matches_honorific_suffix(trail_hira: &str, target: &EntryMatchTarget) -> bool {
    let entry_term = target.term.as_str();
    match trail_hira {
        "さま" => entry_term.ends_with("さま") || entry_term.ends_with('様'),
        "さん" => entry_term.ends_with("さん"),
        "ちゃん" => entry_term.ends_with("ちゃん"),
        "くん" => entry_term.ends_with("くん") || entry_term.ends_with('君'),
        "たち" | "だち" => entry_term.ends_with(trail_hira) || entry_term.ends_with('達'),
        "ども" => entry_term.ends_with("ども") || entry_term.ends_with('共'),
        "どの" => entry_term.ends_with("どの") || entry_term.ends_with('殿'),
        _ => false,
    }
}

fn matches_trailing_hiragana(
    cand: &DeinflectionCandidate,
    trail_hira: &str,
    target: &EntryMatchTarget,
) -> bool {
    let has_kanji_or_kata = contains_kanji(&target.term) || has_katakana(&target.term);
    if trail_hira.is_empty() {
        return has_kanji_or_kata;
    }
    if cand.rules != 0 {
        return true;
    }
    if has_kanji_or_kata && matches_honorific_suffix(trail_hira, target) {
        return true;
    }
    // Base-form headword with Kanji/Katakana stem + Hiragana okurigana/auxiliary:
    // require either an inflectable rule tag or a 2+ char Hiragana suffix.
    if has_kanji_or_kata && target.term.ends_with(trail_hira) {
        return parse_rule_flags(&target.rules) != 0 || trail_hira.chars().count() >= 2;
    }
    false
}

/// Checks whether a candidate containing mixed Katakana and Hiragana can legitimately
/// match a dictionary entry `(target.term, target.reading, target.rules)`.
pub fn is_valid_mixed_kana_match(cand: &DeinflectionCandidate, target: &EntryMatchTarget) -> bool {
    if !has_katakana(&cand.term) || !has_hiragana(&cand.term) {
        return true;
    }
    if target.term == cand.term || target.reading == cand.term {
        return true;
    }

    let chars: Vec<char> = cand.term.chars().collect();
    let lead_len = chars.iter().take_while(|&&c| is_hiragana(c)).count();
    let trail_len = chars.iter().rev().take_while(|&&c| is_hiragana(c)).count();
    if lead_len + trail_len >= chars.len() {
        return false;
    }

    let lead_hira: String = chars[..lead_len].iter().collect();
    let trail_hira: String = chars[chars.len() - trail_len..].iter().collect();
    let middle = &chars[lead_len..chars.len() - trail_len];

    let has_kanji_or_kata = contains_kanji(&target.term) || has_katakana(&target.term);
    if !lead_hira.is_empty() && (!has_kanji_or_kata || !target.term.starts_with(&lead_hira)) {
        return false;
    }
    if !middle_hiragana_runs_present(middle, &target.term) {
        return false;
    }
    matches_trailing_hiragana(cand, &trail_hira, target)
}

/// Returns the alternate kana representation if the string contains Hiragana or Katakana.
pub fn to_alternate_kana(s: &str) -> Option<String> {
    let has_kata = has_katakana(s);
    let has_hira = has_hiragana(s);
    if has_kata {
        Some(katakana_to_hiragana(s))
    } else if has_hira {
        Some(hiragana_to_katakana(s))
    } else {
        None
    }
}

/// Returns true if the string contains any CJK Kanji character.
pub fn contains_kanji(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c,
            '\u{3400}'..='\u{4DBF}'
                | '\u{4E00}'..='\u{9FFF}'
                | '\u{F900}'..='\u{FAFF}'
                | '\u{20000}'..='\u{2EBE0}'
        )
    })
}

/// Parses the raw JSON glossary string into `GlossaryEntry` items.
pub fn parse_glossary_json(raw: &str) -> Vec<GlossaryEntry> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return vec![GlossaryEntry::Text(raw.to_string())];
    };

    match val {
        serde_json::Value::Array(arr) => arr
            .into_iter()
            .map(|item| match item {
                serde_json::Value::String(s) => GlossaryEntry::Text(s),
                structured => GlossaryEntry::Structured(structured),
            })
            .collect(),
        serde_json::Value::String(s) => vec![GlossaryEntry::Text(s)],
        other => vec![GlossaryEntry::Structured(other)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_database_crud_and_query() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("test.db");

        let db = DictDatabase::open_or_create(&db_path).unwrap();
        db.conn
            .execute(
                "INSERT INTO metadata (key, value) VALUES ('title', 'Test Jitendex'), ('revision', '2026.08.11.0')",
                [],
            )
            .unwrap();

        db.conn
            .execute(
                "INSERT INTO terms VALUES ('食べる', 'たべる', 'v1 vt', 'v1', 200.0, '[\"to eat\"]', 100, '')",
                [],
            )
            .unwrap();

        let meta = db.get_metadata().unwrap();
        assert_eq!(meta.title, "Test Jitendex");
        assert_eq!(meta.revision, "2026.08.11.0");
        assert_eq!(meta.total_entries, 1);

        // Test finding verbatim term
        let cands = vec![DeinflectionCandidate {
            term: "食べる".to_string(),
            rules: 0,
            reasons: vec![],
        }];
        let results = db.find_terms(&cands).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].term, "食べる");
        assert_eq!(results[0].reading, "たべる");

        // Test finding deinflected term matching rules
        let cands = vec![DeinflectionCandidate {
            term: "食べる".to_string(),
            rules: super::super::deinflect::RULE_V1,
            reasons: vec!["past".to_string()],
        }];
        let results = db.find_terms(&cands).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].inflection_reasons, vec!["past"]);

        // Test finding term with non-matching rules (should reject)
        let cands = vec![DeinflectionCandidate {
            term: "食べる".to_string(),
            rules: super::super::deinflect::RULE_V5, // wrong rule!
            reasons: vec!["past".to_string()],
        }];
        let results = db.find_terms(&cands).unwrap();
        assert_eq!(results.len(), 0);
    }

    #[test]
    fn test_build_database_from_zip() {
        use std::io::Write;
        let dir = tempdir().unwrap();
        let zip_path = dir.path().join("dict.zip");
        let db_path = dir.path().join("out.db");

        // Create a mock Yomitan zip file
        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);

            zip.start_file("index.json", options).unwrap();
            let index_json = serde_json::json!({
                "title": "Jitendex Mini",
                "revision": "2026.10.02",
                "format": 3
            });
            zip.write_all(index_json.to_string().as_bytes()).unwrap();

            zip.start_file("term_bank_1.json", options).unwrap();
            let bank_json = serde_json::json!([
                ["走る", "はしる", "v5r", "v5", 180.0, ["to run"], 1, ""],
                ["読む", "よむ", "v5m", "v5", 190.0, ["to read"], 2, ""]
            ]);
            zip.write_all(bank_json.to_string().as_bytes()).unwrap();

            zip.finish().unwrap();
        }

        let meta = DictDatabase::build_database_from_zip(&zip_path, &db_path, |_, _| {}).unwrap();
        assert_eq!(meta.title, "Jitendex Mini");
        assert_eq!(meta.revision, "2026.10.02");
        assert_eq!(meta.total_entries, 2);

        // Open newly indexed database and query
        let db = DictDatabase::open(&db_path).unwrap();
        let cands = vec![DeinflectionCandidate {
            term: "走る".to_string(),
            rules: 0,
            reasons: vec![],
        }];
        let results = db.find_terms(&cands).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].term, "走る");
        assert_eq!(results[0].reading, "はしる");
    }

    #[test]
    fn test_contains_kanji() {
        assert!(contains_kanji("秋"));
        assert!(contains_kanji("食べる"));
        assert!(contains_kanji("危急存亡の秋"));
        assert!(!contains_kanji("あき"));
        assert!(!contains_kanji("とき"));
        assert!(!contains_kanji("ラーメン"));
        assert!(!contains_kanji("abc 123 !?"));
    }

    fn write_test_zip(path: &Path, entries: &[(&str, &str)]) {
        use std::io::Write;
        let file = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (name, content) in entries {
            zip.start_file(*name, options).unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn test_import_zip_rejects_invalid_archives_and_preserves_existing_db() {
        let dir = tempdir().unwrap();
        let db_path = dir.path().join("jitendex.db");

        // 1. Seed a valid 1-row database with "食べる"
        let seed_zip = dir.path().join("seed.zip");
        write_test_zip(
            &seed_zip,
            &[
                (
                    "index.json",
                    r#"{"title":"Seeded Jitendex","revision":"2026.01.01","format":3}"#,
                ),
                (
                    "term_bank_1.json",
                    r#"[["食べる","たべる","v1 vt","v1",200.0,["to eat"],100,""]]"#,
                ),
            ],
        );
        let seed_meta = DictDatabase::import_zip(&seed_zip, &db_path, |_, _| {}).unwrap();
        assert_eq!(seed_meta.title, "Seeded Jitendex");
        assert_eq!(seed_meta.total_entries, 1);

        let verify_seeded_intact = |db_path: &Path| {
            assert!(
                !db_path.with_extension("db.tmp").exists(),
                "Temporary database file should be cleaned up on failure"
            );
            let db = DictDatabase::open(db_path).unwrap();
            let meta = db.get_metadata().unwrap();
            assert_eq!(meta.title, "Seeded Jitendex");
            assert_eq!(meta.revision, "2026.01.01");
            assert_eq!(meta.total_entries, 1);
            let cands = vec![DeinflectionCandidate {
                term: "食べる".to_string(),
                rules: 0,
                reasons: vec![],
            }];
            let results = db.find_terms(&cands).unwrap();
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].term, "食べる");
            assert_eq!(results[0].reading, "たべる");
        };

        // Case (a): Missing index.json
        let missing_index_zip = dir.path().join("missing_index.zip");
        write_test_zip(
            &missing_index_zip,
            &[(
                "term_bank_1.json",
                r#"[["走る","はしる","v5r","v5",100.0,["to run"],1,""]]"#,
            )],
        );
        assert!(DictDatabase::import_zip(&missing_index_zip, &db_path, |_, _| {}).is_err());
        verify_seeded_intact(&db_path);

        // Case (b): term_bank_1.json containing `{}` instead of `[...]`
        let obj_bank_zip = dir.path().join("obj_bank.zip");
        write_test_zip(
            &obj_bank_zip,
            &[
                (
                    "index.json",
                    r#"{"title":"Broken Dict","revision":"2026.02.01","format":3}"#,
                ),
                ("term_bank_1.json", r#"{}"#),
            ],
        );
        assert!(DictDatabase::import_zip(&obj_bank_zip, &db_path, |_, _| {}).is_err());
        verify_seeded_intact(&db_path);

        // Case (c): Empty term_bank_1.json `[]` (zero imported entries)
        let empty_bank_zip = dir.path().join("empty_bank.zip");
        write_test_zip(
            &empty_bank_zip,
            &[
                (
                    "index.json",
                    r#"{"title":"Empty Dict","revision":"2026.02.01","format":3}"#,
                ),
                ("term_bank_1.json", r#"[]"#),
            ],
        );
        assert!(DictDatabase::import_zip(&empty_bank_zip, &db_path, |_, _| {}).is_err());
        verify_seeded_intact(&db_path);

        // Case (d): Malformed row (empty glossary `[]`)
        let empty_gloss_zip = dir.path().join("empty_gloss.zip");
        write_test_zip(
            &empty_gloss_zip,
            &[
                (
                    "index.json",
                    r#"{"title":"Bad Gloss Dict","revision":"2026.02.01","format":3}"#,
                ),
                (
                    "term_bank_1.json",
                    r#"[["走る","はしる","v5r","v5",100.0,[],1,""]]"#,
                ),
            ],
        );
        assert!(DictDatabase::import_zip(&empty_gloss_zip, &db_path, |_, _| {}).is_err());
        verify_seeded_intact(&db_path);

        // Case (e): Malformed row (fewer than 6 elements)
        let short_row_zip = dir.path().join("short_row.zip");
        write_test_zip(
            &short_row_zip,
            &[
                (
                    "index.json",
                    r#"{"title":"Short Row Dict","revision":"2026.02.01","format":3}"#,
                ),
                ("term_bank_1.json", r#"[["走る","はしる"]]"#),
            ],
        );
        assert!(DictDatabase::import_zip(&short_row_zip, &db_path, |_, _| {}).is_err());
        verify_seeded_intact(&db_path);

        // Finally: A valid archive replaces the database cleanly
        let valid_zip = dir.path().join("valid_update.zip");
        write_test_zip(
            &valid_zip,
            &[
                (
                    "index.json",
                    r#"{"title":"Updated Jitendex","revision":"2026.10.27","format":3}"#,
                ),
                (
                    "term_bank_1.json",
                    r#"[["走る","はしる","v5r","v5",180.0,["to run"],1,""]]"#,
                ),
            ],
        );
        let new_meta = DictDatabase::import_zip(&valid_zip, &db_path, |_, _| {}).unwrap();
        assert_eq!(new_meta.title, "Updated Jitendex");
        assert_eq!(new_meta.total_entries, 1);

        let updated_db = DictDatabase::open(&db_path).unwrap();
        let old_res = updated_db
            .find_terms(&[DeinflectionCandidate {
                term: "食べる".to_string(),
                rules: 0,
                reasons: vec![],
            }])
            .unwrap();
        assert!(old_res.is_empty());
        let new_res = updated_db
            .find_terms(&[DeinflectionCandidate {
                term: "走る".to_string(),
                rules: 0,
                reasons: vec![],
            }])
            .unwrap();
        assert_eq!(new_res.len(), 1);
        assert_eq!(new_res[0].term, "走る");
    }

    #[test]
    fn test_total_entries_persisted_and_backfilled_in_metadata() {
        let dir = tempdir().unwrap();
        let zip_path = dir.path().join("dict_meta.zip");
        let db_path = dir.path().join("dict_meta.db");

        write_test_zip(
            &zip_path,
            &[
                (
                    "index.json",
                    r#"{"title":"Meta Dict","revision":"2026.11.01","format":3}"#,
                ),
                (
                    "term_bank_1.json",
                    r#"[["走る","はしる","v5r","v5",180.0,["to run"],1,""],["読む","よむ","v5m","v5",190.0,["to read"],2,""],["書く","かく","v5k","v5",170.0,["to write"],3,""]]"#,
                ),
            ],
        );

        DictDatabase::build_database_from_zip(&zip_path, &db_path, |_, _| {}).unwrap();

        let stored: String = Connection::open(&db_path)
            .unwrap()
            .query_row(
                "SELECT value FROM metadata WHERE key = 'total_entries'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored, "3");

        // Simulate a legacy DB without `total_entries` opened via read-only `DictDatabase::open`:
        // `get_metadata` must fall back to `COUNT(*)` once and persist `total_entries` to disk.
        Connection::open(&db_path)
            .unwrap()
            .execute("DELETE FROM metadata WHERE key = 'total_entries'", [])
            .unwrap();

        let ro_db = DictDatabase::open(&db_path).unwrap();
        assert_eq!(ro_db.get_metadata().unwrap().total_entries, 3);

        let backfilled: String = Connection::open(&db_path)
            .unwrap()
            .query_row(
                "SELECT value FROM metadata WHERE key = 'total_entries'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(backfilled, "3");
    }
}
