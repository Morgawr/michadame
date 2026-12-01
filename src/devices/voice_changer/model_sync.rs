use crate::config::VoiceModelId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const VC_MANIFEST_VERSION: &str = "rvc-v2-onnx-1";

pub const ORT_WEBGPU_WHEEL_URL: &str =
    "https://files.pythonhosted.org/packages/24/11/6cd5f840be97819cbd172bacc1868726ab5fa54ceaaa79508c5a64e61233/onnxruntime_webgpu-1.27.0-cp312-cp312-manylinux_2_27_x86_64.manylinux_2_28_x86_64.whl";
pub const ORT_WEBGPU_WHEEL_SHA256: &str =
    "fe5e49e00ad71bc667316d57670bfbf525438783d4a3468e0d337314ec985cbe";
pub const ORT_WEBGPU_WHEEL_BYTES: u64 = 25_163_729;
pub const ORT_LIB_SONAME: &str = "libonnxruntime.so.1.27.0";
pub const ORT_LIB_LINKNAME: &str = "libonnxruntime.so";
pub const ORT_SHARED_PROVIDER_NAME: &str = "libonnxruntime_providers_shared.so";

pub const CONTENTVEC_FILENAME: &str = "contentvec_768l12.onnx";
pub const CONTENTVEC_URL: &str =
    "https://huggingface.co/TigreGotico/voiceclonnx-rvc/resolve/main/contentvec_768l12.onnx";
pub const CONTENTVEC_SHA256: &str =
    "cbddd8fa9352b3128df6359e2e3da6be0f9072e768e51e3efc3004e5030ea97f";
pub const CONTENTVEC_EXPECTED_BYTES: u64 = 377_755_911;

pub const RMVPE_FILENAME: &str = "rmvpe.onnx";
pub const RMVPE_URL: &str =
    "https://huggingface.co/TigreGotico/voiceclonnx-rvc/resolve/main/rmvpe.onnx";
pub const RMVPE_SHA256: &str = "5370e71ac80af8b4b7c793d27efd51fd8bf962de3a7ede0766dac0befa3660fd";
pub const RMVPE_EXPECTED_BYTES: u64 = 361_688_443;

pub struct BuiltinVoiceAssetSpec {
    pub url: &'static str,
    pub sha256: &'static str,
    pub expected_bytes: u64,
}

