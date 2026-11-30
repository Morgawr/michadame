use anyhow::{Context, Result};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::process::Command;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

const WRAPPER_MARKER: &str = "# MICHADAME_WRAPPER_V1";
const WRAPPER_SESSION_PREFIX: &str = "# MICHADAME_SESSION=";
const WRAPPER_DIGEST_PREFIX: &str = "# MICHADAME_REAL_DIGEST=";
const WRAPPER_META_FILENAME: &str = ".steam-launch-wrapper.michadame";
const WRAPPER_TMP_FILENAME: &str = ".steam-launch-wrapper.michadame.tmp";

static NEXT_WRAPPER_SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, PartialEq, Eq)]
struct WrapperOwnershipMeta {
    session_id: String,
    real_digest: String,
}

pub fn next_wrapper_session_id(pid: u32) -> String {
    let seq = NEXT_WRAPPER_SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{pid}-{nanos}-{seq}")
}

fn compute_content_digest(bytes: &[u8]) -> String {
    const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x00000100000001b3;
    let mut hash = FNV_OFFSET_BASIS;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    format!("{}:{hash:016x}", bytes.len())
}

fn compute_file_digest(path: &Path) -> Result<String> {
    let bytes =
        fs::read(path).with_context(|| format!("Failed to read {} for digest", path.display()))?;
    Ok(compute_content_digest(&bytes))
}

fn has_michadame_wrapper_marker(content: &str) -> bool {
    content.lines().any(|line| line.trim() == WRAPPER_MARKER)
}

fn parse_wrapper_metadata(content: &str) -> Option<WrapperOwnershipMeta> {
    let mut has_marker = false;
    let mut session_id = None;
    let mut real_digest = None;
    for line in content.lines().take(16) {
        let trimmed = line.trim();
        if trimmed == WRAPPER_MARKER {
            has_marker = true;
        } else if let Some(rest) = trimmed.strip_prefix(WRAPPER_SESSION_PREFIX) {
            if !rest.is_empty() {
                session_id = Some(rest.to_string());
            }
        } else if let Some(rest) = trimmed.strip_prefix(WRAPPER_DIGEST_PREFIX) {
            if !rest.is_empty() {
                real_digest = Some(rest.to_string());
            }
        }
    }
    if !has_marker {
        return None;
    }
    Some(WrapperOwnershipMeta {
        session_id: session_id?,
        real_digest: real_digest?,
    })
}

fn format_wrapper_metadata(meta: &WrapperOwnershipMeta) -> String {
    format!(
        "{WRAPPER_MARKER}\n{WRAPPER_SESSION_PREFIX}{}\n{WRAPPER_DIGEST_PREFIX}{}\n",
        meta.session_id, meta.real_digest
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SteamGame {
    pub appid: String,
    pub name: String,
    pub is_non_steam: bool,
}

pub fn non_steam_game_id(shortcut_appid: u32) -> u64 {
    (u64::from(shortcut_appid) << 32) | 0x0200_0000
}

fn target_game_id_for_appid(appid: &str, is_non_steam: bool) -> String {
    if is_non_steam {
        if let Ok(short_id) = appid.parse::<u32>() {
            return non_steam_game_id(short_id).to_string();
        }
    }
    appid.to_string()
}

impl SteamGame {
    pub fn launch_game_id(&self) -> String {
        target_game_id_for_appid(&self.appid, self.is_non_steam)
    }

    pub fn steam_launch_args(&self) -> Vec<String> {
        if self.is_non_steam {
            vec![format!("steam://rungameid/{}", self.launch_game_id())]
        } else {
            vec!["-applaunch".to_string(), self.appid.clone()]
        }
    }
}

pub fn default_launcher_script_path() -> String {
    if let Ok(home) = std::env::var("HOME") {
        let home_script = PathBuf::from(home).join("bin/michadame-gamescope-steam.sh");
        if home_script.is_file() {
            return home_script.to_string_lossy().to_string();
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let repo_script = cwd.join("scripts/michadame-gamescope-steam.sh");
        if repo_script.is_file() {
            return repo_script.to_string_lossy().to_string();
        }
    }
    String::new()
}

pub fn find_steam_roots() -> Vec<PathBuf> {
    let Ok(home) = std::env::var("HOME") else {
        return Vec::new();
    };
    let home_path = PathBuf::from(home);
    let candidates = [
        home_path.join(".local/share/Steam"),
        home_path.join(".steam/steam"),
        home_path.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"),
    ];
    let mut roots = Vec::new();
    let mut seen_canonical = Vec::new();
    for cand in candidates {
        if cand.is_dir() {
            let canon = cand.canonicalize().unwrap_or_else(|_| cand.clone());
            if !seen_canonical.contains(&canon) {
                seen_canonical.push(canon);
                roots.push(cand);
            }
        }
    }
    roots
}

pub fn is_filtered_steam_tool(appid: &str, name: &str) -> bool {
    if appid == "228980" {
        return true;
    }
    let trimmed = name.trim();
    trimmed.starts_with("Proton ")
        || trimmed.starts_with("Proton -")
        || trimmed.starts_with("Steam Linux Runtime")
        || trimmed.eq_ignore_ascii_case("Steamworks Common Redistributables")
}

pub fn is_steam_game_app_type(app_type: &str) -> bool {
    matches!(
        app_type.trim().to_ascii_lowercase().as_str(),
        "game" | "demo" | "beta" | "mod"
    )
}

const APPINFO_MAGIC_V39: u32 = 0x0756_4427;
const APPINFO_MAGIC_V40: u32 = 0x0756_4428;
const APPINFO_MAGIC_V41: u32 = 0x0756_4429;
const APPINFO_MAGIC_V42: u32 = 0x0756_442A;
const MAX_BVDF_DEPTH: usize = 64;

fn read_u32_le(data: &[u8], offset: usize) -> Option<u32> {
    let bytes: [u8; 4] = data.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn read_i64_le(data: &[u8], offset: usize) -> Option<i64> {
    let bytes: [u8; 8] = data.get(offset..offset + 8)?.try_into().ok()?;
    Some(i64::from_le_bytes(bytes))
}

fn read_cstr<'a>(data: &'a [u8], pos: &mut usize) -> Option<&'a str> {
    let slice = data.get(*pos..)?;
    let nul = slice.iter().position(|&b| b == 0)?;
    let s = std::str::from_utf8(&slice[..nul]).ok()?;
    *pos += nul + 1;
    Some(s)
}

fn read_cstr_lossy(data: &[u8], pos: &mut usize) -> Option<String> {
    let slice = data.get(*pos..)?;
    let nul = slice.iter().position(|&b| b == 0)?;
    let s = String::from_utf8_lossy(&slice[..nul]).into_owned();
    *pos += nul + 1;
    Some(s)
}

fn read_bvdf_key<'a>(
    data: &'a [u8],
    pos: &mut usize,
    strings: Option<&[&'a str]>,
) -> Option<&'a str> {
    if let Some(table) = strings {
        let idx = read_u32_le(data, *pos)? as usize;
        *pos += 4;
        table.get(idx).copied()
    } else {
        read_cstr(data, pos)
    }
}

fn skip_bvdf_value(
    data: &[u8],
    pos: &mut usize,
    tag: u8,
    strings: Option<&[&str]>,
    depth: usize,
) -> Option<()> {
    match tag {
        0x00 => {
            if depth >= MAX_BVDF_DEPTH {
                return None;
            }
            skip_bvdf_map(data, pos, strings, depth + 1)
        }
        0x01 => {
            let slice = data.get(*pos..)?;
            let nul = slice.iter().position(|&b| b == 0)?;
            *pos += nul + 1;
            Some(())
        }
        0x02 | 0x03 | 0x04 | 0x06 => {
            if *pos + 4 > data.len() {
                return None;
            }
            *pos += 4;
            Some(())
        }
        0x05 => {
            // UTF-16LE null-terminated wide string.
            while *pos + 2 <= data.len() {
                let is_nul = data[*pos] == 0 && data[*pos + 1] == 0;
                *pos += 2;
                if is_nul {
                    return Some(());
                }
            }
            None
        }
        0x07 | 0x0A => {
            if *pos + 8 > data.len() {
                return None;
            }
            *pos += 8;
            Some(())
        }
        _ => None,
    }
}

fn skip_bvdf_map(
    data: &[u8],
    pos: &mut usize,
    strings: Option<&[&str]>,
    depth: usize,
) -> Option<()> {
    loop {
        let tag = *data.get(*pos)?;
        *pos += 1;
        if tag == 0x08 || tag == 0x0B {
            return Some(());
        }
        read_bvdf_key(data, pos, strings)?;
        skip_bvdf_value(data, pos, tag, strings, depth)?;
    }
}

fn parse_string_table<'a>(data: &'a [u8], count: usize) -> Option<Vec<&'a str>> {
    let mut strings = Vec::with_capacity(count.min(4096));
    let mut pos = 0;
    for _ in 0..count {
        let slice = data.get(pos..)?;
        let nul = slice.iter().position(|&b| b == 0)?;
        let s = std::str::from_utf8(&slice[..nul]).unwrap_or("");
        strings.push(s);
        pos += nul + 1;
    }
    Some(strings)
}

fn extract_type_from_common_map(
    data: &[u8],
    pos: &mut usize,
    strings: Option<&[&str]>,
    depth: usize,
) -> Option<Option<String>> {
    let mut found = None;
    loop {
        let tag = *data.get(*pos)?;
        *pos += 1;
        if tag == 0x08 || tag == 0x0B {
            return Some(found);
        }
        let key = read_bvdf_key(data, pos, strings)?;
        if tag == 0x01 && key.eq_ignore_ascii_case("type") {
            found = Some(read_cstr_lossy(data, pos)?);
        } else {
            skip_bvdf_value(data, pos, tag, strings, depth)?;
        }
    }
}

