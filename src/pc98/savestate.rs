use crate::pc88::Pc88Config;
use crate::pc98::Pc98Config;
use crate::video::types::RawFrame;
use anyhow::{Context, Result};
use image::imageops::FilterType;
use image::{ImageFormat, RgbaImage};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

static SLOT_GENERATION_COUNTER: AtomicU64 = AtomicU64::new(1);

fn slot_commit_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// Explicitly specified 64-bit FNV-1a digest for platform/compiler-independent identity and integrity hashes.
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Returns the current Unix epoch timestamp in seconds.
pub fn current_unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Number of save-state slots per game (slots `1..=8`).
pub const SAVE_SLOT_COUNT: usize = 8;

/// Standard thumbnail width for save-state preview cards (16:10 CRT aspect).
pub const THUMBNAIL_WIDTH: u32 = 320;
/// Standard thumbnail height for save-state preview cards (16:10 CRT aspect).
pub const THUMBNAIL_HEIGHT: u32 = 200;

/// Metadata persisted alongside each Libretro save-state slot (`slot_{n}.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveStateMeta {
    pub slot: u8,
    pub created_at: i64,
    pub system: String,
    pub game_key: String,
    pub game_title: String,
    #[serde(default)]
    pub fdd1_path: String,
    #[serde(default)]
    pub fdd2_path: String,
    #[serde(default)]
    pub hdd1_path: String,
    #[serde(default)]
    pub tape_path: String,
    pub resolution: (u32, u32),
    pub size_bytes: usize,
    #[serde(default)]
    pub state_len: Option<u64>,
}

impl SaveStateMeta {
    /// Formats `created_at` (Unix epoch seconds) into local `YYYY-MM-DD HH:MM:SS`.
    pub fn formatted_timestamp(&self) -> String {
        if self.created_at <= 0 {
            return "Unknown time".to_string();
        }
        unsafe {
            let t = self.created_at as libc::time_t;
            let mut tm: libc::tm = std::mem::zeroed();
            if libc::localtime_r(&t, &mut tm).is_null() {
                return "Unknown time".to_string();
            }
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min,
                tm.tm_sec
            )
        }
    }

    /// Formats `size_bytes` into a compact human-readable string (`KB` / `MB`).
    pub fn formatted_size(&self) -> String {
        if self.size_bytes >= 1024 * 1024 {
            format!("{:.2} MB", self.size_bytes as f64 / (1024.0 * 1024.0))
        } else if self.size_bytes >= 1024 {
            format!("{} KB", (self.size_bytes + 512) / 1024)
        } else {
            format!("{} B", self.size_bytes)
        }
    }

    /// Returns a short label of the primary mounted media when the state was saved.
    pub fn media_label(&self) -> Option<String> {
        for candidate in [
            &self.fdd1_path,
            &self.tape_path,
            &self.hdd1_path,
            &self.fdd2_path,
        ] {
            let trimmed = candidate.trim();
            if !trimmed.is_empty() {
                if let Some(name) = Path::new(trimmed).file_name().and_then(|s| s.to_str()) {
                    return Some(name.to_string());
                }
            }
        }
        None
    }
}

/// Root directory for PC-98 save states (`~/.local/share/michadame/pc98/states`).
pub fn pc98_states_root() -> PathBuf {
    super::core_sync::pc98_base_dir().join("states")
}

/// Root directory for PC-88 save states (`~/.local/share/michadame/pc88/states`).
pub fn pc88_states_root() -> PathBuf {
    crate::pc88::core_sync::pc88_base_dir().join("states")
}

/// Sanitizes an arbitrary game identifier or file stem into a safe directory name or readable slug.
pub fn sanitize_game_key(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_underscore = false;

    for ch in raw.trim().chars() {
        if ch.is_alphanumeric() || ch == '-' || ch == '.' {
            out.push(ch);
            last_underscore = false;
        } else if !last_underscore && !out.is_empty() {
            out.push('_');
            last_underscore = true;
        }
        if out.chars().count() >= 80 {
            break;
        }
    }

    let cleaned = out.trim_matches(|c: char| c == '_' || c == '.').to_string();
    if cleaned.is_empty() {
        "default_system".to_string()
    } else {
        cleaned
    }
}

fn sanitize_slug_prefix(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(48));
    let mut last_underscore = false;
    for ch in raw.trim().chars() {
        if ch.is_alphanumeric() || ch == '-' || ch == '.' {
            out.push(ch);
            last_underscore = false;
        } else if !last_underscore && !out.is_empty() {
            out.push('_');
            last_underscore = true;
        }
        if out.chars().count() >= 48 {
            break;
        }
    }
    let cleaned = out.trim_matches(|c: char| c == '_' || c == '.').to_string();
    if cleaned.is_empty() {
        "game".to_string()
    } else {
        cleaned
    }
}

fn normalize_path_identity(raw_path: &str) -> String {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let p = Path::new(trimmed);
    if let Ok(canon) = fs::canonicalize(p) {
        return canon.to_string_lossy().into_owned();
    }
    let normalized = trimmed.replace('\\', "/");
    let stripped = normalized.trim_end_matches('/');
    if stripped.is_empty() {
        "/".to_string()
    } else {
        stripped.to_string()
    }
}

/// Inputs for deriving a collision-free canonical save-state directory key.
#[derive(Debug, Clone)]
pub struct CanonicalGameKeyInput {
    pub system: String,
    pub root_dir: String,
    pub canonical_identity: String,
    pub readable_hint: String,
}

/// Builds a collision-free save-state directory key combining a human-readable slug and a
/// deterministic 64-bit FNV-1a digest of the system, library root, and canonical game/media identity.
pub fn build_canonical_game_key(input: &CanonicalGameKeyInput) -> String {
    let slug = sanitize_slug_prefix(&input.readable_hint);
    let norm_root = normalize_path_identity(&input.root_dir);
    let payload = format!(
        "michadame-savekey-v2\0system={}\0root={}\0id={}",
        input.system.trim(),
        norm_root,
        input.canonical_identity.trim()
    );
    let digest = fnv1a_64(payload.as_bytes());
    format!("{slug}__{digest:016x}")
}

/// Extracts the legacy slug portion of a canonical `slug__<16hex>` game key, if present.
fn extract_legacy_slug(game_key: &str) -> Option<&str> {
    let (prefix, hex) = game_key.rsplit_once("__")?;
    if hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit()) && !prefix.is_empty() {
        Some(prefix)
    } else {
        None
    }
}

struct SystemGameKeySpec {
    system: String,
    games_dir: String,
    selected_game: String,
    media_paths: Vec<String>,
    default_key: String,
    default_title: String,
}

impl SystemGameKeySpec {
    fn derive_media_game_key(&self, media_path: &str) -> Option<(String, String)> {
        let trimmed = media_path.trim();
        if trimmed.is_empty() {
            return None;
        }
        let stem = Path::new(trimmed)
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let norm_media = normalize_path_identity(trimmed);
        let key = build_canonical_game_key(&CanonicalGameKeyInput {
            system: self.system.clone(),
            root_dir: String::new(),
            canonical_identity: format!("media:{norm_media}"),
            readable_hint: stem.to_string(),
        });
        Some((key, stem.to_string()))
    }
}

fn derive_system_game_key(spec: &SystemGameKeySpec) -> (String, String) {
    let selected = spec.selected_game.trim();
    if !selected.is_empty() {
        let title = Path::new(selected)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(selected)
            .to_string();
        let key = build_canonical_game_key(&CanonicalGameKeyInput {
            system: spec.system.clone(),
            root_dir: spec.games_dir.clone(),
            canonical_identity: format!("selected:{selected}"),
            readable_hint: selected.to_string(),
        });
        return (key, title);
    }

    if let Some(found) = spec
        .media_paths
        .iter()
        .find_map(|path| spec.derive_media_game_key(path))
    {
        return found;
    }

    (spec.default_key.clone(), spec.default_title.clone())
}

/// Derives `(game_key, game_title)` from a `Pc98Config`.
pub fn derive_pc98_game_key(config: &Pc98Config) -> (String, String) {
    derive_system_game_key(&SystemGameKeySpec {
        system: "PC-98".to_string(),
        games_dir: config.games_dir.clone(),
        selected_game: config.selected_game.clone(),
        media_paths: vec![
            config.fdd1_path.clone(),
            config.hdd1_path.clone(),
            config.cdrom_path.clone(),
            config.fdd2_path.clone(),
        ],
        default_key: "pc98_system".to_string(),
        default_title: "PC-98 System".to_string(),
    })
}

/// Derives `(game_key, game_title)` from a `Pc88Config`.
pub fn derive_pc88_game_key(config: &Pc88Config) -> (String, String) {
    derive_system_game_key(&SystemGameKeySpec {
        system: "PC-88".to_string(),
        games_dir: config.games_dir.clone(),
        selected_game: config.selected_game.clone(),
        media_paths: vec![
            config.fdd1_path.clone(),
            config.tape_path.clone(),
            config.fdd2_path.clone(),
        ],
        default_key: "pc88_system".to_string(),
        default_title: "PC-88 System".to_string(),
    })
}

struct LegacyMigrationFilter {
    expected_title: Option<String>,
    expected_media_dir: Option<PathBuf>,
}

