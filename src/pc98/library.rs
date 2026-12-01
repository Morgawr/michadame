use super::Pc98Config;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const PC98_LIBRARY_CACHE_VERSION: u32 = 1;
const MAX_CACHED_DISK_ENTRIES: usize = 32_768;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedDiskClassification {
    pub len: u64,
    pub mtime_secs: u64,
    pub mtime_nanos: u32,
    pub is_self_bootable: bool,
    pub has_autoexec: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Pc98DiskMetadataCache {
    pub version: u32,
    pub entries: HashMap<String, CachedDiskClassification>,
    #[serde(skip)]
    pub dirty: bool,
}

impl Pc98DiskMetadataCache {
    pub fn new() -> Self {
        Self {
            version: PC98_LIBRARY_CACHE_VERSION,
            entries: HashMap::new(),
            dirty: false,
        }
    }

    pub fn load_from_file(path: &Path) -> Self {
        let Ok(bytes) = fs::read(path) else {
            return Self::new();
        };
        match serde_json::from_slice::<Self>(&bytes) {
            Ok(mut parsed) if parsed.version == PC98_LIBRARY_CACHE_VERSION => {
                parsed.dirty = false;
                parsed
            }
            _ => Self::new(),
        }
    }

    pub fn save_to_file(&mut self, path: &Path) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        if self.entries.len() > MAX_CACHED_DISK_ENTRIES {
            self.entries.retain(|p, _| Path::new(p).exists());
        }
        self.version = PC98_LIBRARY_CACHE_VERSION;
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp_path = path.with_extension("json.tmp");
        let payload = serde_json::to_vec(self)?;
        fs::write(&tmp_path, payload)?;
        fs::rename(&tmp_path, path)?;
        self.dirty = false;
        Ok(())
    }

    fn get_or_compute(
        &mut self,
        path: &Path,
        compute: impl FnOnce(&Path) -> (bool, bool),
    ) -> (bool, bool) {
        let Some((len, mtime_secs, mtime_nanos)) = file_mtime_and_size(path) else {
            return compute(path);
        };
        let key = path.to_string_lossy();
        if let Some(hit) = self.entries.get(key.as_ref()) {
            if hit.len == len && hit.mtime_secs == mtime_secs && hit.mtime_nanos == mtime_nanos {
                return (hit.is_self_bootable, hit.has_autoexec);
            }
        }
        let (is_self_bootable, has_autoexec) = compute(path);
        self.entries.insert(
            key.into_owned(),
            CachedDiskClassification {
                len,
                mtime_secs,
                mtime_nanos,
                is_self_bootable,
                has_autoexec,
            },
        );
        self.dirty = true;
        (is_self_bootable, has_autoexec)
    }
}

pub fn default_pc98_library_cache_path() -> PathBuf {
    confy::get_configuration_file_path("michadame", None)
        .unwrap_or_else(|_| PathBuf::from("michadame.toml"))
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("pc98_library_cache.json")
}

pub(crate) fn file_mtime_and_size(path: &Path) -> Option<(u64, u64, u32)> {
    let meta = fs::metadata(path).ok()?;
    let dur = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .unwrap_or_default();
    Some((meta.len(), dur.as_secs(), dur.subsec_nanos()))
}

pub const FDD_EXTS: &[&str] = &[
    "d88", "88d", "d98", "98d", "fdi", "xdf", "hdm", "dup", "2hd", "tfd", "nfd", "hd4", "hd5",
    "hd9", "fdd", "h01", "hdb", "ddb", "dd6", "dcp", "dcu", "flp", "img", "ima", "fim",
];

pub const HDD_EXTS: &[&str] = &["hdi", "thd", "nhd", "vhd", "slh", "hdn"];