fn extract_appinfo_common_type(data: &[u8], strings: Option<&[&str]>) -> Option<String> {
    let mut pos = 0;
    loop {
        let tag = *data.get(pos)?;
        pos += 1;
        if tag == 0x08 || tag == 0x0B {
            return None;
        }
        let key = read_bvdf_key(data, &mut pos, strings)?;
        if tag == 0x00 && key.eq_ignore_ascii_case("appinfo") {
            loop {
                let sub_tag = *data.get(pos)?;
                pos += 1;
                if sub_tag == 0x08 || sub_tag == 0x0B {
                    return None;
                }
                let sub_key = read_bvdf_key(data, &mut pos, strings)?;
                if sub_tag == 0x00 && sub_key.eq_ignore_ascii_case("common") {
                    return extract_type_from_common_map(data, &mut pos, strings, 2)?;
                }
                skip_bvdf_value(data, &mut pos, sub_tag, strings, 2)?;
            }
        } else if tag == 0x00 && key.eq_ignore_ascii_case("common") {
            return extract_type_from_common_map(data, &mut pos, strings, 1)?;
        } else {
            skip_bvdf_value(data, &mut pos, tag, strings, 1)?;
        }
    }
}

fn parse_appinfo_v42_shard(
    data: &[u8],
    wanted_appids: &HashSet<u32>,
    out_types: &mut HashMap<u32, String>,
) {
    if data.len() < 44 || read_u32_le(data, 0) != Some(APPINFO_MAGIC_V42) {
        return;
    }
    let Some(app_count) = read_u32_le(data, 16).map(|v| v as usize) else {
        return;
    };
    let Some(table_size) = read_u32_le(data, 20).map(|v| v as usize) else {
        return;
    };
    let Some(string_count) = read_u32_le(data, 24).map(|v| v as usize) else {
        return;
    };
    let Some(string_table_size) = read_u32_le(data, 28).map(|v| v as usize) else {
        return;
    };
    let Some(kv_data_size) = read_u32_le(data, 32).map(|v| v as usize) else {
        return;
    };

    if app_count == 0 || table_size % app_count != 0 {
        return;
    }
    let entry_size = table_size / app_count;
    if entry_size < 12 {
        return;
    }

    let table_start = 44usize;
    let Some(str_start) = table_start.checked_add(table_size) else {
        return;
    };
    let Some(kv_start) = str_start.checked_add(string_table_size) else {
        return;
    };
    let Some(kv_end) = kv_start.checked_add(kv_data_size) else {
        return;
    };
    if kv_end > data.len() {
        return;
    }

    let mut matched = Vec::new();
    for i in 0..app_count {
        let entry_off = table_start + i * entry_size;
        let (Some(appid), Some(kv_off), Some(kv_len)) = (
            read_u32_le(data, entry_off),
            read_u32_le(data, entry_off + 4),
            read_u32_le(data, entry_off + 8),
        ) else {
            return;
        };
        if wanted_appids.contains(&appid) && !out_types.contains_key(&appid) {
            matched.push((appid, kv_off as usize, kv_len as usize));
        }
    }
    if matched.is_empty() {
        return;
    }

    let Some(strings) = parse_string_table(&data[str_start..kv_start], string_count) else {
        return;
    };
    let kv_data = &data[kv_start..kv_end];
    for (appid, kv_off, kv_len) in matched {
        let Some(end) = kv_off.checked_add(kv_len) else {
            continue;
        };
        let Some(entry_bytes) = kv_data.get(kv_off..end) else {
            continue;
        };
        // Each v42 KV blob begins with a 20-byte binary VDF SHA-1 hash.
        if entry_bytes.len() <= 20 {
            continue;
        }
        if let Some(app_type) = extract_appinfo_common_type(&entry_bytes[20..], Some(&strings)) {
            out_types.insert(appid, app_type);
        }
    }
}

fn parse_appinfo_monolithic(
    data: &[u8],
    wanted_appids: &HashSet<u32>,
    out_types: &mut HashMap<u32, String>,
) {
    let Some(magic) = read_u32_le(data, 0) else {
        return;
    };
    let (mut pos, entry_header_len, strings) = match magic {
        APPINFO_MAGIC_V39 => (8usize, 40usize, None),
        APPINFO_MAGIC_V40 => (8usize, 60usize, None),
        APPINFO_MAGIC_V41 => {
            let Some(table_off_i64) = read_i64_le(data, 8) else {
                return;
            };
            let Ok(table_off) = usize::try_from(table_off_i64) else {
                return;
            };
            if table_off < 16 || table_off + 4 > data.len() {
                return;
            }
            let Some(string_count) = read_u32_le(data, table_off).map(|v| v as usize) else {
                return;
            };
            let Some(table) = parse_string_table(&data[table_off + 4..], string_count) else {
                return;
            };
            (16usize, 60usize, Some(table))
        }
        _ => return,
    };

    while pos + 4 <= data.len() {
        let Some(appid) = read_u32_le(data, pos) else {
            break;
        };
        pos += 4;
        if appid == 0 {
            break;
        }
        let Some(size) = read_u32_le(data, pos).map(|v| v as usize) else {
            break;
        };
        pos += 4;
        let Some(entry_end) = pos.checked_add(size) else {
            break;
        };
        if entry_end > data.len() {
            break;
        }
        if wanted_appids.contains(&appid)
            && !out_types.contains_key(&appid)
            && size > entry_header_len
        {
            let payload = &data[pos + entry_header_len..entry_end];
            if let Some(app_type) = extract_appinfo_common_type(payload, strings.as_deref()) {
                out_types.insert(appid, app_type);
            }
        }
        pos = entry_end;
    }
}

fn load_steam_app_types(roots: &[PathBuf], wanted_appids: &HashSet<u32>) -> HashMap<u32, String> {
    let mut types = HashMap::new();
    if wanted_appids.is_empty() {
        return types;
    }

    for root in roots {
        if types.len() == wanted_appids.len() {
            break;
        }

        // Steam v42+ sharded appinfo cache (`appcache/appinfo/appinfo_*.vdf`).
        let shard_dir = root.join("appcache/appinfo");
        if let Ok(entries) = fs::read_dir(&shard_dir) {
            let mut shard_paths: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("appinfo_") && n.ends_with(".vdf"))
                })
                .collect();
            shard_paths.sort();
            for shard_path in shard_paths {
                if types.len() == wanted_appids.len() {
                    break;
                }
                if let Ok(bytes) = fs::read(&shard_path) {
                    parse_appinfo_v42_shard(&bytes, wanted_appids, &mut types);
                }
            }
        }

        if types.len() == wanted_appids.len() {
            break;
        }

        // Legacy monolithic appinfo cache (`appcache/appinfo.vdf`, v39-v41).
        let monolithic_path = root.join("appcache/appinfo.vdf");
        if let Ok(bytes) = fs::read(&monolithic_path) {
            parse_appinfo_monolithic(&bytes, wanted_appids, &mut types);
        }
    }

    types
}

fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

pub fn compute_shortcut_appid(exe: &str, app_name: &str) -> u32 {
    let mut input = Vec::with_capacity(exe.len() + app_name.len());
    input.extend_from_slice(exe.as_bytes());
    input.extend_from_slice(app_name.as_bytes());
    crc32_ieee(&input) | 0x8000_0000
}

fn parse_shortcut_entry(data: &[u8], pos: &mut usize) -> Option<Option<SteamGame>> {
    let mut appid: Option<u32> = None;
    let mut appname: Option<String> = None;
    let mut exe: Option<String> = None;
    let mut is_hidden: u32 = 0;

    loop {
        let tag = *data.get(*pos)?;
        *pos += 1;
        if tag == 0x08 || tag == 0x0B {
            break;
        }
        let key = read_cstr(data, pos)?;
        if tag == 0x02 && key.eq_ignore_ascii_case("appid") {
            appid = Some(read_u32_le(data, *pos)?);
            *pos += 4;
        } else if tag == 0x01 && key.eq_ignore_ascii_case("appname") {
            appname = Some(read_cstr_lossy(data, pos)?);
        } else if tag == 0x01 && key.eq_ignore_ascii_case("exe") {
            exe = Some(read_cstr_lossy(data, pos)?);
        } else if tag == 0x02 && key.eq_ignore_ascii_case("ishidden") {
            is_hidden = read_u32_le(data, *pos)?;
            *pos += 4;
        } else {
            skip_bvdf_value(data, pos, tag, None, 2)?;
        }
    }

    if is_hidden != 0 {
        return Some(None);
    }
    let name = appname.unwrap_or_default().trim().to_string();
    if name.is_empty() {
        return Some(None);
    }
    let shortcut_appid = match appid {
        Some(id) if id != 0 => id,
        _ => {
            let exe_str = exe.as_deref().unwrap_or("");
            if exe_str.is_empty() {
                return Some(None);
            }
            compute_shortcut_appid(exe_str, &name)
        }
    };
    Some(Some(SteamGame {
        appid: shortcut_appid.to_string(),
        name,
        is_non_steam: true,
    }))
}

pub fn parse_shortcuts_vdf(data: &[u8]) -> Vec<SteamGame> {
    let mut games = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let tag = data[pos];
        pos += 1;
        if tag == 0x08 || tag == 0x0B {
            break;
        }
        let Some(key) = read_cstr(data, &mut pos) else {
            break;
        };
        if tag == 0x00 && key.eq_ignore_ascii_case("shortcuts") {
            while pos < data.len() {
                let entry_tag = data[pos];
                pos += 1;
                if entry_tag == 0x08 || entry_tag == 0x0B {
                    break;
                }
                if read_cstr(data, &mut pos).is_none() {
                    return games;
                }
                if entry_tag == 0x00 {
                    match parse_shortcut_entry(data, &mut pos) {
                        Some(Some(game)) => games.push(game),
                        Some(None) => {}
                        None => return games,
                    }
                } else if skip_bvdf_value(data, &mut pos, entry_tag, None, 1).is_none() {
                    return games;
                }
            }
            break;
        } else if skip_bvdf_value(data, &mut pos, tag, None, 1).is_none() {
            break;
        }
    }
    games
}

fn parse_vdf_single_token(line: &str) -> Option<String> {
    let mut chars = line.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        if ch == '"' {
            chars.next();
            let mut val = String::new();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    if let Some(escaped) = chars.next() {
                        val.push(escaped);
                    }
                } else if c == '"' {
                    break;
                } else {
                    val.push(c);
                }
            }
            // Reject lines that have a second token (KV lines).
            if chars.any(|c| !c.is_whitespace()) {
                return None;
            }
            return Some(val);
        }
        return None;
    }
    None
}

