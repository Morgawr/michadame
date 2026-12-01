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

pub fn is_filtered_steam_tool(game: &SteamGame) -> bool {
    if game.appid == "228980" {
        return true;
    }
    let trimmed = game.name.trim();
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

#[derive(Clone, Copy, Debug)]
struct BvdfSkipStep {
    tag: u8,
    depth: usize,
}

fn skip_fixed_bytes(data: &[u8], pos: &mut usize, len: usize) -> Option<()> {
    if *pos + len > data.len() {
        return None;
    }
    *pos += len;
    Some(())
}

fn skip_utf16le_cstr(data: &[u8], pos: &mut usize) -> Option<()> {
    while *pos + 2 <= data.len() {
        let is_nul = data[*pos] == 0 && data[*pos + 1] == 0;
        *pos += 2;
        if is_nul {
            return Some(());
        }
    }
    None
}

fn skip_bvdf_value(
    data: &[u8],
    pos: &mut usize,
    strings: Option<&[&str]>,
    step: BvdfSkipStep,
) -> Option<()> {
    match step.tag {
        0x00 if step.depth < MAX_BVDF_DEPTH => skip_bvdf_map(data, pos, strings, step.depth + 1),
        0x01 => {
            let slice = data.get(*pos..)?;
            let nul = slice.iter().position(|&b| b == 0)?;
            *pos += nul + 1;
            Some(())
        }
        0x02..=0x04 | 0x06 => skip_fixed_bytes(data, pos, 4),
        0x05 => skip_utf16le_cstr(data, pos),
        0x07 | 0x0A => skip_fixed_bytes(data, pos, 8),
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
        skip_bvdf_value(data, pos, strings, BvdfSkipStep { tag, depth })?;
    }
}

fn parse_string_table(data: &[u8], count: usize) -> Option<Vec<&str>> {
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
            skip_bvdf_value(data, pos, strings, BvdfSkipStep { tag, depth })?;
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
            return extract_common_type_in_appinfo_block(data, &mut pos, strings);
        } else if tag == 0x00 && key.eq_ignore_ascii_case("common") {
            return extract_type_from_common_map(data, &mut pos, strings, 1)?;
        } else {
            skip_bvdf_value(data, &mut pos, strings, BvdfSkipStep { tag, depth: 1 })?;
        }
    }
}

fn extract_common_type_in_appinfo_block(
    data: &[u8],
    pos: &mut usize,
    strings: Option<&[&str]>,
) -> Option<String> {
    loop {
        let sub_tag = *data.get(*pos)?;
        *pos += 1;
        if sub_tag == 0x08 || sub_tag == 0x0B {
            return None;
        }
        let sub_key = read_bvdf_key(data, pos, strings)?;
        if sub_tag == 0x00 && sub_key.eq_ignore_ascii_case("common") {
            return extract_type_from_common_map(data, pos, strings, 2)?;
        }
        skip_bvdf_value(
            data,
            pos,
            strings,
            BvdfSkipStep {
                tag: sub_tag,
                depth: 2,
            },
        )?;
    }
}

struct V42ShardLayout {
    app_count: usize,
    entry_size: usize,
    table_start: usize,
    str_start: usize,
    kv_start: usize,
    kv_end: usize,
    string_count: usize,
}

fn parse_v42_shard_layout(data: &[u8]) -> Option<V42ShardLayout> {
    if data.len() < 44 || read_u32_le(data, 0) != Some(APPINFO_MAGIC_V42) {
        return None;
    }
    let app_count = read_u32_le(data, 16)? as usize;
    let table_size = read_u32_le(data, 20)? as usize;
    let string_count = read_u32_le(data, 24)? as usize;
    let string_table_size = read_u32_le(data, 28)? as usize;
    let kv_data_size = read_u32_le(data, 32)? as usize;

    if app_count == 0 || !table_size.is_multiple_of(app_count) {
        return None;
    }
    let entry_size = table_size / app_count;
    if entry_size < 12 {
        return None;
    }
    let table_start = 44usize;
    let str_start = table_start.checked_add(table_size)?;
    let kv_start = str_start.checked_add(string_table_size)?;
    let kv_end = kv_start.checked_add(kv_data_size)?;
    (kv_end <= data.len()).then_some(V42ShardLayout {
        app_count,
        entry_size,
        table_start,
        str_start,
        kv_start,
        kv_end,
        string_count,
    })
}

fn collect_v42_matched_entries(
    data: &[u8],
    layout: &V42ShardLayout,
    wanted_appids: &HashSet<u32>,
    out_types: &HashMap<u32, String>,
) -> Option<Vec<(u32, usize, usize)>> {
    let mut matched = Vec::new();
    for i in 0..layout.app_count {
        let entry_off = layout.table_start + i * layout.entry_size;
        let appid = read_u32_le(data, entry_off)?;
        let kv_off = read_u32_le(data, entry_off + 4)? as usize;
        let kv_len = read_u32_le(data, entry_off + 8)? as usize;
        if wanted_appids.contains(&appid) && !out_types.contains_key(&appid) {
            matched.push((appid, kv_off, kv_len));
        }
    }
    Some(matched)
}