pub const CDROM_EXTS: &[&str] = &["cue", "ccd", "cdm", "mds", "nrg", "iso"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pc98BootMode {
    /// Standalone bootable hard disk image (.hdi / .nhd) mounted in HDD 1,
    /// optionally with companion key/scenario floppies in FDD 1 / FDD 2.
    SelfBootHdd,
    /// Game hard disk image (.hdi / .nhd) paired with a dedicated boot floppy (起動ディスク.fdi, etc.).
    /// Boots from FDD 1 (A:) with the game HDD mounted in HDD 1 (C:).
    FloppyBootWithGameHdd,
    /// Non-bootable game hard disk image (.hdi / .nhd) that requires the base MS-DOS drive
    /// mounted in HDD 1 (A:) and the game HDD mounted in HDD 2 (B:).
    DosHddWithGameHdd,
    /// Self-bootable floppy disk game (.fdi / .d88 / .nfd / .hdm / etc.) mounted in FDD 1 (and FDD 2),
    /// with HDD 1 left empty so the PC-98 BIOS boots directly from FDD 1.
    SelfBootFloppy,
    /// Non-bootable DOS floppy disk game (.fdi / .d88 / .nfd / .hdm / etc.) that requires
    /// the base MS-DOS drive mounted in HDD 1 (A:) and the game floppies in FDD 1 (B:) / FDD 2 (C:).
    DosHddWithFloppy,
    /// Standalone CD-ROM image (mounted with the base MS-DOS drive in HDD 1 if configured).
    CdRom,
}

impl Pc98BootMode {
    pub fn short_badge(self, primary_ext: &str) -> String {
        let ext = if primary_ext.is_empty() {
            "DISK".to_string()
        } else {
            primary_ext.to_ascii_uppercase()
        };
        match self {
            Pc98BootMode::SelfBootHdd => format!("{ext} · Bootable HDD"),
            Pc98BootMode::FloppyBootWithGameHdd => "Boot FD + HDD".to_string(),
            Pc98BootMode::DosHddWithGameHdd => format!("{ext} · Needs DOS HDD"),
            Pc98BootMode::SelfBootFloppy => format!("{ext} · Self-Boot"),
            Pc98BootMode::DosHddWithFloppy => format!("{ext} · Needs DOS HDD"),
            Pc98BootMode::CdRom => "CD-ROM".to_string(),
        }
    }

    pub fn requires_dos_hdd(self) -> bool {
        matches!(
            self,
            Pc98BootMode::DosHddWithFloppy | Pc98BootMode::DosHddWithGameHdd | Pc98BootMode::CdRom
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pc98GameEntry {
    /// Unique identifier (relative path from `games_dir`, or file/folder name).
    pub id: String,
    /// Display title of the game.
    pub title: String,
    /// Optional category / parent folder label (e.g. "あ", "同人/ＣＧ集", "Banpresto").
    pub category: Option<String>,
    /// Directory or file path representing the game.
    pub root_path: PathBuf,
    /// Automatically detected boot & mount strategy.
    pub boot_mode: Pc98BootMode,
    /// Ordered list of floppy disk images belonging to this game (boot/system/Disk 1 first).
    pub floppies: Vec<PathBuf>,
    /// Ordered list of hard disk images belonging to this game.
    pub hdds: Vec<PathBuf>,
    /// Ordered list of CD-ROM images belonging to this game.
    pub cdroms: Vec<PathBuf>,
    /// Precomputed multi-representation fuzzy search index (Kanji, Hiragana, Katakana, Romaji, English).
    pub search_index: super::search::Pc98SearchIndex,
}

impl Pc98GameEntry {
    pub fn primary_format_ext(&self) -> &str {
        let primary = match self.boot_mode {
            Pc98BootMode::SelfBootHdd
            | Pc98BootMode::DosHddWithGameHdd
            | Pc98BootMode::FloppyBootWithGameHdd => self.hdds.first().or(self.floppies.first()),
            Pc98BootMode::SelfBootFloppy | Pc98BootMode::DosHddWithFloppy => {
                self.floppies.first().or(self.hdds.first())
            }
            Pc98BootMode::CdRom => self.cdroms.first(),
        };
        primary
            .and_then(|p| p.extension())
            .and_then(|e| e.to_str())
            .unwrap_or("")
    }

    pub fn display_label(&self) -> String {
        let badge = self.boot_mode.short_badge(self.primary_format_ext());
        let disk_count_suffix = if self.floppies.len() > 1 && self.hdds.is_empty() {
            format!(" ({}FD)", self.floppies.len())
        } else {
            String::new()
        };
        if let Some(ref cat) = self.category {
            format!(
                "[{}] {} — [{}{}]",
                cat, self.title, badge, disk_count_suffix
            )
        } else {
            format!("{} — [{}{}]", self.title, badge, disk_count_suffix)
        }
    }
}

pub fn is_fdd_ext(ext: &str) -> bool {
    FDD_EXTS.iter().any(|e| ext.eq_ignore_ascii_case(e))
}

pub fn is_hdd_ext(ext: &str) -> bool {
    HDD_EXTS.iter().any(|e| ext.eq_ignore_ascii_case(e))
}

pub fn is_cdrom_ext(ext: &str) -> bool {
    CDROM_EXTS.iter().any(|e| ext.eq_ignore_ascii_case(e))
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn find_io_sys_dir_offset(data: &[u8]) -> Option<usize> {
    let needle = b"IO      SYS";
    if data.len() < needle.len() {
        return None;
    }
    let mut idx = 0;
    while idx + needle.len() <= data.len() {
        let pos = data[idx..]
            .windows(needle.len())
            .position(|w| w == needle)?;
        let abs = idx + pos;
        let after_start = abs + needle.len();
        let after_end = (after_start + 11).min(data.len());
        if &data[after_start..after_end] != b"MSDOS   SYS" {
            return Some(abs);
        }
        idx = abs + needle.len();
    }
    None
}

/// Checks whether `data` contains an actual FAT directory entry for `IO      SYS`
/// (as opposed to the `IO      SYSMSDOS   SYS` literal string inside a FAT boot sector).
pub fn has_io_sys_dir_entry(data: &[u8]) -> bool {
    find_io_sys_dir_offset(data).is_some()
}

fn read_prefix_from_file(path: &Path, max_bytes: usize) -> Option<(String, Vec<u8>)> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let file = fs::File::open(path).ok()?;
    let mut buf = Vec::with_capacity(max_bytes.min(65536));
    file.take(max_bytes as u64).read_to_end(&mut buf).ok()?;
    Some((ext, buf))
}

fn extract_fdi_payload(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 4096 + 1024 {
        return None;
    }
    let hdr = u32::from_le_bytes([data[8], data[9], data[10], data[11]]) as usize;
    let offset = if (512..=65536).contains(&hdr) {
        hdr
    } else {
        4096
    };
    data.get(offset..).map(|s| s.to_vec())
}

fn extract_d88_payload(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 0x2b0 + 512 {
        return None;
    }
    let t0 = u32::from_le_bytes([data[0x20], data[0x21], data[0x22], data[0x23]]) as usize;
    if t0 == 0 || t0 + 16 >= data.len() {
        return None;
    }
    let mut out = Vec::with_capacity(65536);
    let mut pos = t0;
    while pos + 16 <= data.len() && out.len() < 65536 {
        let sec_size = u16::from_le_bytes([data[pos + 14], data[pos + 15]]) as usize;
        if sec_size == 0 || sec_size > 4096 || pos + 16 + sec_size > data.len() {
            break;
        }
        out.extend_from_slice(&data[pos + 16..pos + 16 + sec_size]);
        pos += 16 + sec_size;
    }
    Some(out)
}

fn extract_nfd_payload(data: &[u8]) -> Option<Vec<u8>> {
    if !data.starts_with(b"T98FDDIMAGE.R0") && !data.starts_with(b"T98FDDIMAGE.R1") {
        return None;
    }
    if data.len() < 0x114 {
        return None;
    }
    let hdr = u32::from_le_bytes([data[0x110], data[0x111], data[0x112], data[0x113]]) as usize;
    data.get(hdr..).map(|s| s.to_vec())
}

fn slice_after_header(data: &[u8], header_len: usize) -> Option<Vec<u8>> {
    (data.len() > header_len).then(|| data[header_len..].to_vec())
}

/// Extracts the logical sector payload (starting at Track 0 Sector 1) from a floppy image header.
fn extract_floppy_payload(ext: &str, data: &[u8]) -> Option<Vec<u8>> {
    match ext {
        "fdi" => extract_fdi_payload(data),
        "d88" | "88d" | "d98" | "98d" => extract_d88_payload(data),
        "nfd" => extract_nfd_payload(data),
        "fim" => slice_after_header(data, 256),
        "fdd" => slice_after_header(data, 220),
        _ => Some(data.to_vec()),
    }
}

fn has_unbootable_short_jmp_stub(bs: &[u8]) -> bool {
    if bs[0] != 0xEB || (bs[1] as usize) >= 0x80 {
        return false;
    }
    let target = 2 + (bs[1] as usize);
    let Some(code) = bs.get(target..target + 16) else {
        return false;
    };
    code.starts_with(&[0xEB, 0xFE])
        || code.starts_with(&[0xF4, 0xEB, 0xFE])
        || code.iter().all(|&b| b == 0)
}

fn has_non_system_message(bs: &[u8]) -> bool {
    contains_bytes(bs, b"Non-System disk")
        || contains_bytes(bs, b"NO SYSTEM")
        || contains_bytes(bs, b"\xbc\xbd\xc3\xd1\xc3\xde\xa8\xbd\xb8")
        || contains_bytes(bs, b"\x83\x56\x83\x58\x83\x65\x83\x80")
}

fn is_floppy_payload_self_bootable(payload: &[u8]) -> bool {
    if payload.len() < 2048 {
        return false;
    }
    let (bs, rest) = (&payload[..1024], &payload[1024..]);
    if bs[..64].iter().all(|&b| b == 0) || bs[..64].iter().all(|&b| b == 0xE5) {
        return false;
    }
    if bs.starts_with(&[0xEB, 0xFE]) || bs[0] == 0xF4 || has_unbootable_short_jmp_stub(bs) {
        return false;
    }

    let has_io_in_dir = has_io_sys_dir_entry(rest)
        || contains_bytes(rest, b"IBMBIO  COM")
        || (contains_bytes(bs, b"AL_DOS  SYS") && contains_bytes(rest, b"AL_DOS  SYS"));
    let bs_checks_iosys = contains_bytes(bs, b"IO      SYS") || contains_bytes(bs, b"MSDOS   SYS");
    if bs_checks_iosys && !has_io_in_dir {
        return false;
    }

    has_io_in_dir || !has_non_system_message(bs)
}

fn floppy_payload_has_autoexec(payload: &[u8]) -> bool {
    payload.len() >= 2048 && contains_bytes(&payload[1024..], b"AUTOEXECBAT")
}

/// Reads a PC-98 floppy image header/boot-sector prefix once and returns
/// `(is_self_bootable, has_autoexec_bat)`.
pub fn inspect_floppy_image(path: &Path) -> (bool, bool) {
    let Some((ext, raw)) = read_prefix_from_file(path, 196_608) else {
        return (false, false);
    };
    let Some(payload) = extract_floppy_payload(&ext, &raw) else {
        return (false, false);
    };
    (
        is_floppy_payload_self_bootable(&payload),
        floppy_payload_has_autoexec(&payload),
    )
}

fn inspect_floppy_image_cached(path: &Path, cache: &mut Pc98DiskMetadataCache) -> (bool, bool) {
    cache.get_or_compute(path, inspect_floppy_image)
}

/// Inspects a PC-98 floppy image's boot sector (Track 0, Sector 1) and FAT root directory
/// to determine whether the disk is self-bootable or requires a separate MS-DOS boot drive.
pub fn is_floppy_self_bootable(path: &Path) -> bool {
    inspect_floppy_image(path).0
}

/// Checks whether a floppy disk image contains an `AUTOEXEC.BAT` entry in its directory area.
pub fn floppy_has_autoexec(path: &Path) -> bool {
    inspect_floppy_image(path).1
}

/// Inspects a PC-98 hard disk image (`.hdi`, `.nhd`, etc.) and returns
/// `(is_self_bootable, has_autoexec_bat)`.
pub fn inspect_hdd_image(path: &Path) -> (bool, bool) {
    let Some((_ext, data)) = read_prefix_from_file(path, 262_144) else {
        return (true, true);
    };
    if data.len() < 8192 {
        return (false, false);
    }
    let has_io_dir = has_io_sys_dir_entry(&data) || contains_bytes(&data, b"IBMBIO  COM");
    let has_autoexec = contains_bytes(&data, b"AUTOEXECBAT");
    let has_dos_boot_stub = contains_bytes(&data, b"IO      SYSMSDOS   SYS")
        || contains_bytes(&data, b"NO SYSTEM FILES");

    let is_self_bootable = if has_io_dir { true } else { !has_dos_boot_stub };
    (is_self_bootable, has_autoexec)
}

fn inspect_hdd_image_cached(path: &Path, cache: &mut Pc98DiskMetadataCache) -> (bool, bool) {
    cache.get_or_compute(path, inspect_hdd_image)
}

pub fn has_boot_floppy_keyword(filename: &str) -> bool {
    let lower = filename.to_lowercase();
    ["起動", "boot", "kidou", "dos62", "dos5", "dos3"]
        .iter()
        .any(|k| lower.contains(k))
}

fn is_base_dos_hdd_path(hdd1_path: &Path, dos_hdd_path: &str) -> bool {
    let dos_str = dos_hdd_path.trim();
    if !dos_str.is_empty() && Path::new(dos_str) == hdd1_path {
        return true;
    }
    hdd1_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.to_ascii_lowercase().contains("master_msdos"))
}

fn existing_non_empty_path(raw: &str) -> Option<&Path> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = Path::new(trimmed);
    path.exists().then_some(path)
}

/// Determines whether `FDD 1` / `FDD 2` should be omitted at initial power-on and mounted
/// after POST (so the PC-98 BIOS boots from `HDD 1`), or mounted immediately at power-on
/// (so the PC-98 BIOS boots from `FDD 1` with `HDD 1` attached as `C:`).
pub fn should_defer_fdd_boot(config: &Pc98Config) -> bool {
    let Some(hdd1_path) = existing_non_empty_path(&config.hdd1_path) else {
        return false;
    };
    if is_base_dos_hdd_path(hdd1_path, &config.dos_hdd_path) {
        return true;
    }
    let Some(fdd1_path) = existing_non_empty_path(&config.fdd1_path) else {
        return true;
    };

    let (fdd_bootable, fdd_has_autoexec) = inspect_floppy_image(fdd1_path);
    if !fdd_bootable {
        return true;
    }

    let fdd1_name = fdd1_path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let (hdd_bootable, hdd_has_autoexec) = inspect_hdd_image(hdd1_path);
    let fdd_is_dedicated_boot = has_boot_floppy_keyword(fdd1_name) && fdd_has_autoexec;
    hdd_bootable && hdd_has_autoexec && !fdd_is_dedicated_boot
}

fn detect_base_dos_startup_command(config: &Pc98Config) -> Option<String> {
    if let Some(fdd1_path) = existing_non_empty_path(&config.fdd1_path) {
        return Some(detect_floppy_startup_command(fdd1_path));
    }
    if !config.hdd2_path.trim().is_empty() {
        return Some("b:\ndir /w\n".to_string());
    }
    None
}

/// Determines the DOS command sequence to auto-type if the emulated PC-98 boots `HDD 1`
/// and drops to an interactive `A:\>` prompt (e.g., `DosHddWithFloppy` games booted via
/// `Master_MSDOS62.hdi`, or `SelfBootHdd` games like `EVE.hdi` whose `AUTOEXEC.BAT` only
/// runs `echo off` / `cls`).
pub fn detect_startup_command(config: &Pc98Config) -> Option<String> {
    let hdd1_path = existing_non_empty_path(&config.hdd1_path)?;
    if is_base_dos_hdd_path(hdd1_path, &config.dos_hdd_path) {
        return detect_base_dos_startup_command(config);
    }
    detect_hdd_fallback_command(hdd1_path)
}

fn is_ascii_dos_ident(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn is_utility_or_driver_exe(stem_upper: &str) -> bool {
    matches!(
        stem_upper,
        "COMMAND"
            | "FORMAT"
            | "SYS"
            | "FDISK"
            | "LHA"
            | "LH"
            | "UNZIP"
            | "PKUNZIP"
            | "DEARJ"
            | "LWEXT"
            | "README"
            | "REMOVE"
            | "MOUSE"
            | "S98MOUSE"
            | "PMD"
            | "PMDB"
            | "PMDB2"
            | "PMD98"
            | "PMD86"
            | "MMD"
            | "FMP"
            | "NAX"
            | "SDN"
            | "OPNDRV"
            | "EMM386"
            | "MAKE_SYS"
    ) || stem_upper.ends_with("_FD1")
}

fn is_installer_stem(stem_upper: &str) -> bool {
    stem_upper.starts_with("INST")
        || stem_upper.starts_with("WINST")
        || stem_upper.starts_with("HDINST")
        || stem_upper.starts_with("HDDINST")
        || stem_upper.starts_with("DOSINST")
        || stem_upper.starts_with("SETUP")
        || stem_upper == "HD"
        || stem_upper == "HDI"
        || stem_upper.starts_with("MAKE")
        || stem_upper.starts_with("COPY")
}

struct Fat12Layout {
    bps: usize,
    spc: usize,
    rdir_off: usize,
    rdir_len: usize,
    data_off: usize,
}

impl Fat12Layout {
    fn parse(payload: &[u8]) -> Option<Self> {
        if payload.len() < 0x2c00 {
            return None;
        }
        let bps = u16::from_le_bytes([payload[0x0b], payload[0x0c]]) as usize;
        let spc = (payload[0x0d] as usize).max(1);
        let res = u16::from_le_bytes([payload[0x0e], payload[0x0f]]) as usize;
        let nfats = payload[0x10] as usize;
        let rent = u16::from_le_bytes([payload[0x11], payload[0x12]]) as usize;
        let spf = u16::from_le_bytes([payload[0x16], payload[0x17]]) as usize;

        let valid = matches!(bps, 512 | 1024)
            && (1..=2).contains(&nfats)
            && (16..=512).contains(&rent)
            && (1..=32).contains(&spf);
        let (bps, spc, res, nfats, rent, spf) = if valid {
            (bps, spc, res, nfats, rent, spf)
        } else {
            (1024, 1, 1, 2, 192, 2)
        };

        let rdir_off = (res + nfats * spf) * bps;
        let rdir_len = rent * 32;
        if rdir_off >= payload.len() {
            return None;
        }
        Some(Self {
            bps,
            spc,
            rdir_off,
            rdir_len,
            data_off: rdir_off + rdir_len,
        })
    }
}

struct InstallerEntry {
    stem: String,
    ext: String,
    body: Vec<u8>,
}

#[derive(Default)]
struct FloppyRootEntries {
    has_autoexec: bool,
    bats: Vec<String>,
    exes: Vec<String>,
    installers: Vec<InstallerEntry>,
}

fn parse_fat_dos_name(ent: &[u8; 32]) -> Option<(String, String)> {
    let raw_name = std::str::from_utf8(&ent[0..8]).ok()?;
    let raw_ext = std::str::from_utf8(&ent[8..11]).ok()?;
    let stem = raw_name.trim().to_ascii_uppercase();
    let fext = raw_ext.trim().to_ascii_uppercase();
    is_ascii_dos_ident(&stem).then_some((stem, fext))
}

fn read_fat_bat_body(payload: &[u8], layout: &Fat12Layout, ent: &[u8; 32]) -> Vec<u8> {
    let clus = u16::from_le_bytes([ent[26], ent[27]]) as usize;
    let fsize = u32::from_le_bytes([ent[28], ent[29], ent[30], ent[31]]) as usize;
    if clus < 2 {
        return Vec::new();
    }
    let foff = layout.data_off + (clus - 2) * layout.spc * layout.bps;
    let fend = (foff + fsize.min(2048)).min(payload.len());
    payload
        .get(foff..fend)
        .map(|s| s.to_vec())
        .unwrap_or_default()
}

fn classify_floppy_root_entry(
    payload: &[u8],
    layout: &Fat12Layout,
    ent: &[u8; 32],
    entries: &mut FloppyRootEntries,
) {
    if ent[0] == 0xE5 || (ent[11] & 0x18) != 0 {
        return;
    }
    let Some((stem, fext)) = parse_fat_dos_name(ent) else {
        return;
    };
    if !matches!(fext.as_str(), "BAT" | "EXE" | "COM") {
        return;
    }
    if stem == "AUTOEXEC" {
        entries.has_autoexec = true;
    } else if is_installer_stem(&stem) {
        let body = if fext == "BAT" {
            read_fat_bat_body(payload, layout, ent)
        } else {
            Vec::new()
        };
        entries.installers.push(InstallerEntry {
            stem,
            ext: fext,
            body,
        });
    } else if fext == "BAT" {
        entries.bats.push(stem);
    } else if !is_utility_or_driver_exe(&stem) {
        entries.exes.push(stem);
    }
}

fn scan_floppy_root_entries(payload: &[u8], layout: &Fat12Layout) -> FloppyRootEntries {
    let mut entries = FloppyRootEntries::default();
    let rdir_end = (layout.rdir_off + layout.rdir_len).min(payload.len());
    for ent in payload[layout.rdir_off..rdir_end].as_chunks::<32>().0 {
        if ent[0] == 0x00 {
            break;
        }
        classify_floppy_root_entry(payload, layout, ent, &mut entries);
    }
    entries
}

fn find_preferred_stem<'a>(candidates: &[String], preferred: &[&'a str]) -> Option<&'a str> {
    preferred
        .iter()
        .copied()
        .find(|pref| candidates.iter().any(|c| c == pref))
}

