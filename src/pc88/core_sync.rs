use super::Pc88Event;
use anyhow::{Context, Result};
use crossbeam_channel::Sender;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

/// URL for the official Libretro nightly Linux x86_64 Quasi88 core archive.
pub const QUASI88_LIBRETRO_URL: &str =
    "https://buildbot.libretro.com/nightly/linux/x86_64/latest/quasi88_libretro.so.zip";

/// Returns the base data directory used for PC-88 cores, BIOS/ROMs, and saves:
/// `~/.local/share/michadame/pc88` (falling back to `/tmp/michadame-pc88`).
pub fn pc88_base_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("michadame").join("pc88");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("michadame")
                .join("pc88");
        }
    }
    std::env::temp_dir().join("michadame-pc88")
}

pub fn pc88_cores_dir() -> PathBuf {
    pc88_base_dir().join("cores")
}

pub fn pc88_system_dir() -> PathBuf {
    pc88_base_dir().join("system")
}

pub fn pc88_saves_dir() -> PathBuf {
    pc88_base_dir().join("saves")
}

pub fn pc88_disk_cache_dir() -> PathBuf {
    pc88_base_dir().join("disk_cache")
}

/// Ensures the Libretro system directory `<system_dir>/quasi88` exists and seeds it with
/// any PC-88 BIOS/Kanji/Dictionary ROMs found on the system or inside the user's `games_dir`
/// (including automatically splitting 112KB `PC88.ROM` bundles into Quasi88's individual ROM files).
pub fn ensure_pc88_system_dir(games_dir: Option<&str>) -> Result<PathBuf> {
    let sys_dir = pc88_system_dir();
    let quasi88_dir = sys_dir.join("quasi88");
    fs::create_dir_all(&quasi88_dir).with_context(|| {
        format!(
            "Failed to create PC-88 system directory {}",
            quasi88_dir.display()
        )
    })?;
    fs::create_dir_all(pc88_saves_dir()).ok();
    fs::create_dir_all(pc88_disk_cache_dir()).ok();

    seed_pc88_roms(&quasi88_dir, games_dir);

    Ok(sys_dir)
}

/// Splits a combined 112KB (`114,688` bytes = `0x1C000`) M88/P88SR `PC88.ROM` file into the
/// individual ROM files expected by `quasi88_libretro` (matching `memory_allocate` in Quasi88):
/// - `0x00000..0x08000` (32KB) -> `N88.ROM`
/// - `0x0C000..0x0E000` (8KB)  -> `N88_0.ROM`
/// - `0x0E000..0x10000` (8KB)  -> `N88_1.ROM`
/// - `0x10000..0x12000` (8KB)  -> `N88_2.ROM`
/// - `0x12000..0x14000` (8KB)  -> `N88_3.ROM`
/// - `0x14000..0x16000` (8KB)  -> `DISK.ROM`
/// - `0x16000..0x1C000` (24KB) + `0x08000..0x0A000` (8KB) -> `N80.ROM` (32KB)
pub fn split_combined_pc88_rom(pc88_rom_bytes: &[u8], dest_dir: &Path) -> Result<()> {
    if pc88_rom_bytes.len() < 0x1C000 {
        anyhow::bail!(
            "PC88.ROM is too small ({} bytes, expected >= 114688)",
            pc88_rom_bytes.len()
        );
    }

    let write_if_different = |name: &str, bytes: &[u8]| -> Result<()> {
        let target = dest_dir.join(name);
        if fs::read(&target).ok().as_deref() != Some(bytes) {
            fs::write(&target, bytes)?;
        }
        Ok(())
    };

    write_if_different("N88.ROM", &pc88_rom_bytes[0x00000..0x08000])?;
    write_if_different("N88_0.ROM", &pc88_rom_bytes[0x0C000..0x0E000])?;
    write_if_different("N88_1.ROM", &pc88_rom_bytes[0x0E000..0x10000])?;
    write_if_different("N88_2.ROM", &pc88_rom_bytes[0x10000..0x12000])?;
    write_if_different("N88_3.ROM", &pc88_rom_bytes[0x12000..0x14000])?;
    write_if_different("DISK.ROM", &pc88_rom_bytes[0x14000..0x14800])?;

    let mut n80 = Vec::with_capacity(0x8000);
    n80.extend_from_slice(&pc88_rom_bytes[0x16000..0x1C000]);
    n80.extend_from_slice(&pc88_rom_bytes[0x08000..0x0A000]);
    write_if_different("N80.ROM", &n80)?;

    Ok(())
}