fn parse_appinfo_v42_shard(
    data: &[u8],
    wanted_appids: &HashSet<u32>,
    out_types: &mut HashMap<u32, String>,
) {
    let Some(layout) = parse_v42_shard_layout(data) else {
        return;
    };
    let Some(matched) = collect_v42_matched_entries(data, &layout, wanted_appids, out_types) else {
        return;
    };
    if matched.is_empty() {
        return;
    }
    let Some(strings) = parse_string_table(
        &data[layout.str_start..layout.kv_start],
        layout.string_count,
    ) else {
        return;
    };
    let kv_data = &data[layout.kv_start..layout.kv_end];
    for (appid, kv_off, kv_len) in matched {
        let Some(entry_bytes) = kv_off
            .checked_add(kv_len)
            .and_then(|end| kv_data.get(kv_off..end))
            .filter(|bytes| bytes.len() > 20)
        else {
            continue;
        };
        // Each v42 KV blob begins with a 20-byte binary VDF SHA-1 hash.
        if let Some(app_type) = extract_appinfo_common_type(&entry_bytes[20..], Some(&strings)) {
            out_types.insert(appid, app_type);
        }
    }
}

fn parse_v41_string_table(data: &[u8]) -> Option<Vec<&str>> {
    let table_off = usize::try_from(read_i64_le(data, 8)?).ok()?;
    if table_off < 16 || table_off + 4 > data.len() {
        return None;
    }
    let string_count = read_u32_le(data, table_off)? as usize;
    parse_string_table(&data[table_off + 4..], string_count)
}

fn parse_monolithic_header(data: &[u8]) -> Option<(usize, usize, Option<Vec<&str>>)> {
    match read_u32_le(data, 0)? {
        APPINFO_MAGIC_V39 => Some((8, 40, None)),
        APPINFO_MAGIC_V40 => Some((8, 60, None)),
        APPINFO_MAGIC_V41 => Some((16, 60, Some(parse_v41_string_table(data)?))),
        _ => None,
    }
}