pub fn builtin_voice_spec(id: VoiceModelId) -> BuiltinVoiceAssetSpec {
    match id {
        VoiceModelId::TsukuyomiChan => BuiltinVoiceAssetSpec {
            url: "https://huggingface.co/wok000/vcclient_model/resolve/main/rvc_v2_alpha/tsukuyomi-chan/tsukuyomi_v2_40k_e100_float.onnx",
            sha256: "aa8be3d080508b4766152ddf5946692618e6f521da0935d0c85c9a49f0ccb4e9",
            expected_bytes: 110_411_680,
        },
        VoiceModelId::Amitaro => BuiltinVoiceAssetSpec {
            url: "https://huggingface.co/wok000/vcclient_model/resolve/main/rvc_v2_alpha/amitaro/amitaro_v2_40k_e100_float.onnx",
            sha256: "473ac222cbdcd2258edc4fb4ab8663398dd398912f9e01ab970b992c17937cb4",
            expected_bytes: 110_411_680,
        },
        VoiceModelId::KikotoKurage => BuiltinVoiceAssetSpec {
            url: "https://huggingface.co/wok000/vcclient_model/resolve/main/rvc_v2_alpha/kikoto_kurage/kikoto_kurage_v2_40k_e100_float.onnx",
            sha256: "91b8541b79e7f15e483eb8447247843ddec013bc711fe13bb0a1e11d924ba465",
            expected_bytes: 110_411_680,
        },
        VoiceModelId::KikotoMahiro => BuiltinVoiceAssetSpec {
            url: "https://huggingface.co/wok000/vcclient_model/resolve/main/rvc_v2_alpha/kikoto_mahiro/kikoto_mahiro_v2_40k_float.onnx",
            sha256: "29d7b1a16be196cb3dca2b27267c488134638d6c6651ea3ea9d7d1cc80ac0d5c",
            expected_bytes: 110_411_680,
        },
        VoiceModelId::TokinaShigure => BuiltinVoiceAssetSpec {
            url: "https://huggingface.co/wok000/vcclient_model/resolve/main/rvc_v2_alpha/tokina_shigure/tokina_shigure_v2_40k_e100_float.onnx",
            sha256: "7d0e915f623b1ec32da110a870c2f7f3bdb70f62ad3b6b91489a94421d21fb58",
            expected_bytes: 110_411_680,
        },
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct VcManifest {
    pub version: String,
    pub runtime_wheel_sha256: String,
    pub contentvec_sha256: String,
    pub rmvpe_sha256: String,
    pub voices: BTreeMap<String, String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VcSyncTarget {
    BaseEngine,
    VoiceModel(VoiceModelId),
}

#[derive(Clone, Debug)]
pub enum VcSyncEvent {
    Progress {
        message: String,
        progress: f32,
    },
    Finished {
        target: VcSyncTarget,
        result: Result<(), String>,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VcInstallStatus {
    pub runtime_ready: bool,
    pub base_models_ready: bool,
    pub voices_ready: [bool; 5],
}

impl VcInstallStatus {
    pub fn is_engine_ready(&self) -> bool {
        (self.runtime_ready || has_system_ort_dylib()) && self.base_models_ready
    }

    pub fn is_voice_installed(&self, id: VoiceModelId) -> bool {
        let idx = VoiceModelId::ALL.iter().position(|&x| x == id).unwrap_or(0);
        self.voices_ready[idx]
    }
}

static STAGING_SEQ: AtomicU64 = AtomicU64::new(1);
const INSTALL_CACHE_TTL: Duration = Duration::from_secs(2);
static INSTALL_CACHE: OnceLock<Mutex<Option<(PathBuf, Instant, VcInstallStatus)>>> =
    OnceLock::new();

fn install_cache() -> &'static Mutex<Option<(PathBuf, Instant, VcInstallStatus)>> {
    INSTALL_CACHE.get_or_init(|| Mutex::new(None))
}

pub fn invalidate_vc_install_cache() {
    if let Ok(mut guard) = install_cache().lock() {
        *guard = None;
    }
}

/// Resolves `~/.config/michadame/voice_changer` alongside the app config root.
pub fn resolve_voice_changer_directory() -> PathBuf {
    if let Ok(config_path) = confy::get_configuration_file_path("michadame", None) {
        if let Some(parent) = config_path.parent() {
            return parent.join("voice_changer");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        PathBuf::from(home)
            .join(".config")
            .join("michadame")
            .join("voice_changer")
    } else {
        PathBuf::from("./voice_changer")
    }
}

pub fn runtime_dir(base_dir: &Path) -> PathBuf {
    base_dir.join("runtime")
}

pub fn runtime_dylib_path(base_dir: &Path) -> PathBuf {
    runtime_dir(base_dir).join(ORT_LIB_SONAME)
}

pub fn contentvec_model_path(base_dir: &Path) -> PathBuf {
    base_dir.join("base").join(CONTENTVEC_FILENAME)
}

pub fn rmvpe_model_path(base_dir: &Path) -> PathBuf {
    base_dir.join("base").join(RMVPE_FILENAME)
}

pub fn builtin_voice_model_path(base_dir: &Path, id: VoiceModelId) -> PathBuf {
    base_dir.join("models").join(id.filename())
}

pub fn manifest_path(base_dir: &Path) -> PathBuf {
    base_dir.join("manifest.json")
}

pub fn has_system_ort_dylib() -> bool {
    if let Ok(p) = std::env::var("ORT_DYLIB_PATH") {
        if !p.is_empty() && Path::new(&p).is_file() {
            return true;
        }
    }
    [
        "/opt/rocm/lib/libonnxruntime.so",
        "/usr/lib64/libonnxruntime.so",
        "/usr/lib/x86_64-linux-gnu/libonnxruntime.so",
        "/usr/lib/libonnxruntime.so",
    ]
    .iter()
    .any(|p| Path::new(p).is_file())
}

fn load_manifest(base_dir: &Path) -> VcManifest {
    std::fs::read_to_string(manifest_path(base_dir))
        .ok()
        .and_then(|s| serde_json::from_str::<VcManifest>(&s).ok())
        .unwrap_or_default()
}

fn save_manifest_atomic(base_dir: &Path, manifest: &VcManifest) -> Result<(), String> {
    std::fs::create_dir_all(base_dir)
        .map_err(|e| format!("Failed to create voice changer directory: {e}"))?;
    let json = serde_json::to_string_pretty(manifest)
        .map_err(|e| format!("Failed to serialize voice changer manifest: {e}"))?;
    let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = base_dir.join(format!(".vc_manifest_{}_{}.tmp", std::process::id(), seq));
    std::fs::write(&tmp, json.as_bytes())
        .map_err(|e| format!("Failed to write temporary manifest: {e}"))?;
    std::fs::rename(&tmp, manifest_path(base_dir)).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("Failed to finalize voice changer manifest: {e}")
    })
}

fn cached_install_status(base_dir: &Path) -> Option<VcInstallStatus> {
    let guard = install_cache().lock().ok()?;
    let (cached_dir, checked_at, status) = guard.as_ref()?;
    if cached_dir == base_dir && checked_at.elapsed() < INSTALL_CACHE_TTL {
        Some(*status)
    } else {
        None
    }
}

fn is_runtime_ready(base_dir: &Path, manifest: &VcManifest) -> bool {
    let rt_file = runtime_dylib_path(base_dir);
    rt_file.is_file()
        && std::fs::metadata(&rt_file).is_ok_and(|m| m.len() > 5_000_000)
        && (manifest.runtime_wheel_sha256.is_empty()
            || manifest.runtime_wheel_sha256 == ORT_WEBGPU_WHEEL_SHA256)
}

fn are_base_models_ready(base_dir: &Path, manifest: &VcManifest) -> bool {
    let cv_file = contentvec_model_path(base_dir);
    let rm_file = rmvpe_model_path(base_dir);
    cv_file.is_file()
        && rm_file.is_file()
        && std::fs::metadata(&cv_file).is_ok_and(|m| m.len() > 100_000_000)
        && std::fs::metadata(&rm_file).is_ok_and(|m| m.len() > 100_000_000)
        && (manifest.contentvec_sha256.is_empty()
            || manifest.contentvec_sha256 == CONTENTVEC_SHA256)
        && (manifest.rmvpe_sha256.is_empty() || manifest.rmvpe_sha256 == RMVPE_SHA256)
}

fn query_voices_ready(base_dir: &Path, manifest: &VcManifest) -> [bool; 5] {
    std::array::from_fn(|idx| {
        let id = VoiceModelId::ALL[idx];
        let spec = builtin_voice_spec(id);
        let path = builtin_voice_model_path(base_dir, id);
        let sha_ok = manifest
            .voices
            .get(id.filename())
            .is_none_or(|recorded| recorded == spec.sha256);
        path.is_file() && std::fs::metadata(&path).is_ok_and(|m| m.len() > 10_000_000) && sha_ok
    })
}

pub fn query_vc_install_status(base_dir: &Path) -> VcInstallStatus {
    if let Some(status) = cached_install_status(base_dir) {
        return status;
    }

    let manifest = load_manifest(base_dir);
    let status = VcInstallStatus {
        runtime_ready: is_runtime_ready(base_dir, &manifest),
        base_models_ready: are_base_models_ready(base_dir, &manifest),
        voices_ready: query_voices_ready(base_dir, &manifest),
    };

    if let Ok(mut guard) = install_cache().lock() {
        *guard = Some((base_dir.to_path_buf(), Instant::now(), status));
    }
    status
}

pub fn delete_builtin_voice_model(base_dir: &Path, id: VoiceModelId) -> Result<(), String> {
    let path = builtin_voice_model_path(base_dir, id);
    if path.exists() {
        std::fs::remove_file(&path)
            .map_err(|e| format!("Failed to delete {}: {e}", id.short_label()))?;
    }
    let mut manifest = load_manifest(base_dir);
    if manifest.voices.remove(id.filename()).is_some() {
        let _ = save_manifest_atomic(base_dir, &manifest);
    }
    invalidate_vc_install_cache();
    Ok(())
}

/// Streaming FIPS 180-4 SHA-256 state so 370+ MB model downloads stream directly
/// to disk in 64 KB chunks without buffering hundreds of megabytes in memory.
pub struct Sha256Hasher {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_bytes: u64,
}

impl Default for Sha256Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256Hasher {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    pub fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);

        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress_block(&block);
                self.buf_len = 0;
            }
        }

        let (blocks, rem) = data.as_chunks::<64>();
        for block in blocks {
            self.compress_block(block);
        }
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    pub fn finalize_hex(mut self) -> String {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;

        if self.buf_len > 56 {
            self.buf[self.buf_len..64].fill(0);
            let block = self.buf;
            self.compress_block(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..56].fill(0);
        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let final_block = self.buf;
        self.compress_block(&final_block);

        let mut out = String::with_capacity(64);
        for word in self.state {
            use std::fmt::Write as _;
            let _ = write!(out, "{word:08x}");
        }
        out
    }

    fn compress_block(&mut self, chunk: &[u8; 64]) {
        let w = expand_message_schedule(chunk);
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (&k, &word) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k)
                .wrapping_add(word);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, delta) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(delta);
        }
    }
}