fn legacy_slot_matches_filter(meta: &SaveStateMeta, filter: &LegacyMigrationFilter) -> bool {
    if let Some(ref exp_title) = filter.expected_title {
        if !meta.game_title.is_empty() && &meta.game_title != exp_title {
            return false;
        }
    }
    let Some(ref exp_dir) = filter.expected_media_dir else {
        return true;
    };
    let slot_media = [
        &meta.fdd1_path,
        &meta.hdd1_path,
        &meta.tape_path,
        &meta.fdd2_path,
    ]
    .into_iter()
    .find(|s| !s.trim().is_empty());
    slot_media
        .and_then(|m| Path::new(m.trim()).parent())
        .is_none_or(|parent| parent == exp_dir.as_path())
}

fn write_migrated_slot_payload(
    location: &SlotLocation,
    meta: &SaveStateMeta,
    state_bytes: &[u8],
    leg_thumb: &Path,
) {
    let _ = write_slot_files(location, meta, state_bytes, None);
    let thumb_bytes = leg_thumb
        .is_file()
        .then(|| fs::read(leg_thumb).ok())
        .flatten();
    if let Some(bytes) = thumb_bytes {
        let _ = write_slot_files_raw_thumbnail(
            location,
            meta,
            state_bytes,
            &RawThumbnailWriteOptions {
                jpeg_bytes: Some(bytes),
                core_id: None,
                fault: None,
            },
        );
    }
}

fn migrate_single_legacy_slot(
    location: &SlotLocation,
    legacy_dir: &Path,
    slot: u8,
    filter: &LegacyMigrationFilter,
) {
    let leg_state = legacy_dir.join(format!("slot_{slot}.state"));
    let leg_meta = legacy_dir.join(format!("slot_{slot}.json"));
    let leg_thumb = legacy_dir.join(format!("slot_{slot}.jpg"));
    if !leg_state.is_file() || !leg_meta.is_file() {
        return;
    }
    let Ok(json_str) = fs::read_to_string(&leg_meta) else {
        return;
    };
    let Ok(mut meta) = serde_json::from_str::<SaveStateMeta>(&json_str) else {
        return;
    };
    if !legacy_slot_matches_filter(&meta, filter) {
        return;
    }
    let Ok(state_bytes) = fs::read(&leg_state) else {
        return;
    };
    meta.game_key = location.game_key.clone();
    meta.size_bytes = state_bytes.len();
    meta.state_len = Some(state_bytes.len() as u64);
    write_migrated_slot_payload(location, &meta, &state_bytes, &leg_thumb);
}

/// Migrates or preserves legacy `<states_root>/<legacy_slug>` save slots when accessed via a new
/// canonical `<slug>__<16hex>` game key.
/// - Detects ambiguity across slots in the legacy directory (e.g. multiple distinct game titles or
///   distinct media parent directories stored in the same legacy directory).
/// - Copies compatible slots into the new canonical directory while always preserving the legacy
///   directory intact so colliding legacy games never lose any of their existing slots.
pub fn migrate_legacy_slots_if_needed(
    states_root: &Path,
    game_key: &str,
    expected_title: Option<&str>,
    expected_media_dir: Option<&Path>,
) {
    let Some(legacy_slug) = extract_legacy_slug(game_key) else {
        return;
    };
    let canonical_dir = states_root.join(sanitize_game_key(game_key));
    if canonical_dir.exists() {
        return;
    }
    let legacy_dir = states_root.join(sanitize_game_key(legacy_slug));
    if !legacy_dir.is_dir() {
        return;
    }

    let _ = fs::create_dir_all(&canonical_dir);
    let location = SlotLocation::new(states_root, game_key);
    let filter = LegacyMigrationFilter {
        expected_title: expected_title.map(str::to_string),
        expected_media_dir: expected_media_dir.map(Path::to_path_buf),
    };
    for slot in 1..=(SAVE_SLOT_COUNT as u8) {
        migrate_single_legacy_slot(&location, &legacy_dir, slot, &filter);
    }
}

pub fn game_states_dir(states_root: &Path, game_key: &str) -> PathBuf {
    let dir = states_root.join(sanitize_game_key(game_key));
    if !dir.exists() {
        migrate_legacy_slots_if_needed(states_root, game_key, None, None);
    }
    dir
}

const SLOT_MANIFEST_SCHEMA_VERSION: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SlotGeneration {
    slot: u8,
    generation: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SlotManifest {
    #[serde(default)]
    schema_version: u32,
    #[serde(default)]
    generation: u64,
    #[serde(default)]
    state_checksum: String,
    #[serde(default)]
    has_thumbnail: bool,
    #[serde(default)]
    thumb_checksum: Option<String>,
    #[serde(default)]
    core_id: String,
    #[serde(flatten)]
    meta: SaveStateMeta,
}

fn slot_gen_state_path(dir: &Path, sg: SlotGeneration) -> PathBuf {
    dir.join(format!("slot_{}.gen_{}.state", sg.slot, sg.generation))
}

fn slot_gen_thumb_path(dir: &Path, sg: SlotGeneration) -> PathBuf {
    dir.join(format!("slot_{}.gen_{}.jpg", sg.slot, sg.generation))
}

fn read_slot_manifest(states_root: &Path, game_key: &str, slot: u8) -> Result<SlotManifest> {
    let slot = slot.clamp(1, SAVE_SLOT_COUNT as u8);
    let meta_path = slot_meta_path(states_root, game_key, slot);
    let json_str = fs::read_to_string(&meta_path)
        .with_context(|| format!("Missing or unreadable metadata file {:?}", meta_path))?;
    let manifest: SlotManifest = serde_json::from_str(&json_str)
        .with_context(|| format!("Corrupted save-state metadata JSON in {:?}", meta_path))?;
    if manifest.meta.slot != slot {
        anyhow::bail!(
            "Save-state metadata slot mismatch: file is for slot {}, declared slot {}",
            slot,
            manifest.meta.slot
        );
    }
    Ok(manifest)
}

fn resolve_manifest_state_path(dir: &Path, slot: u8, manifest: &SlotManifest) -> Option<PathBuf> {
    if manifest.schema_version < SLOT_MANIFEST_SCHEMA_VERSION || manifest.generation == 0 {
        return None;
    }
    let sg = SlotGeneration {
        slot,
        generation: manifest.generation,
    };
    let gen_path = slot_gen_state_path(dir, sg);
    gen_path.exists().then_some(gen_path)
}

pub fn slot_state_path(states_root: &Path, game_key: &str, slot: u8) -> PathBuf {
    let slot = slot.clamp(1, SAVE_SLOT_COUNT as u8);
    let dir = game_states_dir(states_root, game_key);
    if let Some(gen_path) = read_slot_manifest(states_root, game_key, slot)
        .ok()
        .and_then(|m| resolve_manifest_state_path(&dir, slot, &m))
    {
        return gen_path;
    }
    dir.join(format!("slot_{}.state", slot))
}

pub fn slot_meta_path(states_root: &Path, game_key: &str, slot: u8) -> PathBuf {
    let slot = slot.clamp(1, SAVE_SLOT_COUNT as u8);
    game_states_dir(states_root, game_key).join(format!("slot_{}.json", slot))
}

fn resolve_manifest_thumb_path(dir: &Path, slot: u8, manifest: &SlotManifest) -> Option<PathBuf> {
    if manifest.schema_version < SLOT_MANIFEST_SCHEMA_VERSION {
        return None;
    }
    if !manifest.has_thumbnail {
        return Some(dir.join(format!(
            "slot_{}.gen_{}.no_thumb.jpg",
            slot, manifest.generation
        )));
    }
    if manifest.generation == 0 {
        return None;
    }
    let sg = SlotGeneration {
        slot,
        generation: manifest.generation,
    };
    Some(slot_gen_thumb_path(dir, sg))
}

pub fn slot_thumb_path(states_root: &Path, game_key: &str, slot: u8) -> PathBuf {
    let slot = slot.clamp(1, SAVE_SLOT_COUNT as u8);
    let dir = game_states_dir(states_root, game_key);
    if let Some(gen_path) = read_slot_manifest(states_root, game_key, slot)
        .ok()
        .and_then(|m| resolve_manifest_thumb_path(&dir, slot, &m))
    {
        return gen_path;
    }
    dir.join(format!("slot_{}.jpg", slot))
}

/// Fault injection boundaries for testing atomic multi-file slot commits (F06).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveFaultBoundary {
    WriteState,
    RenameState,
    EncodeThumbnail,
    WriteThumbnail,
    RenameThumbnail,
    WriteManifest,
    RenameManifest,
}

fn write_and_sync_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut f =
        fs::File::create(path).with_context(|| format!("Failed to create file {:?}", path))?;
    f.write_all(bytes)
        .with_context(|| format!("Failed to write bytes to {:?}", path))?;
    f.sync_all()
        .with_context(|| format!("Failed to sync file {:?}", path))?;
    Ok(())
}

/// Target save-state root and canonical game key.
#[derive(Debug, Clone)]
pub struct SlotLocation {
    pub states_root: PathBuf,
    pub game_key: String,
}

impl SlotLocation {
    pub fn new(states_root: &Path, game_key: &str) -> Self {
        Self {
            states_root: states_root.to_path_buf(),
            game_key: game_key.to_string(),
        }
    }
}

/// Optional metadata, frame capture, and fault-injection hooks for writing a save slot.
#[derive(Default)]
pub struct SlotWriteOptions {
    pub frame: Option<Arc<RawFrame>>,
    pub core_id: Option<String>,
    pub fault: Option<SaveFaultBoundary>,
}