fn parse_appinfo_monolithic(
    data: &[u8],
    wanted_appids: &HashSet<u32>,
    out_types: &mut HashMap<u32, String>,
) {
    let Some((mut pos, entry_header_len, strings)) = parse_monolithic_header(data) else {
        return;
    };
    while pos + 4 <= data.len() {
        let Some(appid) = read_u32_le(data, pos).filter(|&id| id != 0) else {
            break;
        };
        let Some(size) = read_u32_le(data, pos + 4).map(|v| v as usize) else {
            break;
        };
        pos += 8;
        let Some(entry_end) = pos.checked_add(size).filter(|&end| end <= data.len()) else {
            break;
        };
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

fn load_v42_shards_from_root(
    root: &Path,
    wanted_appids: &HashSet<u32>,
    types: &mut HashMap<u32, String>,
) {
    let Ok(entries) = fs::read_dir(root.join("appcache/appinfo")) else {
        return;
    };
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
            parse_appinfo_v42_shard(&bytes, wanted_appids, types);
        }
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
        load_v42_shards_from_root(root, wanted_appids, &mut types);
        if types.len() == wanted_appids.len() {
            break;
        }
        if let Ok(bytes) = fs::read(root.join("appcache/appinfo.vdf")) {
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShortcutIdentity {
    pub exe: String,
    pub app_name: String,
}

pub fn compute_shortcut_appid(identity: &ShortcutIdentity) -> u32 {
    let mut input = Vec::with_capacity(identity.exe.len() + identity.app_name.len());
    input.extend_from_slice(identity.exe.as_bytes());
    input.extend_from_slice(identity.app_name.as_bytes());
    crc32_ieee(&input) | 0x8000_0000
}

#[derive(Default)]
struct RawShortcutFields {
    appid: Option<u32>,
    appname: Option<String>,
    exe: Option<String>,
    is_hidden: u32,
}

fn apply_shortcut_field(
    data: &[u8],
    pos: &mut usize,
    tag: u8,
    fields: &mut RawShortcutFields,
) -> Option<()> {
    let key = read_cstr(data, pos)?;
    if tag == 0x02 && key.eq_ignore_ascii_case("appid") {
        fields.appid = Some(read_u32_le(data, *pos)?);
        *pos += 4;
    } else if tag == 0x01 && key.eq_ignore_ascii_case("appname") {
        fields.appname = Some(read_cstr_lossy(data, pos)?);
    } else if tag == 0x01 && key.eq_ignore_ascii_case("exe") {
        fields.exe = Some(read_cstr_lossy(data, pos)?);
    } else if tag == 0x02 && key.eq_ignore_ascii_case("ishidden") {
        fields.is_hidden = read_u32_le(data, *pos)?;
        *pos += 4;
    } else {
        skip_bvdf_value(data, pos, None, BvdfSkipStep { tag, depth: 2 })?;
    }
    Some(())
}

fn finalize_shortcut_entry(fields: RawShortcutFields) -> Option<SteamGame> {
    if fields.is_hidden != 0 {
        return None;
    }
    let name = fields.appname.unwrap_or_default().trim().to_string();
    if name.is_empty() {
        return None;
    }
    let shortcut_appid = match fields.appid {
        Some(id) if id != 0 => id,
        _ => {
            let exe = fields.exe.unwrap_or_default();
            if exe.is_empty() {
                return None;
            }
            compute_shortcut_appid(&ShortcutIdentity {
                exe,
                app_name: name.clone(),
            })
        }
    };
    Some(SteamGame {
        appid: shortcut_appid.to_string(),
        name,
        is_non_steam: true,
    })
}

fn parse_shortcut_entry(data: &[u8], pos: &mut usize) -> Option<Option<SteamGame>> {
    let mut fields = RawShortcutFields::default();
    loop {
        let tag = *data.get(*pos)?;
        *pos += 1;
        if tag == 0x08 || tag == 0x0B {
            break;
        }
        apply_shortcut_field(data, pos, tag, &mut fields)?;
    }
    Some(finalize_shortcut_entry(fields))
}

fn parse_shortcuts_map(data: &[u8], pos: &mut usize) -> Vec<SteamGame> {
    let mut games = Vec::new();
    while *pos < data.len() {
        let entry_tag = data[*pos];
        *pos += 1;
        if entry_tag == 0x08 || entry_tag == 0x0B || read_cstr(data, pos).is_none() {
            break;
        }
        if entry_tag == 0x00 {
            match parse_shortcut_entry(data, pos) {
                Some(Some(game)) => games.push(game),
                Some(None) => {}
                None => break,
            }
        } else if skip_bvdf_value(
            data,
            pos,
            None,
            BvdfSkipStep {
                tag: entry_tag,
                depth: 1,
            },
        )
        .is_none()
        {
            break;
        }
    }
    games
}

pub fn parse_shortcuts_vdf(data: &[u8]) -> Vec<SteamGame> {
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
            return parse_shortcuts_map(data, &mut pos);
        }
        if skip_bvdf_value(data, &mut pos, None, BvdfSkipStep { tag, depth: 1 }).is_none() {
            break;
        }
    }
    Vec::new()
}

fn read_quoted_vdf_token(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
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
    val
}

fn parse_vdf_single_token(line: &str) -> Option<String> {
    let mut chars = line.chars().peekable();
    while chars.peek().is_some_and(|ch| ch.is_whitespace()) {
        chars.next();
    }
    if chars.next() != Some('"') {
        return None;
    }
    let val = read_quoted_vdf_token(&mut chars);
    // Reject lines that have a second token (KV lines).
    if chars.any(|c| !c.is_whitespace()) {
        return None;
    }
    Some(val)
}

#[derive(Default)]
struct LoginUserParser {
    depth: usize,
    pending_key: Option<String>,
    current_account: Option<u32>,
    most_recent: bool,
    auto_login: bool,
    timestamp: u64,
    best: Option<((bool, bool, u64), u32)>,
}

impl LoginUserParser {
    const STEAMID64_BASE: u64 = 76_561_197_960_265_728;

    fn on_open_brace(&mut self) {
        self.depth += 1;
        if self.depth == 2 {
            self.current_account = self
                .pending_key
                .as_deref()
                .and_then(|k| k.parse::<u64>().ok())
                .filter(|&id| id >= Self::STEAMID64_BASE)
                .map(|id| (id - Self::STEAMID64_BASE) as u32);
            self.most_recent = false;
            self.auto_login = false;
            self.timestamp = 0;
        }
        self.pending_key = None;
    }

    fn on_close_brace(&mut self) {
        if self.depth == 2 {
            self.finish_current_account();
        }
        self.depth = self.depth.saturating_sub(1);
        self.pending_key = None;
    }

    fn finish_current_account(&mut self) {
        let Some(acct) = self.current_account.take() else {
            return;
        };
        let score = (self.most_recent, self.auto_login, self.timestamp);
        if self.best.is_none_or(|(best_score, _)| score > best_score) {
            self.best = Some((score, acct));
        }
    }

    fn on_kv_entry(&mut self, trimmed: &str) {
        let Some((k, v)) = parse_vdf_kv_line(trimmed) else {
            return;
        };
        if k.eq_ignore_ascii_case("MostRecent") {
            self.most_recent = v.trim() == "1";
        } else if k.eq_ignore_ascii_case("AutoLogin") {
            self.auto_login = v.trim() == "1";
        } else if k.eq_ignore_ascii_case("timestamp") {
            self.timestamp = v.trim().parse::<u64>().unwrap_or(0);
        }
    }

    fn feed_line(&mut self, line: &str) {
        let trimmed = line.trim();
        if trimmed == "{" {
            self.on_open_brace();
        } else if trimmed == "}" {
            self.on_close_brace();
        } else if self.depth == 2 {
            self.on_kv_entry(trimmed);
        } else if let Some(tok) = parse_vdf_single_token(trimmed) {
            self.pending_key = Some(tok);
        }
    }
}

fn parse_loginusers_active_account_id(content: &str) -> Option<u32> {
    let mut parser = LoginUserParser::default();
    for line in content.lines() {
        parser.feed_line(line);
    }
    parser.best.map(|(_, acct)| acct)
}

fn find_active_user_shortcuts_path(root: &Path, by_uid: &[(u32, PathBuf)]) -> Option<PathBuf> {
    let content = fs::read_to_string(root.join("config/loginusers.vdf")).ok()?;
    let active_uid = parse_loginusers_active_account_id(&content)?;
    by_uid
        .iter()
        .find(|(uid, _)| *uid == active_uid)
        .map(|(_, path)| path.clone())
}

fn find_shortcuts_vdf_paths(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root.join("userdata")) else {
        return Vec::new();
    };
    let mut by_uid: Vec<(u32, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let uid = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
                .filter(|&id| id != 0)?;
            let shortcuts_path = entry.path().join("config/shortcuts.vdf");
            shortcuts_path.is_file().then_some((uid, shortcuts_path))
        })
        .collect();
    by_uid.sort_by_key(|(uid, _)| *uid);

    if by_uid.len() > 1 {
        if let Some(active_path) = find_active_user_shortcuts_path(root, &by_uid) {
            return vec![active_path];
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
        if ch != '"' {
            break;
        }
        chars.next();
        tokens.push(read_quoted_vdf_token(&mut chars));
        if tokens.len() == 2 {
            return Some((tokens.remove(0), tokens.remove(0)));
        }
    }
    None
}

pub fn parse_library_folders_vdf(content: &str) -> Vec<PathBuf> {
    content
        .lines()
        .filter_map(parse_vdf_kv_line)
        .filter(|(k, v)| k.eq_ignore_ascii_case("path") && !v.trim().is_empty())
        .map(|(_, v)| PathBuf::from(v))
        .collect()
}