fn expand_message_schedule(chunk: &[u8; 64]) -> [u32; 64] {
    let mut w = [0u32; 64];
    let (words, _) = chunk.as_chunks::<4>();
    for (slot, word) in w.iter_mut().zip(words.iter()) {
        *slot = u32::from_be_bytes(*word);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }
    w
}

#[cfg(test)]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256Hasher::new();
    h.update(bytes);
    h.finalize_hex()
}

#[derive(Clone, Copy, Debug)]
struct ProgressRange {
    base: f32,
    span: f32,
}

impl ProgressRange {
    fn at(self, frac: f32) -> f32 {
        self.base + self.span * frac.clamp(0.0, 1.0)
    }

    fn sub(self, rel: ProgressRange) -> Self {
        Self {
            base: self.base + self.span * rel.base,
            span: self.span * rel.span,
        }
    }
}

struct VerifiedDownloadSpec {
    url: &'static str,
    expected_sha256: &'static str,
    fallback_size: u64,
    dest_path: PathBuf,
    label: String,
    progress: ProgressRange,
}

struct DownloadTransfer {
    total_bytes: u64,
    tmp_path: PathBuf,
}

fn staging_download_path(parent: &Path, label: &str) -> PathBuf {
    let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let safe_tag: String = label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    parent.join(format!(
        ".vc_dl_{}_{}_{}.tmp",
        safe_tag,
        std::process::id(),
        seq
    ))
}