struct RawThumbnailWriteOptions {
    jpeg_bytes: Option<Vec<u8>>,
    core_id: Option<String>,
    fault: Option<SaveFaultBoundary>,
}

/// Atomically writes a new generation of `slot` state, thumbnail, and metadata manifest,
/// retaining the previous valid generation until the manifest pointer is atomically replaced.
pub fn write_slot_files(
    location: &SlotLocation,
    meta: &SaveStateMeta,
    state_bytes: &[u8],
    frame: Option<&RawFrame>,
) -> Result<()> {
    let jpeg_bytes = frame.map(encode_frame_thumbnail_jpeg).transpose()?;
    write_slot_files_raw_thumbnail(
        location,
        meta,
        state_bytes,
        &RawThumbnailWriteOptions {
            jpeg_bytes,
            core_id: None,
            fault: None,
        },
    )
}

/// Extended slot writer supporting an explicit `core_id` and optional fault injection boundary.
pub fn write_slot_files_with_options(
    location: &SlotLocation,
    meta: &SaveStateMeta,
    state_bytes: &[u8],
    options: &SlotWriteOptions,
) -> Result<()> {
    let jpeg_bytes = if let Some(ref raw) = options.frame {
        if options.fault == Some(SaveFaultBoundary::EncodeThumbnail) {
            anyhow::bail!("Injected fault at EncodeThumbnail");
        }
        Some(encode_frame_thumbnail_jpeg(raw)?)
    } else {
        None
    };

    write_slot_files_raw_thumbnail(
        location,
        meta,
        state_bytes,
        &RawThumbnailWriteOptions {
            jpeg_bytes,
            core_id: options.core_id.clone(),
            fault: options.fault,
        },
    )
}

/// Asynchronous save-state disk commit payload offloaded from the real-time emulator thread.
pub struct SaveStateCommitRequest {
    pub states_root: PathBuf,
    pub game_key: String,
    pub meta: SaveStateMeta,
    pub state_bytes: Vec<u8>,
    pub frame: Option<Arc<RawFrame>>,
    pub core_id: Option<String>,
    pub on_complete: Box<dyn FnOnce(Result<SaveStateMeta>) + Send + 'static>,
}

enum CommitWorkerCmd {
    Commit(Box<SaveStateCommitRequest>),
    Flush(crossbeam_channel::Sender<()>),
}

/// Per-session ordered background worker that performs thumbnail JPEG encoding, FNV-1a hashing,
/// atomic tempfile writes, and `sync_all()` off the real-time emulation thread while preserving
/// strict FIFO commit ordering and `LoadState` / shutdown flush barriers.
pub struct SaveStateCommitWorker {
    cmd_tx: Option<crossbeam_channel::Sender<CommitWorkerCmd>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl SaveStateCommitWorker {
    pub fn new(thread_name: &str) -> Self {
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<CommitWorkerCmd>();
        let handle = std::thread::Builder::new()
            .name(thread_name.to_string())
            .spawn(move || {
                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        CommitWorkerCmd::Commit(req) => Self::execute_commit(*req),
                        CommitWorkerCmd::Flush(ack_tx) => {
                            let _ = ack_tx.send(());
                        }
                    }
                }
            })
            .ok();

        if handle.is_some() {
            Self {
                cmd_tx: Some(cmd_tx),
                handle,
            }
        } else {
            Self {
                cmd_tx: None,
                handle: None,
            }
        }
    }

    fn execute_commit(req: SaveStateCommitRequest) {
        let mut committed_meta = req.meta;
        committed_meta.slot = committed_meta.slot.clamp(1, SAVE_SLOT_COUNT as u8);
        committed_meta.size_bytes = req.state_bytes.len();
        committed_meta.state_len = Some(req.state_bytes.len() as u64);
        let location = SlotLocation {
            states_root: req.states_root,
            game_key: req.game_key,
        };
        let options = SlotWriteOptions {
            frame: req.frame,
            core_id: req.core_id,
            fault: None,
        };
        let res =
            write_slot_files_with_options(&location, &committed_meta, &req.state_bytes, &options)
                .map(|()| committed_meta);
        (req.on_complete)(res);
    }

    /// Enqueues a save-state commit in strict FIFO order (falling back synchronously only if
    /// spawning the worker thread failed).
    pub fn submit(&self, req: SaveStateCommitRequest) {
        let Some(ref tx) = self.cmd_tx else {
            Self::execute_commit(req);
            return;
        };
        if let Err(err) = tx.send(CommitWorkerCmd::Commit(Box::new(req))) {
            if let CommitWorkerCmd::Commit(unsent) = err.0 {
                Self::execute_commit(*unsent);
            }
        }
    }

    /// Blocks until all previously submitted save-state commits on this session have finished
    /// flushing to disk and sending their completion events.
    pub fn flush(&self) {
        if let Some(ref tx) = self.cmd_tx {
            let (ack_tx, ack_rx) = crossbeam_channel::bounded(1);
            if tx.send(CommitWorkerCmd::Flush(ack_tx)).is_ok() {
                let _ = ack_rx.recv();
            }
        }
    }
}