const MIN_CORE_SO_BYTES: u64 = 200_000;

fn collect_game_roots(games_dir: Option<&str>) -> Vec<PathBuf> {
    let mut game_roots: Vec<PathBuf> = games_dir
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .into_iter()
        .collect();
    if let Ok(home) = std::env::var("HOME") {
        let default_gamelist = PathBuf::from(home).join("Games/PC88/GameList");
        if default_gamelist.is_dir() && !game_roots.contains(&default_gamelist) {
            game_roots.push(default_gamelist);
        }
    }
    game_roots
}

const ROM_HOME_SUBDIRS: &[&str] = &[
    ".config/retroarch/system/quasi88",
    ".config/retroarch/system",
    ".quasi88/rom",
    ".quasi88",
    "Games/PC88/ROM",
    "Games/PC88/bios",
];

const ROM_GAME_ROOT_SUBDIRS: &[&str] = &[
    "",
    "R/rom_88fa",
    "R/rom_88ma2",
    "R/rom_98dop",
    "K/kanji_88",
    "M/mc",
    "R/rythm_98",
];

fn collect_rom_candidate_dirs(games_dir: Option<&str>) -> Vec<PathBuf> {
    let home_dirs = std::env::var("HOME").into_iter().flat_map(|home| {
        let home_path = PathBuf::from(home);
        ROM_HOME_SUBDIRS
            .iter()
            .map(move |sub| home_path.join(sub))
            .collect::<Vec<_>>()
    });
    let game_dirs = collect_game_roots(games_dir).into_iter().flat_map(|root| {
        ROM_GAME_ROOT_SUBDIRS
            .iter()
            .map(move |sub| {
                if sub.is_empty() {
                    root.clone()
                } else {
                    root.join(sub)
                }
            })
            .collect::<Vec<_>>()
    });
    home_dirs.chain(game_dirs).collect()
}

fn canonical_rom_dest_name(upper: &str) -> Option<&str> {
    match upper {
        "N88.ROM" | "N88_0.ROM" | "N88_1.ROM" | "N88_2.ROM" | "N88_3.ROM" | "N88EXT0.ROM"
        | "N88EXT1.ROM" | "N88EXT2.ROM" | "N88EXT3.ROM" | "N80.ROM" | "N88N.ROM" | "DISK.ROM"
        | "N88SUB.ROM" | "KANJI1.ROM" | "N88KNJ1.ROM" | "KANJI2.ROM" | "N88KNJ2.ROM"
        | "JISYO.ROM" | "N88JISHO.ROM" | "FONT.ROM" | "FONT2.ROM" | "FONT3.ROM" => Some(upper),
        s if s.starts_with("2608_") && s.ends_with(".WAV") => Some(upper),
        _ => None,
    }
}

fn try_split_pc88_bundle(path: &Path, quasi88_dir: &Path) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    bytes.len() >= 0x1C000 && split_combined_pc88_rom(&bytes, quasi88_dir).is_ok()
}

fn seed_rom_file(path: &Path, quasi88_dir: &Path, split_bundle_done: &mut bool) {
    let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
        return;
    };
    let upper = fname.to_ascii_uppercase();
    if upper == "PC88.ROM" {
        if !*split_bundle_done && try_split_pc88_bundle(path, quasi88_dir) {
            *split_bundle_done = true;
        }
        return;
    }

    let Some(dest_name) = canonical_rom_dest_name(&upper) else {
        return;
    };
    let dest = quasi88_dir.join(dest_name);
    if !dest.exists() {
        let _ = fs::copy(path, &dest);
    }
}