struct DownloadProgressTracker {
    downloaded: u64,
    last_report: u64,
    total: u64,
}

impl DownloadProgressTracker {
    fn new(total: u64) -> Self {
        Self {
            downloaded: 0,
            last_report: 0,
            total,
        }
    }

    fn advance<F>(&mut self, delta: u64, spec: &VerifiedDownloadSpec, progress_cb: &mut F)
    where
        F: FnMut(String, f32),
    {
        self.downloaded += delta;
        if self.downloaded.saturating_sub(self.last_report) < 256 * 1024
            && self.downloaded < self.total
        {
            return;
        }
        self.last_report = self.downloaded;
        let frac = self.downloaded as f32 / self.total.max(1) as f32;
        progress_cb(
            format!(
                "Downloading {}... {:.1} / {:.1} MB",
                spec.label,
                self.downloaded as f32 / (1024.0 * 1024.0),
                self.total as f32 / (1024.0 * 1024.0)
            ),
            spec.progress.at(frac),
        );
    }
}

fn download_and_hash_to_file<R, F>(
    mut reader: R,
    spec: &VerifiedDownloadSpec,
    transfer: &DownloadTransfer,
    progress_cb: &mut F,
) -> Result<String, String>
where
    R: Read,
    F: FnMut(String, f32),
{
    let mut file = std::fs::File::create(&transfer.tmp_path)
        .map_err(|e| format!("Failed to create temp file for {}: {e}", spec.label))?;
    let mut hasher = Sha256Hasher::new();
    let mut buf = [0u8; 65_536];
    let mut tracker = DownloadProgressTracker::new(transfer.total_bytes);

    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("Network read error while downloading {}: {e}", spec.label))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])
            .map_err(|e| format!("Disk write error for {}: {e}", spec.label))?;
        hasher.update(&buf[..n]);
        tracker.advance(n as u64, spec, progress_cb);
    }

    file.flush()
        .map_err(|e| format!("Failed to flush {} to disk: {e}", spec.label))?;
    Ok(hasher.finalize_hex())
}