fn select_installer_command(installers: &[InstallerEntry]) -> Option<String> {
    if installers.iter().any(|i| i.stem == "WINSTALL") {
        return Some("b:\nwinstall\n".to_string());
    }
    let inst_bat = installers
        .iter()
        .find(|i| i.stem == "INSTALL" && i.ext == "BAT")?;
    if contains_bytes(&inst_bat.body, b"%1") && contains_bytes(&inst_bat.body, b"%2") {
        Some("b:\ninstall b: a:\n".to_string())
    } else {
        Some("b:\ninstall\n".to_string())
    }
}

fn select_fallback_installer_command(installers: &[InstallerEntry]) -> Option<String> {
    for pref in ["INSTALL", "HDINST", "INST", "SETUP"] {
        if installers.iter().any(|i| i.stem == pref) {
            return Some(format!("b:\n{}\n", pref.to_ascii_lowercase()));
        }
    }
    installers
        .first()
        .map(|i| format!("b:\n{}\n", i.stem.to_ascii_lowercase()))
}

fn select_floppy_startup_command(entries: &FloppyRootEntries) -> String {
    if entries.has_autoexec {
        return "b:\nautoexec\n".to_string();
    }
    let bat_prefs = ["START", "GAME", "MAIN", "GO", "RUN", "PLAY", "MENU", "CG98"];
    if let Some(pref) = find_preferred_stem(&entries.bats, &bat_prefs) {
        return format!("b:\n{}\n", pref.to_ascii_lowercase());
    }
    if entries.bats.len() == 1 {
        return format!("b:\n{}\n", entries.bats[0].to_ascii_lowercase());
    }
    if let Some(cmd) = select_installer_command(&entries.installers) {
        return cmd;
    }
    if entries.exes.len() == 1 {
        return format!("b:\n{}\n", entries.exes[0].to_ascii_lowercase());
    }
    let exe_prefs = ["START", "GAME", "MAIN", "PLAY", "MENU"];
    if let Some(pref) = find_preferred_stem(&entries.exes, &exe_prefs) {
        return format!("b:\n{}\n", pref.to_ascii_lowercase());
    }
    select_fallback_installer_command(&entries.installers)
        .unwrap_or_else(|| "b:\ndir /w\n".to_string())
}

