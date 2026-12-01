use super::lens::{
    build_line_text_and_spans, estimate_line_char_em, is_dot_leader_char, line_axis_range,
    LineEmSpec, LineSpanSpec, NormalizedBox,
};
use super::models::{
    CenterRotatedBox, Geometry, ImageSize, ParsedLine, ScaleDimensions, TextLayoutWord,
    WritingDirection,
};
use crossbeam_channel::Sender;
use prost::Message;
use serde::{Deserialize, Serialize};
use std::ffi::{c_char, c_void, CStr};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

pub const CIPD_PACKAGE: &str = "chromium/third_party/screen-ai/linux";
pub const CIPD_RESOLVE_URL: &str =
    "https://chrome-infra-packages.appspot.com/prpc/cipd.Repository/ResolveVersion";
pub const CIPD_DESCRIBE_URL: &str =
    "https://chrome-infra-packages.appspot.com/prpc/cipd.Repository/DescribeInstance";

pub const DEFAULT_MAX_DIMENSION: u32 = 2048;

static STAGING_SEQ: AtomicU64 = AtomicU64::new(1);

/// Fast-path readiness flag set to `true` once `SCREEN_AI_RUNTIME` has initialized its native
/// library and model callbacks in this process. Steady-state UI frames perform a single
/// `Ordering::Relaxed` atomic load instead of statting model files or parsing `manifest.json`.
pub static SCREEN_AI_READY_PINNED: AtomicBool = AtomicBool::new(false);

const SCREEN_AI_INSTALL_CACHE_TTL: Duration = Duration::from_secs(2);
static SCREEN_AI_INSTALL_CACHE: OnceLock<Mutex<Option<(PathBuf, Instant, bool)>>> = OnceLock::new();

#[derive(Clone, Copy)]
enum ModelListSource {
    FilesListOcr,
    ManifestJson,
}

impl ModelListSource {
    fn label(self) -> &'static str {
        match self {
            ModelListSource::FilesListOcr => "files_list_ocr.txt",
            ModelListSource::ManifestJson => "manifest.json",
        }
    }
}

struct DownloadStreamSpec {
    version: String,
    total_bytes: u64,
}

struct StagingActivationSpec {
    versions_dir: PathBuf,
    staging_dir: PathBuf,
    final_dir: PathBuf,
    final_name: String,
    seq: u64,
}

/// Normalized bounding box together with the original rotation angle reported by Screen AI.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NormalizedRotatedBox {
    pub center_x: f32,
    pub center_y: f32,
    pub width: f32,
    pub height: f32,
    pub angle_deg: f32,
}

impl NormalizedRotatedBox {
    fn as_normalized_box(self) -> NormalizedBox {
        NormalizedBox {
            center_x: self.center_x,
            center_y: self.center_y,
            width: self.width,
            height: self.height,
        }
    }
}

#[derive(Clone, Copy)]
struct BgraXSample {
    x0_off: usize,
    x1_off: usize,
    wx: u32,
}

#[derive(Clone, Copy)]
struct BgraBilinearRow {
    row0_off: usize,
    row1_off: usize,
    wy: u32,
}

fn screen_ai_install_cache() -> &'static Mutex<Option<(PathBuf, Instant, bool)>> {
    SCREEN_AI_INSTALL_CACHE.get_or_init(|| Mutex::new(None))
}

pub fn invalidate_screen_ai_install_cache() {
    if let Ok(mut guard) = screen_ai_install_cache().lock() {
        *guard = None;
    }
}

/// Metadata describing an installed or remote Chrome Screen AI OCR package.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScreenAiMetadata {
    pub version: String,
    pub instance_digest: String,
}

/// Pinned state of the currently loaded native Screen AI runtime in this process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveRuntimePin {
    pub base_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub metadata: ScreenAiMetadata,
}

/// Background events sent between Screen AI sync/update worker threads and the UI.
#[derive(Debug)]
pub enum ScreenAiEvent {
    UpdateCheckFinished {
        update_available: bool,
        remote_metadata: Option<ScreenAiMetadata>,
    },
    SyncProgress {
        message: String,
        progress: f32,
    },
    SyncFinished(Result<ScreenAiMetadata, String>),
}

/// Resolves the standard directory path for storing Chrome Screen AI model files
/// (`~/.config/michadame/screen_ai`).
pub fn resolve_screen_ai_directory() -> PathBuf {
    if let Ok(config_path) = confy::get_configuration_file_path("michadame", None) {
        if let Some(parent) = config_path.parent() {
            return parent.join("screen_ai");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        PathBuf::from(home)
            .join(".config")
            .join("michadame")
            .join("screen_ai")
    } else {
        PathBuf::from("./screen_ai")
    }
}

fn parse_single_normal_segment(raw: &str) -> Option<&Path> {
    let ver_id = raw.trim();
    if ver_id.is_empty() {
        return None;
    }
    let rel = Path::new(ver_id);
    let is_single_normal = rel.components().count() == 1
        && rel.components().all(|c| matches!(c, Component::Normal(_)));
    is_single_normal.then_some(rel)
}

/// Resolves the active versioned directory inside `dir` (via `active_version` -> `versions/<id>`),
/// falling back to `dir` itself for legacy flat layouts or when `dir` is already a version directory.
pub fn resolve_active_version_dir(dir: &Path) -> PathBuf {
    let active_marker = dir.join("active_version");
    let resolved = std::fs::read_to_string(&active_marker)
        .ok()
        .and_then(|raw| {
            let rel = parse_single_normal_segment(&raw)?;
            let version_dir = dir.join("versions").join(rel);
            version_dir.is_dir().then_some(version_dir)
        });
    resolved.unwrap_or_else(|| dir.to_path_buf())
}

fn resolve_model_file_path_in_concrete_dir(dir: &Path, rel_path: &str) -> Option<PathBuf> {
    let trimmed = rel_path.trim_start_matches("./").trim_start_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let rel = Path::new(trimmed);
    if !rel.components().all(|c| matches!(c, Component::Normal(_))) {
        return None;
    }
    let direct = dir.join(rel);
    if direct.is_file() {
        return Some(direct);
    }
    let nested = dir.join("resources").join(rel);
    nested.is_file().then_some(nested)
}

/// Resolves a relative model file path inside `screen_ai_dir`, checking the active version
/// subdirectory first, then the root directory and `resources/` subdirectory.
pub fn resolve_model_file_path(dir: &Path, rel_path: &str) -> Option<PathBuf> {
    let active_dir = resolve_active_version_dir(dir);
    if let Some(found) = resolve_model_file_path_in_concrete_dir(&active_dir, rel_path) {
        return Some(found);
    }
    if active_dir != dir {
        return resolve_model_file_path_in_concrete_dir(dir, rel_path);
    }
    None
}

fn validate_screen_ai_shared_library(dir: &Path) -> Result<(), String> {
    let so_path =
        resolve_model_file_path_in_concrete_dir(dir, "libchromescreenai.so").ok_or_else(|| {
            format!(
                "Missing libchromescreenai.so in extracted Screen AI directory {}",
                dir.display()
            )
        })?;
    let mut so_file = std::fs::File::open(&so_path)
        .map_err(|e| format!("Failed to open {}: {e}", so_path.display()))?;
    let so_len = so_file
        .metadata()
        .map_err(|e| format!("Failed to stat {}: {e}", so_path.display()))?
        .len();
    if so_len < 4 {
        return Err(format!(
            "Invalid libchromescreenai.so in {}: file is too small ({so_len} bytes)",
            dir.display()
        ));
    }
    let mut magic = [0u8; 4];
    so_file
        .read_exact(&mut magic)
        .map_err(|e| format!("Failed to read ELF header from {}: {e}", so_path.display()))?;
    if &magic != b"\x7fELF" {
        return Err(format!(
            "Invalid libchromescreenai.so in {}: missing ELF magic header",
            dir.display()
        ));
    }
    Ok(())
}

fn validate_non_empty_listed_file(
    dir: &Path,
    rel_name: &str,
    source: ModelListSource,
) -> Result<(), String> {
    let label = source.label();
    let resolved = resolve_model_file_path_in_concrete_dir(dir, rel_name).ok_or_else(|| {
        format!(
            "File '{rel_name}' listed in {label} is missing in {}",
            dir.display()
        )
    })?;
    let file_len = std::fs::metadata(&resolved)
        .map_err(|e| format!("Failed to stat model file {}: {e}", resolved.display()))?
        .len();
    if file_len == 0 {
        return Err(format!(
            "File '{rel_name}' listed in {label} is empty (0 bytes)"
        ));
    }
    Ok(())
}

fn validate_files_list_ocr(dir: &Path) -> Result<(), String> {
    let list_path =
        resolve_model_file_path_in_concrete_dir(dir, "files_list_ocr.txt").ok_or_else(|| {
            format!(
                "Missing files_list_ocr.txt in extracted Screen AI directory {}",
                dir.display()
            )
        })?;
    let list_content = std::fs::read_to_string(&list_path)
        .map_err(|e| format!("Failed to read {}: {e}", list_path.display()))?;
    let mut listed_count = 0usize;
    for line in list_content
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
    {
        listed_count += 1;
        validate_non_empty_listed_file(dir, line, ModelListSource::FilesListOcr)?;
    }
    if listed_count == 0 {
        return Err(format!(
            "Invalid files_list_ocr.txt in {}: no model files listed",
            dir.display()
        ));
    }
    Ok(())
}

fn extract_manifest_file_name(item: &serde_json::Value) -> Option<&str> {
    let rel_name = item.as_str().or_else(|| {
        item.as_object()
            .and_then(|o| o.get("name").or_else(|| o.get("path")))
            .and_then(|v| v.as_str())
    })?;
    let clean = rel_name
        .trim_start_matches("./")
        .trim_start_matches('/')
        .strip_prefix("resources/")
        .unwrap_or(rel_name);
    (!clean.is_empty() && !clean.starts_with(".cipdpkg")).then_some(clean)
}

fn validate_optional_manifest_json(dir: &Path) -> Result<(), String> {
    let Some(manifest_path) = resolve_model_file_path_in_concrete_dir(dir, "manifest.json") else {
        return Ok(());
    };
    let manifest_raw = std::fs::read_to_string(&manifest_path)
        .map_err(|e| format!("Failed to read {}: {e}", manifest_path.display()))?;
    let manifest_val: serde_json::Value = serde_json::from_str(&manifest_raw)
        .map_err(|e| format!("Invalid JSON in {}: {e}", manifest_path.display()))?;
    let Some(files_arr) = manifest_val.get("files").and_then(|v| v.as_array()) else {
        return Ok(());
    };
    for clean in files_arr.iter().filter_map(extract_manifest_file_name) {
        validate_non_empty_listed_file(dir, clean, ModelListSource::ManifestJson)?;
    }
    Ok(())
}

/// Validates that a concrete Screen AI directory contains a valid ELF `libchromescreenai.so`
/// and a non-empty `files_list_ocr.txt` (plus optional `manifest.json`) whose listed files
/// all exist on disk and are non-empty.
pub fn validate_staged_screen_ai_dir(dir: &Path) -> Result<(), String> {
    validate_screen_ai_shared_library(dir)?;
    validate_files_list_ocr(dir)?;
    validate_optional_manifest_json(dir)
}

fn is_screen_ai_installed_uncached(dir: &Path) -> bool {
    let active_dir = resolve_active_version_dir(dir);
    if validate_staged_screen_ai_dir(&active_dir).is_ok() {
        return true;
    }
    if active_dir != dir {
        return validate_staged_screen_ai_dir(dir).is_ok();
    }
    false
}

fn lookup_cached_install_status(dir: &Path, now: Instant) -> Option<bool> {
    let guard = screen_ai_install_cache().lock().ok()?;
    let (cached_dir, checked_at, result) = guard.as_ref()?;
    let fresh = cached_dir == dir
        && now.saturating_duration_since(*checked_at) < SCREEN_AI_INSTALL_CACHE_TTL;
    fresh.then_some(*result)
}

fn is_screen_ai_installed_cached(dir: &Path) -> bool {
    let now = Instant::now();
    if let Some(result) = lookup_cached_install_status(dir, now) {
        return result;
    }
    let installed = is_screen_ai_installed_uncached(dir);
    if let Ok(mut guard) = screen_ai_install_cache().lock() {
        *guard = Some((dir.to_path_buf(), now, installed));
    }
    installed
}

/// Fast-path readiness check for Chrome Screen AI: returns `true` via a single `Ordering::Relaxed`
/// atomic load once `SCREEN_AI_RUNTIME` is initialized, falling back to `is_screen_ai_installed`.
#[inline]
pub fn is_screen_ai_ready(dir: &Path) -> bool {
    if SCREEN_AI_READY_PINNED.load(Ordering::Relaxed) {
        #[cfg(not(test))]
        {
            return true;
        }
        #[cfg(test)]
        if active_pinned_matches_dir(dir) {
            return true;
        }
    }
    is_screen_ai_installed(dir)
}

/// Returns true if the Chrome Screen AI shared library and model manifest are present and valid on disk.
pub fn is_screen_ai_installed(dir: &Path) -> bool {
    if SCREEN_AI_READY_PINNED.load(Ordering::Relaxed) {
        #[cfg(not(test))]
        {
            return true;
        }
        #[cfg(test)]
        if active_pinned_matches_dir(dir) {
            return true;
        }
    }
    #[cfg(not(test))]
    {
        is_screen_ai_installed_cached(dir)
    }
    #[cfg(test)]
    {
        is_screen_ai_installed_uncached(dir)
    }
}

/// Loads installed `ScreenAiMetadata` from `dir/metadata.json` (or the active version directory)
/// if the model files exist and are valid.
pub fn load_installed_metadata(dir: &Path) -> Option<ScreenAiMetadata> {
    if !is_screen_ai_installed(dir) {
        return None;
    }
    let active_dir = resolve_active_version_dir(dir);
    for candidate_dir in [dir, active_dir.as_path()] {
        let meta_path = candidate_dir.join("metadata.json");
        if let Ok(content) = std::fs::read_to_string(&meta_path) {
            if let Ok(meta) = serde_json::from_str::<ScreenAiMetadata>(&content) {
                return Some(meta);
            }
        }
    }
    Some(ScreenAiMetadata {
        version: "installed".to_string(),
        instance_digest: String::new(),
    })
}

fn write_file_atomically(path: &Path, content: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create directory {}: {e}", parent.display()))?;
    }
    let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = path.with_extension(format!("tmp.{}.{}", std::process::id(), seq));
    if let Err(e) = std::fs::write(&tmp_path, content) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "Failed to write temporary file {}: {e}",
            tmp_path.display()
        ));
    }
    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!(
            "Failed to atomically replace {}: {e}",
            path.display()
        ));
    }
    Ok(())
}