fn verify_and_finalize_download(
    tmp_path: &Path,
    spec: &VerifiedDownloadSpec,
    actual_sha: &str,
) -> Result<(), String> {
    if actual_sha != spec.expected_sha256 {
        let _ = std::fs::remove_file(tmp_path);
        return Err(format!(
            "SHA-256 verification failed for {}: expected {}, got {actual_sha}",
            spec.label, spec.expected_sha256
        ));
    }
    std::fs::rename(tmp_path, &spec.dest_path).map_err(|e| {
        let _ = std::fs::remove_file(tmp_path);
        format!("Failed to finalize {} on disk: {e}", spec.label)
    })
}

fn open_download_transfer(
    agent: &ureq::Agent,
    spec: &VerifiedDownloadSpec,
    parent: &Path,
) -> Result<(Box<dyn Read + Send + Sync>, DownloadTransfer), String> {
    let resp = agent
        .get(spec.url)
        .call()
        .map_err(|e| format!("Failed to download {}: {e}", spec.label))?;
    let total_bytes = resp
        .header("Content-Length")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(spec.fallback_size);
    let transfer = DownloadTransfer {
        total_bytes,
        tmp_path: staging_download_path(parent, &spec.label),
    };
    Ok((resp.into_reader(), transfer))
}

fn stream_verified_file<F>(
    agent: &ureq::Agent,
    spec: &VerifiedDownloadSpec,
    progress_cb: &mut F,
) -> Result<(), String>
where
    F: FnMut(String, f32),
{
    let parent = spec
        .dest_path
        .parent()
        .ok_or_else(|| "Invalid destination path".to_string())?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("Failed to create directory {}: {e}", parent.display()))?;

    progress_cb(
        format!("Connecting for {}...", spec.label),
        spec.progress.base,
    );
    let (reader, transfer) = open_download_transfer(agent, spec, parent)?;
    let actual_sha = match download_and_hash_to_file(reader, spec, &transfer, progress_cb) {
        Ok(sha) => sha,
        Err(e) => {
            let _ = std::fs::remove_file(&transfer.tmp_path);
            return Err(e);
        }
    };
    verify_and_finalize_download(&transfer.tmp_path, spec, &actual_sha)
}