impl Drop for SaveStateCommitWorker {
    fn drop(&mut self) {
        drop(self.cmd_tx.take());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct StagedSlotPaths {
    dir: PathBuf,
    slot_gen: SlotGeneration,
    gen_state: PathBuf,
    tmp_state: PathBuf,
    gen_thumb: PathBuf,
    tmp_thumb: PathBuf,
    meta: PathBuf,
    tmp_meta: PathBuf,
}

impl StagedSlotPaths {
    fn new(location: &SlotLocation, dir: PathBuf, slot_gen: SlotGeneration) -> Self {
        let slot = slot_gen.slot;
        let generation = slot_gen.generation;
        Self {
            gen_state: slot_gen_state_path(&dir, slot_gen),
            tmp_state: dir.join(format!("slot_{slot}.gen_{generation}.state.tmp")),
            gen_thumb: slot_gen_thumb_path(&dir, slot_gen),
            tmp_thumb: dir.join(format!("slot_{slot}.gen_{generation}.jpg.tmp")),
            meta: slot_meta_path(&location.states_root, &location.game_key, slot),
            tmp_meta: dir.join(format!("slot_{slot}.gen_{generation}.json.tmp")),
            dir,
            slot_gen,
        }
    }

    fn cleanup(&self) {
        let _ = fs::remove_file(&self.tmp_state);
        let _ = fs::remove_file(&self.gen_state);
        let _ = fs::remove_file(&self.tmp_thumb);
        let _ = fs::remove_file(&self.gen_thumb);
        let _ = fs::remove_file(&self.tmp_meta);
    }
}

struct AtomicFileWriteSpec {
    tmp_path: PathBuf,
    dst_path: PathBuf,
    write_fault: SaveFaultBoundary,
    rename_fault: SaveFaultBoundary,
    label: &'static str,
}

fn write_and_rename_staged(
    spec: &AtomicFileWriteSpec,
    bytes: &[u8],
    injected_fault: Option<SaveFaultBoundary>,
) -> Result<()> {
    if injected_fault == Some(spec.write_fault) {
        anyhow::bail!("Injected fault at {:?}", spec.write_fault);
    }
    write_and_sync_file(&spec.tmp_path, bytes)
        .with_context(|| format!("Failed to write {} to {:?}", spec.label, spec.tmp_path))?;
    if injected_fault == Some(spec.rename_fault) {
        anyhow::bail!("Injected fault at {:?}", spec.rename_fault);
    }
    fs::rename(&spec.tmp_path, &spec.dst_path)
        .with_context(|| format!("Failed to finalize {} {:?}", spec.label, spec.dst_path))?;
    Ok(())
}

fn stage_slot_thumbnail(
    paths: &StagedSlotPaths,
    options: &RawThumbnailWriteOptions,
) -> Result<(bool, Option<String>)> {
    let Some(ref jpeg) = options.jpeg_bytes else {
        return Ok((false, None));
    };
    let thumb_spec = AtomicFileWriteSpec {
        tmp_path: paths.tmp_thumb.clone(),
        dst_path: paths.gen_thumb.clone(),
        write_fault: SaveFaultBoundary::WriteThumbnail,
        rename_fault: SaveFaultBoundary::RenameThumbnail,
        label: "thumbnail",
    };
    write_and_rename_staged(&thumb_spec, jpeg, options.fault)?;
    Ok((true, Some(format!("{:016x}", fnv1a_64(jpeg)))))
}

fn build_slot_manifest(
    slot_gen: SlotGeneration,
    meta: &SaveStateMeta,
    state_bytes: &[u8],
    thumb: (bool, Option<String>),
) -> SlotManifest {
    let mut normalized_meta = meta.clone();
    normalized_meta.slot = slot_gen.slot;
    normalized_meta.size_bytes = state_bytes.len();
    normalized_meta.state_len = Some(state_bytes.len() as u64);
    SlotManifest {
        schema_version: SLOT_MANIFEST_SCHEMA_VERSION,
        generation: slot_gen.generation,
        state_checksum: format!("{:016x}", fnv1a_64(state_bytes)),
        has_thumbnail: thumb.0,
        thumb_checksum: thumb.1,
        core_id: String::new(),
        meta: normalized_meta,
    }
}

fn commit_staged_slot_files(
    paths: &StagedSlotPaths,
    meta: &SaveStateMeta,
    state_bytes: &[u8],
    options: &RawThumbnailWriteOptions,
) -> Result<()> {
    let state_spec = AtomicFileWriteSpec {
        tmp_path: paths.tmp_state.clone(),
        dst_path: paths.gen_state.clone(),
        write_fault: SaveFaultBoundary::WriteState,
        rename_fault: SaveFaultBoundary::RenameState,
        label: "state data",
    };
    write_and_rename_staged(&state_spec, state_bytes, options.fault)?;
    let thumb = stage_slot_thumbnail(paths, options)?;

    let mut manifest = build_slot_manifest(paths.slot_gen, meta, state_bytes, thumb);
    manifest.core_id = options.core_id.clone().unwrap_or_default();
    let json = serde_json::to_string_pretty(&manifest)
        .context("Failed to serialize save-state metadata JSON")?;
    let meta_spec = AtomicFileWriteSpec {
        tmp_path: paths.tmp_meta.clone(),
        dst_path: paths.meta.clone(),
        write_fault: SaveFaultBoundary::WriteManifest,
        rename_fault: SaveFaultBoundary::RenameManifest,
        label: "metadata",
    };
    write_and_rename_staged(&meta_spec, json.as_bytes(), options.fault)
}

fn write_slot_files_raw_thumbnail(
    location: &SlotLocation,
    meta: &SaveStateMeta,
    state_bytes: &[u8],
    options: &RawThumbnailWriteOptions,
) -> Result<()> {
    if state_bytes.is_empty() {
        anyhow::bail!("Cannot save empty state buffer");
    }

    let _guard = slot_commit_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    let slot = meta.slot.clamp(1, SAVE_SLOT_COUNT as u8);
    let dir = game_states_dir(&location.states_root, &location.game_key);
    fs::create_dir_all(&dir)
        .with_context(|| format!("Failed to create save-state directory {:?}", dir))?;

    let prev_gen = read_slot_manifest(&location.states_root, &location.game_key, slot)
        .map(|m| m.generation)
        .unwrap_or(0);
    let next_counter = SLOT_GENERATION_COUNTER.fetch_add(1, Ordering::SeqCst);
    let slot_gen = SlotGeneration {
        slot,
        generation: prev_gen.saturating_add(1).max(next_counter),
    };
    let paths = StagedSlotPaths::new(location, dir, slot_gen);

    if let Err(err) = commit_staged_slot_files(&paths, meta, state_bytes, options) {
        paths.cleanup();
        return Err(err);
    }

    garbage_collect_old_slot_generations(&paths.dir, slot_gen);
    Ok(())
}

fn garbage_collect_old_slot_generations(dir: &Path, active: SlotGeneration) {
    let prefix = format!("slot_{}.gen_", active.slot);
    let keep_state = format!("slot_{}.gen_{}.state", active.slot, active.generation);
    let keep_thumb = format!("slot_{}.gen_{}.jpg", active.slot, active.generation);

    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let fname = entry.file_name().to_string_lossy().into_owned();
            if fname.starts_with(&prefix) && fname != keep_state && fname != keep_thumb {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    // Remove legacy un-versioned thumbnail if the new commit has no thumbnail
    let legacy_thumb = dir.join(format!("slot_{}.jpg", active.slot));
    if legacy_thumb.exists() {
        let _ = fs::remove_file(legacy_thumb);
    }
}

/// Downscales an emulator `RawFrame` (RGBA8) to `320x200` and encodes it as a JPEG thumbnail.
pub fn encode_frame_thumbnail_jpeg(raw: &RawFrame) -> Result<Vec<u8>> {
    if raw.width == 0 || raw.height == 0 {
        anyhow::bail!("Empty frame dimensions");
    }
    let expected_len = (raw.width as usize)
        .saturating_mul(raw.height as usize)
        .saturating_mul(4);
    if raw.data.len() < expected_len {
        anyhow::bail!("RawFrame data buffer is smaller than width*height*4");
    }

    let img = RgbaImage::from_raw(raw.width, raw.height, raw.data[..expected_len].to_vec())
        .context("Failed to construct RgbaImage from RawFrame")?;
    let resized = image::imageops::resize(
        &img,
        THUMBNAIL_WIDTH,
        THUMBNAIL_HEIGHT,
        FilterType::Triangle,
    );
    let rgb = image::DynamicImage::ImageRgba8(resized).into_rgb8();

    let mut buf = Vec::with_capacity(24 * 1024);
    rgb.write_to(&mut Cursor::new(&mut buf), ImageFormat::Jpeg)
        .context("Failed to encode save-state thumbnail as JPEG")?;
    Ok(buf)
}

fn ensure_manifest_file_exists(dir: &Path, meta_path: &Path, slot: u8) -> Result<()> {
    if meta_path.is_file() {
        return Ok(());
    }
    let legacy_state = dir.join(format!("slot_{slot}.state"));
    if legacy_state.is_file() {
        anyhow::bail!(
            "Slot {} is missing its metadata manifest (use explicit legacy recovery)",
            slot
        );
    }
    anyhow::bail!("Slot {} is empty (no save state found)", slot);
}

fn active_state_path_for_manifest(dir: &Path, slot: u8, manifest: &SlotManifest) -> PathBuf {
    if manifest.schema_version >= SLOT_MANIFEST_SCHEMA_VERSION && manifest.generation > 0 {
        slot_gen_state_path(
            dir,
            SlotGeneration {
                slot,
                generation: manifest.generation,
            },
        )
    } else {
        dir.join(format!("slot_{slot}.state"))
    }
}

fn verify_state_checksum(slot: u8, manifest: &SlotManifest, state_bytes: &[u8]) -> Result<()> {
    if manifest.schema_version < SLOT_MANIFEST_SCHEMA_VERSION || manifest.state_checksum.is_empty()
    {
        return Ok(());
    }
    let actual_checksum = format!("{:016x}", fnv1a_64(state_bytes));
    if actual_checksum != manifest.state_checksum {
        anyhow::bail!(
            "Slot {} state checksum mismatch: expected {}, got {}",
            slot,
            manifest.state_checksum,
            actual_checksum
        );
    }
    Ok(())
}

fn validate_state_bytes_against_manifest(
    slot: u8,
    manifest: &SlotManifest,
    state_bytes: &[u8],
) -> Result<()> {
    if state_bytes.is_empty() {
        anyhow::bail!("Slot {} state file is empty", slot);
    }
    if let Some(expected_len) = manifest.meta.state_len {
        if state_bytes.len() as u64 != expected_len {
            anyhow::bail!(
                "Slot {} state length mismatch: metadata declared {} bytes, got {} bytes",
                slot,
                expected_len,
                state_bytes.len()
            );
        }
    }
    if state_bytes.len() != manifest.meta.size_bytes {
        anyhow::bail!(
            "Slot {} state size mismatch: metadata declared {} bytes, got {} bytes",
            slot,
            manifest.meta.size_bytes,
            state_bytes.len()
        );
    }
    verify_state_checksum(slot, manifest, state_bytes)
}

fn read_and_validate_manifest_slot(
    states_root: &Path,
    game_key: &str,
    slot: u8,
) -> Result<(SlotManifest, Vec<u8>)> {
    let slot = slot.clamp(1, SAVE_SLOT_COUNT as u8);
    let dir = game_states_dir(states_root, game_key);
    let meta_path = slot_meta_path(states_root, game_key, slot);
    ensure_manifest_file_exists(&dir, &meta_path, slot)?;

    let manifest = read_slot_manifest(states_root, game_key, slot)?;
    let state_path = active_state_path_for_manifest(&dir, slot, &manifest);
    if !state_path.is_file() {
        anyhow::bail!(
            "Slot {} state payload {:?} is missing",
            slot,
            state_path.file_name().unwrap_or_default()
        );
    }

    let state_bytes = fs::read(&state_path)
        .with_context(|| format!("Failed to read save state {:?}", state_path))?;
    validate_state_bytes_against_manifest(slot, &manifest, &state_bytes)?;
    Ok((manifest, state_bytes))
}

/// Reads and validates the serialized Libretro state bytes and metadata for `slot` (`1..=8`).
pub fn read_slot_state(
    states_root: &Path,
    game_key: &str,
    slot: u8,
) -> Result<(SaveStateMeta, Vec<u8>)> {
    let (manifest, state_bytes) = read_and_validate_manifest_slot(states_root, game_key, slot)?;
    Ok((manifest.meta, state_bytes))
}

/// Request parameters for recovering a legacy v1 orphaned `.state` file without a `.json` manifest.
#[derive(Debug, Clone)]
pub struct LegacyOrphanSlotRequest {
    pub states_root: PathBuf,
    pub game_key: String,
    pub slot: u8,
    pub system: String,
}

/// Explicit legacy recovery helper for orphaned v1 `.state` files that lack a `.json` manifest.
pub fn recover_legacy_orphan_slot(
    req: &LegacyOrphanSlotRequest,
) -> Result<(SaveStateMeta, Vec<u8>)> {
    let slot = req.slot.clamp(1, SAVE_SLOT_COUNT as u8);
    let dir = game_states_dir(&req.states_root, &req.game_key);
    let legacy_state = dir.join(format!("slot_{slot}.state"));
    let state_bytes = fs::read(&legacy_state)
        .with_context(|| format!("No legacy state file at {:?}", legacy_state))?;
    if state_bytes.is_empty() {
        anyhow::bail!("Legacy state file is empty");
    }
    let mtime = fs::metadata(&legacy_state)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let meta = SaveStateMeta {
        slot,
        created_at: mtime,
        system: req.system.clone(),
        game_key: req.game_key.clone(),
        game_title: req.game_key.clone(),
        fdd1_path: String::new(),
        fdd2_path: String::new(),
        hdd1_path: String::new(),
        tape_path: String::new(),
        resolution: (640, 400),
        size_bytes: state_bytes.len(),
        state_len: Some(state_bytes.len() as u64),
    };
    Ok((meta, state_bytes))
}

/// Request parameters for validating a save slot before loading it into an active emulator session.
#[derive(Debug, Clone)]
pub struct SessionSlotValidationRequest {
    pub states_root: PathBuf,
    pub game_key: String,
    pub slot: u8,
    pub expected_system: String,
    pub expected_core_id: Option<String>,
    pub expected_serialize_size: Option<usize>,
}

fn validate_slot_identity(
    manifest: &SlotManifest,
    req: &SessionSlotValidationRequest,
) -> Result<()> {
    if !manifest.meta.system.is_empty() && manifest.meta.system != req.expected_system {
        anyhow::bail!(
            "Slot {} belongs to system '{}', expected '{}'",
            req.slot,
            manifest.meta.system,
            req.expected_system
        );
    }
    if !manifest.meta.game_key.is_empty() && manifest.meta.game_key != req.game_key {
        let legacy_match =
            extract_legacy_slug(&req.game_key).is_some_and(|slug| manifest.meta.game_key == slug);
        if !legacy_match {
            anyhow::bail!(
                "Slot {} belongs to game '{}', expected '{}'",
                req.slot,
                manifest.meta.game_key,
                req.game_key
            );
        }
    }
    if let Some(ref exp_core) = req.expected_core_id {
        if !manifest.core_id.is_empty() && &manifest.core_id != exp_core {
            anyhow::bail!(
                "Slot {} was created with incompatible core '{}' (current: '{}')",
                req.slot,
                manifest.core_id,
                exp_core
            );
        }
    }
    Ok(())
}

fn validate_slot_media_files(slot: u8, meta: &SaveStateMeta) -> Result<()> {
    for (drive_label, media_path) in [
        ("FDD1", meta.fdd1_path.trim()),
        ("FDD2", meta.fdd2_path.trim()),
        ("HDD1", meta.hdd1_path.trim()),
        ("TAPE", meta.tape_path.trim()),
    ] {
        if !media_path.is_empty() && !Path::new(media_path).is_file() {
            anyhow::bail!(
                "Slot {} references missing {} media file '{}'",
                slot,
                drive_label,
                media_path
            );
        }
    }
    Ok(())
}

/// Validates slot identity, core compatibility, state size, and referenced disk media before
/// modifying a running emulator session (F07).
pub fn validate_slot_for_session_load(
    req: &SessionSlotValidationRequest,
) -> Result<(SaveStateMeta, Vec<u8>)> {
    let (manifest, state_bytes) =
        read_and_validate_manifest_slot(&req.states_root, &req.game_key, req.slot)?;
    validate_slot_identity(&manifest, req)?;

    if let Some(max_size) = req.expected_serialize_size {
        if max_size > 0 && state_bytes.len() > max_size {
            anyhow::bail!(
                "Slot {} state payload ({} bytes) exceeds core serialize capacity ({} bytes)",
                req.slot,
                state_bytes.len(),
                max_size
            );
        }
    }
    validate_slot_media_files(req.slot, &manifest.meta)?;
    Ok((manifest.meta, state_bytes))
}

/// Active floppy drive mounts updated atomically during save-state load with rollback.
#[derive(Debug, Clone, Default)]
pub struct MountedFloppyDrives {
    pub fdd1: Option<PathBuf>,
    pub fdd2: Option<PathBuf>,
}

/// Core mount and unserialize callbacks for `execute_load_state_with_rollback`.
pub struct LoadStateCallbacks<M, U> {
    pub mount_drive: M,
    pub unserialize: U,
}

fn resolve_target_drive_path(
    saved_path: &str,
    fallback: &Option<PathBuf>,
    drive_label: &str,
) -> Result<Option<PathBuf>> {
    let trimmed = saved_path.trim();
    if trimmed.is_empty() {
        return Ok(fallback.clone());
    }
    let path = PathBuf::from(trimmed);
    if !path.is_file() {
        anyhow::bail!(
            "Saved {} image does not exist: {}",
            drive_label,
            path.display()
        );
    }
    Ok(Some(path))
}

fn mount_target_drives_with_rollback<M>(
    drives: &mut MountedFloppyDrives,
    targets: MountedFloppyDrives,
    prev: &MountedFloppyDrives,
    mount_drive: &mut M,
) -> Result<(bool, bool)>
where
    M: FnMut(u8, Option<&Path>) -> bool,
{
    let fdd1_changed = targets.fdd1 != drives.fdd1;
    let fdd2_changed = targets.fdd2 != drives.fdd2;

    if fdd1_changed {
        if !mount_drive(0, targets.fdd1.as_deref()) {
            let _ = mount_drive(0, prev.fdd1.as_deref());
            anyhow::bail!("Core failed to mount saved FDD1 image before state load");
        }
        drives.fdd1 = targets.fdd1;
    }
    if fdd2_changed && !mount_drive(1, targets.fdd2.as_deref()) {
        let _ = mount_drive(1, prev.fdd2.as_deref());
        if fdd1_changed {
            let _ = mount_drive(0, prev.fdd1.as_deref());
            drives.fdd1 = prev.fdd1.clone();
        }
        anyhow::bail!("Core failed to mount saved FDD2 image before state load");
    }
    if fdd2_changed {
        drives.fdd2 = targets.fdd2;
    }
    Ok((fdd1_changed, fdd2_changed))
}

/// Coordinates mounting saved floppy disks and invoking `unserialize` with automatic media and
/// state rollback if mounting or `unserialize` fails (F07).
pub fn execute_load_state_with_rollback<M, U>(
    meta: &SaveStateMeta,
    state_bytes: &[u8],
    drives: &mut MountedFloppyDrives,
    mut callbacks: LoadStateCallbacks<M, U>,
) -> Result<()>
where
    M: FnMut(u8, Option<&Path>) -> bool,
    U: FnMut(&[u8]) -> bool,
{
    let prev = drives.clone();
    let targets = MountedFloppyDrives {
        fdd1: resolve_target_drive_path(&meta.fdd1_path, &prev.fdd1, "FDD1")?,
        fdd2: resolve_target_drive_path(&meta.fdd2_path, &prev.fdd2, "FDD2")?,
    };

    let (fdd1_changed, fdd2_changed) =
        mount_target_drives_with_rollback(drives, targets, &prev, &mut callbacks.mount_drive)?;

    if !(callbacks.unserialize)(state_bytes) {
        if fdd2_changed {
            let _ = (callbacks.mount_drive)(1, prev.fdd2.as_deref());
            drives.fdd2 = prev.fdd2;
        }
        if fdd1_changed {
            let _ = (callbacks.mount_drive)(0, prev.fdd1.as_deref());
            drives.fdd1 = prev.fdd1;
        }
        anyhow::bail!(
            "Core rejected save-state data in slot {}; restored previous mounted disks",
            meta.slot
        );
    }

    Ok(())
}

fn verify_legacy_summary_checksum(
    slot: u8,
    manifest: &SlotManifest,
    state_path: &Path,
) -> Result<()> {
    if manifest.schema_version < SLOT_MANIFEST_SCHEMA_VERSION || manifest.state_checksum.is_empty()
    {
        return Ok(());
    }
    let state_bytes = fs::read(state_path)
        .with_context(|| format!("Failed to read save state {:?}", state_path))?;
    let actual_checksum = format!("{:016x}", fnv1a_64(&state_bytes));
    if actual_checksum != manifest.state_checksum {
        anyhow::bail!(
            "Slot {} state checksum mismatch: expected {}, got {}",
            slot,
            manifest.state_checksum,
            actual_checksum
        );
    }
    Ok(())
}

fn verify_summary_length_and_checksum(
    slot: u8,
    manifest: &SlotManifest,
    state_path: &Path,
    actual_len: u64,
) -> Result<()> {
    if let Some(expected_len) = manifest.meta.state_len {
        if actual_len != expected_len {
            anyhow::bail!(
                "Slot {} state length mismatch: metadata declared {} bytes, got {} bytes",
                slot,
                expected_len,
                actual_len
            );
        }
        if manifest.meta.size_bytes > 0 && actual_len != manifest.meta.size_bytes as u64 {
            anyhow::bail!(
                "Slot {} state size mismatch: metadata declared {} bytes, got {} bytes",
                slot,
                manifest.meta.size_bytes,
                actual_len
            );
        }
        return Ok(());
    }
    if actual_len != manifest.meta.size_bytes as u64 {
        anyhow::bail!(
            "Slot {} state size mismatch: metadata declared {} bytes, got {} bytes",
            slot,
            manifest.meta.size_bytes,
            actual_len
        );
    }
    verify_legacy_summary_checksum(slot, manifest, state_path)
}

/// Fast O(1) metadata + `stat()` summary reader for UI slot listing (`list_game_slots`).
/// Verifies active generation / legacy slot resolution and checks `.state` file existence,
/// regular-file status, non-zero size, and exact byte length (`meta.state_len`) via
/// `std::fs::metadata` without reading or FNV-1a hashing multi-MB `.state` payloads.
/// Falls back to full byte hashing ONLY for legacy manifests where `meta.state_len` is `None`.
pub fn read_slot_summary_fast(
    states_root: &Path,
    game_key: &str,
    slot: u8,
) -> Result<SaveStateMeta> {
    let slot = slot.clamp(1, SAVE_SLOT_COUNT as u8);
    let dir = game_states_dir(states_root, game_key);
    let meta_path = slot_meta_path(states_root, game_key, slot);
    ensure_manifest_file_exists(&dir, &meta_path, slot)?;

    let manifest = read_slot_manifest(states_root, game_key, slot)?;
    let state_path = active_state_path_for_manifest(&dir, slot, &manifest);
    let md = fs::metadata(&state_path).with_context(|| {
        format!(
            "Slot {} state payload {:?} is missing",
            slot,
            state_path.file_name().unwrap_or_default()
        )
    })?;
    if !md.is_file() {
        anyhow::bail!(
            "Slot {} state payload {:?} is not a regular file",
            slot,
            state_path.file_name().unwrap_or_default()
        );
    }
    let actual_len = md.len();
    if actual_len == 0 {
        anyhow::bail!("Slot {} state file is empty", slot);
    }

    verify_summary_length_and_checksum(slot, &manifest, &state_path, actual_len)?;
    Ok(manifest.meta)
}

/// Returns metadata for all 8 save slots (`index = (slot - 1) as usize`) of `game_key`.
/// Only valid, intact slots are returned.
pub fn list_game_slots(
    states_root: &Path,
    game_key: &str,
) -> [Option<SaveStateMeta>; SAVE_SLOT_COUNT] {
    let mut slots: [Option<SaveStateMeta>; SAVE_SLOT_COUNT] = Default::default();
    for (idx, entry) in slots.iter_mut().enumerate() {
        let slot = (idx + 1) as u8;
        if let Ok(meta) = read_slot_summary_fast(states_root, game_key, slot) {
            *entry = Some(meta);
        }
    }
    slots
}

/// Decodes the active generation's thumbnail into RGBA8 `(width, height, rgba_bytes)` for `egui::ColorImage`.
pub fn load_slot_thumbnail_rgba(
    states_root: &Path,
    game_key: &str,
    slot: u8,
) -> Option<(u32, u32, Vec<u8>)> {
    let slot = slot.clamp(1, SAVE_SLOT_COUNT as u8);
    let dir = game_states_dir(states_root, game_key);
    let manifest = read_slot_manifest(states_root, game_key, slot).ok()?;
    if manifest.schema_version >= SLOT_MANIFEST_SCHEMA_VERSION && !manifest.has_thumbnail {
        return None;
    }
    let thumb_path =
        if manifest.schema_version >= SLOT_MANIFEST_SCHEMA_VERSION && manifest.generation > 0 {
            slot_gen_thumb_path(
                &dir,
                SlotGeneration {
                    slot,
                    generation: manifest.generation,
                },
            )
        } else {
            dir.join(format!("slot_{slot}.jpg"))
        };
    let bytes = fs::read(&thumb_path).ok()?;
    if let Some(ref exp_hash) = manifest.thumb_checksum {
        let actual_hash = format!("{:016x}", fnv1a_64(&bytes));
        if &actual_hash != exp_hash {
            return None;
        }
    }
    let decoded = image::load_from_memory(&bytes).ok()?.into_rgba8();
    let (w, h) = decoded.dimensions();
    Some((w, h, decoded.into_raw()))
}

/// Deletes all state, manifest, and thumbnail files for the given `game_key` and `slot`.
pub fn delete_slot(states_root: &Path, game_key: &str, slot: u8) -> Result<()> {
    let _guard = slot_commit_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let slot = slot.clamp(1, SAVE_SLOT_COUNT as u8);
    let dir = game_states_dir(states_root, game_key);

    for p in [
        dir.join(format!("slot_{slot}.state")),
        dir.join(format!("slot_{slot}.json")),
        dir.join(format!("slot_{slot}.jpg")),
    ] {
        if p.exists() {
            fs::remove_file(&p)
                .with_context(|| format!("Failed to delete save-state file {:?}", p))?;
        }
    }

    let prefix = format!("slot_{slot}.gen_");
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let fname = entry.file_name().to_string_lossy().into_owned();
            if fname.starts_with(&prefix) {
                fs::remove_file(entry.path()).with_context(|| {
                    format!("Failed to delete save-state file {:?}", entry.path())
                })?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_frame(r: u8, g: u8, b: u8) -> RawFrame {
        let mut rgba = vec![0u8; 64 * 40 * 4];
        for px in rgba.as_chunks_mut::<4>().0 {
            px[0] = r;
            px[1] = g;
            px[2] = b;
            px[3] = 255;
        }
        RawFrame {
            width: 64,
            height: 40,
            data: rgba,
            format: ffmpeg_next::format::Pixel::RGBA,
            color_range: crate::video::types::ColorRange::Full,
            captured_at: 0,
            rate: crate::replay::config::Rate { num: 60, den: 1 },
        }
    }

    #[test]
    fn test_sanitize_and_derive_game_keys() {
        assert_eq!(
            sanitize_game_key("Touhou 02 - Story of Eastern Wonderland/disk1"),
            "Touhou_02_-_Story_of_Eastern_Wonderland_disk1"
        );
        assert_eq!(sanitize_game_key("   ///   "), "default_system");

        let mut cfg98 = Pc98Config::default();
        assert_eq!(
            derive_pc98_game_key(&cfg98),
            ("pc98_system".to_string(), "PC-98 System".to_string())
        );
        cfg98.fdd1_path = "/games/pc98/Policenauts_DiskA.fdi".to_string();
        let (key_media, title_media) = derive_pc98_game_key(&cfg98);
        assert!(key_media.starts_with("Policenauts_DiskA__"));
        assert_eq!(title_media, "Policenauts_DiskA");

        cfg98.selected_game = "Action/Rusty".to_string();
        let (key_sel, title_sel) = derive_pc98_game_key(&cfg98);
        assert!(key_sel.starts_with("Action_Rusty__"));
        assert_eq!(title_sel, "Rusty");

        let cfg88 = Pc88Config {
            selected_game: "RPG/Ys_II".to_string(),
            ..Default::default()
        };
        let (key88, title88) = derive_pc88_game_key(&cfg88);
        assert!(key88.starts_with("RPG_Ys_II__"));
        assert_eq!(title88, "Ys_II");
    }

    #[test]
    fn test_f05_game_key_collision_resistance_and_legacy_migration() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        // 1. Punctuation / separator collisions: "A/Game" vs "A_Game"
        let c1 = Pc98Config {
            selected_game: "A/Game".to_string(),
            ..Default::default()
        };
        let c2 = Pc98Config {
            selected_game: "A_Game".to_string(),
            ..Default::default()
        };
        let (k1, _) = derive_pc98_game_key(&c1);
        let (k2, _) = derive_pc98_game_key(&c2);
        assert_ne!(k1, k2, "A/Game and A_Game must not collide");

        // 2. Long common prefix > 80 chars
        let long_prefix = "Super_Long_PC98_Game_Title_With_More_Than_Eighty_Characters_In_Its_Prefix_Section_0123456789";
        let cl1 = Pc98Config {
            selected_game: format!("{long_prefix}_Part_A"),
            ..Default::default()
        };
        let cl2 = Pc98Config {
            selected_game: format!("{long_prefix}_Part_B"),
            ..Default::default()
        };
        assert_ne!(derive_pc98_game_key(&cl1).0, derive_pc98_game_key(&cl2).0);

        // 3. Unicode names
        let cu1 = Pc98Config {
            selected_game: "東方靈異伝/博麗".to_string(),
            ..Default::default()
        };
        let cu2 = Pc98Config {
            selected_game: "東方靈異伝_博麗".to_string(),
            ..Default::default()
        };
        assert_ne!(derive_pc98_game_key(&cu1).0, derive_pc98_game_key(&cu2).0);

        // 4. Identical media stems in different directories
        let cm1 = Pc88Config {
            fdd1_path: "/games/pc88/GameAlpha/disk1.d88".to_string(),
            ..Default::default()
        };
        let cm2 = Pc88Config {
            fdd1_path: "/games/pc88/GameBeta/disk1.d88".to_string(),
            ..Default::default()
        };
        let (km1, _) = derive_pc88_game_key(&cm1);
        let (km2, _) = derive_pc88_game_key(&cm2);
        assert_ne!(km1, km2, "disk1.d88 in different folders must not collide");

        // 5. Same relative game in two different library roots
        let cr1 = Pc98Config {
            games_dir: "/mnt/lib_a".to_string(),
            selected_game: "RPG/Brandish".to_string(),
            ..Default::default()
        };
        let cr2 = Pc98Config {
            games_dir: "/mnt/lib_b".to_string(),
            selected_game: "RPG/Brandish".to_string(),
            ..Default::default()
        };
        assert_ne!(derive_pc98_game_key(&cr1).0, derive_pc98_game_key(&cr2).0);

        // 6. Saving in one must never overwrite the other
        let meta1 = SaveStateMeta {
            slot: 1,
            created_at: 100,
            system: "PC-98".to_string(),
            game_key: k1.clone(),
            game_title: "Game".to_string(),
            fdd1_path: String::new(),
            fdd2_path: String::new(),
            hdd1_path: String::new(),
            tape_path: String::new(),
            resolution: (640, 400),
            size_bytes: 6,
            state_len: Some(6),
        };
        let mut meta2 = meta1.clone();
        meta2.game_key = k2.clone();
        write_slot_files(&SlotLocation::new(root, &k1), &meta1, b"STATE1", None).unwrap();
        write_slot_files(&SlotLocation::new(root, &k2), &meta2, b"STATE2", None).unwrap();
        assert_eq!(read_slot_state(root, &k1, 1).unwrap().1, b"STATE1");
        assert_eq!(read_slot_state(root, &k2, 1).unwrap().1, b"STATE2");

        // 7. Legacy directory migration preserves colliding legacy slots
        let legacy_dir = root.join("Legacy_Game");
        fs::create_dir_all(&legacy_dir).unwrap();
        let leg_meta = SaveStateMeta {
            slot: 2,
            created_at: 555,
            system: "PC-98".to_string(),
            game_key: "Legacy_Game".to_string(),
            game_title: "Game".to_string(),
            fdd1_path: String::new(),
            fdd2_path: String::new(),
            hdd1_path: String::new(),
            tape_path: String::new(),
            resolution: (640, 400),
            size_bytes: 12,
            state_len: None,
        };
        fs::write(legacy_dir.join("slot_2.state"), b"LEGACY_BYTES").unwrap();
        fs::write(
            legacy_dir.join("slot_2.json"),
            serde_json::to_string(&leg_meta).unwrap(),
        )
        .unwrap();

        let cfg_leg_a = Pc98Config {
            selected_game: "Legacy/Game".to_string(),
            ..Default::default()
        };
        let cfg_leg_b = Pc98Config {
            selected_game: "Legacy_Game".to_string(),
            ..Default::default()
        };
        let (k_leg_a, _) = derive_pc98_game_key(&cfg_leg_a);
        let (k_leg_b, _) = derive_pc98_game_key(&cfg_leg_b);
        assert_eq!(
            read_slot_state(root, &k_leg_a, 2).unwrap().1,
            b"LEGACY_BYTES"
        );
        assert_eq!(
            read_slot_state(root, &k_leg_b, 2).unwrap().1,
            b"LEGACY_BYTES"
        );
        // Legacy directory itself is still preserved
        assert!(legacy_dir.join("slot_2.state").is_file());
    }

    #[test]
    fn test_f06_atomic_slot_commit_fault_boundaries_and_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let game_key = "atomic_test_game";
        let loc = SlotLocation::new(root, game_key);

        let frame_v1 = make_test_frame(20, 180, 240);
        let meta_v1 = SaveStateMeta {
            slot: 1,
            created_at: 1_000,
            system: "PC-98".to_string(),
            game_key: game_key.to_string(),
            game_title: "Atomic Test".to_string(),
            fdd1_path: "/roms/v1_disk1.fdi".to_string(),
            fdd2_path: String::new(),
            hdd1_path: String::new(),
            tape_path: String::new(),
            resolution: (640, 400),
            size_bytes: 8,
            state_len: Some(8),
        };
        write_slot_files(&loc, &meta_v1, b"STATE_V1", Some(&frame_v1)).unwrap();
        let thumb_v1 = load_slot_thumbnail_rgba(root, game_key, 1).unwrap().2;

        // Inject failures at every boundary during an attempted overwrite with V2
        let frame_v2 = Arc::new(make_test_frame(250, 30, 30));
        let meta_v2 = SaveStateMeta {
            slot: 1,
            created_at: 2_000,
            system: "PC-98".to_string(),
            game_key: game_key.to_string(),
            game_title: "Atomic Test".to_string(),
            fdd1_path: "/roms/v2_disk1.fdi".to_string(),
            fdd2_path: String::new(),
            hdd1_path: String::new(),
            tape_path: String::new(),
            resolution: (640, 400),
            size_bytes: 8,
            state_len: Some(8),
        };

        for fault in [
            SaveFaultBoundary::WriteState,
            SaveFaultBoundary::RenameState,
            SaveFaultBoundary::EncodeThumbnail,
            SaveFaultBoundary::WriteThumbnail,
            SaveFaultBoundary::RenameThumbnail,
            SaveFaultBoundary::WriteManifest,
            SaveFaultBoundary::RenameManifest,
        ] {
            let res = write_slot_files_with_options(
                &loc,
                &meta_v2,
                b"STATE_V2",
                &SlotWriteOptions {
                    frame: Some(Arc::clone(&frame_v2)),
                    core_id: Some("np2kai".to_string()),
                    fault: Some(fault),
                },
            );
            assert!(res.is_err(), "Fault {fault:?} should have returned Err");

            // Reopening the slot must resolve to the complete V1 generation!
            let (loaded_meta, loaded_bytes) = read_slot_state(root, game_key, 1).unwrap();
            assert_eq!(
                loaded_meta, meta_v1,
                "Metadata changed after fault {fault:?}"
            );
            assert_eq!(
                loaded_bytes, b"STATE_V1",
                "State bytes changed after fault {fault:?}"
            );
            let loaded_thumb = load_slot_thumbnail_rgba(root, game_key, 1).unwrap().2;
            assert_eq!(
                loaded_thumb, thumb_v1,
                "Thumbnail changed after fault {fault:?}"
            );
        }

        // Now save V2 WITHOUT a frame (`frame = None`) -> stale V1 thumbnail must NOT be retained!
        write_slot_files(&loc, &meta_v2, b"STATE_V2", None).unwrap();
        let (loaded_meta, loaded_bytes) = read_slot_state(root, game_key, 1).unwrap();
        assert_eq!(loaded_meta, meta_v2);
        assert_eq!(loaded_bytes, b"STATE_V2");
        assert!(
            load_slot_thumbnail_rgba(root, game_key, 1).is_none(),
            "Saving without a frame must not retain a stale thumbnail from an earlier generation"
        );

        // Truncating state bytes must be rejected by read_slot_state and list_game_slots
        let active_state_file = slot_state_path(root, game_key, 1);
        fs::write(&active_state_file, b"TRUNC").unwrap();
        assert!(read_slot_state(root, game_key, 1).is_err());
        assert!(list_game_slots(root, game_key)[0].is_none());

        // Restore valid V2, then corrupt metadata JSON -> must be rejected rather than synthesizing fake defaults
        write_slot_files(&loc, &meta_v2, b"STATE_V2", None).unwrap();
        fs::write(slot_meta_path(root, game_key, 1), b"{corrupted json").unwrap();
        assert!(read_slot_state(root, game_key, 1).is_err());
        assert!(list_game_slots(root, game_key)[0].is_none());
    }

    #[test]
    fn test_f07_rejected_load_rolls_back_mounted_disks_and_validates_compatibility() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let game_key = "rollback_test_game";
        let loc = SlotLocation::new(root, game_key);

        let disk_orig_1 = root.join("orig1.d88");
        let disk_orig_2 = root.join("orig2.d88");
        let disk_save_1 = root.join("save1.d88");
        let disk_save_2 = root.join("save2.d88");
        for p in [&disk_orig_1, &disk_orig_2, &disk_save_1, &disk_save_2] {
            fs::write(p, b"DUMMY_DISK").unwrap();
        }

        let meta = SaveStateMeta {
            slot: 1,
            created_at: 1_500,
            system: "PC-88".to_string(),
            game_key: game_key.to_string(),
            game_title: "Rollback Game".to_string(),
            fdd1_path: disk_save_1.to_string_lossy().into_owned(),
            fdd2_path: disk_save_2.to_string_lossy().into_owned(),
            hdd1_path: String::new(),
            tape_path: String::new(),
            resolution: (640, 400),
            size_bytes: 9,
            state_len: Some(9),
        };
        write_slot_files_with_options(
            &loc,
            &meta,
            b"GOODSTATE",
            &SlotWriteOptions {
                frame: None,
                core_id: Some("quasi88_v1".to_string()),
                fault: None,
            },
        )
        .unwrap();

        // 1. Incompatible core version is rejected before mounting
        assert!(
            validate_slot_for_session_load(&SessionSlotValidationRequest {
                states_root: root.to_path_buf(),
                game_key: game_key.to_string(),
                slot: 1,
                expected_system: "PC-88".to_string(),
                expected_core_id: Some("quasi88_v2".to_string()),
                expected_serialize_size: Some(64),
            })
            .is_err()
        );

        // 2. State exceeding core serialize size is rejected
        assert!(
            validate_slot_for_session_load(&SessionSlotValidationRequest {
                states_root: root.to_path_buf(),
                game_key: game_key.to_string(),
                slot: 1,
                expected_system: "PC-88".to_string(),
                expected_core_id: Some("quasi88_v1".to_string()),
                expected_serialize_size: Some(4),
            })
            .is_err()
        );

        // 3. Fake core that rejects unserialization leaves mounted disks rolled back to original
        let (validated_meta, state_bytes) =
            validate_slot_for_session_load(&SessionSlotValidationRequest {
                states_root: root.to_path_buf(),
                game_key: game_key.to_string(),
                slot: 1,
                expected_system: "PC-88".to_string(),
                expected_core_id: Some("quasi88_v1".to_string()),
                expected_serialize_size: Some(64),
            })
            .unwrap();

        let mut drives = MountedFloppyDrives {
            fdd1: Some(disk_orig_1.clone()),
            fdd2: Some(disk_orig_2.clone()),
        };
        let mut mounted_hw: [Option<PathBuf>; 2] =
            [Some(disk_orig_1.clone()), Some(disk_orig_2.clone())];

        let res = execute_load_state_with_rollback(
            &validated_meta,
            &state_bytes,
            &mut drives,
            LoadStateCallbacks {
                mount_drive: |drive: u8, path: Option<&Path>| {
                    mounted_hw[drive as usize] = path.map(|p| p.to_path_buf());
                    true
                },
                unserialize: |_bytes: &[u8]| false, // Fake core rejects unserialize!
            },
        );
        assert!(res.is_err());
        assert_eq!(drives.fdd1.as_ref(), Some(&disk_orig_1));
        assert_eq!(drives.fdd2.as_ref(), Some(&disk_orig_2));
        assert_eq!(mounted_hw[0].as_ref(), Some(&disk_orig_1));
        assert_eq!(mounted_hw[1].as_ref(), Some(&disk_orig_2));

        // 4. Missing saved media is rejected before any drive is changed
        fs::remove_file(&disk_save_2).unwrap();
        assert!(
            validate_slot_for_session_load(&SessionSlotValidationRequest {
                states_root: root.to_path_buf(),
                game_key: game_key.to_string(),
                slot: 1,
                expected_system: "PC-88".to_string(),
                expected_core_id: Some("quasi88_v1".to_string()),
                expected_serialize_size: Some(64),
            })
            .is_err()
        );
    }

    #[test]
    fn test_write_read_list_and_delete_slot() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let game_key = "test_game_98";
        let frame = make_test_frame(20, 180, 240);

        let meta = SaveStateMeta {
            slot: 3,
            created_at: 1_700_000_000,
            system: "PC-98".to_string(),
            game_key: game_key.to_string(),
            game_title: "Test Game 98".to_string(),
            fdd1_path: "/roms/disk1.fdi".to_string(),
            fdd2_path: "/roms/disk2.fdi".to_string(),
            hdd1_path: String::new(),
            tape_path: String::new(),
            resolution: (640, 400),
            size_bytes: 5,
            state_len: Some(5),
        };

        write_slot_files(
            &SlotLocation::new(root, game_key),
            &meta,
            b"STATE",
            Some(&frame),
        )
        .unwrap();

        let slots = list_game_slots(root, game_key);
        assert!(slots[0].is_none());
        assert!(slots[1].is_none());
        assert_eq!(slots[2].as_ref(), Some(&meta));
        assert_eq!(
            slots[2].as_ref().unwrap().media_label().as_deref(),
            Some("disk1.fdi")
        );

        let (loaded_meta, loaded_bytes) = read_slot_state(root, game_key, 3).unwrap();
        assert_eq!(loaded_meta, meta);
        assert_eq!(loaded_bytes, b"STATE");

        let (tw, th, thumb_rgba) = load_slot_thumbnail_rgba(root, game_key, 3).unwrap();
        assert_eq!(tw, THUMBNAIL_WIDTH);
        assert_eq!(th, THUMBNAIL_HEIGHT);
        assert_eq!(
            thumb_rgba.len(),
            (THUMBNAIL_WIDTH * THUMBNAIL_HEIGHT * 4) as usize
        );

        delete_slot(root, game_key, 3).unwrap();
        let slots_after = list_game_slots(root, game_key);
        assert!(slots_after[2].is_none());
        assert!(load_slot_thumbnail_rgba(root, game_key, 3).is_none());
    }