/// Inspects the FAT12 root directory of a floppy image mounted in `FDD 1` (`B:`)
/// and returns the command sequence to switch to `B:` and start the game or installer.
pub fn detect_floppy_startup_command(fdd1_path: &Path) -> String {
    let Some((ext, raw)) = read_prefix_from_file(fdd1_path, 262_144) else {
        return "b:\ndir /w\n".to_string();
    };
    let Some(payload) = extract_floppy_payload(&ext, &raw) else {
        return "b:\ndir /w\n".to_string();
    };
    let Some(layout) = Fat12Layout::parse(&payload) else {
        return "b:\ndir /w\n".to_string();
    };
    let entries = scan_floppy_root_entries(&payload, &layout);
    select_floppy_startup_command(&entries)
}

fn is_valid_hdd_root_entry(ent: &[u8; 32]) -> bool {
    ent[0] != 0x00
        && ent[0] != 0xE5
        && (ent[11] & 0x18) == 0
        && matches!(ent[11], 0x20 | 0x27 | 0x07 | 0x00 | 0x01)
        && ent[0..11].iter().all(|&b| (0x20..=0x7E).contains(&b))
}

fn collect_hdd_root_executables(dir_slice: &[u8]) -> (Vec<String>, Vec<String>) {
    let mut bats = Vec::new();
    let mut exes = Vec::new();
    for ent in dir_slice.as_chunks::<32>().0 {
        if !is_valid_hdd_root_entry(ent) {
            continue;
        }
        let Some((stem, fext)) = parse_fat_dos_name(ent) else {
            continue;
        };
        if stem == "AUTOEXEC" || is_installer_stem(&stem) {
            continue;
        }
        if fext == "BAT" {
            bats.push(stem);
        } else if matches!(fext.as_str(), "EXE" | "COM") && !is_utility_or_driver_exe(&stem) {
            exes.push(stem);
        }
    }
    (bats, exes)
}