fn seed_roms_from_dir(src_dir: &Path, quasi88_dir: &Path, split_bundle_done: &mut bool) {
    let Ok(entries) = fs::read_dir(src_dir) else {
        return;
    };
    for path in entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
    {
        seed_rom_file(&path, quasi88_dir, split_bundle_done);
    }
}

fn seed_pc88_roms(quasi88_dir: &Path, games_dir: Option<&str>) {
    let mut split_bundle_done = false;
    for src_dir in collect_rom_candidate_dirs(games_dir)
        .into_iter()
        .filter(|dir| dir.is_dir())
    {
        seed_roms_from_dir(&src_dir, quasi88_dir, &mut split_bundle_done);
    }
}

fn is_valid_core_binary(path: &Path) -> bool {
    path.is_file() && fs::metadata(path).is_ok_and(|meta| meta.len() > MIN_CORE_SO_BYTES)
}

fn local_quasi88_core_candidates() -> Vec<PathBuf> {
    const HOME_CORES: &[&str] = &[
        ".config/retroarch/cores/quasi88_libretro.so",
        ".var/app/org.libretro.RetroArch/config/retroarch/cores/quasi88_libretro.so",
    ];
    const SYSTEM_CORES: &[&str] = &[
        "/usr/lib/libretro/quasi88_libretro.so",
        "/usr/lib64/libretro/quasi88_libretro.so",
        "/usr/lib/x86_64-linux-gnu/libretro/quasi88_libretro.so",
    ];

    let home_candidates = std::env::var("HOME").into_iter().flat_map(|home| {
        let hp = PathBuf::from(home);
        HOME_CORES
            .iter()
            .map(move |rel| hp.join(rel))
            .collect::<Vec<_>>()
    });
    let sys_candidates = SYSTEM_CORES.iter().map(PathBuf::from);
    home_candidates.chain(sys_candidates).collect()
}

fn try_copy_local_core(target_so: &Path) -> Result<bool> {
    let Some(candidate) = local_quasi88_core_candidates()
        .into_iter()
        .find(|cand| is_valid_core_binary(cand))
    else {
        return Ok(false);
    };
    fs::copy(&candidate, target_so)?;
    Ok(true)
}

fn emit_sync_progress(event_tx: Option<&Sender<Pc88Event>>, message: &str) {
    if let Some(tx) = event_tx {
        let _ = tx.send(Pc88Event::SyncProgress(message.to_string()));
    }
}

fn download_quasi88_archive() -> Result<Vec<u8>> {
    let response = ureq::get(QUASI88_LIBRETRO_URL)
        .timeout(std::time::Duration::from_secs(60))
        .call()
        .context("Failed to download quasi88_libretro.so.zip from Libretro buildbot")?;

    let mut zip_bytes = Vec::with_capacity(1_500_000);
    response
        .into_reader()
        .take(25 * 1024 * 1024)
        .read_to_end(&mut zip_bytes)
        .context("Failed to read quasi88_libretro.so.zip payload")?;
    Ok(zip_bytes)
}

fn extract_quasi88_from_zip(zip_bytes: &[u8], cores_dir: &Path, target_so: &Path) -> Result<()> {
    let cursor = std::io::Cursor::new(zip_bytes);
    let mut archive =
        zip::ZipArchive::new(cursor).context("Failed to open quasi88_libretro.so.zip archive")?;

    let tmp_so = cores_dir.join("quasi88_libretro.so.tmp");
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        if !entry.name().ends_with("quasi88_libretro.so") {
            continue;
        }
        let mut buf = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut buf)?;
        fs::write(&tmp_so, &buf)
            .with_context(|| format!("Failed to write {}", tmp_so.display()))?;
        fs::rename(&tmp_so, target_so)
            .with_context(|| format!("Failed to move {} into place", target_so.display()))?;
        return Ok(());
    }

    anyhow::bail!("quasi88_libretro.so was not found inside downloaded archive")
}