fn match_ort_wheel_entry(name: &str) -> Option<&'static str> {
    if name.ends_with(ORT_LIB_SONAME) {
        Some(ORT_LIB_SONAME)
    } else if name.ends_with(ORT_SHARED_PROVIDER_NAME) {
        Some(ORT_SHARED_PROVIDER_NAME)
    } else {
        None
    }
}

fn extract_zip_entry_atomic<R: Read>(
    entry: &mut R,
    rt_dir: &Path,
    fname: &str,
) -> Result<(), String> {
    let dest = rt_dir.join(fname);
    let tmp = rt_dir.join(format!(".{fname}.{}.tmp", std::process::id()));
    let mut out =
        std::fs::File::create(&tmp).map_err(|e| format!("Failed to stage {fname}: {e}"))?;
    std::io::copy(entry, &mut out).map_err(|e| format!("Failed to extract {fname}: {e}"))?;
    out.flush()
        .map_err(|e| format!("Failed to flush {fname}: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755));
    }
    std::fs::rename(&tmp, &dest).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("Failed to install {fname}: {e}")
    })
}

fn ensure_ort_soname_link(rt_dir: &Path) {
    let link_path = rt_dir.join(ORT_LIB_LINKNAME);
    let _ = std::fs::remove_file(&link_path);
    #[cfg(unix)]
    {
        if std::os::unix::fs::symlink(ORT_LIB_SONAME, &link_path).is_err() {
            let _ = std::fs::copy(rt_dir.join(ORT_LIB_SONAME), &link_path);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = std::fs::copy(rt_dir.join(ORT_LIB_SONAME), &link_path);
    }
}

/// Extracts `libonnxruntime.so.1.27.0` and `libonnxruntime_providers_shared.so` from a verified
/// ONNX Runtime wheel `.whl` (ZIP) into `runtime/` and creates `libonnxruntime.so`.
pub fn extract_ort_runtime_wheel(wheel_path: &Path, rt_dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(rt_dir)
        .map_err(|e| format!("Failed to create runtime dir {}: {e}", rt_dir.display()))?;

    let wheel_file = std::fs::File::open(wheel_path)
        .map_err(|e| format!("Failed to open downloaded runtime bundle: {e}"))?;
    let mut archive = zip::ZipArchive::new(wheel_file)
        .map_err(|e| format!("Corrupt runtime ZIP archive: {e}"))?;

    let mut found_main_so = false;
    for idx in 0..archive.len() {
        let mut entry = archive
            .by_index(idx)
            .map_err(|e| format!("ZIP entry error: {e}"))?;
        let Some(fname) = match_ort_wheel_entry(entry.name()) else {
            continue;
        };
        if fname == ORT_LIB_SONAME {
            found_main_so = true;
        }
        extract_zip_entry_atomic(&mut entry, rt_dir, fname)?;
    }

    if !found_main_so {
        return Err(format!(
            "Runtime archive did not contain expected {ORT_LIB_SONAME}"
        ));
    }

    ensure_ort_soname_link(rt_dir);
    Ok(())
}

fn build_http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(Duration::from_secs(300))
        .build()
}

/// Ensures the ONNX Runtime GPU library + ContentVec + RMVPE base models are downloaded and verified.
pub fn download_and_install_base_engine<F>(
    base_dir: &Path,
    mut progress_cb: F,
) -> Result<(), String>
where
    F: FnMut(String, f32),
{
    download_base_engine_inner(
        base_dir,
        ProgressRange {
            base: 0.0,
            span: 1.0,
        },
        &mut progress_cb,
    )?;
    invalidate_vc_install_cache();
    Ok(())
}