fn parse_loginusers_active_account_id(content: &str) -> Option<u32> {
    const STEAMID64_BASE: u64 = 76_561_197_960_265_728;
    let mut depth: usize = 0;
    let mut pending_key: Option<String> = None;
    let mut current_account: Option<u32> = None;
    let mut most_recent = false;
    let mut auto_login = false;
    let mut timestamp: u64 = 0;
    let mut best: Option<((bool, bool, u64), u32)> = None;

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed == "{" {
            depth += 1;
            if depth == 2 {
                current_account = pending_key
                    .as_deref()
                    .and_then(|k| k.parse::<u64>().ok())
                    .filter(|&id| id >= STEAMID64_BASE)
                    .map(|id| (id - STEAMID64_BASE) as u32);
                most_recent = false;
                auto_login = false;
                timestamp = 0;
            }
            pending_key = None;
            continue;
        }
        if trimmed == "}" {
            if depth == 2 {
                if let Some(acct) = current_account.take() {
                    let score = (most_recent, auto_login, timestamp);
                    if best.is_none_or(|(best_score, _)| score > best_score) {
                        best = Some((score, acct));
                    }
                }
            }
            depth = depth.saturating_sub(1);
            pending_key = None;
            continue;
        }
        if depth == 2 {
            if let Some((k, v)) = parse_vdf_kv_line(trimmed) {
                if k.eq_ignore_ascii_case("MostRecent") {
                    most_recent = v.trim() == "1";
                } else if k.eq_ignore_ascii_case("AutoLogin") {
                    auto_login = v.trim() == "1";
                } else if k.eq_ignore_ascii_case("timestamp") {
                    timestamp = v.trim().parse::<u64>().unwrap_or(0);
                }
            }
        } else if let Some(tok) = parse_vdf_single_token(trimmed) {
            pending_key = Some(tok);
        }
    }

    best.map(|(_, acct)| acct)
}

fn find_shortcuts_vdf_paths(root: &Path) -> Vec<PathBuf> {
    let userdata_dir = root.join("userdata");
    let Ok(entries) = fs::read_dir(&userdata_dir) else {
        return Vec::new();
    };

    let mut by_uid: Vec<(u32, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(uid) = name
            .to_str()
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|&id| id != 0)
        else {
            continue;
        };
        let shortcuts_path = entry.path().join("config/shortcuts.vdf");
        if shortcuts_path.is_file() {
            by_uid.push((uid, shortcuts_path));
        }
    }
    by_uid.sort_by_key(|(uid, _)| *uid);

    if by_uid.len() > 1 {
        let loginusers_path = root.join("config/loginusers.vdf");
        if let Ok(content) = fs::read_to_string(&loginusers_path) {
            if let Some(active_uid) = parse_loginusers_active_account_id(&content) {
                if let Some((_, active_path)) = by_uid.iter().find(|(uid, _)| *uid == active_uid) {
                    return vec![active_path.clone()];
                }
            }
        }
    }

    by_uid.into_iter().map(|(_, p)| p).collect()
}

pub fn parse_vdf_kv_line(line: &str) -> Option<(String, String)> {
    let mut chars = line.chars().peekable();
    let mut tokens = Vec::with_capacity(2);

    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        if ch == '"' {
            chars.next();
            let mut val = String::new();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    if let Some(escaped) = chars.next() {
                        val.push(escaped);
                    }
                } else if c == '"' {
                    break;
                } else {
                    val.push(c);
                }
            }
            tokens.push(val);
            if tokens.len() == 2 {
                return Some((tokens.remove(0), tokens.remove(0)));
            }
        } else {
            break;
        }
    }
    None
}

pub fn parse_library_folders_vdf(content: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in content.lines() {
        if let Some((k, v)) = parse_vdf_kv_line(line) {
            if k.eq_ignore_ascii_case("path") && !v.trim().is_empty() {
                paths.push(PathBuf::from(v));
            }
        }
    }
    paths
}

pub fn parse_appmanifest_acf(content: &str) -> Option<SteamGame> {
    let mut appid = None;
    let mut name = None;
    for line in content.lines() {
        if let Some((k, v)) = parse_vdf_kv_line(line) {
            if k.eq_ignore_ascii_case("appid") {
                appid = Some(v);
            } else if k.eq_ignore_ascii_case("name") {
                name = Some(v);
            }
        }
    }
    let appid = appid?.trim().to_string();
    let name = name?.trim().to_string();
    if appid.is_empty() || name.is_empty() || is_filtered_steam_tool(&appid, &name) {
        return None;
    }
    Some(SteamGame {
        appid,
        name,
        is_non_steam: false,
    })
}

pub fn scan_steam_games() -> Vec<SteamGame> {
    let roots = find_steam_roots();
    let mut games = scan_steam_games_from_roots(&roots);
    // When Michadame itself is launched through Steam (e.g. as a non-Steam shortcut on Steam Deck),
    // exclude our own shortcut so we don't offer to launch ourselves recursively.
    if let Ok(self_appid) = std::env::var("SteamAppId") {
        let self_appid = self_appid.trim();
        if !self_appid.is_empty() && self_appid != "0" {
            games.retain(|g| !(g.is_non_steam && g.appid == self_appid));
        }
    }
    games
}

pub fn scan_steam_games_from_roots(roots: &[PathBuf]) -> Vec<SteamGame> {
    let mut steam_candidates: BTreeMap<String, SteamGame> = BTreeMap::new();
    let mut library_dirs = Vec::new();

    for root in roots {
        if !library_dirs.contains(root) {
            library_dirs.push(root.clone());
        }
        let vdf_path = root.join("steamapps/libraryfolders.vdf");
        if let Ok(content) = fs::read_to_string(&vdf_path) {
            for lib_path in parse_library_folders_vdf(&content) {
                if !library_dirs.contains(&lib_path) {
                    library_dirs.push(lib_path);
                }
            }
        }
    }

    for lib_dir in &library_dirs {
        let steamapps = lib_dir.join("steamapps");
        let Ok(entries) = fs::read_dir(&steamapps) else {
            continue;
        };
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let name_str = file_name.to_string_lossy();
            if name_str.starts_with("appmanifest_") && name_str.ends_with(".acf") {
                if let Ok(content) = fs::read_to_string(entry.path()) {
                    if let Some(game) = parse_appmanifest_acf(&content) {
                        steam_candidates.entry(game.appid.clone()).or_insert(game);
                    }
                }
            }
        }
    }

    let wanted_appids: HashSet<u32> = steam_candidates
        .keys()
        .filter_map(|id| id.parse::<u32>().ok())
        .collect();
    let app_types = load_steam_app_types(roots, &wanted_appids);

    let mut by_appid: BTreeMap<String, SteamGame> = BTreeMap::new();
    for (appid, game) in steam_candidates {
        let is_game = appid
            .parse::<u32>()
            .ok()
            .and_then(|id| app_types.get(&id))
            .map(|t| is_steam_game_app_type(t))
            .unwrap_or(true);
        if is_game {
            by_appid.insert(appid, game);
        }
    }

    for root in roots {
        for shortcuts_path in find_shortcuts_vdf_paths(root) {
            if let Ok(bytes) = fs::read(&shortcuts_path) {
                for shortcut in parse_shortcuts_vdf(&bytes) {
                    by_appid.entry(shortcut.appid.clone()).or_insert(shortcut);
                }
            }
        }
    }

    let mut games: Vec<SteamGame> = by_appid.into_values().collect();
    games.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.appid.cmp(&b.appid))
    });
    games
}

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn build_ephemeral_wrapper_script(
    steam_root: &Path,
    appid: &str,
    launcher_script: &Path,
    michadame_pid: u32,
) -> String {
    let session_id = next_wrapper_session_id(michadame_pid);
    build_ephemeral_wrapper_script_with_session(
        steam_root,
        appid,
        launcher_script,
        michadame_pid,
        &session_id,
        "0:0000000000000000",
    )
}

pub fn build_ephemeral_wrapper_script_with_session(
    steam_root: &Path,
    appid: &str,
    launcher_script: &Path,
    michadame_pid: u32,
    session_id: &str,
    real_digest: &str,
) -> String {
    let is_non_steam = appid.parse::<u32>().is_ok_and(|id| id >= 0x8000_0000);
    let target_gameid = target_game_id_for_appid(appid, is_non_steam);
    build_wrapper(
        steam_root,
        appid,
        &target_gameid,
        launcher_script,
        michadame_pid,
        session_id,
        real_digest,
        false,
    )
}