    #[test]
    fn test_cycle_slot_wraparound_and_boot_load_dispatch() {
        let mut pc98 = crate::pc98::Pc98State::default();
        assert_eq!(pc98.active_slot, 1);
        assert_eq!(pc98.cycle_slot(-1), 8);
        assert_eq!(pc98.cycle_slot(1), 1);
        assert_eq!(pc98.cycle_slot(2), 3);

        let mut pc88 = crate::pc88::Pc88State::default();
        assert_eq!(pc88.active_slot, 1);
        assert_eq!(pc88.cycle_slot(-1), 8);
        assert_eq!(pc88.cycle_slot(1), 1);
    }

    #[test]
    fn test_list_game_slots_fast_stat_validation_and_load_byte_flip_checksum() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let game_key = "fast_list_game";

        let payload = vec![0x5Au8; 64 * 1024];
        let meta = SaveStateMeta {
            slot: 2,
            created_at: 1_700_123_456,
            system: "PC-98".to_string(),
            game_key: game_key.to_string(),
            game_title: "Fast Slot Test".to_string(),
            fdd1_path: String::new(),
            fdd2_path: String::new(),
            hdd1_path: String::new(),
            tape_path: String::new(),
            resolution: (640, 400),
            size_bytes: 0,
            state_len: None,
        };
        write_slot_files(&SlotLocation::new(root, game_key), &meta, &payload, None).unwrap();