/// Saves `ScreenAiMetadata` to `dir/metadata.json` (and the active version directory if distinct).
#[cfg(test)]
pub fn save_installed_metadata(dir: &Path, meta: &ScreenAiMetadata) -> Result<(), String> {
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("Failed to create Screen AI directory: {e}"))?;
    let json = serde_json::to_string_pretty(meta)
        .map_err(|e| format!("Failed to serialize Screen AI metadata: {e}"))?;
    write_file_atomically(&dir.join("metadata.json"), json.as_bytes())?;

    let active_dir = resolve_active_version_dir(dir);
    if active_dir != dir && active_dir.is_dir() {
        let _ = write_file_atomically(&active_dir.join("metadata.json"), json.as_bytes());
        let cipd_version_json = serde_json::json!({
            "package_name": CIPD_PACKAGE,
            "instance_id": meta.instance_digest,
            "version": meta.version,
        });
        if let Ok(cipd_bytes) = serde_json::to_vec_pretty(&cipd_version_json) {
            let _ = write_file_atomically(&active_dir.join(".cipd_version"), &cipd_bytes);
        }
    }
    invalidate_screen_ai_install_cache();
    Ok(())
}

/// Strips the pRPC XSSI protection prefix `)]}'` from a CIPD JSON response body.
pub fn strip_prpc_xssi_prefix(raw: &str) -> &str {
    let trimmed = raw.trim_start();
    if let Some(rest) = trimmed.strip_prefix(")]}'") {
        rest.trim_start()
    } else {
        trimmed
    }
}

fn parse_single_cipd_version_tag(tag_obj: &serde_json::Value) -> Option<String> {
    let key_is_version = tag_obj.get("key").and_then(|k| k.as_str()) == Some("version");
    if key_is_version {
        if let Some(val) = tag_obj
            .get("value")
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
        {
            return Some(val.to_string());
        }
    }
    tag_obj
        .get("tag")
        .and_then(|t| t.as_str())
        .and_then(|s| s.strip_prefix("version:"))
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

fn extract_cipd_version_from_describe(describe_body: &str) -> Option<String> {
    let desc_json: serde_json::Value =
        serde_json::from_str(strip_prpc_xssi_prefix(describe_body)).ok()?;
    desc_json
        .get("tags")?
        .as_array()?
        .iter()
        .find_map(parse_single_cipd_version_tag)
}

/// Parses the JSON bodies from `ResolveVersion` and `DescribeInstance` into `ScreenAiMetadata`.
pub fn parse_cipd_version_responses(
    resolve_body: &str,
    describe_body: Option<&str>,
) -> Result<ScreenAiMetadata, String> {
    let resolve_json: serde_json::Value =
        serde_json::from_str(strip_prpc_xssi_prefix(resolve_body))
            .map_err(|e| format!("Failed to parse CIPD ResolveVersion JSON: {e}"))?;
    let hex_digest = resolve_json
        .get("instance")
        .and_then(|i| i.get("hexDigest"))
        .and_then(|d| d.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing instance.hexDigest in CIPD ResolveVersion response".to_string())?
        .to_string();
    let version = describe_body
        .and_then(extract_cipd_version_from_describe)
        .unwrap_or_else(|| hex_digest[..hex_digest.len().min(12)].to_string());
    Ok(ScreenAiMetadata {
        version,
        instance_digest: hex_digest,
    })
}

fn decode_hex_bytes(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    for &[hi_b, lo_b] in hex.as_bytes().as_chunks::<2>().0 {
        let hi = (hi_b as char).to_digit(16)?;
        let lo = (lo_b as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

fn base64url_encode_no_pad(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        out.push(ALPHABET[((triple >> 18) & 0x3F) as usize] as char);
        out.push(ALPHABET[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((triple >> 6) & 0x3F) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(triple & 0x3F) as usize] as char);
        }
    }
    out
}

/// Converts a resolved `ScreenAiMetadata` into an immutable CIPD download URL pinned to the
/// exact resolved instance digest (never falling back to mutable `latest`).
pub fn build_cipd_instance_download_url(meta: &ScreenAiMetadata) -> Result<String, String> {
    let digest = meta.instance_digest.trim();
    if digest.is_empty() || digest.eq_ignore_ascii_case("latest") {
        return Err(
            "Cannot build immutable CIPD download URL: missing resolved instance_digest"
                .to_string(),
        );
    }

    // CIPD ObjectRefToInstanceID encodes SHA256 as base64url(digest || hash_algo).
    // The algorithm byte is a suffix, not a prefix.
    let instance_ref = if digest.len() == 64 && digest.chars().all(|c| c.is_ascii_hexdigit()) {
        let raw_hash = decode_hex_bytes(digest)
            .ok_or_else(|| "Invalid SHA256 hex digest in ScreenAiMetadata".to_string())?;
        let mut payload = Vec::with_capacity(1 + raw_hash.len());
        payload.extend_from_slice(&raw_hash);
        payload.push(0x02);
        base64url_encode_no_pad(&payload)
    } else if digest
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
    {
        digest.to_string()
    } else {
        return Err(format!(
            "Invalid characters in Screen AI instance_digest: '{digest}'"
        ));
    };

    Ok(format!(
        "https://chrome-infra-packages.appspot.com/dl/{CIPD_PACKAGE}/+/{instance_ref}"
    ))
}

fn post_cipd_json(
    agent: &ureq::Agent,
    url: &str,
    payload: &serde_json::Value,
) -> Result<String, String> {
    agent
        .post(url)
        .set("Content-Type", "application/json")
        .set("Accept", "application/json")
        .send_string(&payload.to_string())
        .map_err(|e| format!("CIPD request to {url} failed: {e}"))?
        .into_string()
        .map_err(|e| format!("Failed to read CIPD response from {url}: {e}"))
}

/// Queries CIPD pRPC endpoints to resolve the latest `chromium/third_party/screen-ai/linux` version.
pub fn check_remote_screen_ai_version() -> Result<ScreenAiMetadata, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(15))
        .timeout_write(Duration::from_secs(10))
        .build();
    let resolve_req = serde_json::json!({
        "package": CIPD_PACKAGE,
        "version": "latest"
    });
    let resolve_body = post_cipd_json(&agent, CIPD_RESOLVE_URL, &resolve_req)?;
    let partial = parse_cipd_version_responses(&resolve_body, None)?;
    let describe_req = serde_json::json!({
        "package": CIPD_PACKAGE,
        "instance": {
            "hashAlgo": "SHA256",
            "hexDigest": partial.instance_digest
        },
        "describeTags": true
    });
    let describe_body = post_cipd_json(&agent, CIPD_DESCRIBE_URL, &describe_req).ok();
    parse_cipd_version_responses(&resolve_body, describe_body.as_deref())
}

fn sanitize_version_dir_name(meta: &ScreenAiMetadata) -> String {
    let sanitize = |s: &str| -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect::<String>()
            .trim_matches('.')
            .to_string()
    };

    let ver = sanitize(meta.version.trim());
    let dig = sanitize(meta.instance_digest.trim());
    let short_dig = &dig[..dig.len().min(12)];

    match (ver.is_empty(), short_dig.is_empty()) {
        (false, false) if ver != short_dig => format!("{ver}-{short_dig}"),
        (false, _) => ver,
        (true, false) => short_dig.to_string(),
        (true, true) => "installed".to_string(),
    }
}

struct StagingCleanupGuard {
    staging_dir: PathBuf,
    committed: bool,
}

impl StagingCleanupGuard {
    fn new(staging_dir: PathBuf) -> Self {
        Self {
            staging_dir,
            committed: false,
        }
    }

    fn commit(&mut self) {
        self.committed = true;
    }
}

fn remove_dir_if_empty(dir: &Path) {
    let is_empty = dir
        .read_dir()
        .ok()
        .is_some_and(|mut it| it.next().is_none());
    if is_empty {
        let _ = std::fs::remove_dir(dir);
    }
}

impl Drop for StagingCleanupGuard {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let _ = std::fs::remove_dir_all(&self.staging_dir);
        if let Some(versions_dir) = self.staging_dir.parent() {
            remove_dir_if_empty(versions_dir);
        }
    }
}

fn report_download_progress<F: Fn(String, f32)>(
    downloaded: u64,
    spec: &DownloadStreamSpec,
    progress_cb: &F,
) {
    let frac = (downloaded as f32 / spec.total_bytes.max(1) as f32).clamp(0.0, 1.0);
    let mb_done = downloaded as f32 / (1024.0 * 1024.0);
    let mb_total = spec.total_bytes as f32 / (1024.0 * 1024.0);
    progress_cb(
        format!(
            "Downloading Chrome Screen AI ({})... {:.1} / {:.1} MB",
            spec.version, mb_done, mb_total
        ),
        0.05 + 0.70 * frac,
    );
}

fn stream_download_to_file<R, F>(
    reader: &mut R,
    out_file: &mut std::fs::File,
    spec: &DownloadStreamSpec,
    progress_cb: &F,
) -> Result<(), String>
where
    R: Read,
    F: Fn(String, f32),
{
    let mut buf = [0u8; 65536];
    let mut downloaded: u64 = 0;
    let mut last_report: u64 = 0;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("Error reading Chrome Screen AI download stream: {e}"))?;
        if n == 0 {
            break;
        }
        out_file
            .write_all(&buf[..n])
            .map_err(|e| format!("Error writing temporary zip file: {e}"))?;
        downloaded += n as u64;
        if downloaded - last_report >= 512 * 1024 || downloaded >= spec.total_bytes {
            last_report = downloaded;
            report_download_progress(downloaded, spec, progress_cb);
        }
    }
    out_file
        .flush()
        .map_err(|e| format!("Failed to flush temporary zip file: {e}"))
}

fn download_archive_to_temp_file<F>(
    meta: &ScreenAiMetadata,
    tmp_zip_path: &Path,
    progress_cb: &F,
) -> Result<(), String>
where
    F: Fn(String, f32),
{
    let download_url = build_cipd_instance_download_url(meta)?;
    progress_cb(
        format!("Downloading Chrome Screen AI ({})...", meta.version),
        0.05,
    );
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(15))
        .timeout_read(Duration::from_secs(120))
        .build();
    let resp = agent
        .get(&download_url)
        .call()
        .map_err(|e| format!("Failed to download Chrome Screen AI package: {e}"))?;
    let total_bytes = resp
        .header("Content-Length")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(78_000_000);
    let mut out_file = std::fs::File::create(tmp_zip_path)
        .map_err(|e| format!("Failed to create temporary zip file: {e}"))?;
    let mut reader = resp.into_reader();
    let spec = DownloadStreamSpec {
        version: meta.version.clone(),
        total_bytes,
    };
    stream_download_to_file(&mut reader, &mut out_file, &spec, progress_cb)
}

/// Downloads and installs the resolved Chrome Screen AI Linux package from CIPD into `target_dir`
/// using a staged versioned directory and atomic activation.
pub fn download_and_install_screen_ai<F>(
    target_dir: &Path,
    progress_cb: F,
) -> Result<ScreenAiMetadata, String>
where
    F: Fn(String, f32),
{
    std::fs::create_dir_all(target_dir)
        .map_err(|e| format!("Failed to create directory {}: {e}", target_dir.display()))?;
    progress_cb(
        "Checking latest Chrome Screen AI version...".to_string(),
        0.02,
    );
    let meta = check_remote_screen_ai_version()?;
    let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_zip_path = target_dir.join(format!(
        ".screen_ai_download_{}_{}.zip.tmp",
        std::process::id(),
        seq
    ));
    if let Err(e) = download_archive_to_temp_file(&meta, &tmp_zip_path, &progress_cb) {
        let _ = std::fs::remove_file(&tmp_zip_path);
        return Err(e);
    }
    progress_cb(
        "Extracting Chrome Screen AI model files...".to_string(),
        0.76,
    );
    let install_result = install_screen_ai_archive(&tmp_zip_path, target_dir, &meta, &progress_cb);
    let _ = std::fs::remove_file(&tmp_zip_path);
    install_result?;
    progress_cb("Chrome Screen AI local model ready.".to_string(), 1.0);
    Ok(meta)
}