fn detect_hdd_fallback_command(hdd1_path: &Path) -> Option<String> {
    let (_ext, data) = read_prefix_from_file(hdd1_path, 262_144)?;
    if data.len() < 8192 {
        return None;
    }
    let dir_start = (find_io_sys_dir_offset(&data)? / 1024) * 1024;
    let dir_end = (dir_start + 24576).min(data.len());
    let (bats, exes) = collect_hdd_root_executables(&data[dir_start..dir_end]);

    if let Some(pref) = find_preferred_stem(&bats, &["START", "GAME", "MAIN", "RUN"]) {
        return Some(format!("{}\n", pref.to_ascii_lowercase()));
    }
    if bats.len() == 1 {
        return Some(format!("{}\n", bats[0].to_ascii_lowercase()));
    }
    if bats.is_empty() && exes.len() == 1 {
        return Some(format!("{}\n", exes[0].to_ascii_lowercase()));
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NaturalSortKey(pub String);

impl NaturalSortKey {
    pub fn new(value: &str) -> Self {
        Self(value.to_string())
    }
}

fn take_ascii_number(iter: &mut std::iter::Peekable<std::str::Chars<'_>>) -> (u64, usize) {
    let mut value: u64 = 0;
    let mut digits: usize = 0;
    while let Some(&ch) = iter.peek() {
        if !ch.is_ascii_digit() {
            break;
        }
        value = value
            .saturating_mul(10)
            .saturating_add((ch as u8 - b'0') as u64);
        digits += 1;
        iter.next();
    }
    (value, digits)
}

fn compare_char_step(
    ia: &mut std::iter::Peekable<std::str::Chars<'_>>,
    ib: &mut std::iter::Peekable<std::str::Chars<'_>>,
    ca: char,
    cb: char,
) -> std::cmp::Ordering {
    if ca.is_ascii_digit() && cb.is_ascii_digit() {
        let (na, len_a) = take_ascii_number(ia);
        let (nb, len_b) = take_ascii_number(ib);
        return na.cmp(&nb).then_with(|| len_a.cmp(&len_b));
    }
    let la = ca.to_lowercase().next().unwrap_or(ca);
    let lb = cb.to_lowercase().next().unwrap_or(cb);
    ia.next();
    ib.next();
    la.cmp(&lb)
}

/// Case-insensitive natural string comparison (compares embedded numbers numerically).
pub fn natural_cmp(lhs: &NaturalSortKey, rhs: &NaturalSortKey) -> std::cmp::Ordering {
    let mut ia = lhs.0.chars().peekable();
    let mut ib = rhs.0.chars().peekable();

    loop {
        match (ia.peek().copied(), ib.peek().copied()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(ca), Some(cb)) => {
                let ord = compare_char_step(&mut ia, &mut ib, ca, cb);
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

const TIER4_USER_KEYWORDS: &[&str] = &[
    "user",
    "usr",
    "ﾕｰｻﾞ",
    "ユーザ",
    "save",
    "sav",
    "ｾｰﾌﾞ",
    "セーブ",
    "解答",
    "マップ",
    "エディタ",
    "brefing",
    "briefing",
    "hd起動",
    "hd_起動",
    "hdd起動",
    "hdboot",
    "hdinstall",
    "hdインストール",
    "hdｲﾝｽﾄｰﾙ",
];

const TIER3_ENDING_KEYWORDS: &[&str] =
    &["end", "ending", "エンディング", "ｴﾝﾃﾞｨﾝｸﾞ", "vis", "visual"];

const TIER0_BOOT_KEYWORDS: &[&str] = &[
    "起動",
    "boot",
    "kidou",
    "sys",
    "system",
    "ｼｽﾃﾑ",
    "システム",
    "prog",
    "program",
    "ﾌﾟﾛｸﾞﾗﾑ",
    "プログラム",
    "start",
    "open",
    "opening",
    "opn",
    "main",
];

const TIER2_DATA_KEYWORDS: &[&str] = &[
    "data",
    "dat",
    "ﾃﾞｰﾀ",
    "データ",
    "scen",
    "sinario",
    "ｼﾅﾘｵ",
    "シナリオ",
];

/// Assigns a role priority tier to a floppy disk filename so system/boot/opening/program
/// disks are mounted in FDD 1, game/numbered/data disks in FDD 2, and user/save/utility disks last.
pub fn floppy_role_tier(filename: &str) -> u8 {
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(filename)
        .to_lowercase();

    if TIER4_USER_KEYWORDS.iter().any(|k| stem.contains(k)) {
        return 4;
    }
    if TIER3_ENDING_KEYWORDS.iter().any(|k| stem.contains(k)) {
        return 3;
    }
    if TIER0_BOOT_KEYWORDS.iter().any(|k| stem.contains(k))
        || stem.ends_with("_s")
        || stem.ends_with("-s")
        || stem.ends_with("sy")
        || stem.ends_with("pr")
    {
        return 0;
    }
    if TIER2_DATA_KEYWORDS.iter().any(|k| stem.contains(k)) || stem.ends_with("da") {
        return 2;
    }
    1
}

/// Orders floppy disk paths so the boot/system/first disk is at index 0 (`FDD 1`)
/// and the second disk (`Disk 2` / `Disk B` / `Game` / `Data`) is at index 1 (`FDD 2`).
/// Also returns whether at least one floppy in the set is self-bootable.
pub fn order_floppies_and_check_bootable(floppies: &mut [PathBuf]) -> bool {
    let mut cache = Pc98DiskMetadataCache::new();
    order_floppies_and_check_bootable_with_cache(floppies, &mut cache)
}

fn sort_floppies_by_role(floppies: &mut [PathBuf]) {
    floppies.sort_by(|a, b| {
        let name_a = a.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let name_b = b.file_name().and_then(|n| n.to_str()).unwrap_or("");
        floppy_role_tier(name_a)
            .cmp(&floppy_role_tier(name_b))
            .then_with(|| natural_cmp(&NaturalSortKey::new(name_a), &NaturalSortKey::new(name_b)))
    });
}

fn is_promotable_boot_candidate(path: &Path, cache: &mut Pc98DiskMetadataCache) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if floppy_role_tier(name) >= 3 || is_numbered_continuation_disk(name) {
        return false;
    }
    inspect_floppy_image_cached(path, cache).0
}

fn order_floppies_and_check_bootable_with_cache(
    floppies: &mut [PathBuf],
    cache: &mut Pc98DiskMetadataCache,
) -> bool {
    sort_floppies_by_role(floppies);
    if floppies.is_empty() {
        return false;
    }
    if inspect_floppy_image_cached(&floppies[0], cache).0 {
        return true;
    }
    let Some(idx) =
        (1..floppies.len()).find(|&i| is_promotable_boot_candidate(&floppies[i], cache))
    else {
        return false;
    };
    floppies[..=idx].rotate_right(1);
    true
}

fn is_numbered_continuation_disk(filename: &str) -> bool {
    let stem = Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(filename)
        .trim();
    // Ends with digit 2..=9 or 10..
    stem.chars()
        .last()
        .is_some_and(|ch| ch.is_ascii_digit() && ch != '1' && ch != '0')
}

fn is_format_subfolder_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "d88"
            | "fdi"
            | "hdi"
            | "nhd"
            | "nfd"
            | "hdm"
            | "2hd"
            | "xdf"
            | "dup"
            | "fdd"
            | "cd"
            | "cdrom"
    )
}

fn is_ignored_subfolder_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "alts" | "alt" | "scp" | "mfi" | "hfe" | "extras" | "extra" | "manual" | "manuals"
    )
}

#[derive(Default)]
struct RawFolderMedia {
    floppies: Vec<PathBuf>,
    hdds: Vec<PathBuf>,
    cdroms: Vec<PathBuf>,
}

impl RawFolderMedia {
    fn is_empty(&self) -> bool {
        self.floppies.is_empty() && self.hdds.is_empty() && self.cdroms.is_empty()
    }
}

fn is_msdos_hdd_candidate(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    (name.contains("master_msdos") || name.starts_with("msdos"))
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(is_hdd_ext)
}

/// Attempts to automatically locate a master bootable MS-DOS hard disk image
/// (such as `Master_MSDOS62.hdi`) inside `root_dir`.
pub fn detect_default_dos_hdd(root_dir: &Path) -> Option<PathBuf> {
    if !root_dir.is_dir() {
        return None;
    }
    let direct = root_dir.join("Master_MSDOS62.hdi");
    if direct.is_file() {
        return Some(direct);
    }
    if let Ok(entries) = fs::read_dir(root_dir) {
        if let Some(found) = entries
            .flatten()
            .map(|e| e.path())
            .find(|p| is_msdos_hdd_candidate(p))
        {
            return Some(found);
        }
    }
    let os_sub = root_dir
        .join("ＯＳ")
        .join("Master_MSDOS62")
        .join("Master_MSDOS62.hdi");
    os_sub.is_file().then_some(os_sub)
}

fn is_master_dos_file(path: &Path, dos_hdd_path: Option<&Path>) -> bool {
    if dos_hdd_path.is_some_and(|dos_p| path == dos_p) {
        return true;
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("Master_MSDOS62.hdi"))
}

/// Recursively scans `root_dir` and returns all discovered PC-98 games, sorted by title.
/// In non-test builds, persists `(mtime, size)` disk boot-sector classifications in
/// `pc98_library_cache.json` so unchanged disk images skip 64-256 KB header reads on rescan.
pub fn scan_games_directory(root_dir: &Path, dos_hdd_path: &str) -> Result<Vec<Pc98GameEntry>> {
    if cfg!(test) {
        let mut cache = Pc98DiskMetadataCache::new();
        return scan_games_directory_with_cache(root_dir, dos_hdd_path, &mut cache);
    }

    let cache_path = default_pc98_library_cache_path();
    let mut cache = Pc98DiskMetadataCache::load_from_file(&cache_path);
    let games = scan_games_directory_with_cache(root_dir, dos_hdd_path, &mut cache)?;
    if cache.dirty {
        if let Err(e) = cache.save_to_file(&cache_path) {
            tracing::debug!("Failed to save PC-98 library metadata cache: {e}");
        }
    }
    Ok(games)
}

enum MediaKind {
    Hdd,
    Fdd,
    CdRom,
}

fn classify_media_extension(path: &Path) -> Option<MediaKind> {
    let ext = path.extension().and_then(|e| e.to_str())?;
    if is_hdd_ext(ext) {
        Some(MediaKind::Hdd)
    } else if is_fdd_ext(ext) {
        Some(MediaKind::Fdd)
    } else if is_cdrom_ext(ext) {
        Some(MediaKind::CdRom)
    } else {
        None
    }
}

fn resolve_media_group_key(root_dir: &Path, current_dir: &Path, file_path: &Path) -> PathBuf {
    if current_dir == root_dir {
        return file_path.to_path_buf();
    }
    let dir_name = current_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if is_format_subfolder_name(dir_name) {
        current_dir.parent().unwrap_or(current_dir).to_path_buf()
    } else {
        current_dir.to_path_buf()
    }
}

struct FolderWalkContext {
    root_dir: PathBuf,
    dos_path_opt: Option<PathBuf>,
    folder_map: BTreeMap<PathBuf, RawFolderMedia>,
}

impl FolderWalkContext {
    fn record_file(&mut self, current_dir: &Path, path: PathBuf) {
        if is_master_dos_file(&path, self.dos_path_opt.as_deref()) {
            return;
        }
        let Some(kind) = classify_media_extension(&path) else {
            return;
        };
        let group_key = resolve_media_group_key(&self.root_dir, current_dir, &path);
        let media = self.folder_map.entry(group_key).or_default();
        match kind {
            MediaKind::Hdd => media.hdds.push(path),
            MediaKind::Fdd => media.floppies.push(path),
            MediaKind::CdRom => media.cdroms.push(path),
        }
    }