        // 1. `write_slot_files` populates `state_len` and `size_bytes` in the persisted manifest.
        let listed = list_game_slots(root, game_key);
        let slot2 = listed[1].as_ref().expect("slot 2 should be listed");
        assert_eq!(slot2.state_len, Some(payload.len() as u64));
        assert_eq!(slot2.size_bytes, payload.len());

        // 2. Truncated `.state` file is rejected via O(1) `fs::metadata` length check.
        let state_file = slot_state_path(root, game_key, 2);
        fs::write(&state_file, &payload[..1024]).unwrap();
        assert!(list_game_slots(root, game_key)[1].is_none());
        assert!(read_slot_state(root, game_key, 2).is_err());

        // 3. In-place byte flip keeping exact file length: `list_game_slots` does NOT read or hash
        //    the multi-MB payload when `state_len` is `Some`, whereas `read_slot_state` (`LoadState`)
        //    still catches the in-place byte-flip corruption via `state_checksum` (FNV-1a).
        let mut flipped = payload.clone();
        flipped[32_000] ^= 0xFF;
        fs::write(&state_file, &flipped).unwrap();
        assert!(
            list_game_slots(root, game_key)[1].is_some(),
            "Fast stat summary should not read/hash payload when state_len matches"
        );
        let load_err = read_slot_state(root, game_key, 2)
            .expect_err("read_slot_state must catch in-place byte-flip corruption via FNV-1a");
        assert!(
            load_err.to_string().contains("checksum mismatch"),
            "unexpected error: {load_err}"
        );