fn resolve_safe_archive_rel_path(raw_name: &str) -> Result<Option<&Path>, String> {
    if raw_name.starts_with(".cipdpkg/") || raw_name == ".cipdpkg" {
        return Ok(None);
    }
    let rel_str = raw_name.strip_prefix("resources/").unwrap_or(raw_name);
    if rel_str.is_empty() {
        return Ok(None);
    }
    let rel_path = Path::new(rel_str);
    if !rel_path
        .components()
        .all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(format!(
            "Refusing to extract unsafe archive entry path: '{raw_name}'"
        ));
    }
    Ok(Some(rel_path))
}

fn set_so_executable_if_needed(out_path: &Path) {
    #[cfg(unix)]
    if out_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".so"))
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(out_path, std::fs::Permissions::from_mode(0o755));
    }
}

fn write_zip_file_entry<R: Read>(entry: &mut R, out_path: &Path) -> Result<(), String> {
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Failed to create parent dir {}: {e}", parent.display()))?;
    }
    let mut out_file = std::fs::File::create(out_path)
        .map_err(|e| format!("Failed to create file {}: {e}", out_path.display()))?;
    std::io::copy(entry, &mut out_file)
        .map_err(|e| format!("Failed to extract {}: {e}", out_path.display()))?;
    out_file
        .flush()
        .map_err(|e| format!("Failed to flush {}: {e}", out_path.display()))?;
    set_so_executable_if_needed(out_path);
    Ok(())
}

fn extract_zip_into_staging_dir<F>(
    zip_path: &Path,
    staging_dir: &Path,
    progress_cb: &F,
) -> Result<(), String>
where
    F: Fn(String, f32),
{
    let file = std::fs::File::open(zip_path)
        .map_err(|e| format!("Failed to open downloaded zip archive: {e}"))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| format!("Failed to read Chrome Screen AI zip archive: {e}"))?;
    let total_entries = archive.len().max(1);
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| format!("Failed to read zip entry #{i}: {e}"))?;
        let raw_name = entry.name().to_string();
        let Some(rel_path) = resolve_safe_archive_rel_path(&raw_name)? else {
            continue;
        };
        let out_path = staging_dir.join(rel_path);
        if entry.is_dir() {
            std::fs::create_dir_all(&out_path)
                .map_err(|e| format!("Failed to create directory {}: {e}", out_path.display()))?;
            continue;
        }
        write_zip_file_entry(&mut entry, &out_path)?;
        let done = i + 1;
        let msg = format!("Extracting Chrome Screen AI model files ({done}/{total_entries})...");
        progress_cb(msg, 0.76 + 0.22 * (done as f32 / total_entries as f32));
    }
    validate_staged_screen_ai_dir(staging_dir)
}

fn create_staging_dir(versions_dir: &Path, version_id: &str, seq: u64) -> Result<PathBuf, String> {
    let staging_dir = versions_dir.join(format!(
        ".staging-{}-{}-{}",
        version_id,
        std::process::id(),
        seq
    ));
    if staging_dir.exists() {
        let _ = std::fs::remove_dir_all(&staging_dir);
    }
    std::fs::create_dir_all(&staging_dir).map_err(|e| {
        format!(
            "Failed to create staging dir {}: {e}",
            staging_dir.display()
        )
    })?;
    Ok(staging_dir)
}

fn write_staged_metadata_files(
    staging_dir: &Path,
    meta: &ScreenAiMetadata,
) -> Result<String, String> {
    let meta_json = serde_json::to_string_pretty(meta)
        .map_err(|e| format!("Failed to serialize Screen AI metadata: {e}"))?;
    std::fs::write(staging_dir.join("metadata.json"), &meta_json)
        .map_err(|e| format!("Failed to write staged metadata.json: {e}"))?;
    let cipd_version_json = serde_json::json!({
        "package_name": CIPD_PACKAGE,
        "instance_id": meta.instance_digest,
        "version": meta.version,
    });
    let cipd_version_str = serde_json::to_string_pretty(&cipd_version_json)
        .map_err(|e| format!("Failed to serialize .cipd_version: {e}"))?;
    std::fs::write(staging_dir.join(".cipd_version"), cipd_version_str)
        .map_err(|e| format!("Failed to write staged .cipd_version: {e}"))?;
    Ok(meta_json)
}

fn resolve_final_version_dir(versions_dir: &Path, version_id: &str, seq: u64) -> (PathBuf, String) {
    let candidate = versions_dir.join(version_id);
    let final_dir = if active_pinned_runtime_dir()
        .as_deref()
        .is_some_and(|pinned| pinned == candidate.as_path())
    {
        versions_dir.join(format!("{version_id}-r{seq}"))
    } else {
        candidate
    };
    let final_name = final_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(version_id)
        .to_string();
    (final_dir, final_name)
}

fn activate_staged_dir_atomically(spec: &StagingActivationSpec) -> Result<(), String> {
    let backup_dir = if spec.final_dir.exists() {
        let bak = spec.versions_dir.join(format!(
            ".backup-{}-{}-{}",
            spec.final_name,
            std::process::id(),
            spec.seq
        ));
        let _ = std::fs::remove_dir_all(&bak);
        std::fs::rename(&spec.final_dir, &bak).map_err(|e| {
            format!(
                "Failed to move existing version dir {} aside: {e}",
                spec.final_dir.display()
            )
        })?;
        Some(bak)
    } else {
        None
    };
    if let Err(e) = std::fs::rename(&spec.staging_dir, &spec.final_dir) {
        if let Some(ref bak) = backup_dir {
            let _ = std::fs::rename(bak, &spec.final_dir);
        }
        return Err(format!(
            "Failed to atomically activate staged Screen AI directory {}: {e}",
            spec.final_dir.display()
        ));
    }
    if let Some(bak) = backup_dir {
        let _ = std::fs::remove_dir_all(bak);
    }
    Ok(())
}

/// Extracts a Chrome Screen AI ZIP archive into a staged versioned subdirectory under `target_dir`,
/// validates `libchromescreenai.so` (ELF magic) and all files listed in `files_list_ocr.txt` /
/// `manifest.json`, writes `.cipd_version` and `metadata.json`, and atomically activates the new
/// version without mutating any currently pinned runtime directory.
pub fn install_screen_ai_archive<F>(
    zip_path: &Path,
    target_dir: &Path,
    meta: &ScreenAiMetadata,
    progress_cb: &F,
) -> Result<PathBuf, String>
where
    F: Fn(String, f32),
{
    let versions_dir = target_dir.join("versions");
    std::fs::create_dir_all(&versions_dir)
        .map_err(|e| format!("Failed to create {}: {e}", versions_dir.display()))?;
    let version_id = sanitize_version_dir_name(meta);
    let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging_dir = create_staging_dir(&versions_dir, &version_id, seq)?;
    let mut guard = StagingCleanupGuard::new(staging_dir.clone());
    extract_zip_into_staging_dir(zip_path, &staging_dir, progress_cb)?;
    let meta_json = write_staged_metadata_files(&staging_dir, meta)?;
    let (final_dir, final_name) = resolve_final_version_dir(&versions_dir, &version_id, seq);
    let activation = StagingActivationSpec {
        versions_dir,
        staging_dir,
        final_dir: final_dir.clone(),
        final_name: final_name.clone(),
        seq,
    };
    activate_staged_dir_atomically(&activation)?;
    guard.commit();
    write_file_atomically(&target_dir.join("active_version"), final_name.as_bytes())?;
    write_file_atomically(&target_dir.join("metadata.json"), meta_json.as_bytes())?;
    update_active_model_dir_if_unpinned(&final_dir);
    invalidate_screen_ai_install_cache();
    Ok(final_dir)
}

#[cfg(test)]
fn extract_screen_ai_archive<F>(
    zip_path: &Path,
    target_dir: &Path,
    progress_cb: &F,
) -> Result<(), String>
where
    F: Fn(String, f32),
{
    let existing_meta = load_installed_metadata(target_dir).unwrap_or_else(|| ScreenAiMetadata {
        version: "installed".to_string(),
        instance_digest: String::new(),
    });
    install_screen_ai_archive(zip_path, target_dir, &existing_meta, progress_cb).map(|_| ())
}

/// Spawns a background thread to check if a newer Chrome Screen AI package is available on CIPD.
pub fn spawn_check_screen_ai_version(
    current_digest: Option<String>,
    is_checking: Arc<AtomicBool>,
    event_tx: Sender<ScreenAiEvent>,
) {
    if is_checking.swap(true, Ordering::AcqRel) {
        return;
    }

    let _ = std::thread::Builder::new()
        .name("screen-ai-version-check".into())
        .spawn(move || {
            let res = check_remote_screen_ai_version();
            is_checking.store(false, Ordering::Release);
            match res {
                Ok(remote) => {
                    let update_available = match current_digest {
                        Some(ref cur) if !cur.is_empty() => cur != &remote.instance_digest,
                        Some(_) => false,
                        None => true,
                    };
                    let _ = event_tx.send(ScreenAiEvent::UpdateCheckFinished {
                        update_available,
                        remote_metadata: Some(remote),
                    });
                }
                Err(e) => {
                    tracing::debug!("Screen AI version check failed: {}", e);
                    let _ = event_tx.send(ScreenAiEvent::UpdateCheckFinished {
                        update_available: current_digest.is_none(),
                        remote_metadata: None,
                    });
                }
            }
        });
}

/// Spawns a background thread to download and install the Chrome Screen AI model.
pub fn spawn_sync_screen_ai(
    target_dir: PathBuf,
    is_syncing: Arc<AtomicBool>,
    event_tx: Sender<ScreenAiEvent>,
) {
    if is_syncing.swap(true, Ordering::AcqRel) {
        return;
    }

    let _ = std::thread::Builder::new()
        .name("screen-ai-sync".into())
        .spawn(move || {
            let tx_prog = event_tx.clone();
            let result = download_and_install_screen_ai(&target_dir, move |message, progress| {
                let _ = tx_prog.send(ScreenAiEvent::SyncProgress { message, progress });
            });
            is_syncing.store(false, Ordering::Release);
            let _ = event_tx.send(ScreenAiEvent::SyncFinished(result));
        });
}

// ============================================================================
// SkBitmap C++ ABI & libchromescreenai.so FFI Bindings
// ============================================================================

/// Skia `SkColorType::kBGRA_8888_SkColorType`
pub const SK_COLOR_TYPE_BGRA_8888: i32 = 6;
/// Skia `SkAlphaType::kPremul_SkAlphaType`
pub const SK_ALPHA_TYPE_PREMUL: i32 = 2;

#[repr(C)]
pub struct SkImageInfo {
    pub f_color_space: *const c_void,
    pub f_color_type: i32,
    pub f_alpha_type: i32,
    pub f_width: i32,
    pub f_height: i32,
}

#[repr(C)]
pub struct SkPixmap {
    pub f_pixels: *const c_void,
    pub f_row_bytes: usize,
    pub f_info: SkImageInfo,
}

#[repr(C)]
pub struct FakeSkPixelRef {
    pub vtable_ptr: *const *const c_void,
    pub refcount: i32,
    pub _pad: i32,
    pub f_width: i32,
    pub f_height: i32,
    pub f_pixels: *const c_void,
    pub f_row_bytes: usize,
    pub _extra: [u8; 64],
}

#[repr(C)]
pub struct SkBitmap {
    pub f_pixel_ref: *const FakeSkPixelRef,
    pub f_pixmap: SkPixmap,
    pub f_flags: u8,
}

static DUMMY_VTABLE: [usize; 16] = [0; 16];

static ACTIVE_MODEL_DIR: OnceLock<RwLock<PathBuf>> = OnceLock::new();
static PINNED_RUNTIME_STATE: OnceLock<RwLock<Option<ActiveRuntimePin>>> = OnceLock::new();

fn active_model_dir_lock() -> &'static RwLock<PathBuf> {
    ACTIVE_MODEL_DIR.get_or_init(|| {
        let base = resolve_screen_ai_directory();
        RwLock::new(resolve_active_version_dir(&base))
    })
}

fn pinned_runtime_state_lock() -> &'static RwLock<Option<ActiveRuntimePin>> {
    PINNED_RUNTIME_STATE.get_or_init(|| RwLock::new(None))
}

fn active_pinned_runtime_dir() -> Option<PathBuf> {
    pinned_runtime_state_lock()
        .read()
        .ok()
        .and_then(|g| g.as_ref().map(|p| p.runtime_dir.clone()))
}

#[cfg(test)]
fn active_pinned_matches_dir(dir: &Path) -> bool {
    pinned_runtime_state_lock()
        .read()
        .ok()
        .and_then(|g| {
            g.as_ref()
                .map(|p| p.base_dir == dir || p.runtime_dir == dir)
        })
        .unwrap_or(false)
}

fn update_active_model_dir_if_unpinned(dir: &Path) {
    if active_pinned_runtime_dir().is_some() {
        return;
    }
    let concrete = resolve_active_version_dir(dir);
    if let Ok(mut guard) = active_model_dir_lock().write() {
        *guard = concrete;
    }
}

/// Returns the immutable model directory currently serving the active Screen AI callbacks.
pub fn active_runtime_model_dir() -> PathBuf {
    if let Some(pinned_dir) = active_pinned_runtime_dir() {
        return pinned_dir;
    }
    active_model_dir_lock()
        .read()
        .map(|g| resolve_active_version_dir(&g))
        .unwrap_or_else(|_| resolve_active_version_dir(&resolve_screen_ai_directory()))
}