    fn scan_directory(&mut self, current_dir: &Path) -> Vec<PathBuf> {
        let Ok(read_dir) = fs::read_dir(current_dir) else {
            return Vec::new();
        };
        let mut subdirs = Vec::new();
        for entry in read_dir.flatten() {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                let dir_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if !dir_name.starts_with('.') && !is_ignored_subfolder_name(dir_name) {
                    subdirs.push(path);
                }
            } else if ft.is_file() {
                self.record_file(current_dir, path);
            }
        }
        subdirs.sort();
        subdirs
    }
}

fn collect_raw_folder_media(
    root_dir: &Path,
    dos_path_opt: Option<&Path>,
) -> BTreeMap<PathBuf, RawFolderMedia> {
    let mut ctx = FolderWalkContext {
        root_dir: root_dir.to_path_buf(),
        dos_path_opt: dos_path_opt.map(Path::to_path_buf),
        folder_map: BTreeMap::new(),
    };
    let mut dirs_to_visit = vec![root_dir.to_path_buf()];
    while let Some(current_dir) = dirs_to_visit.pop() {
        let subdirs = ctx.scan_directory(&current_dir);
        dirs_to_visit.extend(subdirs.into_iter().rev());
    }
    ctx.folder_map
}

fn sort_paths_naturally(paths: &mut [PathBuf]) {
    paths.sort_by(|a, b| {
        let na = a.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let nb = b.file_name().and_then(|n| n.to_str()).unwrap_or("");
        natural_cmp(&NaturalSortKey::new(na), &NaturalSortKey::new(nb))
    });
}

fn detect_game_boot_mode(
    hdds: &[PathBuf],
    floppies: &[PathBuf],
    any_fdd_bootable: bool,
    cache: &mut Pc98DiskMetadataCache,
) -> Pc98BootMode {
    if let Some(first_hdd) = hdds.first() {
        let (hdd_bootable, hdd_has_autoexec) = inspect_hdd_image_cached(first_hdd, cache);
        let fdd_has_boot_kw = floppies.iter().any(|f| {
            f.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(has_boot_floppy_keyword)
                && inspect_floppy_image_cached(f, cache).1
        });
        if any_fdd_bootable && (!hdd_bootable || !hdd_has_autoexec || fdd_has_boot_kw) {
            return Pc98BootMode::FloppyBootWithGameHdd;
        }
        return if hdd_bootable {
            Pc98BootMode::SelfBootHdd
        } else {
            Pc98BootMode::DosHddWithGameHdd
        };
    }
    if !floppies.is_empty() {
        return if any_fdd_bootable {
            Pc98BootMode::SelfBootFloppy
        } else {
            Pc98BootMode::DosHddWithFloppy
        };
    }
    Pc98BootMode::CdRom
}

fn derive_game_title(group_path: &Path, fallback_id: &str) -> String {
    let os_name = if group_path.is_file() {
        group_path.file_stem()
    } else {
        group_path.file_name()
    };
    os_name
        .and_then(|s| s.to_str())
        .unwrap_or(fallback_id)
        .to_string()
}

fn derive_game_category(rel: &Path) -> Option<String> {
    rel.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_string_lossy().replace('\\', "/"))
}

fn build_game_entry(
    root_dir: &Path,
    group_path: PathBuf,
    mut raw: RawFolderMedia,
    cache: &mut Pc98DiskMetadataCache,
) -> Option<Pc98GameEntry> {
    if raw.is_empty() {
        return None;
    }
    sort_paths_naturally(&mut raw.hdds);
    sort_paths_naturally(&mut raw.cdroms);
    let any_fdd_bootable = order_floppies_and_check_bootable_with_cache(&mut raw.floppies, cache);
    let boot_mode = detect_game_boot_mode(&raw.hdds, &raw.floppies, any_fdd_bootable, cache);

    let rel = group_path.strip_prefix(root_dir).unwrap_or(&group_path);
    let id = rel.to_string_lossy().to_string();
    let title = derive_game_title(&group_path, &id);
    let category = derive_game_category(rel);
    let search_input = super::search::Pc98SearchIndexInput::from_media_groups(
        &title,
        category.as_deref(),
        &[&raw.floppies, &raw.hdds, &raw.cdroms],
    );
    let search_index = super::search::Pc98SearchIndex::build(&search_input);

    Some(Pc98GameEntry {
        id,
        title,
        category,
        root_path: group_path,
        boot_mode,
        floppies: raw.floppies,
        hdds: raw.hdds,
        cdroms: raw.cdroms,
        search_index,
    })
}

pub fn scan_games_directory_with_cache(
    root_dir: &Path,
    dos_hdd_path: &str,
    cache: &mut Pc98DiskMetadataCache,
) -> Result<Vec<Pc98GameEntry>> {
    if !root_dir.exists() {
        anyhow::bail!("Directory does not exist: {}", root_dir.display());
    }
    if !root_dir.is_dir() {
        anyhow::bail!("Path is not a directory: {}", root_dir.display());
    }

    let dos_path_opt = Some(dos_hdd_path.trim())
        .filter(|s| !s.is_empty())
        .map(Path::new);
    let folder_map = collect_raw_folder_media(root_dir, dos_path_opt);

    let mut games: Vec<Pc98GameEntry> = folder_map
        .into_iter()
        .filter_map(|(group_path, raw)| build_game_entry(root_dir, group_path, raw, cache))
        .collect();

    games.sort_by(|a, b| {
        a.category
            .as_deref()
            .unwrap_or("")
            .cmp(b.category.as_deref().unwrap_or(""))
            .then_with(|| {
                natural_cmp(
                    &NaturalSortKey::new(&a.title),
                    &NaturalSortKey::new(&b.title),
                )
            })
    });

    Ok(games)
}

fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

fn is_generic_boot_floppy_without_autoexec(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(has_boot_floppy_keyword)
        && !floppy_has_autoexec(path)
}

fn effective_game_floppies(game: &Pc98GameEntry) -> Vec<PathBuf> {
    if game.boot_mode != Pc98BootMode::SelfBootHdd {
        return game.floppies.clone();
    }
    game.floppies
        .iter()
        .filter(|f| !is_generic_boot_floppy_without_autoexec(f))
        .cloned()
        .collect()
}

fn apply_hdd_paths_for_boot_mode(game: &Pc98GameEntry, config: &mut Pc98Config) {
    match game.boot_mode {
        Pc98BootMode::SelfBootHdd | Pc98BootMode::FloppyBootWithGameHdd => {
            config.hdd1_path = game
                .hdds
                .first()
                .map(|p| path_to_string(p))
                .unwrap_or_default();
            config.hdd2_path = game
                .hdds
                .get(1)
                .map(|p| path_to_string(p))
                .unwrap_or_default();
        }
        Pc98BootMode::DosHddWithGameHdd => {
            config.hdd1_path = config.dos_hdd_path.trim().to_string();
            config.hdd2_path = game
                .hdds
                .first()
                .map(|p| path_to_string(p))
                .unwrap_or_default();
        }
        Pc98BootMode::SelfBootFloppy => {
            config.hdd1_path.clear();
            config.hdd2_path.clear();
        }
        Pc98BootMode::DosHddWithFloppy | Pc98BootMode::CdRom => {
            config.hdd1_path = config.dos_hdd_path.trim().to_string();
            config.hdd2_path.clear();
        }
    }
}