fn build_wrapper(
    steam_root: &Path,
    appid: &str,
    target_gameid: &str,
    launcher_script: &Path,
    michadame_pid: u32,
    session_id: &str,
    real_digest: &str,
    deck: bool,
) -> String {
    if deck {
        return include_str!("../../scripts/michadame-steam-deck-wrapper.sh")
            .replace("@SESSION_HEADER@", &session_id.replace(['\n', '\r'], ""))
            .replace("@DIGEST_HEADER@", &real_digest.replace(['\n', '\r'], ""))
            .replace(
                "@STEAM_ROOT@",
                &shell_single_quote(&steam_root.to_string_lossy()),
            )
            .replace("@APPID@", &shell_single_quote(appid))
            .replace("@GAMEID@", &shell_single_quote(target_gameid))
            .replace("@PID@", &michadame_pid.to_string())
            .replace("@SESSION@", &shell_single_quote(session_id))
            .replace(
                "@LAUNCHER@",
                &shell_single_quote(&launcher_script.to_string_lossy()),
            )
            .replace(
                "@FLOCK@",
                &shell_single_quote(&crate::portable::helper_path("flock").to_string_lossy()),
            );
    }
    let nesting_guard = if deck {
        "[ \"${PULSE_SINK:-}\" = \"michadame_gamescope\" ]"
    } else {
        "[ -n \"${GAMESCOPE_WAYLAND_DISPLAY:-}\" ] || [ \"${PULSE_SINK:-}\" = \"michadame_gamescope\" ]"
    };
    let clean_session: String = session_id
        .chars()
        .filter(|&c| c != '\n' && c != '\r')
        .collect();
    let clean_digest: String = real_digest
        .chars()
        .filter(|&c| c != '\n' && c != '\r')
        .collect();
    let quoted_root = shell_single_quote(&steam_root.to_string_lossy());
    let quoted_target = shell_single_quote(&format!("AppId={appid}"));
    let quoted_appid_num = shell_single_quote(appid);
    let quoted_gameid = shell_single_quote(target_gameid);
    let quoted_launcher = shell_single_quote(&launcher_script.to_string_lossy());
    let quoted_session = shell_single_quote(&clean_session);

    format!(
        "#!/bin/sh\n\
{WRAPPER_MARKER}\n\
{WRAPPER_SESSION_PREFIX}{clean_session}\n\
{WRAPPER_DIGEST_PREFIX}{clean_digest}\n\
{{\n\
    SELF=\"$0\"\n\
    REAL=\"${{SELF}}.real\"\n\
    STEAM_ROOT={quoted_root}\n\
    TARGET_APPID={quoted_target}\n\
    TARGET_APPID_NUM={quoted_appid_num}\n\
    TARGET_GAMEID={quoted_gameid}\n\
    MICHADAME_PID=\"{michadame_pid}\"\n\
    MICHADAME_SESSION={quoted_session}\n\
    LAUNCHER_SCRIPT={quoted_launcher}\n\
\n\
    restore_all() {{\n\
        for dir in \"$STEAM_ROOT/steamrt64\" \"$STEAM_ROOT/ubuntu12_32\"; do\n\
            if [ -f \"$dir/steam-launch-wrapper.real\" ] && [ -f \"$dir/steam-launch-wrapper\" ]; then\n\
                if grep -Fxq '{WRAPPER_MARKER}' \"$dir/steam-launch-wrapper\" 2>/dev/null && \\\n\
                   grep -Fxq \"{WRAPPER_SESSION_PREFIX}$MICHADAME_SESSION\" \"$dir/steam-launch-wrapper\" 2>/dev/null; then\n\
                    mv -f \"$dir/steam-launch-wrapper.real\" \"$dir/steam-launch-wrapper\" 2>/dev/null || true\n\
                    rm -f \"$dir/{WRAPPER_META_FILENAME}\" 2>/dev/null || true\n\
                fi\n\
            fi\n\
        done\n\
    }}\n\
\n\
    if ! kill -0 \"$MICHADAME_PID\" 2>/dev/null; then\n\
        restore_all\n\
        if [ -x \"$REAL\" ]; then\n\
            exec \"$REAL\" \"$@\"\n\
        fi\n\
        exec \"$SELF\" \"$@\"\n\
    fi\n\
\n\
    is_target=0\n\
    explicit_appid=0\n\
    is_install=0\n\
    for arg in \"$@\"; do\n\
        case \"$arg\" in\n\
            AppId=*) explicit_appid=1; [ \"$arg\" != \"$TARGET_APPID\" ] || is_target=1 ;;\n\
            Install=1) is_install=1 ;;\n\
        esac\n\
    done\n\
    if [ \"$explicit_appid\" = \"0\" ] && {{ [ \"${{SteamAppId:-}}\" = \"$TARGET_APPID_NUM\" ] || [ \"${{SteamGameId:-}}\" = \"$TARGET_APPID_NUM\" ] || [ \"${{SteamGameId:-}}\" = \"$TARGET_GAMEID\" ]; }}; then\n\
        is_target=1\n\
    fi\n\
\n\
    if [ \"$is_install\" = \"1\" ]; then\n\
        if [ -x \"$REAL\" ]; then\n\
            exec \"$REAL\" \"$@\"\n\
        fi\n\
        restore_all\n\
        exec \"$SELF\" \"$@\"\n\
    fi\n\
\n\
    restore_all\n\
\n\
    if {nesting_guard}; then\n\
        exec \"$SELF\" \"$@\"\n\
    fi\n\
\n\
    if [ \"$is_target\" = \"1\" ] && [ -x \"$LAUNCHER_SCRIPT\" ]; then\n\
        exec \"$LAUNCHER_SCRIPT\" \"$SELF\" \"$@\"\n\
    fi\n\
\n\
    exec \"$SELF\" \"$@\"\n\
}}\n"
    )
}

pub fn restore_steam_launch_wrappers() {
    let roots = find_steam_roots();
    restore_steam_launch_wrappers_in_roots(&roots);
}

pub fn restore_steam_launch_wrappers_in_roots(roots: &[PathBuf]) {
    restore_steam_launch_wrappers_for_session(roots, None);
}

pub fn restore_steam_launch_wrappers_for_session(
    roots: &[PathBuf],
    expected_session: Option<&str>,
) {
    for root in roots {
        for sub in ["steamrt64", "ubuntu12_32"] {
            let dir = root.join(sub);
            let wrapper = dir.join("steam-launch-wrapper");
            let real = dir.join("steam-launch-wrapper.real");
            let meta_path = dir.join(WRAPPER_META_FILENAME);
            let tmp_path = dir.join(WRAPPER_TMP_FILENAME);

            if expected_session.is_none() && tmp_path.is_file() {
                let _ = fs::remove_file(&tmp_path);
            }

            if !real.is_file() {
                if meta_path.is_file() {
                    let should_remove = match expected_session {
                        None => true,
                        Some(req_session) => fs::read(&meta_path)
                            .ok()
                            .and_then(|b| parse_wrapper_metadata(&String::from_utf8_lossy(&b)))
                            .is_some_and(|m| m.session_id == req_session),
                    };
                    if should_remove {
                        let _ = fs::remove_file(&meta_path);
                    }
                }
                continue;
            }

            let meta_file_meta = fs::read(&meta_path)
                .ok()
                .and_then(|b| parse_wrapper_metadata(&String::from_utf8_lossy(&b)));
            let wrapper_bytes = fs::read(&wrapper).ok();
            let wrapper_meta = wrapper_bytes
                .as_deref()
                .and_then(|b| parse_wrapper_metadata(&String::from_utf8_lossy(b)));
            let wrapper_has_marker = wrapper_bytes
                .as_deref()
                .is_some_and(|b| has_michadame_wrapper_marker(&String::from_utf8_lossy(b)));

            if let Some(w_meta) = wrapper_meta {
                if let Some(req_session) = expected_session {
                    if w_meta.session_id != req_session {
                        continue;
                    }
                }
                if let Some(ref m_meta) = meta_file_meta {
                    if m_meta.session_id != w_meta.session_id
                        || m_meta.real_digest != w_meta.real_digest
                    {
                        tracing::warn!(
                            "Refusing to restore {}: wrapper header and companion metadata disagree",
                            wrapper.display()
                        );
                        continue;
                    }
                }
                let Ok(actual_real_digest) = compute_file_digest(&real) else {
                    tracing::warn!(
                        "Refusing to restore {}: failed to digest {}",
                        wrapper.display(),
                        real.display()
                    );
                    continue;
                };
                if actual_real_digest != w_meta.real_digest {
                    tracing::warn!(
                        "Refusing to restore {}: {} digest mismatch (expected {}, got {})",
                        wrapper.display(),
                        real.display(),
                        w_meta.real_digest,
                        actual_real_digest
                    );
                    continue;
                }

                if let Err(e) = fs::rename(&real, &wrapper) {
                    tracing::warn!(
                        "Failed to restore {} -> {}: {e}",
                        real.display(),
                        wrapper.display()
                    );
                } else {
                    let _ = fs::remove_file(&meta_path);
                    tracing::info!("Restored original {}", wrapper.display());
                }
            } else if !wrapper_has_marker {
                let Some(m_meta) = meta_file_meta else {
                    // No Michadame marker in wrapper and no Michadame companion metadata:
                    // `.real` is an unowned file created outside Michadame. Leave untouched.
                    continue;
                };
                if let Some(req_session) = expected_session {
                    if m_meta.session_id != req_session {
                        continue;
                    }
                }
                let Ok(actual_real_digest) = compute_file_digest(&real) else {
                    continue;
                };
                if actual_real_digest != m_meta.real_digest {
                    continue;
                }

                if wrapper_bytes.is_some() {
                    // Steam (or another external update) replaced `steam-launch-wrapper`
                    // with a new non-wrapper file while Michadame was armed. Preserve the
                    // updated file and remove our obsolete `.real` backup and metadata.
                    let _ = fs::remove_file(&real);
                    let _ = fs::remove_file(&meta_path);
                    tracing::info!(
                        "Detected external update to {}; preserved updated file and removed obsolete backup {}",
                        wrapper.display(),
                        real.display()
                    );
                } else {
                    // `steam-launch-wrapper` is missing after an interrupted transition;
                    // restore the verified `.real` backup.
                    if fs::rename(&real, &wrapper).is_ok() {
                        let _ = fs::remove_file(&meta_path);
                        tracing::info!(
                            "Recovered missing {} from verified backup {}",
                            wrapper.display(),
                            real.display()
                        );
                    }
                }
            }
        }
    }
}

fn rollback_armed_dirs(armed_dirs: &[PathBuf]) {
    for dir in armed_dirs.iter().rev() {
        let wrapper = dir.join("steam-launch-wrapper");
        let real = dir.join("steam-launch-wrapper.real");
        let meta_path = dir.join(WRAPPER_META_FILENAME);
        let tmp_path = dir.join(WRAPPER_TMP_FILENAME);
        let _ = fs::remove_file(&tmp_path);
        if real.is_file() {
            let _ = fs::rename(&real, &wrapper);
        }
        let _ = fs::remove_file(&meta_path);
    }
}

pub fn arm_steam_launch_wrapper_in_roots(
    roots: &[PathBuf],
    appid: &str,
    launcher_script: &Path,
    michadame_pid: u32,
) -> Result<Vec<PathBuf>> {
    let session_id = next_wrapper_session_id(michadame_pid);
    arm_steam_launch_wrapper_in_roots_with_session(
        roots,
        appid,
        launcher_script,
        michadame_pid,
        &session_id,
    )
}

pub fn arm_steam_launch_wrapper_in_roots_with_session(
    roots: &[PathBuf],
    appid: &str,
    launcher_script: &Path,
    michadame_pid: u32,
    session_id: &str,
) -> Result<Vec<PathBuf>> {
    let is_non_steam = appid.parse::<u32>().is_ok_and(|id| id >= 0x8000_0000);
    let target_gameid = target_game_id_for_appid(appid, is_non_steam);
    arm_wrapper(
        roots,
        appid,
        &target_gameid,
        launcher_script,
        michadame_pid,
        session_id,
        false,
    )
}