fn install_ort_runtime<F>(
    agent: &ureq::Agent,
    base_dir: &Path,
    range: ProgressRange,
    progress_cb: &mut F,
) -> Result<(), String>
where
    F: FnMut(String, f32),
{
    let wheel_tmp = runtime_dir(base_dir).join(format!(".ort_wheel_{}.whl", std::process::id()));
    let spec = VerifiedDownloadSpec {
        url: ORT_WEBGPU_WHEEL_URL,
        expected_sha256: ORT_WEBGPU_WHEEL_SHA256,
        fallback_size: ORT_WEBGPU_WHEEL_BYTES,
        dest_path: wheel_tmp.clone(),
        label: "ONNX Runtime (Vulkan GPU + CPU)".to_string(),
        progress: range.sub(ProgressRange {
            base: 0.0,
            span: 0.06,
        }),
    };
    stream_verified_file(agent, &spec, progress_cb)?;
    progress_cb(
        "Extracting ONNX Runtime GPU libraries...".to_string(),
        range.at(0.07),
    );
    let extract_res = extract_ort_runtime_wheel(&wheel_tmp, &runtime_dir(base_dir));
    let _ = std::fs::remove_file(&wheel_tmp);
    extract_res
}

fn install_base_model_if_missing<F>(
    agent: &ureq::Agent,
    spec: &VerifiedDownloadSpec,
    progress_cb: &mut F,
) -> Result<(), String>
where
    F: FnMut(String, f32),
{
    let installed = spec.dest_path.is_file()
        && std::fs::metadata(&spec.dest_path).is_ok_and(|m| m.len() == spec.fallback_size);
    if !installed {
        stream_verified_file(agent, spec, progress_cb)?;
    }
    Ok(())
}

fn contentvec_download_spec(base_dir: &Path, range: ProgressRange) -> VerifiedDownloadSpec {
    VerifiedDownloadSpec {
        url: CONTENTVEC_URL,
        expected_sha256: CONTENTVEC_SHA256,
        fallback_size: CONTENTVEC_EXPECTED_BYTES,
        dest_path: contentvec_model_path(base_dir),
        label: "ContentVec 768d Encoder".to_string(),
        progress: range.sub(ProgressRange {
            base: 0.08,
            span: 0.46,
        }),
    }
}

fn rmvpe_download_spec(base_dir: &Path, range: ProgressRange) -> VerifiedDownloadSpec {
    VerifiedDownloadSpec {
        url: RMVPE_URL,
        expected_sha256: RMVPE_SHA256,
        fallback_size: RMVPE_EXPECTED_BYTES,
        dest_path: rmvpe_model_path(base_dir),
        label: "RMVPE Neural Pitch Tracker".to_string(),
        progress: range.sub(ProgressRange {
            base: 0.54,
            span: 0.45,
        }),
    }
}

fn download_base_engine_inner<F>(
    base_dir: &Path,
    range: ProgressRange,
    progress_cb: &mut F,
) -> Result<(), String>
where
    F: FnMut(String, f32),
{
    std::fs::create_dir_all(base_dir)
        .map_err(|e| format!("Failed to create {}: {e}", base_dir.display()))?;
    let agent = build_http_agent();
    let status = query_vc_install_status(base_dir);
    let mut manifest = load_manifest(base_dir);
    manifest.version = VC_MANIFEST_VERSION.to_string();

    if !status.runtime_ready {
        install_ort_runtime(&agent, base_dir, range, progress_cb)?;
        manifest.runtime_wheel_sha256 = ORT_WEBGPU_WHEEL_SHA256.to_string();
        save_manifest_atomic(base_dir, &manifest)?;
    } else if manifest.runtime_wheel_sha256.is_empty() {
        manifest.runtime_wheel_sha256 = ORT_WEBGPU_WHEEL_SHA256.to_string();
    }

    let cv_spec = contentvec_download_spec(base_dir, range);
    install_base_model_if_missing(&agent, &cv_spec, progress_cb)?;
    manifest.contentvec_sha256 = CONTENTVEC_SHA256.to_string();
    save_manifest_atomic(base_dir, &manifest)?;

    let rm_spec = rmvpe_download_spec(base_dir, range);
    install_base_model_if_missing(&agent, &rm_spec, progress_cb)?;
    manifest.rmvpe_sha256 = RMVPE_SHA256.to_string();
    save_manifest_atomic(base_dir, &manifest)
}