pub fn parse_appmanifest_acf(content: &str) -> Option<SteamGame> {
    let mut appid = None;
    let mut name = None;
    for (k, v) in content.lines().filter_map(parse_vdf_kv_line) {
        if k.eq_ignore_ascii_case("appid") {
            appid = Some(v);
        } else if k.eq_ignore_ascii_case("name") {
            name = Some(v);
        }
    }
    let game = SteamGame {
        appid: appid?.trim().to_string(),
        name: name?.trim().to_string(),
        is_non_steam: false,
    };
    if game.appid.is_empty() || game.name.is_empty() || is_filtered_steam_tool(&game) {
        return None;
    }
    Some(game)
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

fn collect_library_dirs(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut library_dirs = Vec::new();
    for root in roots {
        if !library_dirs.contains(root) {
            library_dirs.push(root.clone());
        }
        let Ok(content) = fs::read_to_string(root.join("steamapps/libraryfolders.vdf")) else {
            continue;
        };
        for lib_path in parse_library_folders_vdf(&content) {
            if !library_dirs.contains(&lib_path) {
                library_dirs.push(lib_path);
            }
        }
    }
    library_dirs
}

fn parse_appmanifest_entry(entry: &fs::DirEntry) -> Option<SteamGame> {
    let file_name = entry.file_name();
    let name_str = file_name.to_string_lossy();
    if !name_str.starts_with("appmanifest_") || !name_str.ends_with(".acf") {
        return None;
    }
    let content = fs::read_to_string(entry.path()).ok()?;
    parse_appmanifest_acf(&content)
}

fn collect_steam_appmanifests(library_dirs: &[PathBuf]) -> BTreeMap<String, SteamGame> {
    let mut candidates = BTreeMap::new();
    for lib_dir in library_dirs {
        let Ok(entries) = fs::read_dir(lib_dir.join("steamapps")) else {
            continue;
        };
        for game in entries
            .flatten()
            .filter_map(|e| parse_appmanifest_entry(&e))
        {
            candidates.entry(game.appid.clone()).or_insert(game);
        }
    }
    candidates
}

fn collect_non_steam_shortcuts(roots: &[PathBuf], by_appid: &mut BTreeMap<String, SteamGame>) {
    for shortcuts_path in roots.iter().flat_map(|root| find_shortcuts_vdf_paths(root)) {
        let Ok(bytes) = fs::read(&shortcuts_path) else {
            continue;
        };
        for shortcut in parse_shortcuts_vdf(&bytes) {
            by_appid.entry(shortcut.appid.clone()).or_insert(shortcut);
        }
    }
}

pub fn scan_steam_games_from_roots(roots: &[PathBuf]) -> Vec<SteamGame> {
    let library_dirs = collect_library_dirs(roots);
    let steam_candidates = collect_steam_appmanifests(&library_dirs);
    let wanted_appids: HashSet<u32> = steam_candidates
        .keys()
        .filter_map(|id| id.parse::<u32>().ok())
        .collect();
    let app_types = load_steam_app_types(roots, &wanted_appids);

    let mut by_appid: BTreeMap<String, SteamGame> = steam_candidates
        .into_iter()
        .filter(|(appid, _)| {
            appid
                .parse::<u32>()
                .ok()
                .and_then(|id| app_types.get(&id))
                .is_none_or(|t| is_steam_game_app_type(t))
        })
        .collect();

    collect_non_steam_shortcuts(roots, &mut by_appid);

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WrapperTargetMode {
    Desktop,
    SteamDeck,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrapperScriptSpec {
    pub steam_root: PathBuf,
    pub appid: String,
    pub target_gameid: String,
    pub launcher_script: PathBuf,
    pub michadame_pid: u32,
    pub session_id: String,
    pub real_digest: String,
    pub mode: WrapperTargetMode,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArmWrapperRequest {
    pub appid: String,
    pub target_gameid: String,
    pub launcher_script: PathBuf,
    pub michadame_pid: u32,
    pub session_id: String,
    pub mode: WrapperTargetMode,
}

struct WrapperDirPaths {
    dir: PathBuf,
    wrapper: PathBuf,
    real: PathBuf,
    meta: PathBuf,
    tmp: PathBuf,
}

impl WrapperDirPaths {
    fn new(dir: PathBuf) -> Self {
        let wrapper = dir.join("steam-launch-wrapper");
        let real = dir.join("steam-launch-wrapper.real");
        let meta = dir.join(WRAPPER_META_FILENAME);
        let tmp = dir.join(WRAPPER_TMP_FILENAME);
        Self {
            dir,
            wrapper,
            real,
            meta,
            tmp,
        }
    }
}

const DESKTOP_WRAPPER_TEMPLATE: &str = r#"#!/bin/sh
@WRAPPER_MARKER@
@WRAPPER_SESSION_PREFIX@@CLEAN_SESSION@
@WRAPPER_DIGEST_PREFIX@@CLEAN_DIGEST@
{
    SELF="$0"
    REAL="${SELF}.real"
    STEAM_ROOT=@QUOTED_ROOT@
    TARGET_APPID=@QUOTED_TARGET@
    TARGET_APPID_NUM=@QUOTED_APPID_NUM@
    TARGET_GAMEID=@QUOTED_GAMEID@
    MICHADAME_PID="@MICHADAME_PID@"
    MICHADAME_SESSION=@QUOTED_SESSION@
    LAUNCHER_SCRIPT=@QUOTED_LAUNCHER@

    restore_all() {
        for dir in "$STEAM_ROOT/steamrt64" "$STEAM_ROOT/ubuntu12_32"; do
            if [ -f "$dir/steam-launch-wrapper.real" ] && [ -f "$dir/steam-launch-wrapper" ]; then
                if grep -Fxq '@WRAPPER_MARKER@' "$dir/steam-launch-wrapper" 2>/dev/null && \
                   grep -Fxq "@WRAPPER_SESSION_PREFIX@$MICHADAME_SESSION" "$dir/steam-launch-wrapper" 2>/dev/null; then
                    mv -f "$dir/steam-launch-wrapper.real" "$dir/steam-launch-wrapper" 2>/dev/null || true
                    rm -f "$dir/@WRAPPER_META_FILENAME@" 2>/dev/null || true
                fi
            fi
        done
    }

    if ! kill -0 "$MICHADAME_PID" 2>/dev/null; then
        restore_all
        if [ -x "$REAL" ]; then
            exec "$REAL" "$@"
        fi
        exec "$SELF" "$@"
    fi

    is_target=0
    explicit_appid=0
    is_install=0
    for arg in "$@"; do
        case "$arg" in
            AppId=*) explicit_appid=1; [ "$arg" != "$TARGET_APPID" ] || is_target=1 ;;
            Install=1) is_install=1 ;;
        esac
    done
    if [ "$explicit_appid" = "0" ] && { [ "${SteamAppId:-}" = "$TARGET_APPID_NUM" ] || [ "${SteamGameId:-}" = "$TARGET_APPID_NUM" ] || [ "${SteamGameId:-}" = "$TARGET_GAMEID" ]; }; then
        is_target=1
    fi

    if [ "$is_install" = "1" ]; then
        if [ -x "$REAL" ]; then
            exec "$REAL" "$@"
        fi
        restore_all
        exec "$SELF" "$@"
    fi

    restore_all

    if [ -n "${GAMESCOPE_WAYLAND_DISPLAY:-}" ] || [ "${PULSE_SINK:-}" = "michadame_gamescope" ]; then
        exec "$SELF" "$@"
    fi

    if [ "$is_target" = "1" ] && [ -x "$LAUNCHER_SCRIPT" ]; then
        exec "$LAUNCHER_SCRIPT" "$SELF" "$@"
    fi

    exec "$SELF" "$@"
}
"#;

fn strip_newlines(s: &str) -> String {
    s.chars().filter(|&c| c != '\n' && c != '\r').collect()
}

pub fn build_ephemeral_wrapper_script(
    steam_root: &Path,
    appid: &str,
    launcher_script: &Path,
    michadame_pid: u32,
) -> String {
    let is_non_steam = appid.parse::<u32>().is_ok_and(|id| id >= 0x8000_0000);
    let spec = WrapperScriptSpec {
        steam_root: steam_root.to_path_buf(),
        appid: appid.to_string(),
        target_gameid: target_game_id_for_appid(appid, is_non_steam),
        launcher_script: launcher_script.to_path_buf(),
        michadame_pid,
        session_id: next_wrapper_session_id(michadame_pid),
        real_digest: "0:0000000000000000".to_string(),
        mode: WrapperTargetMode::Desktop,
    };
    build_ephemeral_wrapper_script_with_session(&spec)
}

pub fn build_ephemeral_wrapper_script_with_session(spec: &WrapperScriptSpec) -> String {
    build_wrapper(spec)
}

fn build_deck_wrapper(spec: &WrapperScriptSpec) -> String {
    include_str!("../../scripts/michadame-steam-deck-wrapper.sh")
        .replace("@SESSION_HEADER@", &strip_newlines(&spec.session_id))
        .replace("@DIGEST_HEADER@", &strip_newlines(&spec.real_digest))
        .replace(
            "@STEAM_ROOT@",
            &shell_single_quote(&spec.steam_root.to_string_lossy()),
        )
        .replace("@APPID@", &shell_single_quote(&spec.appid))
        .replace("@GAMEID@", &shell_single_quote(&spec.target_gameid))
        .replace("@PID@", &spec.michadame_pid.to_string())
        .replace("@SESSION@", &shell_single_quote(&spec.session_id))
        .replace(
            "@LAUNCHER@",
            &shell_single_quote(&spec.launcher_script.to_string_lossy()),
        )
        .replace(
            "@FLOCK@",
            &shell_single_quote(&crate::portable::helper_path("flock").to_string_lossy()),
        )
}

fn build_desktop_wrapper(spec: &WrapperScriptSpec) -> String {
    let clean_session = strip_newlines(&spec.session_id);
    let clean_digest = strip_newlines(&spec.real_digest);
    DESKTOP_WRAPPER_TEMPLATE
        .replace("@WRAPPER_MARKER@", WRAPPER_MARKER)
        .replace("@WRAPPER_SESSION_PREFIX@", WRAPPER_SESSION_PREFIX)
        .replace("@WRAPPER_DIGEST_PREFIX@", WRAPPER_DIGEST_PREFIX)
        .replace("@WRAPPER_META_FILENAME@", WRAPPER_META_FILENAME)
        .replace("@CLEAN_SESSION@", &clean_session)
        .replace("@CLEAN_DIGEST@", &clean_digest)
        .replace(
            "@QUOTED_ROOT@",
            &shell_single_quote(&spec.steam_root.to_string_lossy()),
        )
        .replace(
            "@QUOTED_TARGET@",
            &shell_single_quote(&format!("AppId={}", spec.appid)),
        )
        .replace("@QUOTED_APPID_NUM@", &shell_single_quote(&spec.appid))
        .replace("@QUOTED_GAMEID@", &shell_single_quote(&spec.target_gameid))
        .replace("@MICHADAME_PID@", &spec.michadame_pid.to_string())
        .replace("@QUOTED_SESSION@", &shell_single_quote(&clean_session))
        .replace(
            "@QUOTED_LAUNCHER@",
            &shell_single_quote(&spec.launcher_script.to_string_lossy()),
        )
}

fn build_wrapper(spec: &WrapperScriptSpec) -> String {
    match spec.mode {
        WrapperTargetMode::SteamDeck => build_deck_wrapper(spec),
        WrapperTargetMode::Desktop => build_desktop_wrapper(spec),
    }
}

pub fn restore_steam_launch_wrappers() {
    let roots = find_steam_roots();
    restore_steam_launch_wrappers_in_roots(&roots);
}

pub fn restore_steam_launch_wrappers_in_roots(roots: &[PathBuf]) {
    restore_steam_launch_wrappers_for_session(roots, None);
}

fn read_wrapper_meta_file(path: &Path) -> Option<WrapperOwnershipMeta> {
    let bytes = fs::read(path).ok()?;
    parse_wrapper_metadata(&String::from_utf8_lossy(&bytes))
}

fn cleanup_stale_meta_without_real(paths: &WrapperDirPaths, expected_session: Option<&str>) {
    if !paths.meta.is_file() {
        return;
    }
    let should_remove = match expected_session {
        None => true,
        Some(req_session) => {
            read_wrapper_meta_file(&paths.meta).is_some_and(|m| m.session_id == req_session)
        }
    };
    if should_remove {
        let _ = fs::remove_file(&paths.meta);
    }
}

fn verify_real_digest_for_restore(paths: &WrapperDirPaths, expected_digest: &str) -> bool {
    let Ok(actual_real_digest) = compute_file_digest(&paths.real) else {
        tracing::warn!(
            "Refusing to restore {}: failed to digest {}",
            paths.wrapper.display(),
            paths.real.display()
        );
        return false;
    };
    if actual_real_digest != expected_digest {
        tracing::warn!(
            "Refusing to restore {}: {} digest mismatch (expected {}, got {})",
            paths.wrapper.display(),
            paths.real.display(),
            expected_digest,
            actual_real_digest
        );
        return false;
    }
    true
}

fn restore_from_wrapper_meta(
    paths: &WrapperDirPaths,
    w_meta: &WrapperOwnershipMeta,
    meta_file_meta: Option<&WrapperOwnershipMeta>,
    expected_session: Option<&str>,
) {
    if expected_session.is_some_and(|req| w_meta.session_id != req) {
        return;
    }
    if meta_file_meta
        .is_some_and(|m| m.session_id != w_meta.session_id || m.real_digest != w_meta.real_digest)
    {
        tracing::warn!(
            "Refusing to restore {}: wrapper header and companion metadata disagree",
            paths.wrapper.display()
        );
        return;
    }
    if !verify_real_digest_for_restore(paths, &w_meta.real_digest) {
        return;
    }
    if let Err(e) = fs::rename(&paths.real, &paths.wrapper) {
        tracing::warn!(
            "Failed to restore {} -> {}: {e}",
            paths.real.display(),
            paths.wrapper.display()
        );
    } else {
        let _ = fs::remove_file(&paths.meta);
        tracing::info!("Restored original {}", paths.wrapper.display());
    }
}

fn restore_when_unmarked(
    paths: &WrapperDirPaths,
    meta_file_meta: Option<&WrapperOwnershipMeta>,
    has_wrapper_file: bool,
    expected_session: Option<&str>,
) {
    let Some(m_meta) = meta_file_meta else {
        return;
    };
    if expected_session.is_some_and(|req| m_meta.session_id != req) {
        return;
    }
    if compute_file_digest(&paths.real).ok().as_deref() != Some(m_meta.real_digest.as_str()) {
        return;
    }
    if has_wrapper_file {
        // Steam (or another external update) replaced `steam-launch-wrapper` with a new
        // non-wrapper file while Michadame was armed. Preserve it and drop obsolete backup.
        let _ = fs::remove_file(&paths.real);
        let _ = fs::remove_file(&paths.meta);
        tracing::info!(
            "Detected external update to {}; preserved updated file and removed obsolete backup {}",
            paths.wrapper.display(),
            paths.real.display()
        );
    } else if fs::rename(&paths.real, &paths.wrapper).is_ok() {
        let _ = fs::remove_file(&paths.meta);
        tracing::info!(
            "Recovered missing {} from verified backup {}",
            paths.wrapper.display(),
            paths.real.display()
        );
    }
}

fn restore_wrapper_dir(paths: &WrapperDirPaths, expected_session: Option<&str>) {
    if expected_session.is_none() && paths.tmp.is_file() {
        let _ = fs::remove_file(&paths.tmp);
    }
    if !paths.real.is_file() {
        cleanup_stale_meta_without_real(paths, expected_session);
        return;
    }
    let meta_file_meta = read_wrapper_meta_file(&paths.meta);
    let wrapper_bytes = fs::read(&paths.wrapper).ok();
    let wrapper_meta = wrapper_bytes
        .as_deref()
        .and_then(|b| parse_wrapper_metadata(&String::from_utf8_lossy(b)));
    let wrapper_has_marker = wrapper_bytes
        .as_deref()
        .is_some_and(|b| has_michadame_wrapper_marker(&String::from_utf8_lossy(b)));

    if let Some(ref w_meta) = wrapper_meta {
        restore_from_wrapper_meta(paths, w_meta, meta_file_meta.as_ref(), expected_session);
    } else if !wrapper_has_marker {
        restore_when_unmarked(
            paths,
            meta_file_meta.as_ref(),
            wrapper_bytes.is_some(),
            expected_session,
        );
    }
}

pub fn restore_steam_launch_wrappers_for_session(
    roots: &[PathBuf],
    expected_session: Option<&str>,
) {
    for root in roots {
        for sub in ["steamrt64", "ubuntu12_32"] {
            let paths = WrapperDirPaths::new(root.join(sub));
            restore_wrapper_dir(&paths, expected_session);
        }
    }
}

fn rollback_armed_dirs(armed_dirs: &[PathBuf]) {
    for dir in armed_dirs.iter().rev() {
        let paths = WrapperDirPaths::new(dir.clone());
        let _ = fs::remove_file(&paths.tmp);
        if paths.real.is_file() {
            let _ = fs::rename(&paths.real, &paths.wrapper);
        }
        let _ = fs::remove_file(&paths.meta);
    }
}

pub fn arm_steam_launch_wrapper_in_roots(
    roots: &[PathBuf],
    appid: &str,
    launcher_script: &Path,
    michadame_pid: u32,
) -> Result<Vec<PathBuf>> {
    let is_non_steam = appid.parse::<u32>().is_ok_and(|id| id >= 0x8000_0000);
    let request = ArmWrapperRequest {
        appid: appid.to_string(),
        target_gameid: target_game_id_for_appid(appid, is_non_steam),
        launcher_script: launcher_script.to_path_buf(),
        michadame_pid,
        session_id: next_wrapper_session_id(michadame_pid),
        mode: WrapperTargetMode::Desktop,
    };
    arm_steam_launch_wrapper_in_roots_with_session(roots, &request)
}

pub fn arm_steam_launch_wrapper_in_roots_with_session(
    roots: &[PathBuf],
    request: &ArmWrapperRequest,
) -> Result<Vec<PathBuf>> {
    arm_wrapper(roots, request)
}

fn check_armable_wrapper_dir(paths: &WrapperDirPaths) -> Result<bool> {
    match fs::symlink_metadata(&paths.real) {
        Ok(_) => anyhow::bail!(
            "Refusing to arm {}: unowned or unrestorable backup {} already exists",
            paths.wrapper.display(),
            paths.real.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(e).with_context(|| {
                format!("Failed to inspect backup path {}", paths.real.display())
            });
        }
    }
    match fs::metadata(&paths.wrapper) {
        Ok(m) => Ok(m.is_file()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e)
            .with_context(|| format!("Failed to inspect wrapper path {}", paths.wrapper.display())),
    }
}

fn write_executable_wrapper(tmp_path: &Path, script_content: &str) -> Result<()> {
    fs::write(tmp_path, script_content.as_bytes()).with_context(|| {
        format!(
            "Failed to write temporary wrapper to {}",
            tmp_path.display()
        )
    })?;
    let mut perms = fs::metadata(tmp_path)?.permissions();
    perms.set_mode(0o755);
    fs::set_permissions(tmp_path, perms)?;
    Ok(())
}

fn publish_wrapper_in_dir(
    root: &Path,
    paths: &WrapperDirPaths,
    request: &ArmWrapperRequest,
) -> Result<()> {
    let orig_bytes = fs::read(&paths.wrapper)
        .with_context(|| format!("Failed to read {}", paths.wrapper.display()))?;
    if has_michadame_wrapper_marker(&String::from_utf8_lossy(&orig_bytes)) {
        anyhow::bail!(
            "Refusing to arm {}: file is already a Michadame wrapper without a valid backup",
            paths.wrapper.display()
        );
    }

    let real_digest = compute_content_digest(&orig_bytes);
    let meta = WrapperOwnershipMeta {
        session_id: request.session_id.clone(),
        real_digest: real_digest.clone(),
    };
    let script_content = build_wrapper(&WrapperScriptSpec {
        steam_root: root.to_path_buf(),
        appid: request.appid.clone(),
        target_gameid: request.target_gameid.clone(),
        launcher_script: request.launcher_script.clone(),
        michadame_pid: request.michadame_pid,
        session_id: request.session_id.clone(),
        real_digest,
        mode: request.mode,
    });
    write_executable_wrapper(&paths.tmp, &script_content)?;
    fs::write(&paths.meta, format_wrapper_metadata(&meta).as_bytes()).with_context(|| {
        format!(
            "Failed to write wrapper metadata to {}",
            paths.meta.display()
        )
    })?;
    swap_wrapper_files(paths)
}

fn swap_wrapper_files(paths: &WrapperDirPaths) -> Result<()> {
    fs::rename(&paths.wrapper, &paths.real).with_context(|| {
        format!(
            "Failed to move {} to {}",
            paths.wrapper.display(),
            paths.real.display()
        )
    })?;
    if let Err(e) = fs::rename(&paths.tmp, &paths.wrapper) {
        let _ = fs::rename(&paths.real, &paths.wrapper);
        let _ = fs::remove_file(&paths.meta);
        let _ = fs::remove_file(&paths.tmp);
        return Err(e).with_context(|| {
            format!(
                "Failed to publish ephemeral wrapper to {}",
                paths.wrapper.display()
            )
        });
    }
    Ok(())
}

fn arm_single_wrapper_dir(
    root: &Path,
    paths: &WrapperDirPaths,
    request: &ArmWrapperRequest,
) -> Result<bool> {
    if !check_armable_wrapper_dir(paths)? {
        return Ok(false);
    }
    if let Err(e) = publish_wrapper_in_dir(root, paths, request) {
        let _ = fs::remove_file(&paths.tmp);
        let _ = fs::remove_file(&paths.meta);
        return Err(e);
    }
    Ok(true)
}

fn arm_wrapper(roots: &[PathBuf], request: &ArmWrapperRequest) -> Result<Vec<PathBuf>> {
    if request.session_id.trim().is_empty() {
        anyhow::bail!("Wrapper session ID must not be empty");
    }
    restore_steam_launch_wrappers_in_roots(roots);

    let mut armed = Vec::new();
    let mut armed_dirs = Vec::new();
    for root in roots {
        for sub in ["steamrt64", "ubuntu12_32"] {
            let paths = WrapperDirPaths::new(root.join(sub));
            match arm_single_wrapper_dir(root, &paths, request) {
                Ok(true) => {
                    armed_dirs.push(paths.dir);
                    armed.push(paths.wrapper);
                }
                Ok(false) => {}
                Err(e) => {
                    rollback_armed_dirs(&armed_dirs);
                    return Err(e);
                }
            }
        }
    }
    Ok(armed)
}

pub fn launch_steam_game(game: &SteamGame, launcher_script_str: &str) -> Result<()> {
    launch_game(game, launcher_script_str, WrapperTargetMode::Desktop)
}

pub fn launch_steam_deck_game(game: &SteamGame, launcher_script: &str) -> Result<()> {
    launch_game(game, launcher_script, WrapperTargetMode::SteamDeck)
}

fn validate_launcher_script(launcher_script_str: &str) -> Result<PathBuf> {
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
    Ok(launcher_path)
}

fn spawn_steam_and_schedule_restore(
    game: &SteamGame,
    roots: Vec<PathBuf>,
    session_id: String,
    mode: WrapperTargetMode,
) -> Result<()> {
    let args = game.steam_launch_args();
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
    let timeout_secs = match mode {
        WrapperTargetMode::SteamDeck => 300,
        WrapperTargetMode::Desktop => 30,
    };
    let _ = std::thread::Builder::new()
        .name("steam-wrapper-restore".to_string())
        .spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(timeout_secs));
            restore_steam_launch_wrappers_for_session(&roots, Some(&session_id));
        });
    Ok(())
}