fn arm_wrapper(
    roots: &[PathBuf],
    appid: &str,
    target_gameid: &str,
    launcher_script: &Path,
    michadame_pid: u32,
    session_id: &str,
    deck: bool,
) -> Result<Vec<PathBuf>> {
    if session_id.trim().is_empty() {
        anyhow::bail!("Wrapper session ID must not be empty");
    }

    restore_steam_launch_wrappers_in_roots(roots);

    let mut armed = Vec::new();
    let mut armed_dirs = Vec::new();

    for root in roots {
        for sub in ["steamrt64", "ubuntu12_32"] {
            let dir = root.join(sub);
            let wrapper = dir.join("steam-launch-wrapper");
            let real = dir.join("steam-launch-wrapper.real");
            let meta_path = dir.join(WRAPPER_META_FILENAME);
            let tmp_path = dir.join(WRAPPER_TMP_FILENAME);

            match fs::symlink_metadata(&real) {
                Ok(_) => {
                    rollback_armed_dirs(&armed_dirs);
                    anyhow::bail!(
                        "Refusing to arm {}: unowned or unrestorable backup {} already exists",
                        wrapper.display(),
                        real.display()
                    );
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    rollback_armed_dirs(&armed_dirs);
                    return Err(e).with_context(|| {
                        format!("Failed to inspect backup path {}", real.display())
                    });
                }
            }

            let wrapper_is_file = match fs::metadata(&wrapper) {
                Ok(m) => m.is_file(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => {
                    rollback_armed_dirs(&armed_dirs);
                    return Err(e).with_context(|| {
                        format!("Failed to inspect wrapper path {}", wrapper.display())
                    });
                }
            };

            if !wrapper_is_file {
                continue;
            }

            let step_result = (|| -> Result<()> {
                let orig_bytes = fs::read(&wrapper)
                    .with_context(|| format!("Failed to read {}", wrapper.display()))?;
                if has_michadame_wrapper_marker(&String::from_utf8_lossy(&orig_bytes)) {
                    anyhow::bail!(
                        "Refusing to arm {}: file is already a Michadame wrapper without a valid backup",
                        wrapper.display()
                    );
                }

                let real_digest = compute_content_digest(&orig_bytes);
                let meta = WrapperOwnershipMeta {
                    session_id: session_id.to_string(),
                    real_digest: real_digest.clone(),
                };
                let script_content = build_wrapper(
                    root,
                    appid,
                    target_gameid,
                    launcher_script,
                    michadame_pid,
                    session_id,
                    &real_digest,
                    deck,
                );

                fs::write(&tmp_path, script_content.as_bytes()).with_context(|| {
                    format!(
                        "Failed to write temporary wrapper to {}",
                        tmp_path.display()
                    )
                })?;
                let mut perms = fs::metadata(&tmp_path)?.permissions();
                perms.set_mode(0o755);
                fs::set_permissions(&tmp_path, perms)?;

                fs::write(&meta_path, format_wrapper_metadata(&meta).as_bytes()).with_context(
                    || {
                        format!(
                            "Failed to write wrapper metadata to {}",
                            meta_path.display()
                        )
                    },
                )?;

                fs::rename(&wrapper, &real).with_context(|| {
                    format!("Failed to move {} to {}", wrapper.display(), real.display())
                })?;

                if let Err(e) = fs::rename(&tmp_path, &wrapper) {
                    let _ = fs::rename(&real, &wrapper);
                    let _ = fs::remove_file(&meta_path);
                    let _ = fs::remove_file(&tmp_path);
                    return Err(e).with_context(|| {
                        format!(
                            "Failed to publish ephemeral wrapper to {}",
                            wrapper.display()
                        )
                    });
                }

                Ok(())
            })();

            if let Err(e) = step_result {
                let _ = fs::remove_file(&tmp_path);
                let _ = fs::remove_file(&meta_path);
                rollback_armed_dirs(&armed_dirs);
                return Err(e);
            }

            armed_dirs.push(dir);
            armed.push(wrapper);
        }
    }
    Ok(armed)
}

pub fn launch_steam_game(game: &SteamGame, launcher_script_str: &str) -> Result<()> {
    launch_game(game, launcher_script_str, false)
}

pub fn launch_steam_deck_game(game: &SteamGame, launcher_script: &str) -> Result<()> {
    launch_game(game, launcher_script, true)
}

fn launch_game(game: &SteamGame, launcher_script_str: &str, deck: bool) -> Result<()> {
    let trimmed = launcher_script_str.trim();
    if trimmed.is_empty() {
        anyhow::bail!(
            "No launcher script configured. Set the Launcher Script path in Capture & Replay settings."
        );
    }
    let launcher_path = PathBuf::from(trimmed);
    if !launcher_path.is_file() {
        anyhow::bail!(
            "Launcher script not found at '{}'. Check Capture & Replay settings.",
            launcher_path.display()
        );
    }

    let roots = find_steam_roots();
    if roots.is_empty() {
        anyhow::bail!("Could not locate local Steam installation directory.");
    }

    let pid = std::process::id();
    let session_id = next_wrapper_session_id(pid);
    let target_gameid = game.launch_game_id();
    let armed = arm_wrapper(
        &roots,
        &game.appid,
        &target_gameid,
        &launcher_path,
        pid,
        &session_id,
        deck,
    )?;
    if armed.is_empty() {
        anyhow::bail!("Could not find steam-launch-wrapper in Steam installation.");
    }

    let args = game.steam_launch_args();
    tracing::info!(
        "Launching Steam game '{}' (AppId={}) with args {:?} via wrapper {} (session={})",
        game.name,
        game.appid,
        args,
        launcher_path.display(),
        session_id
    );

    if let Err(e) = crate::portable::host_command("steam")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        restore_steam_launch_wrappers_for_session(&roots, Some(&session_id));
        anyhow::bail!("Failed to execute 'steam' command: {e}");
    }

    // Fallback cleanup thread in case Steam never invokes steam-launch-wrapper
    // (e.g. user cancels a pre-launch dialog in Steam).
    let roots_clone = roots.clone();
    let _ = std::thread::Builder::new()
        .name("steam-wrapper-restore".to_string())
        .spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(if deck { 300 } else { 30 }));
            restore_steam_launch_wrappers_for_session(&roots_clone, Some(&session_id));
        });

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deck_hook_survives_unrelated_launches_and_different_pid_namespaces() {
        let root = tempfile::tempdir().unwrap();
        for sub in ["steamrt64", "ubuntu12_32"] {
            let dir = root.path().join(sub);
            fs::create_dir(&dir).unwrap();
            let wrapper = dir.join("steam-launch-wrapper");
            fs::write(&wrapper, "#!/bin/sh\nprintf ORIGINAL_GAME\n").unwrap();
            fs::set_permissions(wrapper, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let launcher = root.path().join("launcher.sh");
        fs::write(&launcher, "#!/bin/sh\nprintf NESTED_GAME\n").unwrap();
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
        let lease =
            crate::steam_deck::launch::hold_lease(&root.path().join("viewer.lock")).unwrap();
        // This PID cannot identify the viewer; the shared lease must be used.
        arm_wrapper(
            &[root.path().to_path_buf()],
            "1234",
            "1234",
            &launcher,
            u32::MAX,
            "namespace-test",
            true,
        )
        .unwrap();
        let wrapper = root.path().join("steamrt64/steam-launch-wrapper");
        let unrelated = Command::new(&wrapper)
            .arg("AppId=9999")
            .env("SteamAppId", "1234")
            .output()
            .unwrap();
        assert!(unrelated.status.success());
        assert_eq!(unrelated.stdout, b"ORIGINAL_GAME");
        assert!(fs::read_to_string(&wrapper)
            .unwrap()
            .contains(WRAPPER_MARKER));
        let install = Command::new(&wrapper)
            .args(["AppId=1234", "Install=1"])
            .output()
            .unwrap();
        assert_eq!(install.stdout, b"ORIGINAL_GAME");
        assert!(fs::read_to_string(&wrapper)
            .unwrap()
            .contains(WRAPPER_MARKER));
        // Some Steam paths supply AppID through the environment only. An outer
        // Gamescope/null sink is expected in Game Mode and must not skip nesting.
        let target = Command::new(&wrapper)
            .arg("--")
            .env("SteamAppId", "1234")
            .env("PULSE_SINK", "michadame_gamescope")
            .env("GAMESCOPE_WAYLAND_DISPLAY", "gamescope-outer")
            .output()
            .unwrap();
        assert!(
            target.status.success(),
            "{}",
            String::from_utf8_lossy(&target.stderr)
        );
        assert_eq!(target.stdout, b"NESTED_GAME");
        for sub in ["steamrt64", "ubuntu12_32"] {
            assert!(!root
                .path()
                .join(sub)
                .join("steam-launch-wrapper.real")
                .exists());
        }
        drop(lease);
    }

    #[test]
    fn deck_wrapper_nests_under_steamos_while_desktop_wrapper_keeps_its_guard() {
        for deck in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let runtime = root.path().join("steamrt64");
            fs::create_dir(&runtime).unwrap();
            let launcher = root.path().join("launcher.sh");
            fs::write(&launcher, "#!/bin/sh\nprintf 'NESTED_GAME'\n").unwrap();
            fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();
            let wrapper = runtime.join("steam-launch-wrapper");
            let real = runtime.join("steam-launch-wrapper.real");
            fs::write(&real, "#!/bin/sh\nprintf 'ORIGINAL_GAME'\n").unwrap();
            fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(
                &wrapper,
                build_wrapper(
                    root.path(),
                    "1234",
                    "1234",
                    &launcher,
                    std::process::id(),
                    "deck-test",
                    "unused",
                    deck,
                ),
            )
            .unwrap();
            fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
            let output = Command::new(&wrapper)
                .arg("AppId=1234")
                .env("GAMESCOPE_WAYLAND_DISPLAY", "gamescope-outer")
                .env_remove("PULSE_SINK")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(
                String::from_utf8_lossy(&output.stdout),
                if deck { "NESTED_GAME" } else { "ORIGINAL_GAME" }
            );
            assert!(!real.exists());
        }
    }

    #[test]
    fn test_parse_library_folders_and_acf() {
        let vdf = r#"
"libraryfolders"
{
	"0"
	{
		"path"		"/home/user/.local/share/Steam"
		"label"		""
	}
	"1"
	{
		"path"		"/mnt/games/SteamLibrary"
	}
}
"#;
        let folders = parse_library_folders_vdf(vdf);
        assert_eq!(
            folders,
            vec![
                PathBuf::from("/home/user/.local/share/Steam"),
                PathBuf::from("/mnt/games/SteamLibrary")
            ]
        );

        let acf_game = r#"
"AppState"
{
	"appid"		"3259780"
	"Universe"		"1"
	"name"		"FINAL FANTASY RESONANCE"
	"StateFlags"		"4"
}
"#;
        let parsed = parse_appmanifest_acf(acf_game).expect("should parse valid game");
        assert_eq!(parsed.appid, "3259780");
        assert_eq!(parsed.name, "FINAL FANTASY RESONANCE");
        assert_eq!(
            parsed.steam_launch_args(),
            vec!["-applaunch".to_string(), "3259780".to_string()]
        );

        let acf_proton = r#"
"AppState"
{
	"appid"		"1493710"
	"name"		"Proton Experimental"
}
"#;
        assert!(parse_appmanifest_acf(acf_proton).is_none());

        let acf_slr = r#"
"AppState"
{
	"appid"		"1628350"
	"name"		"Steam Linux Runtime 3.0 (sniper)"
}
"#;
        assert!(parse_appmanifest_acf(acf_slr).is_none());
    }

    #[test]
    fn test_ephemeral_wrapper_self_restores_and_wraps() {
        let temp_dir = std::env::temp_dir().join(format!(
            "michadame_steam_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let rt64 = temp_dir.join("steamrt64");
        let u32_dir = temp_dir.join("ubuntu12_32");
        fs::create_dir_all(&rt64).unwrap();
        fs::create_dir_all(&u32_dir).unwrap();

        let orig_content = "#!/bin/sh\necho \"ORIG_RAN:$*\"\n";
        for sub in [&rt64, &u32_dir] {
            let w = sub.join("steam-launch-wrapper");
            fs::write(&w, orig_content).unwrap();
            let mut p = fs::metadata(&w).unwrap().permissions();
            p.set_mode(0o755);
            fs::set_permissions(&w, p).unwrap();
        }

        let launcher = temp_dir.join("launcher.sh");
        fs::write(
            &launcher,
            "#!/bin/sh\necho \"LAUNCHER_WRAPPED\"\nexec \"$@\"\n",
        )
        .unwrap();
        let mut lp = fs::metadata(&launcher).unwrap().permissions();
        lp.set_mode(0o755);
        fs::set_permissions(&launcher, lp).unwrap();

        let roots = vec![temp_dir.clone()];
        let armed =
            arm_steam_launch_wrapper_in_roots(&roots, "3259780", &launcher, std::process::id())
                .unwrap();
        assert_eq!(armed.len(), 2);
        assert!(rt64.join("steam-launch-wrapper.real").is_file());
        assert!(u32_dir.join("steam-launch-wrapper.real").is_file());

        // 1. Install=1 step should not consume the hook or wrap
        let out_install = Command::new(rt64.join("steam-launch-wrapper"))
            .args([
                "--",
                "reaper",
                "SteamLaunch",
                "AppId=3259780",
                "Install=1",
                "--",
                "setup.exe",
            ])
            .output()
            .unwrap();
        let stdout_install = String::from_utf8_lossy(&out_install.stdout);
        assert!(stdout_install.contains("ORIG_RAN:"));
        assert!(!stdout_install.contains("LAUNCHER_WRAPPED"));
        assert!(rt64.join("steam-launch-wrapper.real").is_file());

        // 2. Actual game launch should wrap with launcher AND immediately restore both binaries
        let out_game = Command::new(rt64.join("steam-launch-wrapper"))
            .args([
                "--",
                "reaper",
                "SteamLaunch",
                "AppId=3259780",
                "--",
                "game.exe",
                "-skipintro",
            ])
            .output()
            .unwrap();
        let stdout_game = String::from_utf8_lossy(&out_game.stdout);
        assert!(stdout_game.contains("LAUNCHER_WRAPPED"));
        assert!(stdout_game
            .contains("ORIG_RAN:-- reaper SteamLaunch AppId=3259780 -- game.exe -skipintro"));
        assert!(!rt64.join("steam-launch-wrapper.real").exists());
        assert!(!u32_dir.join("steam-launch-wrapper.real").exists());
        assert!(!rt64.join(WRAPPER_META_FILENAME).exists());
        assert!(!u32_dir.join(WRAPPER_META_FILENAME).exists());
        assert_eq!(
            fs::read_to_string(rt64.join("steam-launch-wrapper")).unwrap(),
            orig_content
        );
        assert_eq!(
            fs::read_to_string(u32_dir.join("steam-launch-wrapper")).unwrap(),
            orig_content
        );

        let _ = fs::remove_dir_all(&temp_dir);
    }

    fn make_temp_steam_test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "michadame_steam_{tag}_{}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            next_wrapper_session_id(std::process::id())
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_multi_location_rollback_on_failure() {
        let temp_dir = make_temp_steam_test_dir("rollback");
        let rt64 = temp_dir.join("steamrt64");
        let u32_dir = temp_dir.join("ubuntu12_32");
        fs::create_dir_all(&rt64).unwrap();
        fs::create_dir_all(&u32_dir).unwrap();

        let orig_rt64 = "#!/bin/sh\necho \"ORIG_RT64\"\n";
        let orig_u32 = "#!/bin/sh\necho \"ORIG_U32\"\n";
        fs::write(rt64.join("steam-launch-wrapper"), orig_rt64).unwrap();
        fs::write(u32_dir.join("steam-launch-wrapper"), orig_u32).unwrap();
        for sub in [&rt64, &u32_dir] {
            let w = sub.join("steam-launch-wrapper");
            let mut p = fs::metadata(&w).unwrap().permissions();
            p.set_mode(0o755);
            fs::set_permissions(&w, p).unwrap();
        }

        let launcher = temp_dir.join("launcher.sh");
        fs::write(&launcher, "#!/bin/sh\nexec \"$@\"\n").unwrap();
        let mut lp = fs::metadata(&launcher).unwrap().permissions();
        lp.set_mode(0o755);
        fs::set_permissions(&launcher, lp).unwrap();

        let roots = vec![temp_dir.clone()];

        // Case 1: Second directory has an unowned `.real` backup.
        let unowned_real = u32_dir.join("steam-launch-wrapper.real");
        fs::write(&unowned_real, "USER_CUSTOM_BACKUP").unwrap();

        let res =
            arm_steam_launch_wrapper_in_roots(&roots, "3259780", &launcher, std::process::id());
        assert!(res.is_err(), "arming should fail when unowned .real exists");

        // First directory (`steamrt64`) must be rolled back completely.
        assert_eq!(
            fs::read_to_string(rt64.join("steam-launch-wrapper")).unwrap(),
            orig_rt64
        );
        assert!(!rt64.join("steam-launch-wrapper.real").exists());
        assert!(!rt64.join(WRAPPER_META_FILENAME).exists());
        // Second directory's files must be untouched.
        assert_eq!(
            fs::read_to_string(u32_dir.join("steam-launch-wrapper")).unwrap(),
            orig_u32
        );
        assert_eq!(
            fs::read_to_string(&unowned_real).unwrap(),
            "USER_CUSTOM_BACKUP"
        );

        fs::remove_file(&unowned_real).unwrap();

        // Case 2: Second directory is read-only so writing the wrapper fails.
        let mut ro_perms = fs::metadata(&u32_dir).unwrap().permissions();
        ro_perms.set_mode(0o555);
        fs::set_permissions(&u32_dir, ro_perms).unwrap();

        let res_ro =
            arm_steam_launch_wrapper_in_roots(&roots, "3259780", &launcher, std::process::id());

        let mut rw_perms = fs::metadata(&u32_dir).unwrap().permissions();
        rw_perms.set_mode(0o755);
        fs::set_permissions(&u32_dir, rw_perms).unwrap();

        assert!(
            res_ro.is_err(),
            "arming should fail when second directory is read-only"
        );
        assert_eq!(
            fs::read_to_string(rt64.join("steam-launch-wrapper")).unwrap(),
            orig_rt64
        );
        assert!(!rt64.join("steam-launch-wrapper.real").exists());
        assert!(!rt64.join(WRAPPER_META_FILENAME).exists());
        assert_eq!(
            fs::read_to_string(u32_dir.join("steam-launch-wrapper")).unwrap(),
            orig_u32
        );
        assert!(!u32_dir.join("steam-launch-wrapper.real").exists());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_session_isolation_overlapping_launches() {
        let temp_dir = make_temp_steam_test_dir("session_isolation");
        let rt64 = temp_dir.join("steamrt64");
        let u32_dir = temp_dir.join("ubuntu12_32");
        fs::create_dir_all(&rt64).unwrap();
        fs::create_dir_all(&u32_dir).unwrap();

        let orig_content = "#!/bin/sh\necho \"ORIG_BINARY\"\n";
        for sub in [&rt64, &u32_dir] {
            let w = sub.join("steam-launch-wrapper");
            fs::write(&w, orig_content).unwrap();
            let mut p = fs::metadata(&w).unwrap().permissions();
            p.set_mode(0o755);
            fs::set_permissions(&w, p).unwrap();
        }

        let launcher = temp_dir.join("launcher.sh");
        fs::write(&launcher, "#!/bin/sh\nexec \"$@\"\n").unwrap();
        let mut lp = fs::metadata(&launcher).unwrap().permissions();
        lp.set_mode(0o755);
        fs::set_permissions(&launcher, lp).unwrap();

        let roots = vec![temp_dir.clone()];
        let pid = std::process::id();
        let session_a = next_wrapper_session_id(pid);
        let session_b = next_wrapper_session_id(pid);
        assert_ne!(session_a, session_b);

        // Launch A arms wrappers with session_a
        arm_steam_launch_wrapper_in_roots_with_session(&roots, "1001", &launcher, pid, &session_a)
            .unwrap();
        let wrapper_a = fs::read_to_string(rt64.join("steam-launch-wrapper")).unwrap();
        assert!(wrapper_a.contains(&format!("{WRAPPER_SESSION_PREFIX}{session_a}")));
        assert!(wrapper_a.contains("AppId=1001"));

        // Launch B arms wrappers with session_b before Launch A's 30s cleanup fires
        arm_steam_launch_wrapper_in_roots_with_session(&roots, "2002", &launcher, pid, &session_b)
            .unwrap();
        let wrapper_b = fs::read_to_string(rt64.join("steam-launch-wrapper")).unwrap();
        assert!(wrapper_b.contains(&format!("{WRAPPER_SESSION_PREFIX}{session_b}")));
        assert!(wrapper_b.contains("AppId=2002"));
        assert_eq!(
            fs::read_to_string(rt64.join("steam-launch-wrapper.real")).unwrap(),
            orig_content
        );

        // Delayed cleanup from Launch A runs: must NOT clobber Launch B's armed wrapper!
        restore_steam_launch_wrappers_for_session(&roots, Some(&session_a));
        assert!(rt64.join("steam-launch-wrapper.real").is_file());
        assert!(u32_dir.join("steam-launch-wrapper.real").is_file());
        assert!(rt64.join(WRAPPER_META_FILENAME).is_file());
        let after_a_cleanup = fs::read_to_string(rt64.join("steam-launch-wrapper")).unwrap();
        assert_eq!(after_a_cleanup, wrapper_b);

        // Cleanup for Launch B runs: must restore original wrapper and remove .real + metadata
        restore_steam_launch_wrappers_for_session(&roots, Some(&session_b));
        assert!(!rt64.join("steam-launch-wrapper.real").exists());
        assert!(!u32_dir.join("steam-launch-wrapper.real").exists());
        assert!(!rt64.join(WRAPPER_META_FILENAME).exists());
        assert!(!u32_dir.join(WRAPPER_META_FILENAME).exists());
        assert_eq!(
            fs::read_to_string(rt64.join("steam-launch-wrapper")).unwrap(),
            orig_content
        );
        assert_eq!(
            fs::read_to_string(u32_dir.join("steam-launch-wrapper")).unwrap(),
            orig_content
        );

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_unowned_real_is_not_restored_over_steam_wrapper() {
        let temp_dir = make_temp_steam_test_dir("unowned_real");
        let rt64 = temp_dir.join("steamrt64");
        fs::create_dir_all(&rt64).unwrap();

        let wrapper_path = rt64.join("steam-launch-wrapper");
        let real_path = rt64.join("steam-launch-wrapper.real");
        let steam_binary = "#!/bin/sh\necho \"OFFICIAL_STEAM_WRAPPER\"\n";
        let unrelated_real = "#!/bin/sh\necho \"UNOWNED_REAL_FILE\"\n";

        fs::write(&wrapper_path, steam_binary).unwrap();
        fs::write(&real_path, unrelated_real).unwrap();

        let roots = vec![temp_dir.clone()];
        restore_steam_launch_wrappers_in_roots(&roots);

        assert_eq!(fs::read_to_string(&wrapper_path).unwrap(), steam_binary);
        assert_eq!(fs::read_to_string(&real_path).unwrap(), unrelated_real);

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_steam_update_during_armed_interval_preserves_new_binary() {
        let temp_dir = make_temp_steam_test_dir("steam_update");
        let rt64 = temp_dir.join("steamrt64");
        fs::create_dir_all(&rt64).unwrap();

        let wrapper_path = rt64.join("steam-launch-wrapper");
        let real_path = rt64.join("steam-launch-wrapper.real");
        let meta_path = rt64.join(WRAPPER_META_FILENAME);

        let old_steam_binary = "#!/bin/sh\necho \"STEAM_WRAPPER_V1\"\n";
        fs::write(&wrapper_path, old_steam_binary).unwrap();
        let mut p = fs::metadata(&wrapper_path).unwrap().permissions();
        p.set_mode(0o755);
        fs::set_permissions(&wrapper_path, p).unwrap();

        let launcher = temp_dir.join("launcher.sh");
        fs::write(&launcher, "#!/bin/sh\nexec \"$@\"\n").unwrap();
        let mut lp = fs::metadata(&launcher).unwrap().permissions();
        lp.set_mode(0o755);
        fs::set_permissions(&launcher, lp).unwrap();

        let roots = vec![temp_dir.clone()];
        let pid = std::process::id();
        let session_id = next_wrapper_session_id(pid);
        arm_steam_launch_wrapper_in_roots_with_session(
            &roots,
            "3259780",
            &launcher,
            pid,
            &session_id,
        )
        .unwrap();
        assert!(real_path.is_file());
        assert!(meta_path.is_file());

        // Simulate Steam updating `steam-launch-wrapper` while the wrapper was armed
        let updated_steam_binary = "#!/bin/sh\necho \"STEAM_WRAPPER_V2_UPDATED\"\n";
        fs::write(&wrapper_path, updated_steam_binary).unwrap();

        // Restoration must NOT overwrite the updated Steam binary with the old `.real` backup
        restore_steam_launch_wrappers_for_session(&roots, Some(&session_id));

        assert_eq!(
            fs::read_to_string(&wrapper_path).unwrap(),
            updated_steam_binary
        );
        assert!(!real_path.exists());
        assert!(!meta_path.exists());

        let _ = fs::remove_dir_all(&temp_dir);
    }

    fn bvdf_push_cstr(buf: &mut Vec<u8>, s: &str) {
        buf.extend_from_slice(s.as_bytes());
        buf.push(0);
    }

    fn build_shortcut_entry_bvdf(
        idx: &str,
        appid: Option<u32>,
        name: &str,
        exe: &str,
        is_hidden: u32,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(0x00);
        bvdf_push_cstr(&mut out, idx);
        if let Some(id) = appid {
            out.push(0x02);
            bvdf_push_cstr(&mut out, "appid");
            out.extend_from_slice(&id.to_le_bytes());
        }
        out.push(0x01);
        bvdf_push_cstr(&mut out, "AppName");
        bvdf_push_cstr(&mut out, name);
        out.push(0x01);
        bvdf_push_cstr(&mut out, "Exe");
        bvdf_push_cstr(&mut out, exe);
        out.push(0x02);
        bvdf_push_cstr(&mut out, "IsHidden");
        out.extend_from_slice(&is_hidden.to_le_bytes());
        out.push(0x00);
        bvdf_push_cstr(&mut out, "tags");
        out.push(0x01);
        bvdf_push_cstr(&mut out, "0");
        bvdf_push_cstr(&mut out, "favorite");
        out.push(0x08);
        out.push(0x08);
        out
    }

    fn build_shortcuts_vdf(entries: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        out.push(0x00);
        bvdf_push_cstr(&mut out, "shortcuts");
        for e in entries {
            out.extend_from_slice(e);
        }
        out.push(0x08);
        out.push(0x08);
        out
    }

    fn build_appinfo_kv_indexed(appid: u32, name: &str, app_type: &str) -> Vec<u8> {
        // String table indices: 0="appinfo", 1="appid", 2="common", 3="name", 4="type"
        let mut kv = Vec::new();
        kv.push(0x00);
        kv.extend_from_slice(&0u32.to_le_bytes());
        kv.push(0x02);
        kv.extend_from_slice(&1u32.to_le_bytes());
        kv.extend_from_slice(&appid.to_le_bytes());
        kv.push(0x00);
        kv.extend_from_slice(&2u32.to_le_bytes());
        kv.push(0x01);
        kv.extend_from_slice(&3u32.to_le_bytes());
        bvdf_push_cstr(&mut kv, name);
        kv.push(0x01);
        kv.extend_from_slice(&4u32.to_le_bytes());
        bvdf_push_cstr(&mut kv, app_type);
        kv.push(0x08);
        kv.push(0x08);
        kv.push(0x08);
        kv
    }

    fn build_appinfo_kv_inline(appid: u32, name: &str, app_type: &str) -> Vec<u8> {
        let mut kv = Vec::new();
        kv.push(0x00);
        bvdf_push_cstr(&mut kv, "appinfo");
        kv.push(0x02);
        bvdf_push_cstr(&mut kv, "appid");
        kv.extend_from_slice(&appid.to_le_bytes());
        kv.push(0x00);
        bvdf_push_cstr(&mut kv, "common");
        kv.push(0x01);
        bvdf_push_cstr(&mut kv, "name");
        bvdf_push_cstr(&mut kv, name);
        kv.push(0x01);
        bvdf_push_cstr(&mut kv, "type");
        bvdf_push_cstr(&mut kv, app_type);
        kv.push(0x08);
        kv.push(0x08);
        kv.push(0x08);
        kv
    }

    fn build_appinfo_v42_shard(apps: &[(u32, &str, &str)]) -> Vec<u8> {
        let strings = ["appinfo", "appid", "common", "name", "type"];
        let mut str_table = Vec::new();
        for s in strings {
            bvdf_push_cstr(&mut str_table, s);
        }

        let mut kv_data = Vec::new();
        let mut table = Vec::new();
        for &(appid, name, app_type) in apps {
            let kv_off = kv_data.len() as u32;
            // 20-byte SHA-1 prefix + binary VDF payload
            kv_data.extend_from_slice(&[0xAA; 20]);
            kv_data.extend_from_slice(&build_appinfo_kv_indexed(appid, name, app_type));
            let kv_len = (kv_data.len() as u32) - kv_off;

            let mut row = [0u8; 80];
            row[0..4].copy_from_slice(&appid.to_le_bytes());
            row[4..8].copy_from_slice(&kv_off.to_le_bytes());
            row[8..12].copy_from_slice(&kv_len.to_le_bytes());
            table.extend_from_slice(&row);
        }

        let mut out = Vec::new();
        out.extend_from_slice(&APPINFO_MAGIC_V42.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes()); // universe
        out.extend_from_slice(&0u32.to_le_bytes()); // shard_index
        out.extend_from_slice(&256u32.to_le_bytes()); // num_shards
        out.extend_from_slice(&(apps.len() as u32).to_le_bytes());
        out.extend_from_slice(&(table.len() as u32).to_le_bytes());
        out.extend_from_slice(&(strings.len() as u32).to_le_bytes());
        out.extend_from_slice(&(str_table.len() as u32).to_le_bytes());
        out.extend_from_slice(&(kv_data.len() as u32).to_le_bytes());
        out.extend_from_slice(&[0u8; 8]); // checksum/reserved
        out.extend_from_slice(&table);
        out.extend_from_slice(&str_table);
        out.extend_from_slice(&kv_data);
        out
    }

    fn build_appinfo_monolithic(magic: u32, apps: &[(u32, &str, &str)]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&magic.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes()); // universe
        if magic == APPINFO_MAGIC_V41 {
            out.extend_from_slice(&0i64.to_le_bytes()); // placeholder for string table offset
        }

        let entry_header_len = if magic == APPINFO_MAGIC_V39 { 40 } else { 60 };
        for &(appid, name, app_type) in apps {
            let payload = if magic == APPINFO_MAGIC_V41 {
                build_appinfo_kv_indexed(appid, name, app_type)
            } else {
                build_appinfo_kv_inline(appid, name, app_type)
            };
            let size = (entry_header_len + payload.len()) as u32;
            out.extend_from_slice(&appid.to_le_bytes());
            out.extend_from_slice(&size.to_le_bytes());
            out.resize(out.len() + entry_header_len, 0);
            out.extend_from_slice(&payload);
        }
        out.extend_from_slice(&0u32.to_le_bytes()); // end sentinel

        if magic == APPINFO_MAGIC_V41 {
            let str_table_offset = out.len() as i64;
            out[8..16].copy_from_slice(&str_table_offset.to_le_bytes());
            let strings = ["appinfo", "appid", "common", "name", "type"];
            out.extend_from_slice(&(strings.len() as u32).to_le_bytes());
            for s in strings {
                bvdf_push_cstr(&mut out, s);
            }
        }
        out
    }

    fn write_acf(steamapps: &Path, appid: u32, name: &str) {
        let content =
            format!("\"AppState\"\n{{\n\t\"appid\"\t\t\"{appid}\"\n\t\"name\"\t\t\"{name}\"\n}}\n");
        fs::write(steamapps.join(format!("appmanifest_{appid}.acf")), content).unwrap();
    }

    #[test]
    fn test_parse_shortcuts_vdf_and_launch_args() {
        let exe_for_hash = "\"/usr/bin/flatpak\"";
        let expected_hash_appid = compute_shortcut_appid(exe_for_hash, "Chiaki");
        assert_eq!(expected_hash_appid, 3_189_437_676);

        let data = build_shortcuts_vdf(&[
            build_shortcut_entry_bvdf(
                "0",
                Some(4_244_834_160),
                "Refrain Blue",
                "\"/game/AI5WIN.exe\"",
                0,
            ),
            build_shortcut_entry_bvdf("1", None, "Chiaki", exe_for_hash, 0),
            build_shortcut_entry_bvdf("2", Some(3_000_000_001), "Hidden App", "\"/bin/hidden\"", 1),
            build_shortcut_entry_bvdf("3", Some(3_000_000_002), "   ", "\"/bin/noname\"", 0),
        ]);

        let parsed = parse_shortcuts_vdf(&data);
        assert_eq!(parsed.len(), 2);

        assert_eq!(parsed[0].appid, "4244834160");
        assert_eq!(parsed[0].name, "Refrain Blue");
        assert!(parsed[0].is_non_steam);
        assert_eq!(
            parsed[0].steam_launch_args(),
            vec!["steam://rungameid/18231423894177185792".to_string()]
        );

        assert_eq!(parsed[1].appid, "3189437676");
        assert_eq!(parsed[1].name, "Chiaki");
        assert!(parsed[1].is_non_steam);
        assert_eq!(
            parsed[1].steam_launch_args(),
            vec![format!(
                "steam://rungameid/{}",
                non_steam_game_id(3_189_437_676)
            )]
        );
    }

    #[test]
    fn test_scan_filters_non_game_steam_apps_v42_and_includes_shortcuts() {
        let root = tempfile::tempdir().unwrap();
        let steamapps = root.path().join("steamapps");
        let appinfo_dir = root.path().join("appcache/appinfo");
        let userdata_cfg = root.path().join("userdata/34920143/config");
        fs::create_dir_all(&steamapps).unwrap();
        fs::create_dir_all(&appinfo_dir).unwrap();
        fs::create_dir_all(&userdata_cfg).unwrap();

        write_acf(&steamapps, 1_091_500, "Cyberpunk 2077");
        write_acf(&steamapps, 4_474_710, "FINAL FANTASY RESONANCE DEMO");
        write_acf(&steamapps, 365_670, "Blender");
        write_acf(&steamapps, 451_290, "Soundtrack");
        write_acf(&steamapps, 1_493_710, "Proton Experimental");
        write_acf(&steamapps, 9_999_999, "Uncached Indie Game");

        let shard = build_appinfo_v42_shard(&[
            (1_091_500, "Cyberpunk 2077", "Game"),
            (4_474_710, "FINAL FANTASY RESONANCE DEMO", "Demo"),
            (365_670, "Blender", "Application"),
            (451_290, "Soundtrack", "Music"),
            (1_493_710, "Proton Experimental", "Tool"),
        ]);
        fs::write(appinfo_dir.join("appinfo_00.vdf"), shard).unwrap();

        let shortcuts = build_shortcuts_vdf(&[
            build_shortcut_entry_bvdf(
                "0",
                Some(4_244_834_160),
                "Refrain Blue",
                "\"/games/AI5WIN.exe\"",
                0,
            ),
            build_shortcut_entry_bvdf(
                "1",
                Some(3_189_437_676),
                "External Blender Build",
                "\"/opt/blender/blender\"",
                0,
            ),
        ]);
        fs::write(userdata_cfg.join("shortcuts.vdf"), shortcuts).unwrap();

        let games = scan_steam_games_from_roots(&[root.path().to_path_buf()]);
        let summary: Vec<(&str, &str, bool)> = games
            .iter()
            .map(|g| (g.appid.as_str(), g.name.as_str(), g.is_non_steam))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("1091500", "Cyberpunk 2077", false),
                ("3189437676", "External Blender Build", true),
                ("4474710", "FINAL FANTASY RESONANCE DEMO", false),
                ("4244834160", "Refrain Blue", true),
                ("9999999", "Uncached Indie Game", false),
            ]
        );
    }

    #[test]
    fn test_scan_filters_non_game_steam_apps_monolithic_v40_and_v41() {
        for magic in [APPINFO_MAGIC_V39, APPINFO_MAGIC_V40, APPINFO_MAGIC_V41] {
            let root = tempfile::tempdir().unwrap();
            let steamapps = root.path().join("steamapps");
            let appcache = root.path().join("appcache");
            fs::create_dir_all(&steamapps).unwrap();
            fs::create_dir_all(&appcache).unwrap();

            write_acf(&steamapps, 646_570, "Slay the Spire");
            write_acf(&steamapps, 365_670, "Blender");
            write_acf(&steamapps, 404_790, "Godot Engine");
            write_acf(&steamapps, 3_830_120, "Drakantos Playtest");

            let blob = build_appinfo_monolithic(
                magic,
                &[
                    (646_570, "Slay the Spire", "game"),
                    (365_670, "Blender", "Application"),
                    (404_790, "Godot Engine", "Application"),
                    (3_830_120, "Drakantos Playtest", "Beta"),
                ],
            );
            fs::write(appcache.join("appinfo.vdf"), blob).unwrap();

            let games = scan_steam_games_from_roots(&[root.path().to_path_buf()]);
            let names: Vec<&str> = games.iter().map(|g| g.name.as_str()).collect();
            assert_eq!(
                names,
                vec!["Drakantos Playtest", "Slay the Spire"],
                "failed for appinfo magic {magic:#x}"
            );
        }
    }

    #[test]
    fn test_loginusers_selects_active_user_shortcuts() {
        let root = tempfile::tempdir().unwrap();
        let cfg_dir = root.path().join("config");
        let user_old = root.path().join("userdata/11111/config");
        let user_active = root.path().join("userdata/22222/config");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::create_dir_all(&user_old).unwrap();
        fs::create_dir_all(&user_active).unwrap();

        let steamid_old = 76_561_197_960_265_728u64 + 11111;
        let steamid_active = 76_561_197_960_265_728u64 + 22222;
        fs::write(
            cfg_dir.join("loginusers.vdf"),
            format!(
                "\"users\"\n{{\n\t\"{steamid_old}\"\n\t{{\n\t\t\"timestamp\"\t\t\"1000\"\n\t}}\n\t\"{steamid_active}\"\n\t{{\n\t\t\"AutoLogin\"\t\t\"1\"\n\t\t\"timestamp\"\t\t\"2000\"\n\t}}\n}}\n"
            ),
        )
        .unwrap();

        fs::write(
            user_old.join("shortcuts.vdf"),
            build_shortcuts_vdf(&[build_shortcut_entry_bvdf(
                "0",
                Some(3_100_000_001),
                "Old Account Game",
                "\"/old\"",
                0,
            )]),
        )
        .unwrap();
        fs::write(
            user_active.join("shortcuts.vdf"),
            build_shortcuts_vdf(&[build_shortcut_entry_bvdf(
                "0",
                Some(3_200_000_002),
                "Active Account Game",
                "\"/active\"",
                0,
            )]),
        )
        .unwrap();

        let games = scan_steam_games_from_roots(&[root.path().to_path_buf()]);
        let names: Vec<&str> = games.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, vec!["Active Account Game"]);
    }

    #[test]
    fn test_non_steam_wrapper_matches_appid_and_steam_game_id() {
        let shortcut_appid = "4244834160";
        let shortcut_gameid = non_steam_game_id(4_244_834_160).to_string();

        for deck in [false, true] {
            for use_env_only in [false, true] {
                let root = tempfile::tempdir().unwrap();
                let runtime = root.path().join("steamrt64");
                fs::create_dir(&runtime).unwrap();
                let launcher = root.path().join("launcher.sh");
                fs::write(&launcher, "#!/bin/sh\nprintf 'WRAPPED_NON_STEAM'\n").unwrap();
                fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700)).unwrap();

                let wrapper = runtime.join("steam-launch-wrapper");
                let real = runtime.join("steam-launch-wrapper.real");
                fs::write(&real, "#!/bin/sh\nprintf 'ORIG_NON_STEAM'\n").unwrap();
                fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();

                fs::write(
                    &wrapper,
                    build_wrapper(
                        root.path(),
                        shortcut_appid,
                        &shortcut_gameid,
                        &launcher,
                        std::process::id(),
                        "non-steam-test",
                        "unused",
                        deck,
                    ),
                )
                .unwrap();
                fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();

                let mut cmd = Command::new(&wrapper);
                cmd.env_remove("GAMESCOPE_WAYLAND_DISPLAY")
                    .env_remove("PULSE_SINK");
                if use_env_only {
                    cmd.arg("--").env("SteamGameId", &shortcut_gameid);
                } else {
                    cmd.args([
                        "--",
                        "reaper",
                        "SteamLaunch",
                        &format!("AppId={shortcut_appid}"),
                        "--",
                        "AI5WIN.exe",
                    ]);
                }
                let out = cmd.output().unwrap();
                assert!(
                    out.status.success(),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                assert_eq!(
                    String::from_utf8_lossy(&out.stdout),
                    "WRAPPED_NON_STEAM",
                    "deck={deck} use_env_only={use_env_only}"
                );
                assert!(!real.exists());
            }
        }
    }
}