/// Ensures `quasi88_libretro.so` is present in `~/.local/share/michadame/pc88/cores/`,
/// copying from a local RetroArch installation if available or downloading from Libretro buildbot.
pub fn ensure_quasi88_core(event_tx: Option<&Sender<Pc88Event>>) -> Result<PathBuf> {
    let cores_dir = pc88_cores_dir();
    fs::create_dir_all(&cores_dir).with_context(|| {
        format!(
            "Failed to create PC-88 cores directory {}",
            cores_dir.display()
        )
    })?;

    let target_so = cores_dir.join("quasi88_libretro.so");
    if is_valid_core_binary(&target_so) || try_copy_local_core(&target_so)? {
        return Ok(target_so);
    }

    emit_sync_progress(
        event_tx,
        "Downloading NEC PC-88 core (quasi88_libretro.so) from Libretro buildbot...",
    );
    tracing::info!(
        "Downloading Quasi88 Libretro core from {}",
        QUASI88_LIBRETRO_URL
    );

    let zip_bytes = download_quasi88_archive()?;
    emit_sync_progress(event_tx, "Extracting quasi88_libretro.so...");
    extract_quasi88_from_zip(&zip_bytes, &cores_dir, &target_so)?;

    tracing::info!("Quasi88 Libretro core installed at {}", target_so.display());
    Ok(target_so)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_split_combined_pc88_rom() {
        let mut fake_rom = vec![0u8; 0x1C000];
        fake_rom[0x00000] = 0xAA; // N88.ROM start
        fake_rom[0x0C000] = 0xBB; // N88_0.ROM start
        fake_rom[0x0E000] = 0xB1; // N88_1.ROM start
        fake_rom[0x10000] = 0xB2; // N88_2.ROM start
        fake_rom[0x12000] = 0xB3; // N88_3.ROM start
        fake_rom[0x14000] = 0xCC; // DISK.ROM start
        fake_rom[0x16000] = 0xDD; // N80.ROM part 1 start
        fake_rom[0x08000] = 0xEE; // N80.ROM part 2 start

        let tmp =
            std::env::temp_dir().join(format!("michadame_pc88_rom_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        split_combined_pc88_rom(&fake_rom, &tmp).unwrap();

        let n88 = fs::read(tmp.join("N88.ROM")).unwrap();
        assert_eq!(n88.len(), 0x8000);
        assert_eq!(n88[0], 0xAA);

        let n88_0 = fs::read(tmp.join("N88_0.ROM")).unwrap();
        assert_eq!(n88_0.len(), 0x2000);
        assert_eq!(n88_0[0], 0xBB);

        let n88_1 = fs::read(tmp.join("N88_1.ROM")).unwrap();
        assert_eq!(n88_1.len(), 0x2000);
        assert_eq!(n88_1[0], 0xB1);

        let n88_2 = fs::read(tmp.join("N88_2.ROM")).unwrap();
        assert_eq!(n88_2.len(), 0x2000);
        assert_eq!(n88_2[0], 0xB2);

        let n88_3 = fs::read(tmp.join("N88_3.ROM")).unwrap();
        assert_eq!(n88_3.len(), 0x2000);
        assert_eq!(n88_3[0], 0xB3);

        let disk = fs::read(tmp.join("DISK.ROM")).unwrap();
        assert_eq!(disk.len(), 0x800);
        assert_eq!(disk[0], 0xCC);

        let n80 = fs::read(tmp.join("N80.ROM")).unwrap();
        assert_eq!(n80.len(), 0x8000);
        assert_eq!(n80[0], 0xDD);
        assert_eq!(n80[0x6000], 0xEE);

        let _ = fs::remove_dir_all(&tmp);
    }
}