        // 4. Legacy manifest without `state_len` (`None`) falls back to FNV-1a verification.
        let meta_file = slot_meta_path(root, game_key, 2);
        let mut legacy_manifest: SlotManifest =
            serde_json::from_str(&fs::read_to_string(&meta_file).unwrap()).unwrap();
        legacy_manifest.meta.state_len = None;
        fs::write(
            &meta_file,
            serde_json::to_string_pretty(&legacy_manifest).unwrap(),
        )
        .unwrap();
        assert!(
            list_game_slots(root, game_key)[1].is_none(),
            "Legacy manifest without state_len must fall back to checksum verification"
        );
        fs::write(&state_file, &payload).unwrap();
        assert!(list_game_slots(root, game_key)[1].is_some());
    }

    #[test]
    fn test_async_savestate_commit_worker_fifo_ordering_and_flush_barrier() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let game_key = "async_worker_game";

        let worker = SaveStateCommitWorker::new("test-savestate-commit");
        let (done_tx, done_rx) = crossbeam_channel::unbounded::<(u8, usize)>();

        for (seq, bytes) in [
            (1usize, b"FIRST_STATE".as_slice()),
            (2usize, b"SECOND_STATE_NEWER".as_slice()),
            (3usize, b"THIRD_STATE_FINAL!".as_slice()),
        ] {
            let tx = done_tx.clone();
            let meta = SaveStateMeta {
                slot: 1,
                created_at: 1_700_000_000 + seq as i64,
                system: "PC-98".to_string(),
                game_key: game_key.to_string(),
                game_title: format!("Seq {seq}"),
                fdd1_path: String::new(),
                fdd2_path: String::new(),
                hdd1_path: String::new(),
                tape_path: String::new(),
                resolution: (640, 400),
                size_bytes: bytes.len(),
                state_len: Some(bytes.len() as u64),
            };
            worker.submit(SaveStateCommitRequest {
                states_root: root.clone(),
                game_key: game_key.to_string(),
                meta,
                state_bytes: bytes.to_vec(),
                frame: Some(Arc::new(make_test_frame(seq as u8 * 40, 100, 200))),
                core_id: Some("np2kai_libretro".to_string()),
                on_complete: Box::new(move |res| {
                    let committed = res.expect("async commit must succeed");
                    let _ = tx.send((committed.slot, seq));
                }),
            });
        }

        // Flush acts as a strict barrier before LoadState: all 3 back-to-back saves must have
        // committed in FIFO order, leaving generation #3 active on disk.
        worker.flush();

        let completions: Vec<(u8, usize)> = done_rx.try_iter().collect();
        assert_eq!(completions, vec![(1, 1), (1, 2), (1, 3)]);

        let (loaded_meta, loaded_bytes) = read_slot_state(&root, game_key, 1).unwrap();
        assert_eq!(loaded_bytes, b"THIRD_STATE_FINAL!");
        assert_eq!(loaded_meta.game_title, "Seq 3");
        assert_eq!(
            loaded_meta.state_len,
            Some(b"THIRD_STATE_FINAL!".len() as u64)
        );
    }
}