/// Configures `config`'s `hdd1_path`, `hdd2_path`, `fdd1_path`, `fdd2_path`, and `cdrom_path`
/// for the given `game` entry according to its detected `Pc98BootMode`.
pub fn apply_game_to_config(game: &mut Pc98GameEntry, config: &mut Pc98Config) -> Result<()> {
    let effective_floppies = effective_game_floppies(game);
    apply_hdd_paths_for_boot_mode(game, config);
    config.fdd1_path = effective_floppies
        .first()
        .map(|p| path_to_string(p))
        .unwrap_or_default();
    config.fdd2_path = effective_floppies
        .get(1)
        .map(|p| path_to_string(p))
        .unwrap_or_default();
    config.cdrom_path = game
        .cdroms
        .first()
        .map(|p| path_to_string(p))
        .unwrap_or_default();
    config.selected_game = game.id.clone();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_fdi_image(boot_sector: &[u8], root_dir_data: &[u8]) -> Vec<u8> {
        let mut buf = vec![0u8; 4096 + 8192];
        // FDI header_size = 4096 at offset 8
        buf[8..12].copy_from_slice(&4096u32.to_le_bytes());
        let bs_len = boot_sector.len().min(1024);
        buf[4096..4096 + bs_len].copy_from_slice(&boot_sector[..bs_len]);
        let rd_len = root_dir_data.len().min(4096);
        buf[4096 + 1024..4096 + 1024 + rd_len].copy_from_slice(&root_dir_data[..rd_len]);
        buf
    }

    #[test]
    fn test_bootable_vs_non_bootable_fdi_detection() {
        let tmp = tempfile::tempdir().unwrap();

        // 1. Self-bootable FDI with custom IPL
        let boot_fdi = tmp.path().join("selfboot.fdi");
        let mut bs_custom = vec![0xEBu8, 0x1C, 0x90];
        bs_custom.extend_from_slice(b"IPL 1.00");
        bs_custom.resize(1024, 0x90);
        fs::write(&boot_fdi, make_fdi_image(&bs_custom, b"")).unwrap();
        assert!(is_floppy_self_bootable(&boot_fdi));

        // 2. Non-bootable DOS FDI (boot sector looks for IO.SYS/MSDOS.SYS, but no IO.SYS in dir)
        let nonboot_fdi = tmp.path().join("needs_dos.fdi");
        let mut bs_dos = vec![0xEBu8, 0x1C, 0x90];
        bs_dos.extend_from_slice(b"NEC  5.0");
        bs_dos.resize(512, 0x90);
        bs_dos.extend_from_slice(b"IO      SYSMSDOS   SYS");
        bs_dos.resize(1024, 0);
        fs::write(
            &nonboot_fdi,
            make_fdi_image(&bs_dos, b"GAME    EXE\x20\x00\x00\x00"),
        )
        .unwrap();
        assert!(!is_floppy_self_bootable(&nonboot_fdi));

        // 3. Bootable DOS FDI (boot sector looks for IO.SYS AND IO.SYS is present in root dir)
        let dos_boot_fdi = tmp.path().join("dos_boot.fdi");
        fs::write(
            &dos_boot_fdi,
            make_fdi_image(&bs_dos, b"IO      SYS\x07\x00\x00\x00\x00MSDOS   SYS\x07"),
        )
        .unwrap();
        assert!(is_floppy_self_bootable(&dos_boot_fdi));

        // 4. EB FE (infinite loop stub) non-bootable disk
        let ebfe_fdi = tmp.path().join("ebfe.fdi");
        let mut bs_ebfe = vec![0xEBu8, 0xFE, 0x90];
        bs_ebfe.extend_from_slice(b"S/3M 1.0");
        bs_ebfe.resize(1024, 0);
        fs::write(&ebfe_fdi, make_fdi_image(&bs_ebfe, b"")).unwrap();
        assert!(!is_floppy_self_bootable(&ebfe_fdi));
    }

    #[test]
    fn test_natural_sort_and_floppy_role_ordering() {
        let mut disks = vec![
            PathBuf::from("Userdisk.fdi"),
            PathBuf::from("Disk_10.fdi"),
            PathBuf::from("Disk_2.fdi"),
            PathBuf::from("Disk_1.fdi"),
            PathBuf::from("System.fdi"),
        ];
        order_floppies_and_check_bootable(&mut disks);
        let names: Vec<&str> = disks
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()))
            .collect();
        assert_eq!(
            names,
            vec![
                "System.fdi",
                "Disk_1.fdi",
                "Disk_2.fdi",
                "Disk_10.fdi",
                "Userdisk.fdi"
            ]
        );
    }

    #[test]
    fn test_scan_games_directory_and_apply_config() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        let dos_hdd = root.join("Master_MSDOS62.hdi");
        fs::write(&dos_hdd, vec![0u8; 16384]).unwrap();

        // Game 1: Self-bootable HDI game
        let g1_dir = root.join("あ").join("YUNO");
        fs::create_dir_all(&g1_dir).unwrap();
        let mut hdi_bytes = vec![0u8; 16384];
        hdi_bytes[8..12].copy_from_slice(&4096u32.to_le_bytes());
        hdi_bytes[8192..8192 + 12].copy_from_slice(b"IO      SYS\x07");
        fs::write(g1_dir.join("YUNO.HDI"), hdi_bytes).unwrap();

        // Game 2: Non-bootable D88 game requiring DOS HDD
        let g2_dir = root.join("さ").join("SimGame");
        fs::create_dir_all(&g2_dir).unwrap();
        let mut bs_dos = vec![0xEBu8, 0x1C, 0x90];
        bs_dos.extend_from_slice(b"NEC  5.0");
        bs_dos.resize(512, 0x90);
        bs_dos.extend_from_slice(b"IO      SYSMSDOS   SYS");
        bs_dos.resize(1024, 0);
        fs::write(g2_dir.join("DISK_1.FDI"), make_fdi_image(&bs_dos, b"")).unwrap();
        fs::write(g2_dir.join("DISK_2.FDI"), make_fdi_image(&bs_dos, b"")).unwrap();

        // Game 3: Self-bootable FDI game
        let g3_dir = root.join("ね").join("Neji");
        fs::create_dir_all(&g3_dir).unwrap();
        let mut bs_custom = vec![0xEBu8, 0x1C, 0x90];
        bs_custom.resize(1024, 0x90);
        fs::write(g3_dir.join("neji_1.fdi"), make_fdi_image(&bs_custom, b"")).unwrap();
        fs::write(g3_dir.join("neji_2.fdi"), make_fdi_image(&bs_custom, b"")).unwrap();

        let detected_dos = detect_default_dos_hdd(root).unwrap();
        assert_eq!(detected_dos, dos_hdd);

        let mut games = scan_games_directory(root, &dos_hdd.to_string_lossy()).unwrap();
        assert_eq!(games.len(), 3);

        let mut cfg = Pc98Config {
            dos_hdd_path: dos_hdd.to_string_lossy().to_string(),
            ..Default::default()
        };

        // Check Game 1 (YUNO -> SelfBootHdd)
        assert_eq!(games[0].title, "YUNO");
        assert_eq!(games[0].boot_mode, Pc98BootMode::SelfBootHdd);
        apply_game_to_config(&mut games[0], &mut cfg).unwrap();
        assert!(cfg.hdd1_path.ends_with("YUNO.HDI"));
        assert!(cfg.fdd1_path.is_empty());

        // Check Game 2 (SimGame -> DosHddWithFloppy)
        assert_eq!(games[1].title, "SimGame");
        assert_eq!(games[1].boot_mode, Pc98BootMode::DosHddWithFloppy);
        apply_game_to_config(&mut games[1], &mut cfg).unwrap();
        assert_eq!(cfg.hdd1_path, dos_hdd.to_string_lossy());
        assert!(cfg.fdd1_path.ends_with("DISK_1.FDI"));
        assert!(cfg.fdd2_path.ends_with("DISK_2.FDI"));

        // Check Game 3 (Neji -> SelfBootFloppy)
        assert_eq!(games[2].title, "Neji");
        assert_eq!(games[2].boot_mode, Pc98BootMode::SelfBootFloppy);
        apply_game_to_config(&mut games[2], &mut cfg).unwrap();
        assert!(cfg.hdd1_path.is_empty());
        assert!(cfg.fdd1_path.ends_with("neji_1.fdi"));
        assert!(cfg.fdd2_path.ends_with("neji_2.fdi"));
    }

    #[test]
    fn test_floppy_boot_with_game_hdd_and_dos_hdd_with_game_hdd() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        let dos_hdd = root.join("Master_MSDOS62.hdi");
        fs::write(&dos_hdd, vec![0u8; 16384]).unwrap();

        // Game A: Boot floppy (起動ディスク.fdi) + Game HDD (game.hdi without AUTOEXEC.BAT)
        let ga_dir = root.join("り").join("Ryuou");
        fs::create_dir_all(&ga_dir).unwrap();
        let mut bs_custom = vec![0xEBu8, 0x1C, 0x90];
        bs_custom.resize(1024, 0x90);
        fs::write(
            ga_dir.join("龍王三国志 起動ディスク.fdi"),
            make_fdi_image(&bs_custom, b"IO      SYS\x07AUTOEXECBAT\x20"),
        )
        .unwrap();
        let mut hdi_no_auto = vec![0u8; 16384];
        hdi_no_auto[8..12].copy_from_slice(&4096u32.to_le_bytes());
        hdi_no_auto[8192..8192 + 12].copy_from_slice(b"IO      SYS\x07");
        fs::write(ga_dir.join("龍王三国志.hdi"), hdi_no_auto).unwrap();

        // Game B: Non-bootable HDD (no IO.SYS in dir, has "NO SYSTEM FILES")
        let gb_dir = root.join("る").join("Ruri");
        fs::create_dir_all(&gb_dir).unwrap();
        let mut hdi_nonboot = vec![0u8; 16384];
        hdi_nonboot[8..12].copy_from_slice(&4096u32.to_le_bytes());
        hdi_nonboot[4096..4096 + 37].copy_from_slice(b"IO      SYSMSDOS   SYSNO SYSTEM FILES");
        fs::write(gb_dir.join("瑠璃色の雪.hdi"), hdi_nonboot).unwrap();

        let mut games = scan_games_directory(root, &dos_hdd.to_string_lossy()).unwrap();
        assert_eq!(games.len(), 2);

        let mut cfg = Pc98Config {
            dos_hdd_path: dos_hdd.to_string_lossy().to_string(),
            ..Default::default()
        };

        // Game A -> FloppyBootWithGameHdd (should NOT defer FDD boot!)
        assert_eq!(games[0].title, "Ryuou");
        assert_eq!(games[0].boot_mode, Pc98BootMode::FloppyBootWithGameHdd);
        apply_game_to_config(&mut games[0], &mut cfg).unwrap();
        assert!(cfg.hdd1_path.ends_with("龍王三国志.hdi"));
        assert!(cfg.fdd1_path.ends_with("龍王三国志 起動ディスク.fdi"));
        assert!(!should_defer_fdd_boot(&cfg));

        // Game B -> DosHddWithGameHdd (HDD1 = Master_MSDOS62.hdi, HDD2 = 瑠璃色の雪.hdi)
        assert_eq!(games[1].title, "Ruri");
        assert_eq!(games[1].boot_mode, Pc98BootMode::DosHddWithGameHdd);
        apply_game_to_config(&mut games[1], &mut cfg).unwrap();
        assert_eq!(cfg.hdd1_path, dos_hdd.to_string_lossy());
        assert!(cfg.hdd2_path.ends_with("瑠璃色の雪.hdi"));
        assert!(cfg.fdd1_path.is_empty());
    }

    #[test]
    fn test_hd_boot_utility_disk_sorted_after_game_disks() {
        let mut disks = vec![
            PathBuf::from("エアーマネジメントⅡ_HD起動.fdi"),
            PathBuf::from("エアーマネジメントⅡ_C.fdi"),
            PathBuf::from("エアーマネジメントⅡ_B.fdi"),
            PathBuf::from("エアーマネジメントⅡ_A.fdi"),
        ];
        order_floppies_and_check_bootable(&mut disks);
        let names: Vec<&str> = disks
            .iter()
            .filter_map(|p| p.file_name().and_then(|n| n.to_str()))
            .collect();
        assert_eq!(
            names,
            vec![
                "エアーマネジメントⅡ_A.fdi",
                "エアーマネジメントⅡ_B.fdi",
                "エアーマネジメントⅡ_C.fdi",
                "エアーマネジメントⅡ_HD起動.fdi",
            ]
        );
    }

    #[test]
    fn test_generic_dos_boot_floppy_ignored_when_hdd_has_autoexec() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dos_hdd = root.join("Master_MSDOS62.hdi");
        fs::write(&dos_hdd, vec![0u8; 16384]).unwrap();

        let eve_dir = root.join("い").join("EVE burst error");
        fs::create_dir_all(&eve_dir).unwrap();

        // Bootable DOS floppy WITHOUT AUTOEXEC.BAT (DOS62.FDI)
        let mut bs_dos = vec![0xEBu8, 0x1C, 0x90];
        bs_dos.resize(1024, 0x90);
        fs::write(
            eve_dir.join("DOS62.FDI"),
            make_fdi_image(&bs_dos, b"IO      SYS\x07\x00\x00\x00\x00MSDOS   SYS\x07"),
        )
        .unwrap();

        // Self-bootable EVE.hdi WITH AUTOEXEC.BAT and EVE.BAT in root dir
        let mut hdi = vec![0u8; 16384];
        hdi[8..12].copy_from_slice(&4096u32.to_le_bytes());
        let mut root_ent = vec![0u8; 32 * 4];
        root_ent[0..12].copy_from_slice(b"IO      SYS\x27");
        root_ent[32..44].copy_from_slice(b"MSDOS   SYS\x27");
        root_ent[64..76].copy_from_slice(b"AUTOEXECBAT\x20");
        root_ent[96..108].copy_from_slice(b"EVE     BAT\x20");
        hdi[8192..8192 + root_ent.len()].copy_from_slice(&root_ent);
        fs::write(eve_dir.join("EVE.hdi"), hdi).unwrap();

        let mut games = scan_games_directory(root, &dos_hdd.to_string_lossy()).unwrap();
        assert_eq!(games.len(), 1);
        assert_eq!(games[0].boot_mode, Pc98BootMode::SelfBootHdd);

        let mut cfg = Pc98Config {
            dos_hdd_path: dos_hdd.to_string_lossy().to_string(),
            ..Default::default()
        };
        apply_game_to_config(&mut games[0], &mut cfg).unwrap();
        assert!(cfg.hdd1_path.ends_with("EVE.hdi"));
        assert!(cfg.fdd1_path.is_empty());
        assert_eq!(detect_startup_command(&cfg).as_deref(), Some("eve\n"));
    }

    #[test]
    fn test_inspect_floppy_image_and_metadata_cache_persistence() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cache_file = root.join("pc98_library_cache.json");
        let game_dir = root.join("TestGame");
        fs::create_dir_all(&game_dir).unwrap();

        let mut bs_boot = vec![0xEBu8, 0x1C, 0x90];
        bs_boot.resize(1024, 0x90);
        let disk_path = game_dir.join("boot_disk.fdi");
        fs::write(
            &disk_path,
            make_fdi_image(&bs_boot, b"IO      SYS\x07\x00\x00\x00\x00AUTOEXECBAT\x20"),
        )
        .unwrap();

        assert_eq!(
            inspect_floppy_image(&disk_path),
            (
                is_floppy_self_bootable(&disk_path),
                floppy_has_autoexec(&disk_path)
            )
        );
        assert_eq!(inspect_floppy_image(&disk_path), (true, true));

        let mut cache = Pc98DiskMetadataCache::new();
        let games1 = scan_games_directory_with_cache(root, "", &mut cache).unwrap();
        assert_eq!(games1.len(), 1);
        assert_eq!(games1[0].boot_mode, Pc98BootMode::SelfBootFloppy);
        assert!(cache.dirty);
        cache.save_to_file(&cache_file).unwrap();
        assert!(!cache.dirty);

        // Reload cache from disk and rescan unchanged files: zero cache misses (dirty stays false)
        let mut reloaded = Pc98DiskMetadataCache::load_from_file(&cache_file);
        assert!(!reloaded.dirty);
        let games2 = scan_games_directory_with_cache(root, "", &mut reloaded).unwrap();
        assert_eq!(games2, games1);
        assert!(!reloaded.dirty);

        // Mutate file size + contents to a non-bootable stub -> cache entry invalidates and re-reads
        let mut bs_nonboot = vec![0xEBu8, 0xFE];
        bs_nonboot.resize(1024, 0);
        let mut mutated = make_fdi_image(&bs_nonboot, b"GAME    EXE\x20");
        mutated.extend_from_slice(&[0u8; 512]);
        fs::write(&disk_path, mutated).unwrap();

        let games3 = scan_games_directory_with_cache(root, "", &mut reloaded).unwrap();
        assert_eq!(games3[0].boot_mode, Pc98BootMode::DosHddWithFloppy);
        assert!(reloaded.dirty);
    }
}