/// Returns the metadata of the Screen AI version currently loaded/pinned in this process, if any.
#[cfg(test)]
pub fn active_loaded_screen_ai_metadata() -> Option<ScreenAiMetadata> {
    pinned_runtime_state_lock()
        .read()
        .ok()
        .and_then(|g| g.as_ref().map(|p| p.metadata.clone()))
}

/// Returns true if a newer Screen AI version has been installed into `dir` on disk than the
/// version currently pinned by the loaded runtime in this process (meaning a restart is needed
/// to load the new `libchromescreenai.so`).
pub fn is_screen_ai_restart_required(dir: &Path) -> bool {
    let Some(pin) = pinned_runtime_state_lock()
        .read()
        .ok()
        .and_then(|g| g.clone())
    else {
        return false;
    };
    let disk_version_dir = resolve_active_version_dir(dir);
    if disk_version_dir != pin.runtime_dir {
        return true;
    }
    if let Some(disk_meta) = load_installed_metadata(dir) {
        if !disk_meta.instance_digest.is_empty() && !pin.metadata.instance_digest.is_empty() {
            return disk_meta.instance_digest != pin.metadata.instance_digest;
        }
        return disk_meta.version != pin.metadata.version;
    }
    false
}

/// Pins the process-wide Screen AI file callbacks to the concrete active version directory inside
/// `model_dir` if not already pinned. Once pinned, subsequent installs on disk will not mutate or
/// redirect the directory read by the running native library until `reset_pinned_runtime_state`
/// (or process restart).
pub fn pin_runtime_to_installed_version(model_dir: &Path) -> Result<ActiveRuntimePin, String> {
    if let Some(existing) = pinned_runtime_state_lock()
        .read()
        .ok()
        .and_then(|g| g.clone())
    {
        return Ok(existing);
    }

    let concrete_dir = resolve_active_version_dir(model_dir);
    validate_staged_screen_ai_dir(&concrete_dir)?;

    let metadata = load_installed_metadata(&concrete_dir)
        .or_else(|| load_installed_metadata(model_dir))
        .unwrap_or_else(|| ScreenAiMetadata {
            version: "installed".to_string(),
            instance_digest: String::new(),
        });

    let pin = ActiveRuntimePin {
        base_dir: model_dir.to_path_buf(),
        runtime_dir: concrete_dir.clone(),
        metadata,
    };

    if let Ok(mut dir_guard) = active_model_dir_lock().write() {
        *dir_guard = concrete_dir;
    }
    if let Ok(mut pin_guard) = pinned_runtime_state_lock().write() {
        if pin_guard.is_none() {
            *pin_guard = Some(pin.clone());
        } else if let Some(ref existing) = *pin_guard {
            return Ok(existing.clone());
        }
    }

    Ok(pin)
}

/// Clears the pinned runtime state (used to simulate process restart in tests).
#[cfg(test)]
pub fn reset_pinned_runtime_state() {
    SCREEN_AI_READY_PINNED.store(false, Ordering::Release);
    invalidate_screen_ai_install_cache();
    if let Ok(mut pin_guard) = pinned_runtime_state_lock().write() {
        *pin_guard = None;
    }
}

fn resolve_callback_file_path(relative_file_path: *const c_char) -> Option<PathBuf> {
    if relative_file_path.is_null() {
        return None;
    }
    let rel_str = unsafe { CStr::from_ptr(relative_file_path) }
        .to_str()
        .ok()?;
    let dir = active_runtime_model_dir();
    let found = resolve_model_file_path_in_concrete_dir(&dir, rel_str)
        .or_else(|| resolve_model_file_path(&dir, rel_str));
    if found.is_none() {
        tracing::warn!("Screen AI requested missing model file: {}", rel_str);
    }
    found
}

extern "C" fn get_file_content_size_cb(relative_file_path: *const c_char) -> u32 {
    let Some(full_path) = resolve_callback_file_path(relative_file_path) else {
        return 0;
    };
    std::fs::metadata(full_path)
        .map(|m| m.len() as u32)
        .unwrap_or(0)
}

extern "C" fn get_file_content_cb(
    relative_file_path: *const c_char,
    buffer_size: u32,
    content_buffer: *mut u8,
) {
    if content_buffer.is_null() || buffer_size == 0 {
        return;
    }
    let Some(full_path) = resolve_callback_file_path(relative_file_path) else {
        return;
    };
    let Ok(mut file) = std::fs::File::open(&full_path) else {
        tracing::warn!(
            "Failed to open Screen AI model file {}",
            full_path.display()
        );
        return;
    };
    let file_size = file
        .metadata()
        .map(|m| (m.len() as usize).min(buffer_size as usize))
        .unwrap_or(buffer_size as usize);
    if file_size == 0 {
        return;
    }
    // SAFETY: `content_buffer` is non-null and points to at least `buffer_size` writable bytes
    // allocated by `libchromescreenai.so` following `get_file_content_size_cb`, and `file_size <= buffer_size`.
    let dst = unsafe { std::slice::from_raw_parts_mut(content_buffer, file_size) };
    if let Err(e) = file.read_exact(dst) {
        tracing::warn!(
            "Failed to read Screen AI model file {}: {}",
            full_path.display(),
            e
        );
    }
}

type SetFileContentFunctionsFn = unsafe extern "C" fn(
    extern "C" fn(*const c_char) -> u32,
    extern "C" fn(*const c_char, u32, *mut u8),
);
type InitOCRUsingCallbackFn = unsafe extern "C" fn() -> bool;
type SetOCRLightModeFn = unsafe extern "C" fn(bool);
type GetMaxImageDimensionFn = unsafe extern "C" fn() -> u32;
type PerformOCRFn = unsafe extern "C" fn(*const SkBitmap, &mut u32) -> *mut c_char;
type FreeLibraryAllocatedCharArrayFn = unsafe extern "C" fn(*mut c_char);

struct ScreenAiLibrary {
    _lib: libloading::Library,
    set_file_content_functions: SetFileContentFunctionsFn,
    init_ocr_using_callback: InitOCRUsingCallbackFn,
    set_ocr_light_mode: Option<SetOCRLightModeFn>,
    get_max_image_dimension: Option<GetMaxImageDimensionFn>,
    perform_ocr: PerformOCRFn,
    free_char_array: FreeLibraryAllocatedCharArrayFn,
    initialized: bool,
    max_dimension: u32,
}

static SCREEN_AI_RUNTIME: OnceLock<Mutex<Option<ScreenAiLibrary>>> = OnceLock::new();

fn runtime_mutex() -> &'static Mutex<Option<ScreenAiLibrary>> {
    SCREEN_AI_RUNTIME.get_or_init(|| Mutex::new(None))
}

unsafe fn open_screen_ai_shared_lib(so_path: &Path) -> Result<libloading::Library, String> {
    #[cfg(unix)]
    {
        libloading::os::unix::Library::open(Some(so_path), libc::RTLD_LAZY | libc::RTLD_LOCAL)
            .map(Into::into)
            .map_err(|e| format!("Failed to load {}: {e}", so_path.display()))
    }
    #[cfg(not(unix))]
    {
        libloading::Library::new(so_path)
            .map_err(|e| format!("Failed to load {}: {e}", so_path.display()))
    }
}

fn resolve_screen_ai_so_path(pinned_dir: &Path) -> Result<PathBuf, String> {
    resolve_model_file_path_in_concrete_dir(pinned_dir, "libchromescreenai.so")
        .or_else(|| resolve_model_file_path(pinned_dir, "libchromescreenai.so"))
        .ok_or_else(|| {
            format!(
                "Chrome Screen AI library not found in {}",
                pinned_dir.display()
            )
        })
}

fn load_screen_ai_library(pinned_dir: &Path) -> Result<ScreenAiLibrary, String> {
    let so_path = resolve_screen_ai_so_path(pinned_dir)?;
    unsafe {
        let lib = open_screen_ai_shared_lib(&so_path)?;
        let set_file_content_functions: SetFileContentFunctionsFn = *lib
            .get(b"SetFileContentFunctions\0")
            .map_err(|e| format!("Missing SetFileContentFunctions symbol: {e}"))?;
        let init_ocr_using_callback: InitOCRUsingCallbackFn =
            *lib.get(b"InitOCRUsingCallback\0")
                .map_err(|e| format!("Missing InitOCRUsingCallback symbol: {e}"))?;
        let set_ocr_light_mode: Option<SetOCRLightModeFn> =
            lib.get(b"SetOCRLightMode\0").ok().map(|s| *s);
        let get_max_image_dimension: Option<GetMaxImageDimensionFn> =
            lib.get(b"GetMaxImageDimension\0").ok().map(|s| *s);
        let perform_ocr: PerformOCRFn = *lib
            .get(b"PerformOCR\0")
            .map_err(|e| format!("Missing PerformOCR symbol: {e}"))?;
        let free_char_array: FreeLibraryAllocatedCharArrayFn = *lib
            .get(b"FreeLibraryAllocatedCharArray\0")
            .map_err(|e| format!("Missing FreeLibraryAllocatedCharArray symbol: {e}"))?;
        Ok(ScreenAiLibrary {
            _lib: lib,
            set_file_content_functions,
            init_ocr_using_callback,
            set_ocr_light_mode,
            get_max_image_dimension,
            perform_ocr,
            free_char_array,
            initialized: false,
            max_dimension: DEFAULT_MAX_DIMENSION,
        })
    }
}

fn initialize_screen_ai_library(runtime: &mut ScreenAiLibrary) -> Result<(), String> {
    if runtime.initialized {
        return Ok(());
    }
    unsafe {
        (runtime.set_file_content_functions)(get_file_content_size_cb, get_file_content_cb);
        if let Some(set_light) = runtime.set_ocr_light_mode {
            set_light(false);
        }
        if !(runtime.init_ocr_using_callback)() {
            return Err("Chrome Screen AI InitOCRUsingCallback() returned false".to_string());
        }
        let queried = runtime.get_max_image_dimension.map(|get_max| get_max());
        if let Some(d) = queried.filter(|&d| d >= 256) {
            runtime.max_dimension = d;
        }
        runtime.initialized = true;
    }
    Ok(())
}

fn ensure_runtime_loaded_and_initialized(
    guard: &mut Option<ScreenAiLibrary>,
    model_dir: &Path,
) -> Result<u32, String> {
    let pin = pin_runtime_to_installed_version(model_dir)?;
    if guard.is_none() {
        *guard = Some(load_screen_ai_library(&pin.runtime_dir)?);
    }
    let runtime = guard.as_mut().unwrap();
    initialize_screen_ai_library(runtime)?;
    SCREEN_AI_READY_PINNED.store(true, Ordering::Release);
    Ok(runtime.max_dimension)
}

/// Warms up / initializes the local Chrome Screen AI library if installed in `model_dir`.
pub fn warmup_screen_ai(model_dir: &Path) -> Result<u32, String> {
    if !is_screen_ai_installed(model_dir) {
        return Err("Chrome Screen AI model is not installed yet".to_string());
    }
    let mut guard = runtime_mutex()
        .lock()
        .map_err(|_| "Screen AI mutex poisoned".to_string())?;
    ensure_runtime_loaded_and_initialized(&mut guard, model_dir)
}

fn validate_bgra_buffer(bgra: &[u8], size: ImageSize) -> Result<(), String> {
    if size.is_empty() {
        return Err("Invalid image dimensions for Screen AI OCR".to_string());
    }
    let expected_len = (size.width as usize)
        .checked_mul(size.height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "Image dimensions overflow".to_string())?;
    if bgra.len() < expected_len {
        return Err(format!(
            "BGRA buffer too small: got {} bytes, expected {}",
            bgra.len(),
            expected_len
        ));
    }
    Ok(())
}

fn run_native_perform_ocr(runtime: &ScreenAiLibrary, bgra: &[u8], size: ImageSize) -> Vec<u8> {
    let row_bytes = (size.width as usize) * 4;
    let fake_pixel_ref = FakeSkPixelRef {
        vtable_ptr: DUMMY_VTABLE.as_ptr() as *const *const c_void,
        refcount: 1,
        _pad: 0,
        f_width: size.width as i32,
        f_height: size.height as i32,
        f_pixels: bgra.as_ptr() as *const c_void,
        f_row_bytes: row_bytes,
        _extra: [0u8; 64],
    };
    let bitmap = SkBitmap {
        f_pixel_ref: &fake_pixel_ref as *const FakeSkPixelRef,
        f_pixmap: SkPixmap {
            f_pixels: bgra.as_ptr() as *const c_void,
            f_row_bytes: row_bytes,
            f_info: SkImageInfo {
                f_color_space: std::ptr::null(),
                f_color_type: SK_COLOR_TYPE_BGRA_8888,
                f_alpha_type: SK_ALPHA_TYPE_PREMUL,
                f_width: size.width as i32,
                f_height: size.height as i32,
            },
        },
        f_flags: 0,
    };
    let mut output_len: u32 = 0;
    unsafe {
        let out_ptr = (runtime.perform_ocr)(&bitmap as *const SkBitmap, &mut output_len);
        if out_ptr.is_null() {
            return Vec::new();
        }
        let bytes = std::slice::from_raw_parts(out_ptr as *const u8, output_len as usize).to_vec();
        (runtime.free_char_array)(out_ptr);
        bytes
    }
}