fn record_installed_voice(
    base_dir: &Path,
    model_id: VoiceModelId,
    sha256: &str,
) -> Result<(), String> {
    let mut manifest = load_manifest(base_dir);
    if manifest.version.is_empty() {
        manifest.version = VC_MANIFEST_VERSION.to_string();
    }
    manifest
        .voices
        .insert(model_id.filename().to_string(), sha256.to_string());
    save_manifest_atomic(base_dir, &manifest)
}

fn voice_model_download_spec(
    base_dir: &Path,
    model_id: VoiceModelId,
    progress: ProgressRange,
) -> VerifiedDownloadSpec {
    let asset = builtin_voice_spec(model_id);
    VerifiedDownloadSpec {
        url: asset.url,
        expected_sha256: asset.sha256,
        fallback_size: asset.expected_bytes,
        dest_path: builtin_voice_model_path(base_dir, model_id),
        label: model_id.short_label().to_string(),
        progress,
    }
}

/// Downloads a built-in voice model (and automatically installs the base engine first if missing).
pub fn download_and_install_voice_model<F>(
    base_dir: &Path,
    model_id: VoiceModelId,
    mut progress_cb: F,
) -> Result<(), String>
where
    F: FnMut(String, f32),
{
    let voice_progress = if !query_vc_install_status(base_dir).is_engine_ready() {
        let base_range = ProgressRange {
            base: 0.0,
            span: 0.84,
        };
        download_base_engine_inner(base_dir, base_range, &mut progress_cb)?;
        ProgressRange {
            base: 0.84,
            span: 0.15,
        }
    } else {
        ProgressRange {
            base: 0.02,
            span: 0.96,
        }
    };

    let agent = build_http_agent();
    let spec = voice_model_download_spec(base_dir, model_id, voice_progress);
    stream_verified_file(&agent, &spec, &mut progress_cb)?;
    record_installed_voice(base_dir, model_id, spec.expected_sha256)?;
    invalidate_vc_install_cache();
    progress_cb(format!("{} ready!", model_id.short_label()), 1.0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_streaming_sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        // Multi-chunk streaming across 64-byte block boundaries
        let mut data = Vec::with_capacity(10_000);
        for i in 0..10_000usize {
            data.push((i.wrapping_mul(31) & 0xff) as u8);
        }
        let one_shot = sha256_hex(&data);
        let mut chunked = Sha256Hasher::new();
        for part in data.chunks(37) {
            chunked.update(part);
        }
        assert_eq!(one_shot, chunked.finalize_hex());
    }

    #[test]
    fn test_extract_ort_runtime_wheel_and_status() {
        let dir = tempfile::tempdir().expect("tempdir");
        let wheel_path = dir.path().join("fake_ort.whl");
        {
            let f = std::fs::File::create(&wheel_path).unwrap();
            let mut zip = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file(format!("onnxruntime/capi/{ORT_LIB_SONAME}"), opts)
                .unwrap();
            zip.write_all(&vec![0x7fu8; 6_000_000]).unwrap();
            zip.start_file(format!("onnxruntime/capi/{ORT_SHARED_PROVIDER_NAME}"), opts)
                .unwrap();
            zip.write_all(&[1, 2, 3, 4]).unwrap();
            zip.finish().unwrap();
        }

        let rt = runtime_dir(dir.path());
        extract_ort_runtime_wheel(&wheel_path, &rt).expect("extract wheel");
        assert!(rt.join(ORT_LIB_SONAME).is_file());
        assert!(rt.join(ORT_LIB_LINKNAME).exists());
        assert!(rt.join(ORT_SHARED_PROVIDER_NAME).is_file());
    }
}