fn launch_game(game: &SteamGame, launcher_script_str: &str, mode: WrapperTargetMode) -> Result<()> {
    let launcher_path = validate_launcher_script(launcher_script_str)?;
    let roots = find_steam_roots();
    if roots.is_empty() {
        anyhow::bail!("Could not locate local Steam installation directory.");
    }

    let pid = std::process::id();
    let session_id = next_wrapper_session_id(pid);
    let armed = arm_wrapper(
        &roots,
        &ArmWrapperRequest {
            appid: game.appid.clone(),
            target_gameid: game.launch_game_id(),
            launcher_script: launcher_path.clone(),
            michadame_pid: pid,
            session_id: session_id.clone(),
            mode,
        },
    )?;
    if armed.is_empty() {
        anyhow::bail!("Could not find steam-launch-wrapper in Steam installation.");
    }

    tracing::info!(
        "Launching Steam game '{}' (AppId={}) with args {:?} via wrapper {} (session={})",
        game.name,
        game.appid,
        game.steam_launch_args(),
        launcher_path.display(),
        session_id
    );
    spawn_steam_and_schedule_restore(game, roots, session_id, mode)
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
            &ArmWrapperRequest {
                appid: "1234".to_string(),
                target_gameid: "1234".to_string(),
                launcher_script: launcher,
                michadame_pid: u32::MAX,
                session_id: "namespace-test".to_string(),
                mode: WrapperTargetMode::SteamDeck,
            },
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
                build_wrapper(&WrapperScriptSpec {
                    steam_root: root.path().to_path_buf(),
                    appid: "1234".to_string(),
                    target_gameid: "1234".to_string(),
                    launcher_script: launcher,
                    michadame_pid: std::process::id(),
                    session_id: "deck-test".to_string(),
                    real_digest: "unused".to_string(),
                    mode: if deck {
                        WrapperTargetMode::SteamDeck
                    } else {
                        WrapperTargetMode::Desktop
                    },
                }),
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
        arm_steam_launch_wrapper_in_roots_with_session(
            &roots,
            &ArmWrapperRequest {
                appid: "1001".to_string(),
                target_gameid: "1001".to_string(),
                launcher_script: launcher.clone(),
                michadame_pid: pid,
                session_id: session_a.clone(),
                mode: WrapperTargetMode::Desktop,
            },
        )
        .unwrap();
        let wrapper_a = fs::read_to_string(rt64.join("steam-launch-wrapper")).unwrap();
        assert!(wrapper_a.contains(&format!("{WRAPPER_SESSION_PREFIX}{session_a}")));
        assert!(wrapper_a.contains("AppId=1001"));

        // Launch B arms wrappers with session_b before Launch A's 30s cleanup fires
        arm_steam_launch_wrapper_in_roots_with_session(
            &roots,
            &ArmWrapperRequest {
                appid: "2002".to_string(),
                target_gameid: "2002".to_string(),
                launcher_script: launcher,
                michadame_pid: pid,
                session_id: session_b.clone(),
                mode: WrapperTargetMode::Desktop,
            },
        )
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
            &ArmWrapperRequest {
                appid: "3259780".to_string(),
                target_gameid: "3259780".to_string(),
                launcher_script: launcher,
                michadame_pid: pid,
                session_id: session_id.clone(),
                mode: WrapperTargetMode::Desktop,
            },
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
        let expected_hash_appid = compute_shortcut_appid(&ShortcutIdentity {
            exe: exe_for_hash.to_string(),
            app_name: "Chiaki".to_string(),
        });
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
                    build_wrapper(&WrapperScriptSpec {
                        steam_root: root.path().to_path_buf(),
                        appid: shortcut_appid.to_string(),
                        target_gameid: shortcut_gameid.clone(),
                        launcher_script: launcher,
                        michadame_pid: std::process::id(),
                        session_id: "non-steam-test".to_string(),
                        real_digest: "unused".to_string(),
                        mode: if deck {
                            WrapperTargetMode::SteamDeck
                        } else {
                            WrapperTargetMode::Desktop
                        },
                    }),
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