/// Executes local OCR on a top-down `BGRA_8888` image buffer using `libchromescreenai.so`.
pub fn execute_screen_ai_ocr_bgra(
    model_dir: &Path,
    bgra: &[u8],
    size: ImageSize,
) -> Result<Vec<ParsedLine>, String> {
    validate_bgra_buffer(bgra, size)?;
    let proto_bytes = {
        let mut guard = runtime_mutex()
            .lock()
            .map_err(|_| "Screen AI mutex poisoned".to_string())?;
        ensure_runtime_loaded_and_initialized(&mut guard, model_dir)?;
        run_native_perform_ocr(guard.as_ref().unwrap(), bgra, size)
    };
    if proto_bytes.is_empty() {
        return Ok(Vec::new());
    }
    parse_visual_annotation_to_lines(&proto_bytes, size)
}

// ============================================================================
// Image Conversion & Scaling Helpers
// ============================================================================

/// Computes target dimensions for Chrome Screen AI OCR, preserving aspect ratio and
/// clamping the maximum dimension to `max_dim` (typically `2048`).
pub fn calculate_screen_ai_target_dimensions(size: ImageSize, max_dim: u32) -> ImageSize {
    if size.is_empty() {
        return ImageSize {
            width: 0,
            height: 0,
        };
    }
    let limit = max_dim.max(1);
    if size.width <= limit && size.height <= limit {
        return size;
    }
    let scale = (limit as f32 / size.width as f32).min(limit as f32 / size.height as f32);
    ImageSize {
        width: ((size.width as f32 * scale).round() as u32).max(1),
        height: ((size.height as f32 * scale).round() as u32).max(1),
    }
}

fn flip_gl_rgba_to_bgra_same_size(raw_rgba: &[u8], size: ImageSize, out_bgra: &mut [u8]) {
    let w = size.width as usize;
    let h = size.height as usize;
    let row_bytes = w * 4;
    for dst_y in 0..h {
        let src_y = h - 1 - dst_y;
        let src_row = &raw_rgba[src_y * row_bytes..(src_y + 1) * row_bytes];
        let dst_row = &mut out_bgra[dst_y * row_bytes..(dst_y + 1) * row_bytes];
        for (src_px, dst_px) in src_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
        {
            dst_px[0] = src_px[2]; // B
            dst_px[1] = src_px[1]; // G
            dst_px[2] = src_px[0]; // R
            dst_px[3] = 255; // A (opaque)
        }
    }
}

fn downscale_gl_rgba_to_bgra_2x2(raw_rgba: &[u8], dims: ScaleDimensions, out_bgra: &mut [u8]) {
    let src_stride = (dims.src.width as usize) * 4;
    let dst_stride = (dims.dst.width as usize) * 4;
    let src_h = dims.src.height as usize;
    for dst_y in 0..dims.dst.height as usize {
        let gl_y0 = src_h - 1 - dst_y * 2;
        let gl_y1 = gl_y0 - 1;
        let row0 = &raw_rgba[gl_y0 * src_stride..(gl_y0 + 1) * src_stride];
        let row1 = &raw_rgba[gl_y1 * src_stride..(gl_y1 + 1) * src_stride];
        let dst_row = &mut out_bgra[dst_y * dst_stride..(dst_y + 1) * dst_stride];
        for (dst_x, dst_px) in dst_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x0 = dst_x * 8;
            let r =
                (row0[x0] as u32 + row0[x0 + 4] as u32 + row1[x0] as u32 + row1[x0 + 4] as u32 + 2)
                    >> 2;
            let g = (row0[x0 + 1] as u32
                + row0[x0 + 5] as u32
                + row1[x0 + 1] as u32
                + row1[x0 + 5] as u32
                + 2)
                >> 2;
            let b = (row0[x0 + 2] as u32
                + row0[x0 + 6] as u32
                + row1[x0 + 2] as u32
                + row1[x0 + 6] as u32
                + 2)
                >> 2;
            *dst_px = [b as u8, g as u8, r as u8, 255];
        }
    }
}

fn build_bgra_bilinear_x_samples(dims: ScaleDimensions) -> Vec<BgraXSample> {
    let src_w = dims.src.width as usize;
    let dst_w = dims.dst.width as usize;
    let max_x_fp = ((src_w.saturating_sub(1)) as i64) * 256;
    (0..dst_w)
        .map(|dst_x| {
            let coord_fp = (((dst_x as i64 * 2 + 1) * src_w as i64 * 128) / dst_w as i64 - 128)
                .clamp(0, max_x_fp) as usize;
            let x0 = coord_fp >> 8;
            let x1 = (x0 + 1).min(src_w - 1);
            BgraXSample {
                x0_off: x0 * 4,
                x1_off: x1 * 4,
                wx: (coord_fp & 0xFF) as u32,
            }
        })
        .collect()
}

#[inline]
fn blend_channel_q16(raw_rgba: &[u8], offs: [usize; 4], weights: [u32; 4], ch: usize) -> u8 {
    let sum = raw_rgba[offs[0] + ch] as u32 * weights[0]
        + raw_rgba[offs[1] + ch] as u32 * weights[1]
        + raw_rgba[offs[2] + ch] as u32 * weights[2]
        + raw_rgba[offs[3] + ch] as u32 * weights[3];
    ((sum + 32768) >> 16) as u8
}

fn bilinear_sample_bgra_row(
    raw_rgba: &[u8],
    x_samples: &[BgraXSample],
    row: BgraBilinearRow,
    dst_row: &mut [u8],
) {
    let inv_wy = 256 - row.wy;
    for (&sample, dst_px) in x_samples
        .iter()
        .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
    {
        let inv_wx = 256 - sample.wx;
        let weights = [
            inv_wx * inv_wy,
            sample.wx * inv_wy,
            inv_wx * row.wy,
            sample.wx * row.wy,
        ];
        let offs = [
            row.row0_off + sample.x0_off,
            row.row0_off + sample.x1_off,
            row.row1_off + sample.x0_off,
            row.row1_off + sample.x1_off,
        ];
        let r = blend_channel_q16(raw_rgba, offs, weights, 0);
        let g = blend_channel_q16(raw_rgba, offs, weights, 1);
        let b = blend_channel_q16(raw_rgba, offs, weights, 2);
        *dst_px = [b, g, r, 255];
    }
}

fn bilinear_scale_gl_rgba_to_bgra(raw_rgba: &[u8], dims: ScaleDimensions, out_bgra: &mut [u8]) {
    let x_samples = build_bgra_bilinear_x_samples(dims);
    let src_h = dims.src.height as usize;
    let dst_h = dims.dst.height as usize;
    let src_stride = (dims.src.width as usize) * 4;
    let dst_stride = (dims.dst.width as usize) * 4;
    let max_y_fp = ((src_h.saturating_sub(1)) as i64) * 256;
    for dst_y in 0..dst_h {
        let coord_y_fp = (((dst_y as i64 * 2 + 1) * src_h as i64 * 128) / dst_h as i64 - 128)
            .clamp(0, max_y_fp) as usize;
        let top_y0 = coord_y_fp >> 8;
        let top_y1 = (top_y0 + 1).min(src_h - 1);
        let row = BgraBilinearRow {
            row0_off: (src_h - 1 - top_y0) * src_stride,
            row1_off: (src_h - 1 - top_y1) * src_stride,
            wy: (coord_y_fp & 0xFF) as u32,
        };
        let dst_row = &mut out_bgra[dst_y * dst_stride..(dst_y + 1) * dst_stride];
        bilinear_sample_bgra_row(raw_rgba, &x_samples, row, dst_row);
    }
}

/// Single-pass vertical flip (from OpenGL bottom-left origin to top-left origin),
/// downscale, and `RGBA_8888` -> `BGRA_8888` conversion.
pub fn convert_and_scale_gl_rgba_to_bgra(
    raw_rgba: &[u8],
    dims: ScaleDimensions,
    out_bgra: &mut Vec<u8>,
) {
    out_bgra.clear();
    if dims.src.is_empty() || dims.dst.is_empty() {
        return;
    }
    let expected_src = (dims.src.width as usize) * (dims.src.height as usize) * 4;
    if raw_rgba.len() < expected_src {
        return;
    }
    let total_dst = (dims.dst.width as usize) * (dims.dst.height as usize) * 4;
    out_bgra.resize(total_dst, 0);
    if dims.src == dims.dst {
        flip_gl_rgba_to_bgra_same_size(raw_rgba, dims.src, out_bgra);
    } else if dims.src.width == dims.dst.width * 2 && dims.src.height == dims.dst.height * 2 {
        downscale_gl_rgba_to_bgra_2x2(raw_rgba, dims, out_bgra);
    } else {
        bilinear_scale_gl_rgba_to_bgra(raw_rgba, dims, out_bgra);
    }
}

// ============================================================================
// Chrome Screen AI VisualAnnotation Protobuf Schema & Conversion
// ============================================================================

#[derive(Clone, PartialEq, Message)]
pub struct ScreenAiRect {
    #[prost(int32, tag = "1")]
    pub x: i32,
    #[prost(int32, tag = "2")]
    pub y: i32,
    #[prost(int32, tag = "3")]
    pub width: i32,
    #[prost(int32, tag = "4")]
    pub height: i32,
    #[prost(float, tag = "5")]
    pub angle: f32,
}

#[derive(Clone, PartialEq, Message)]
pub struct ScreenAiSymbolBox {
    #[prost(message, optional, tag = "1")]
    pub bounding_box: Option<ScreenAiRect>,
    #[prost(string, tag = "2")]
    pub utf8_string: String,
    #[prost(float, tag = "3")]
    pub confidence: f32,
}

#[derive(Clone, PartialEq, Message)]
pub struct ScreenAiWordBox {
    #[prost(message, repeated, tag = "1")]
    pub symbols: Vec<ScreenAiSymbolBox>,
    #[prost(message, optional, tag = "2")]
    pub bounding_box: Option<ScreenAiRect>,
    #[prost(string, tag = "3")]
    pub utf8_string: String,
    #[prost(string, tag = "5")]
    pub language: String,
    #[prost(bool, tag = "6")]
    pub has_space_after: bool,
    #[prost(int32, tag = "12")]
    pub direction: i32,
    #[prost(int32, tag = "13")]
    pub content_type: i32,
    #[prost(float, tag = "15")]
    pub confidence: f32,
    #[prost(message, optional, tag = "17")]
    pub whitespace_bounding_box: Option<ScreenAiRect>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ScreenAiLineBox {
    #[prost(message, repeated, tag = "1")]
    pub words: Vec<ScreenAiWordBox>,
    #[prost(message, optional, tag = "2")]
    pub bounding_box: Option<ScreenAiRect>,
    #[prost(string, tag = "3")]
    pub utf8_string: String,
    #[prost(string, tag = "4")]
    pub language: String,
    #[prost(int32, tag = "5")]
    pub block_id: i32,
    #[prost(int32, tag = "7")]
    pub direction: i32,
    #[prost(int32, tag = "8")]
    pub content_type: i32,
    #[prost(float, tag = "10")]
    pub confidence: f32,
    #[prost(int32, tag = "11")]
    pub paragraph_id: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct VisualAnnotation {
    #[prost(message, repeated, tag = "2")]
    pub lines: Vec<ScreenAiLineBox>,
}

/// Maps Chrome Screen AI's `Direction` enum to [`WritingDirection`].
///
/// In `chrome_screen_ai.proto`:
/// - `0 = DIRECTION_UNSPECIFIED`
/// - `1 = DIRECTION_LEFT_TO_RIGHT`
/// - `2 = DIRECTION_RIGHT_TO_LEFT`
/// - `3 = DIRECTION_TOP_TO_BOTTOM`
pub fn screen_ai_direction_to_writing_direction(dir: i32) -> WritingDirection {
    match dir {
        2 => WritingDirection::RightToLeft,
        3 => WritingDirection::TopToBottom,
        _ => WritingDirection::LeftToRight,
    }
}

/// Converts a `ScreenAiRect` (top-left `(x, y)` before clockwise rotation by `angle` degrees)
/// into a normalized bounding box in `[0.0, 1.0]` together with `angle_deg`.
pub fn rect_to_normalized_box(
    rect: &ScreenAiRect,
    img_size: ImageSize,
) -> Option<NormalizedRotatedBox> {
    if rect.width <= 0 || rect.height <= 0 || img_size.is_empty() {
        return None;
    }
    let w_px = rect.width as f32;
    let h_px = rect.height as f32;
    let theta = rect.angle.to_radians();
    let cos_t = theta.cos();
    let sin_t = theta.sin();
    let cx_px = rect.x as f32 + 0.5 * w_px * cos_t - 0.5 * h_px * sin_t;
    let cy_px = rect.y as f32 + 0.5 * w_px * sin_t + 0.5 * h_px * cos_t;
    let screen_w_px = (w_px * cos_t.abs() + h_px * sin_t.abs()).max(1.0);
    let screen_h_px = (w_px * sin_t.abs() + h_px * cos_t.abs()).max(1.0);
    Some(NormalizedRotatedBox {
        center_x: cx_px / img_size.width as f32,
        center_y: cy_px / img_size.height as f32,
        width: screen_w_px / img_size.width as f32,
        height: screen_h_px / img_size.height as f32,
        angle_deg: rect.angle,
    })
}

fn normalized_box_to_geometry(bounds: NormalizedBox) -> Geometry {
    Geometry {
        bounding_box: Some(CenterRotatedBox {
            center_x: bounds.center_x,
            center_y: bounds.center_y,
            width: bounds.width,
            height: bounds.height,
            rotation_z: 0.0,
            coordinate_type: 0,
        }),
    }
}

fn rect_opt_to_geometry(rect: Option<&ScreenAiRect>, img_size: ImageSize) -> Option<Geometry> {
    rect.and_then(|r| rect_to_normalized_box(r, img_size))
        .map(|b| normalized_box_to_geometry(b.as_normalized_box()))
}

fn union_normalized_boxes(boxes: &[NormalizedBox]) -> Option<NormalizedBox> {
    if boxes.is_empty() {
        return None;
    }
    let mut min_x = f32::MAX;
    let mut min_y = f32::MAX;
    let mut max_x = f32::MIN;
    let mut max_y = f32::MIN;
    for b in boxes {
        min_x = min_x.min(b.center_x - 0.5 * b.width);
        max_x = max_x.max(b.center_x + 0.5 * b.width);
        min_y = min_y.min(b.center_y - 0.5 * b.height);
        max_y = max_y.max(b.center_y + 0.5 * b.height);
    }
    if max_x <= min_x || max_y <= min_y {
        return None;
    }
    let width = max_x - min_x;
    let height = max_y - min_y;
    Some(NormalizedBox {
        center_x: min_x + 0.5 * width,
        center_y: min_y + 0.5 * height,
        width,
        height,
    })
}

fn word_separator_after(word: &ScreenAiWordBox, is_last_word: bool) -> Option<String> {
    let has_ws_box = word
        .whitespace_bounding_box
        .as_ref()
        .is_some_and(|r| r.width > 0 && r.height > 0);
    (!is_last_word && (word.has_space_after || has_ws_box)).then(|| " ".to_string())
}

fn collect_dot_leader_symbol_run(
    symbols: &[&ScreenAiSymbolBox],
    start_idx: usize,
    fallback_rect: Option<&ScreenAiRect>,
    img_size: ImageSize,
) -> (TextLayoutWord, usize) {
    let mut dot_text = String::new();
    let mut dot_boxes = Vec::new();
    let mut idx = start_idx;
    while idx < symbols.len() && symbols[idx].utf8_string.chars().all(is_dot_leader_char) {
        let cur_sym = symbols[idx];
        dot_text.push_str(&cur_sym.utf8_string);
        if let Some(norm) = cur_sym
            .bounding_box
            .as_ref()
            .and_then(|r| rect_to_normalized_box(r, img_size))
        {
            dot_boxes.push(norm.as_normalized_box());
        }
        idx += 1;
    }
    let geometry = union_normalized_boxes(&dot_boxes)
        .or_else(|| {
            fallback_rect
                .and_then(|r| rect_to_normalized_box(r, img_size))
                .map(NormalizedRotatedBox::as_normalized_box)
        })
        .map(normalized_box_to_geometry);
    let item = TextLayoutWord {
        id: None,
        plain_text: dot_text,
        text_separator: None,
        geometry,
    };
    (item, idx)
}

fn append_non_empty_symbols(
    symbols: &[&ScreenAiSymbolBox],
    fallback_rect: Option<&ScreenAiRect>,
    img_size: ImageSize,
    out: &mut Vec<TextLayoutWord>,
) {
    let mut s_idx = 0;
    while s_idx < symbols.len() {
        let sym = symbols[s_idx];
        if sym.utf8_string.chars().all(is_dot_leader_char) {
            let (item, next_idx) =
                collect_dot_leader_symbol_run(symbols, s_idx, fallback_rect, img_size);
            out.push(item);
            s_idx = next_idx;
        } else {
            out.push(TextLayoutWord {
                id: None,
                plain_text: sym.utf8_string.clone(),
                text_separator: None,
                geometry: rect_opt_to_geometry(sym.bounding_box.as_ref(), img_size),
            });
            s_idx += 1;
        }
    }
}

fn append_word_symbol_items(
    word: &ScreenAiWordBox,
    sep_after: Option<String>,
    img_size: ImageSize,
    out: &mut Vec<TextLayoutWord>,
) {
    let non_empty_symbols: Vec<&ScreenAiSymbolBox> = word
        .symbols
        .iter()
        .filter(|s| !s.utf8_string.is_empty())
        .collect();
    if non_empty_symbols.is_empty() {
        if !word.utf8_string.is_empty() {
            out.push(TextLayoutWord {
                id: None,
                plain_text: word.utf8_string.clone(),
                text_separator: sep_after,
                geometry: rect_opt_to_geometry(word.bounding_box.as_ref(), img_size),
            });
        }
        return;
    }
    let start_len = out.len();
    append_non_empty_symbols(
        &non_empty_symbols,
        word.bounding_box.as_ref(),
        img_size,
        out,
    );
    if out.len() > start_len {
        out.last_mut().unwrap().text_separator = sep_after;
    }
}

/// Converts a `ScreenAiLineBox`'s words and symbols into `Vec<TextLayoutWord>` with screen-space
/// normalized bounding boxes so [`estimate_line_char_em`] and [`build_line_text_and_spans`] produce
/// exact per-character spans and dot-leader normalizations.
fn build_layout_words_for_line(line: &ScreenAiLineBox, img_size: ImageSize) -> Vec<TextLayoutWord> {
    let mut out = Vec::new();
    if line.words.is_empty() {
        if !line.utf8_string.is_empty() {
            out.push(TextLayoutWord {
                id: None,
                plain_text: line.utf8_string.clone(),
                text_separator: None,
                geometry: rect_opt_to_geometry(line.bounding_box.as_ref(), img_size),
            });
        }
        return out;
    }
    for (w_idx, word) in line.words.iter().enumerate() {
        let sep_after = word_separator_after(word, w_idx + 1 == line.words.len());
        append_word_symbol_items(word, sep_after, img_size, &mut out);
    }
    out
}

fn resolve_screen_ai_line_box(
    line: &ScreenAiLineBox,
    img_size: ImageSize,
) -> Option<NormalizedRotatedBox> {
    if let Some(direct) = line
        .bounding_box
        .as_ref()
        .and_then(|r| rect_to_normalized_box(r, img_size))
    {
        return Some(direct);
    }
    let word_boxes: Vec<NormalizedRotatedBox> = line
        .words
        .iter()
        .filter_map(|w| rect_to_normalized_box(w.bounding_box.as_ref()?, img_size))
        .collect();
    let plain_boxes: Vec<NormalizedBox> =
        word_boxes.iter().map(|b| b.as_normalized_box()).collect();
    let merged = union_normalized_boxes(&plain_boxes)?;
    let avg_angle = if word_boxes.is_empty() {
        0.0
    } else {
        word_boxes.iter().map(|b| b.angle_deg).sum::<f32>() / word_boxes.len() as f32
    };
    Some(NormalizedRotatedBox {
        center_x: merged.center_x,
        center_y: merged.center_y,
        width: merged.width,
        height: merged.height,
        angle_deg: avg_angle,
    })
}

fn determine_screen_ai_writing_direction(
    line: &ScreenAiLineBox,
    resolved: &NormalizedRotatedBox,
    layout_words: &[TextLayoutWord],
) -> WritingDirection {
    let line_dir = screen_ai_direction_to_writing_direction(line.direction);
    let words_vertical = !line.words.is_empty()
        && line
            .words
            .iter()
            .filter(|w| screen_ai_direction_to_writing_direction(w.direction).is_vertical())
            .count()
            * 2
            >= line.words.len();
    let abs_angle = resolved.angle_deg.abs();
    let is_rotated_vert = abs_angle > 45.0 && abs_angle < 135.0;
    let raw_char_count: usize = layout_words
        .iter()
        .map(|w| w.plain_text.chars().count())
        .sum();
    if line_dir.is_vertical()
        || words_vertical
        || is_rotated_vert
        || (resolved.height > 1.8 * resolved.width && raw_char_count >= 2)
    {
        WritingDirection::TopToBottom
    } else {
        line_dir
    }
}

fn build_screen_ai_line_text_and_spans(
    layout_words: &[TextLayoutWord],
    bounds: NormalizedBox,
    img_size: ImageSize,
    is_vertical: bool,
) -> (String, Vec<(f32, f32)>) {
    let char_em = estimate_line_char_em(
        layout_words,
        &LineEmSpec {
            line_w: bounds.width,
            line_h: bounds.height,
            img_size,
            is_vertical,
            is_rotated_vert: false,
        },
    );
    build_line_text_and_spans(
        layout_words,
        &LineSpanSpec {
            range: line_axis_range(bounds, is_vertical),
            char_em,
            is_vertical,
            is_rotated_vert: false,
        },
    )
}

fn parse_single_screen_ai_line(
    line: &ScreenAiLineBox,
    paragraph_idx: usize,
    img_size: ImageSize,
) -> Option<ParsedLine> {
    let layout_words = build_layout_words_for_line(line, img_size);
    if layout_words.is_empty() {
        return None;
    }
    let resolved = resolve_screen_ai_line_box(line, img_size)?;
    let writing_direction = determine_screen_ai_writing_direction(line, &resolved, &layout_words);
    let bounds = NormalizedBox {
        center_x: resolved.center_x.clamp(0.0, 1.0),
        center_y: resolved.center_y.clamp(0.0, 1.0),
        width: resolved.width.clamp(0.001, 1.0),
        height: resolved.height.clamp(0.001, 1.0),
    };
    let (text, char_spans) = build_screen_ai_line_text_and_spans(
        &layout_words,
        bounds,
        img_size,
        writing_direction.is_vertical(),
    );
    if text.is_empty() {
        return None;
    }
    Some(ParsedLine {
        text,
        center_x: bounds.center_x,
        center_y: bounds.center_y,
        width: bounds.width,
        height: bounds.height,
        paragraph_idx,
        writing_direction,
        char_spans,
    })
}

/// Decodes a serialized `chrome_screen_ai.VisualAnnotation` protobuf into `Vec<ParsedLine>`.
pub fn parse_visual_annotation_to_lines(
    proto_bytes: &[u8],
    img_size: ImageSize,
) -> Result<Vec<ParsedLine>, String> {
    if proto_bytes.is_empty() || img_size.is_empty() {
        return Ok(Vec::new());
    }
    let annotation = VisualAnnotation::decode(proto_bytes)
        .map_err(|e| format!("Failed to decode Chrome Screen AI VisualAnnotation protobuf: {e}"))?;
    let mut paragraph_keys: Vec<(i32, i32)> = Vec::new();
    let mut parsed_lines = Vec::new();
    for line in &annotation.lines {
        let p_key = (line.block_id, line.paragraph_id);
        let p_idx = paragraph_keys
            .iter()
            .position(|&k| k == p_key)
            .unwrap_or_else(|| {
                let idx = paragraph_keys.len();
                paragraph_keys.push(p_key);
                idx
            });
        if let Some(parsed) = parse_single_screen_ai_line(line, p_idx, img_size) {
            parsed_lines.push(parsed);
        }
    }
    Ok(parsed_lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocr::lens::group_lines_into_blocks;

    #[test]
    fn test_skbitmap_abi_layout() {
        assert_eq!(std::mem::size_of::<SkImageInfo>(), 24);
        assert_eq!(std::mem::size_of::<SkPixmap>(), 40);
        assert_eq!(std::mem::size_of::<SkBitmap>(), 56);
    }

    #[test]
    fn test_strip_prpc_xssi_prefix_and_parse_cipd() {
        let resolve_resp = ")]}'\n{\"instance\": {\"hashAlgo\": \"SHA256\", \"hexDigest\": \"cd837ed33b7098f1c65f22c4618c79a98dc86e50b58fd7f2d3cae94cf9ce36ac\"}}";
        let describe_resp = ")]}'\n{\"tags\": [{\"key\": \"version\", \"value\": \"153.05\"}]}";

        let meta = parse_cipd_version_responses(resolve_resp, Some(describe_resp)).unwrap();
        assert_eq!(meta.version, "153.05");
        assert_eq!(
            meta.instance_digest,
            "cd837ed33b7098f1c65f22c4618c79a98dc86e50b58fd7f2d3cae94cf9ce36ac"
        );

        // Fallback to short digest when describe body is unavailable
        let fallback = parse_cipd_version_responses(resolve_resp, None).unwrap();
        assert_eq!(fallback.version, "cd837ed33b70");
    }

    #[test]
    fn test_calculate_screen_ai_target_dimensions() {
        let size = |width, height| ImageSize { width, height };
        assert_eq!(
            calculate_screen_ai_target_dimensions(size(0, 1080), 2048),
            size(0, 0)
        );
        assert_eq!(
            calculate_screen_ai_target_dimensions(size(1920, 1080), 2048),
            size(1920, 1080)
        );
        assert_eq!(
            calculate_screen_ai_target_dimensions(size(3840, 2160), 2048),
            size(2048, 1152)
        );
        assert_eq!(
            calculate_screen_ai_target_dimensions(size(1200, 2400), 2048),
            size(1024, 2048)
        );
    }

    #[test]
    fn test_convert_and_scale_gl_rgba_to_bgra_flip_and_swizzle() {
        // 2x2 OpenGL RGBA image:
        // Row 0 (bottom in GL): red (255,0,0,255), green (0,255,0,255)
        // Row 1 (top in GL):    blue (0,0,255,255), yellow (255,255,0,255)
        let raw_rgba = vec![
            255, 0, 0, 255, 0, 255, 0, 255, // bottom row
            0, 0, 255, 255, 255, 255, 0, 255, // top row
        ];
        let mut out_bgra = Vec::new();
        let sz = ImageSize {
            width: 2,
            height: 2,
        };
        convert_and_scale_gl_rgba_to_bgra(
            &raw_rgba,
            ScaleDimensions { src: sz, dst: sz },
            &mut out_bgra,
        );

        // Top row in output should be GL row 1 in BGRA order:
        // blue -> [255, 0, 0, 255], yellow -> [0, 255, 255, 255]
        // Bottom row in output should be GL row 0 in BGRA order:
        // red -> [0, 0, 255, 255], green -> [0, 255, 0, 255]
        assert_eq!(
            out_bgra,
            vec![
                255, 0, 0, 255, 0, 255, 255, 255, // top row
                0, 0, 255, 255, 0, 255, 0, 255, // bottom row
            ]
        );
    }

    #[test]
    fn test_rect_to_normalized_box_horizontal_and_rotated_vertical() {
        // Horizontal rect at (100, 50) with w=200, h=40 on 1000x500 image
        let h_rect = ScreenAiRect {
            x: 100,
            y: 50,
            width: 200,
            height: 40,
            angle: 0.0,
        };
        let hb = rect_to_normalized_box(
            &h_rect,
            ImageSize {
                width: 1000,
                height: 500,
            },
        )
        .unwrap();
        assert!((hb.center_x - 0.20).abs() < 1e-5);
        assert!((hb.center_y - 0.14).abs() < 1e-5);
        assert!((hb.width - 0.20).abs() < 1e-5);
        assert!((hb.height - 0.08).abs() < 1e-5);

        // Vertical rect rotated 90 degrees clockwise at (298, 55) with w=325 (vertical length),
        // h=47 (horizontal column thickness) on 400x600 image
        let v_rect = ScreenAiRect {
            x: 298,
            y: 55,
            width: 325,
            height: 47,
            angle: 90.0,
        };
        let vb = rect_to_normalized_box(
            &v_rect,
            ImageSize {
                width: 400,
                height: 600,
            },
        )
        .unwrap();
        assert!((vb.center_x - 274.5 / 400.0).abs() < 1e-4);
        assert!((vb.center_y - 217.5 / 600.0).abs() < 1e-4);
        assert!((vb.width - 47.0 / 400.0).abs() < 1e-4);
        assert!((vb.height - 325.0 / 600.0).abs() < 1e-4);
    }

    #[test]
    fn test_parse_visual_annotation_horizontal_and_dot_leader() {
        // Construct a line: "……テスト" where "……" is transcribed as 6 '…' symbols over 2 character cells (80px)
        // and "テ", "ス", "ト" are 40px wide each on a 1000x500 screen.
        let mut symbols = Vec::new();
        for i in 0..6 {
            symbols.push(ScreenAiSymbolBox {
                bounding_box: Some(ScreenAiRect {
                    x: 100 + i * 13,
                    y: 100,
                    width: 13,
                    height: 40,
                    angle: 0.0,
                }),
                utf8_string: "…".to_string(),
                confidence: 0.95,
            });
        }
        for (idx, ch) in ["テ", "ス", "ト"].iter().enumerate() {
            symbols.push(ScreenAiSymbolBox {
                bounding_box: Some(ScreenAiRect {
                    x: 180 + (idx as i32) * 40,
                    y: 100,
                    width: 40,
                    height: 40,
                    angle: 0.0,
                }),
                utf8_string: (*ch).to_string(),
                confidence: 0.99,
            });
        }

        let annotation = VisualAnnotation {
            lines: vec![ScreenAiLineBox {
                words: vec![ScreenAiWordBox {
                    symbols,
                    bounding_box: Some(ScreenAiRect {
                        x: 100,
                        y: 100,
                        width: 200,
                        height: 40,
                        angle: 0.0,
                    }),
                    utf8_string: "………………テスト".to_string(),
                    language: "ja".to_string(),
                    has_space_after: false,
                    direction: 1,
                    content_type: 0,
                    confidence: 0.98,
                    whitespace_bounding_box: None,
                }],
                bounding_box: Some(ScreenAiRect {
                    x: 100,
                    y: 100,
                    width: 200,
                    height: 40,
                    angle: 0.0,
                }),
                utf8_string: "………………テスト".to_string(),
                language: "ja".to_string(),
                block_id: 0,
                direction: 1,
                content_type: 0,
                confidence: 0.98,
                paragraph_id: 0,
            }],
        };

        let mut buf = Vec::new();
        annotation.encode(&mut buf).unwrap();

        let lines = parse_visual_annotation_to_lines(
            &buf,
            ImageSize {
                width: 1000,
                height: 500,
            },
        )
        .unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].writing_direction, WritingDirection::LeftToRight);
        assert_eq!(lines[0].text, "……テスト");
        assert_eq!(lines[0].char_spans.len(), 5);
    }

    #[test]
    fn test_parse_visual_annotation_vertical_columns_and_grouping() {
        // Two vertical Japanese columns on a 400x600 screen:
        // Right column (x=298): "縦書き"
        // Left column  (x=245): "日本語"
        let make_vert_col = |x: i32, chars: &[&str], block_id: i32| -> ScreenAiLineBox {
            let symbols: Vec<ScreenAiSymbolBox> = chars
                .iter()
                .enumerate()
                .map(|(i, c)| ScreenAiSymbolBox {
                    bounding_box: Some(ScreenAiRect {
                        x,
                        y: 60 + (i as i32) * 50,
                        width: 48,
                        height: 46,
                        angle: 90.0,
                    }),
                    utf8_string: (*c).to_string(),
                    confidence: 0.99,
                })
                .collect();
            let text: String = chars.iter().copied().collect();
            let total_len = (chars.len() as i32) * 50;
            ScreenAiLineBox {
                words: vec![ScreenAiWordBox {
                    symbols,
                    bounding_box: Some(ScreenAiRect {
                        x,
                        y: 60,
                        width: total_len,
                        height: 46,
                        angle: 90.0,
                    }),
                    utf8_string: text.clone(),
                    language: "ja".to_string(),
                    has_space_after: false,
                    direction: 3, // DIRECTION_TOP_TO_BOTTOM
                    content_type: 0,
                    confidence: 0.99,
                    whitespace_bounding_box: None,
                }],
                bounding_box: Some(ScreenAiRect {
                    x,
                    y: 60,
                    width: total_len,
                    height: 46,
                    angle: 90.0,
                }),
                utf8_string: text,
                language: "ja".to_string(),
                block_id,
                direction: 3, // DIRECTION_TOP_TO_BOTTOM
                content_type: 0,
                confidence: 0.99,
                paragraph_id: 0,
            }
        };

        let annotation = VisualAnnotation {
            lines: vec![
                make_vert_col(298, &["縦", "書", "き"], 0),
                make_vert_col(245, &["日", "本", "語"], 0),
            ],
        };

        let mut buf = Vec::new();
        annotation.encode(&mut buf).unwrap();

        let lines = parse_visual_annotation_to_lines(
            &buf,
            ImageSize {
                width: 400,
                height: 600,
            },
        )
        .unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].writing_direction, WritingDirection::TopToBottom);
        assert_eq!(lines[1].writing_direction, WritingDirection::TopToBottom);
        assert_eq!(lines[0].char_spans.len(), 3);
        assert_eq!(lines[1].char_spans.len(), 3);

        // Verify vertical block grouping merges right-to-left columns into "縦書き日本語"
        let boxes = group_lines_into_blocks(&lines, 0.6);
        assert_eq!(boxes[0].writing_direction, WritingDirection::TopToBottom);
        assert_eq!(boxes[0].text, "縦書き日本語");
    }

    #[test]
    fn test_extract_screen_ai_archive_and_metadata_roundtrip() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "michadame-screen-ai-extract-test-{}-{}",
            std::process::id(),
            crate::replay::now_us()
        ));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let zip_path = tmp_dir.join("pkg.zip");
        let target_dir = tmp_dir.join("installed");

        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();

            zip.start_file(".cipdpkg/manifest.json", options).unwrap();
            zip.write_all(b"{}").unwrap();

            zip.start_file("resources/libchromescreenai.so", options)
                .unwrap();
            zip.write_all(b"\x7fELF-dummy-so").unwrap();

            zip.start_file("resources/files_list_ocr.txt", options)
                .unwrap();
            zip.write_all(b"gocr/model.tflite\n").unwrap();

            zip.start_file("resources/gocr/model.tflite", options)
                .unwrap();
            zip.write_all(b"dummy-tflite").unwrap();

            zip.finish().unwrap();
        }

        extract_screen_ai_archive(&zip_path, &target_dir, &|_, _| {}).unwrap();
        assert!(is_screen_ai_installed(&target_dir));
        assert!(!target_dir.join(".cipdpkg").exists());
        assert!(resolve_model_file_path(&target_dir, "gocr/model.tflite").is_some());
        assert!(resolve_model_file_path(&target_dir, "../outside").is_none());

        let meta = ScreenAiMetadata {
            version: "153.05".to_string(),
            instance_digest: "cd837ed33b70".to_string(),
        };
        save_installed_metadata(&target_dir, &meta).unwrap();
        let loaded = load_installed_metadata(&target_dir).unwrap();
        assert_eq!(loaded, meta);

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    fn write_screen_ai_test_zip(zip_path: &Path, entries: &[(&str, &[u8])]) {
        let file = std::fs::File::create(zip_path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        for (name, bytes) in entries {
            zip.start_file(*name, options).unwrap();
            zip.write_all(bytes).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn test_staged_screen_ai_extraction_failures_preserve_existing_installation() {
        let tmp_dir = tempfile::tempdir().unwrap();
        let target_dir = tmp_dir.path().join("screen_ai");

        // 1. Seed a valid v1 installation
        let v1_zip = tmp_dir.path().join("v1.zip");
        write_screen_ai_test_zip(
            &v1_zip,
            &[
                ("resources/libchromescreenai.so", b"\x7fELF-valid-v1-so"),
                ("resources/files_list_ocr.txt", b"gocr/model.tflite\n"),
                ("resources/gocr/model.tflite", b"v1-model-weights"),
            ],
        );
        let v1_meta = ScreenAiMetadata {
            version: "153.01".to_string(),
            instance_digest: "111111111111".to_string(),
        };
        install_screen_ai_archive(&v1_zip, &target_dir, &v1_meta, &|_, _| {}).unwrap();
        assert!(is_screen_ai_installed(&target_dir));
        assert_eq!(load_installed_metadata(&target_dir), Some(v1_meta.clone()));

        let assert_v1_intact = |target_dir: &Path| {
            assert!(is_screen_ai_installed(target_dir));
            assert_eq!(load_installed_metadata(target_dir), Some(v1_meta.clone()));
            let model_path = resolve_model_file_path(target_dir, "gocr/model.tflite").unwrap();
            assert_eq!(std::fs::read(model_path).unwrap(), b"v1-model-weights");
            let so_path = resolve_model_file_path(target_dir, "libchromescreenai.so").unwrap();
            assert_eq!(std::fs::read(so_path).unwrap(), b"\x7fELF-valid-v1-so");
            // Ensure no leftover .staging-* directories remain
            if let Ok(entries) = std::fs::read_dir(target_dir.join("versions")) {
                for entry in entries.flatten() {
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    assert!(
                        !name_str.starts_with(".staging-"),
                        "Leftover staging dir found: {name_str}"
                    );
                }
            }
        };

        let bad_meta = ScreenAiMetadata {
            version: "153.99".to_string(),
            instance_digest: "999999999999".to_string(),
        };

        // Case (a): Corrupt non-ZIP archive
        let corrupt_zip = tmp_dir.path().join("corrupt.zip");
        std::fs::write(&corrupt_zip, b"not a zip archive at all").unwrap();
        assert!(
            install_screen_ai_archive(&corrupt_zip, &target_dir, &bad_meta, &|_, _| {}).is_err()
        );
        assert_v1_intact(&target_dir);

        // Case (b): libchromescreenai.so without ELF magic header
        let non_elf_zip = tmp_dir.path().join("non_elf.zip");
        write_screen_ai_test_zip(
            &non_elf_zip,
            &[
                (
                    "resources/libchromescreenai.so",
                    b"NOT_AN_ELF_SHARED_OBJECT",
                ),
                ("resources/files_list_ocr.txt", b"gocr/model.tflite\n"),
                ("resources/gocr/model.tflite", b"v2-model-weights"),
            ],
        );
        assert!(
            install_screen_ai_archive(&non_elf_zip, &target_dir, &bad_meta, &|_, _| {}).is_err()
        );
        assert_v1_intact(&target_dir);

        // Case (c): files_list_ocr.txt references a missing model file
        let missing_model_zip = tmp_dir.path().join("missing_model.zip");
        write_screen_ai_test_zip(
            &missing_model_zip,
            &[
                ("resources/libchromescreenai.so", b"\x7fELF-valid-v2-so"),
                (
                    "resources/files_list_ocr.txt",
                    b"gocr/model.tflite\ngocr/missing_detector.tflite\n",
                ),
                ("resources/gocr/model.tflite", b"v2-model-weights"),
            ],
        );
        assert!(
            install_screen_ai_archive(&missing_model_zip, &target_dir, &bad_meta, &|_, _| {})
                .is_err()
        );
        assert_v1_intact(&target_dir);

        // Case (d): manifest.json references a missing file
        let bad_manifest_zip = tmp_dir.path().join("bad_manifest.zip");
        write_screen_ai_test_zip(
            &bad_manifest_zip,
            &[
                ("resources/libchromescreenai.so", b"\x7fELF-valid-v2-so"),
                ("resources/files_list_ocr.txt", b"gocr/model.tflite\n"),
                ("resources/gocr/model.tflite", b"v2-model-weights"),
                (
                    "resources/manifest.json",
                    br#"{"files":["gocr/model.tflite","gocr/missing_manifest_file.tflite"]}"#,
                ),
            ],
        );
        assert!(
            install_screen_ai_archive(&bad_manifest_zip, &target_dir, &bad_meta, &|_, _| {})
                .is_err()
        );
        assert_v1_intact(&target_dir);
    }

    fn pinned_test_guard() -> std::sync::MutexGuard<'static, ()> {
        static PINNED_TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        PINNED_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn test_pinned_runtime_isolation_across_versioned_update() {
        use std::ffi::CString;

        let _lock = pinned_test_guard();
        let tmp_dir = tempfile::tempdir().unwrap();
        let target_dir = tmp_dir.path().join("screen_ai");

        reset_pinned_runtime_state();

        // 1. Install v1 and pin runtime to v1
        let v1_zip = tmp_dir.path().join("v1.zip");
        write_screen_ai_test_zip(
            &v1_zip,
            &[
                ("resources/libchromescreenai.so", b"\x7fELF-v1-so"),
                ("resources/files_list_ocr.txt", b"gocr/model.tflite\n"),
                ("resources/gocr/model.tflite", b"model-v1-weights"),
            ],
        );
        let v1_meta = ScreenAiMetadata {
            version: "153.01".to_string(),
            instance_digest: "aaaa11112222".to_string(),
        };
        let v1_dir = install_screen_ai_archive(&v1_zip, &target_dir, &v1_meta, &|_, _| {}).unwrap();
        let pin = pin_runtime_to_installed_version(&target_dir).unwrap();
        assert_eq!(pin.runtime_dir, v1_dir);
        assert_eq!(active_loaded_screen_ai_metadata(), Some(v1_meta.clone()));
        assert!(!is_screen_ai_restart_required(&target_dir));

        let c_rel = CString::new("gocr/model.tflite").unwrap();
        let read_via_cb = || -> Vec<u8> {
            let sz = get_file_content_size_cb(c_rel.as_ptr());
            let mut buf = vec![0u8; sz as usize];
            get_file_content_cb(c_rel.as_ptr(), sz, buf.as_mut_ptr());
            buf
        };
        assert_eq!(read_via_cb(), b"model-v1-weights");

        // 2. Install v2 while v1 runtime is still pinned
        let v2_zip = tmp_dir.path().join("v2.zip");
        write_screen_ai_test_zip(
            &v2_zip,
            &[
                ("resources/libchromescreenai.so", b"\x7fELF-v2-so"),
                ("resources/files_list_ocr.txt", b"gocr/model.tflite\n"),
                ("resources/gocr/model.tflite", b"model-v2-updated-weights"),
            ],
        );
        let v2_meta = ScreenAiMetadata {
            version: "153.05".to_string(),
            instance_digest: "bbbb33334444".to_string(),
        };
        let v2_dir = install_screen_ai_archive(&v2_zip, &target_dir, &v2_meta, &|_, _| {}).unwrap();
        assert_ne!(v1_dir, v2_dir);

        // Disk metadata reflects v2, while active loaded runtime remains pinned to v1
        assert_eq!(load_installed_metadata(&target_dir), Some(v2_meta.clone()));
        assert_eq!(active_loaded_screen_ai_metadata(), Some(v1_meta.clone()));
        assert!(is_screen_ai_restart_required(&target_dir));
        assert_eq!(active_runtime_model_dir(), v1_dir);
        assert_eq!(
            read_via_cb(),
            b"model-v1-weights",
            "Pinned runtime callbacks must continue reading v1 model files until restart"
        );

        // 3. Simulate restart -> runtime pins to v2 and reads v2 model files
        reset_pinned_runtime_state();
        let pin2 = pin_runtime_to_installed_version(&target_dir).unwrap();
        assert_eq!(pin2.runtime_dir, v2_dir);
        assert_eq!(active_loaded_screen_ai_metadata(), Some(v2_meta));
        assert!(!is_screen_ai_restart_required(&target_dir));
        assert_eq!(read_via_cb(), b"model-v2-updated-weights");

        reset_pinned_runtime_state();
    }

    #[test]
    fn test_build_cipd_instance_download_url_rejects_mutable_and_encodes_sha256() {
        let empty_meta = ScreenAiMetadata {
            version: "latest".to_string(),
            instance_digest: String::new(),
        };
        assert!(build_cipd_instance_download_url(&empty_meta).is_err());

        let latest_meta = ScreenAiMetadata {
            version: "latest".to_string(),
            instance_digest: "latest".to_string(),
        };
        assert!(build_cipd_instance_download_url(&latest_meta).is_err());

        let valid_sha256 = ScreenAiMetadata {
            version: "153.05".to_string(),
            instance_digest: "cd837ed33b7098f1c65f22c4618c79a98dc86e50b58fd7f2d3cae94cf9ce36ac"
                .to_string(),
        };
        let url = build_cipd_instance_download_url(&valid_sha256).unwrap();
        // Known CIPD instance ID resolved from the upstream registry. Checking
        // only the URL prefix previously missed an invalid hash encoding.
        assert_eq!(url,
            "https://chrome-infra-packages.appspot.com/dl/chromium/third_party/screen-ai/linux/+/zYN-0ztwmPHGXyLEYYx5qY3IblC1j9fy08rpTPnONqwC");
    }

    #[test]
    #[ignore = "downloads the live Screen AI package; requires MICHADAME_TEST_SCREEN_AI_DIR"]
    fn download_and_initialize_screen_ai() {
        let target = std::env::var_os("MICHADAME_TEST_SCREEN_AI_DIR")
            .expect("Set MICHADAME_TEST_SCREEN_AI_DIR to a disposable installation directory");
        let target = Path::new(&target);
        let metadata = download_and_install_screen_ai(target, |message, _| {
            eprintln!("{message}");
        })
        .expect("Screen AI download and installation failed");
        assert!(is_screen_ai_installed(target));
        assert_eq!(load_installed_metadata(target), Some(metadata));
        let max_dimension =
            warmup_screen_ai(target).expect("Downloaded Screen AI failed to initialize");
        assert!(max_dimension >= 1024);
        eprintln!("Downloaded Screen AI initialized; maximum dimension: {max_dimension}");
    }

    #[test]
    #[ignore]
    fn test_live_screen_ai_ocr_execution() {
        let model_dir = std::env::var_os("MICHADAME_TEST_SCREEN_AI_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(resolve_screen_ai_directory);
        if !is_screen_ai_installed(&model_dir) {
            return;
        }
        let max_dim = warmup_screen_ai(&model_dir).expect("Failed to warmup Screen AI");
        assert!(max_dim >= 1024);

        let img = image::open("examples/retro.png")
            .or_else(|_| image::open("assets/logo.png"))
            .expect("Failed to open test image");
        let rgba = img.to_rgba8();
        let (w, h) = (rgba.width(), rgba.height());
        let mut bgra = Vec::with_capacity((w * h * 4) as usize);
        for px in rgba.pixels() {
            bgra.push(px[2]);
            bgra.push(px[1]);
            bgra.push(px[0]);
            bgra.push(255);
        }

        let lines = execute_screen_ai_ocr_bgra(
            &model_dir,
            &bgra,
            ImageSize {
                width: w,
                height: h,
            },
        )
        .expect("Failed to execute Screen AI OCR");
        assert!(
            !lines.is_empty(),
            "Expected local Screen AI OCR to detect text"
        );
        let boxes = group_lines_into_blocks(&lines, 0.6);
        assert!(!boxes.is_empty());
    }

    #[test]
    fn test_screen_ai_ready_pinned_fast_path_and_ttl_cache() {
        use std::ffi::CString;

        let _lock = pinned_test_guard();
        reset_pinned_runtime_state();

        let tmp_dir = tempfile::tempdir().unwrap();
        let target_dir = tmp_dir.path().join("screen_ai");
        assert!(!is_screen_ai_installed_cached(&target_dir));
        assert!(!is_screen_ai_ready(&target_dir));

        // Installing an archive invalidates the negative TTL cache immediately.
        let zip_path = tmp_dir.path().join("pkg.zip");
        write_screen_ai_test_zip(
            &zip_path,
            &[
                ("resources/libchromescreenai.so", b"\x7fELF-fastpath-so"),
                ("resources/files_list_ocr.txt", b"gocr/model.tflite\n"),
                ("resources/gocr/model.tflite", b"weights-0123456789abcdef"),
            ],
        );
        let meta = ScreenAiMetadata {
            version: "153.10".to_string(),
            instance_digest: "deadbeef1234".to_string(),
        };
        install_screen_ai_archive(&zip_path, &target_dir, &meta, &|_, _| {}).unwrap();
        assert!(is_screen_ai_installed_cached(&target_dir));
        assert!(is_screen_ai_ready(&target_dir));

        // Pin runtime and test zero-double-copy `get_file_content_cb` (full & clamped buffer sizes).
        let _pin = pin_runtime_to_installed_version(&target_dir).unwrap();
        let c_rel = CString::new("gocr/model.tflite").unwrap();
        let sz = get_file_content_size_cb(c_rel.as_ptr());
        assert_eq!(sz as usize, b"weights-0123456789abcdef".len());

        let mut full_buf = vec![0xAAu8; sz as usize];
        get_file_content_cb(c_rel.as_ptr(), sz, full_buf.as_mut_ptr());
        assert_eq!(&full_buf[..], b"weights-0123456789abcdef");

        let mut partial_buf = vec![0xBBu8; 8];
        get_file_content_cb(c_rel.as_ptr(), 7, partial_buf.as_mut_ptr());
        assert_eq!(&partial_buf[..7], b"weights");
        assert_eq!(partial_buf[7], 0xBB);

        // Once SCREEN_AI_READY_PINNED is set, readiness for the pinned dir short-circuits without stat,
        // while an unrelated empty custom dir in tests still reports false.
        SCREEN_AI_READY_PINNED.store(true, Ordering::Release);
        assert!(is_screen_ai_ready(&target_dir));
        assert!(is_screen_ai_installed(&target_dir));

        let other_dir = tmp_dir.path().join("other_missing");
        assert!(!is_screen_ai_installed(&other_dir));

        reset_pinned_runtime_state();
        assert!(!SCREEN_AI_READY_PINNED.load(Ordering::Acquire));
    }

    #[test]
    fn test_convert_and_scale_gl_rgba_to_bgra_fast_box_and_bilinear_downscale() {
        // 1. Exact 2x2 box downscale (4x4 GL RGBA -> 2x2 top-down BGRA)
        let mut gl_4x4 = vec![0u8; 4 * 4 * 4];
        // Set top-left 2x2 block in image space (which is GL rows y=2 and y=3, cols x=0..1)
        // to 4 distinct RGBA values whose average is R=50, G=100, B=150.
        let set_gl_px = |buf: &mut [u8], w: usize, x: usize, gl_y: usize, rgba: [u8; 4]| {
            let idx = (gl_y * w + x) * 4;
            buf[idx..idx + 4].copy_from_slice(&rgba);
        };
        set_gl_px(&mut gl_4x4, 4, 0, 3, [20, 80, 120, 255]);
        set_gl_px(&mut gl_4x4, 4, 1, 3, [40, 90, 140, 255]);
        set_gl_px(&mut gl_4x4, 4, 0, 2, [60, 110, 160, 255]);
        set_gl_px(&mut gl_4x4, 4, 1, 2, [80, 120, 180, 255]);
        // Bottom-right 2x2 block in image space (GL rows y=0 and y=1, cols x=2..3) = solid [200, 40, 10, 255]
        for gl_y in 0..=1 {
            for x in 2..=3 {
                set_gl_px(&mut gl_4x4, 4, x, gl_y, [200, 40, 10, 128]);
            }
        }

        let mut out_2x2 = Vec::new();
        convert_and_scale_gl_rgba_to_bgra(
            &gl_4x4,
            ScaleDimensions {
                src: ImageSize {
                    width: 4,
                    height: 4,
                },
                dst: ImageSize {
                    width: 2,
                    height: 2,
                },
            },
            &mut out_2x2,
        );
        assert_eq!(out_2x2.len(), 2 * 2 * 4);
        // Top-left pixel (idx 0..4) in BGRA = [150, 100, 50, 255]
        assert_eq!(&out_2x2[0..4], &[150, 100, 50, 255]);
        // Bottom-right pixel (idx 12..16) in BGRA = [10, 40, 200, 255]
        assert_eq!(&out_2x2[12..16], &[10, 40, 200, 255]);

        // 2. Non-power-of-two >2048p fixed-point bilinear downscale (e.g. 6x6 -> 4x4, and 3840x2160 -> 2048x1152 uniform check)
        let mut gl_uniform = vec![0u8; 60 * 36 * 4];
        for px in gl_uniform.as_chunks_mut::<4>().0 {
            *px = [33, 77, 199, 255];
        }
        let mut out_scaled = Vec::new();
        convert_and_scale_gl_rgba_to_bgra(
            &gl_uniform,
            ScaleDimensions {
                src: ImageSize {
                    width: 60,
                    height: 36,
                },
                dst: ImageSize {
                    width: 32,
                    height: 19,
                },
            },
            &mut out_scaled,
        );
        assert_eq!(out_scaled.len(), 32 * 19 * 4);
        for px in out_scaled.as_chunks::<4>().0 {
            assert_eq!(px, &[199, 77, 33, 255]);
        }
    }
}
