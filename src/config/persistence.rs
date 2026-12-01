use super::models::{sanitize_opt_f32, DefaultValue, MichadameConfig, Profile};
use crate::app::models::AppState;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{mpsc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CONFIG_SAVE_DEBOUNCE: Duration = Duration::from_millis(250);

enum PersistCommand {
    Save(PathBuf, Box<MichadameConfig>),
    Flush(mpsc::SyncSender<()>),
}

static CONFIG_WORKER: OnceLock<mpsc::Sender<PersistCommand>> = OnceLock::new();

fn config_worker_sender() -> &'static mpsc::Sender<PersistCommand> {
    CONFIG_WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<PersistCommand>();
        let spawn_res = std::thread::Builder::new()
            .name("config-persistence".to_string())
            .spawn(move || {
                run_persistence_worker_loop(rx, |path, cfg| {
                    if let Err(e) = store_config_atomic_at(path, cfg) {
                        tracing::error!("Failed to save configuration: {}", e);
                    }
                });
            });
        if let Err(e) = spawn_res {
            tracing::error!("Failed to spawn config-persistence thread: {}", e);
        }
        tx
    })
}

fn run_persistence_worker_loop<F>(rx: mpsc::Receiver<PersistCommand>, mut writer: F)
where
    F: FnMut(&Path, &MichadameConfig),
{
    while let Ok(first) = rx.recv() {
        let mut pending_saves: Vec<(PathBuf, Box<MichadameConfig>)> = Vec::new();
        let mut flush_waiters: Vec<mpsc::SyncSender<()>> = Vec::new();

        let mut push_cmd = |cmd: PersistCommand| match cmd {
            PersistCommand::Save(path, cfg) => {
                if let Some(existing) = pending_saves.iter_mut().find(|(p, _)| *p == path) {
                    existing.1 = cfg;
                } else {
                    pending_saves.push((path, cfg));
                }
            }
            PersistCommand::Flush(ack) => {
                flush_waiters.push(ack);
            }
        };

        push_cmd(first);
        while let Ok(newer) = rx.try_recv() {
            push_cmd(newer);
        }

        for (path, cfg) in &pending_saves {
            writer(path, cfg);
        }

        for ack in flush_waiters {
            let _ = ack.send(());
        }
    }
}

pub fn shutdown_flush_config_worker() {
    if let Some(tx) = CONFIG_WORKER.get() {
        let (ack_tx, ack_rx) = mpsc::sync_channel(0);
        if tx.send(PersistCommand::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv();
        }
    }
}

pub fn configuration_path(state: &AppState) -> Result<PathBuf, confy::ConfyError> {
    confy::get_configuration_file_path(
        if state.steam_deck.is_some() {
            "michadame-steam-deck"
        } else {
            "michadame"
        },
        None,
    )
}

fn set_private_file_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn parse_backup_timestamp(file_name: &str) -> Option<u64> {
    file_name
        .strip_prefix("config-")?
        .strip_suffix(".toml")?
        .parse::<u64>()
        .ok()
}

fn has_recent_backup(backups_dir: &Path, now_secs: u64) -> bool {
    let Ok(entries) = std::fs::read_dir(backups_dir) else {
        return false;
    };
    entries.filter_map(|e| e.ok()).any(|entry| {
        let name = entry.file_name();
        parse_backup_timestamp(&name.to_string_lossy())
            .is_some_and(|ts| now_secs.saturating_sub(ts) < 60)
    })
}

fn write_timestamped_backup(config_path: &Path, backups_dir: &Path) {
    if std::fs::create_dir_all(backups_dir).is_err() {
        return;
    }
    let now_secs = current_unix_secs();
    if has_recent_backup(backups_dir, now_secs) {
        return;
    }
    let backup_file = backups_dir.join(format!("config-{}.toml", now_secs));
    if std::fs::copy(config_path, &backup_file).is_ok() {
        set_private_file_permissions(&backup_file);
    }
    prune_old_backups(backups_dir, 20);
}

pub fn quarantine_corrupted_config(path: &Path) -> Option<PathBuf> {
    let is_non_empty = path.exists() && std::fs::metadata(path).is_ok_and(|m| m.len() > 0);
    if !is_non_empty {
        return None;
    }
    let backups_dir = path.parent()?.join("backups");
    let _ = std::fs::create_dir_all(&backups_dir);
    let quarantine_path = backups_dir.join(format!("corrupted-{}.toml", current_unix_secs()));
    if std::fs::copy(path, &quarantine_path).is_ok() {
        set_private_file_permissions(&quarantine_path);
        tracing::warn!("Quarantined unreadable config to {:?}", quarantine_path);
        return Some(quarantine_path);
    }
    None
}

pub fn create_rotating_backup(config_path: &Path) {
    if !config_path.exists() {
        return;
    }
    let size = std::fs::metadata(config_path).map(|m| m.len()).unwrap_or(0);
    if size == 0 {
        return;
    }

    // 1. Direct .bak file alongside config
    let bak_path = config_path.with_extension("toml.bak");
    if std::fs::copy(config_path, &bak_path).is_ok() {
        set_private_file_permissions(&bak_path);
    }

    // 2. Timestamped rotating backup in backups/ (rate-limited to at most once every 60 seconds)
    if let Some(parent) = config_path.parent() {
        write_timestamped_backup(config_path, &parent.join("backups"));
    }
}

pub fn prune_old_backups(dir: &Path, max_keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut backups: Vec<(SystemTime, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter(|e| {
            let name = e.file_name();
            let s = name.to_string_lossy();
            s.starts_with("config-") && s.ends_with(".toml")
        })
        .map(|e| {
            let mtime = e
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(UNIX_EPOCH);
            (mtime, e.path())
        })
        .collect();

    if backups.len() > max_keep {
        backups.sort_by_key(|b| b.0); // oldest first
        let to_remove = backups.len() - max_keep;
        for (_, path) in backups.into_iter().take(to_remove) {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub fn store_config_atomic_at(path: &Path, cfg: &MichadameConfig) -> Result<(), confy::ConfyError> {
    create_rotating_backup(path);

    let parent = path.parent().ok_or_else(|| {
        confy::ConfyError::BadConfigDirectory(format!("{:?} is a root or prefix", path))
    })?;
    std::fs::create_dir_all(parent).map_err(confy::ConfyError::DirectoryCreationFailed)?;

    let tmp_path = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("config"),
        std::process::id()
    ));

    confy::store_path(&tmp_path, cfg)?;
    set_private_file_permissions(&tmp_path);

    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(confy::ConfyError::WriteConfigurationFileError(e));
    }

    Ok(())
}

#[cfg(test)]
fn save_replay_config_at(
    path: &std::path::Path,
    replay: &crate::replay::config::ReplayConfig,
) -> Result<(), confy::ConfyError> {
    // Preserve hardware/profile settings and report read failures rather than
    // replacing an unreadable configuration with defaults.
    let mut cfg: MichadameConfig = confy::load_path(path)?;
    cfg.replay = replay.clone();
    store_config_atomic_at(path, &cfg)
}

fn populate_profile_crt_fields(profile: &mut Profile, state: &AppState) {
    profile.video_format_fourcc = state
        .hardware
        .supported_formats
        .get(state.hardware.selected_format_index)
        .map(|f| f.fourcc.clone());
    profile.crt_filter = Some(state.crt_filter.load(Ordering::Relaxed));
    profile.selected_crt_filter = Some(state.selected_crt_filter as u8);
    profile.scaler_filter = Some(state.scaler_filter.load(Ordering::Relaxed));
    profile.color_range = Some(state.color_range.load(Ordering::Relaxed));
    profile.pixelate_filter_enabled = Some(state.video.pixelate_filter_enabled);
    profile.crt_hard_scan = Some(state.crt.hard_scan);
    profile.crt_warp_x = Some(state.crt.warp_x);
    profile.crt_warp_y = Some(state.crt.warp_y);
    profile.crt_shadow_mask = Some(state.crt.shadow_mask);
    profile.crt_brightboost = Some(state.crt.brightboost);
    profile.crt_hard_bloom_pix = Some(state.crt.hard_bloom_pix);
    profile.crt_hard_bloom_scan = Some(state.crt.hard_bloom_scan);
    profile.crt_bloom_amount = Some(state.crt.bloom_amount);
    profile.crt_shape = Some(state.crt.shape);
    profile.crt_hard_pix = Some(state.crt.hard_pix);
    profile.active_halo_preset = Some(state.active_halo_preset.clone());
    profile.active_beam_preset = Some(state.active_beam_preset.clone());
}

fn populate_profile_frame_and_glass_fields(profile: &mut Profile, state: &AppState) {
    profile.use_magenta_background = Some(state.video.use_magenta_background);
    profile.retro_pc_frame = Some(state.video.retro_pc_frame);
    profile.retro_pc_frame_dark_mode = Some(state.video.retro_pc_frame_dark_mode);
    profile.retro_pc_ambient_glow = Some(state.video.retro_pc_ambient_glow);
    profile.retro_software_mouse = Some(state.video.retro_software_mouse);
    profile.lights_off_night_mode = Some(state.video.lights_off_night_mode);
    profile.realistic_light_switch = Some(state.video.realistic_light_switch);
    profile.night_mode_glow_intensity = Some(state.video.night_mode_glow_intensity);
    profile.crt_glass_enabled = Some(state.video.crt_glass_enabled);
    profile.crt_glass_intensity = Some(state.video.crt_glass_intensity);
    profile.crt_glass_glossiness = Some(state.video.crt_glass_glossiness);
    profile.crt_glass_ceiling_light_enabled = Some(state.video.crt_glass_ceiling_light_enabled);
    profile.crt_glass_photographer_enabled = Some(state.video.crt_glass_photographer_enabled);
    profile.crt_glass_photographer_intensity = Some(state.video.crt_glass_photographer_intensity);
    profile.crt_glass_flash_enabled = Some(state.video.crt_glass_flash_enabled);
    profile.crt_glass_flash_intensity = Some(state.video.crt_glass_flash_intensity);
}

fn sanitized_fft_mask_name(raw_name: &str) -> Option<String> {
    if raw_name.trim().is_empty() {
        return None;
    }
    Some(
        crate::config::fft_masks::sanitize_mask_name(raw_name)
            .unwrap_or_else(|_| raw_name.to_string()),
    )
}

fn populate_profile_video_fields(profile: &mut Profile, state: &AppState) {
    profile.horizontal_stretch = Some(state.video.horizontal_stretch);
    profile.fsr1_sharpness = Some(state.video.fsr1_sharpness);
    profile.median_filter_enabled = Some(state.video.median_filter_enabled);
    profile.median_mix = Some(state.video.median_mix);
    profile.deinterlace_filter_enabled = Some(state.video.deinterlace_filter_enabled);
    profile.deinterlace_mode = Some(state.video.deinterlace_mode);
    profile.deinterlace_blend = Some(state.video.deinterlace_blend);
    profile.deinterlace_motion_threshold = Some(state.video.deinterlace_motion_threshold);
    profile.deinterlace_line_spacing = Some(state.video.deinterlace_line_spacing);
    profile.deinterlace_spatial_mix = Some(state.video.deinterlace_spatial_mix);
    profile.brightness = Some(state.video.brightness);
    profile.gamma = Some(state.video.gamma);
    profile.overscan_x = Some(state.video.overscan_x);
    profile.overscan_y = Some(state.video.overscan_y);
    profile.underscan_x = Some(state.video.underscan_x);
    profile.underscan_y = Some(state.video.underscan_y);
    profile.border_crop_left = Some(state.video.border_crop_left);
    profile.border_crop_right = Some(state.video.border_crop_right);
    profile.border_crop_top = Some(state.video.border_crop_top);
    profile.border_crop_bottom = Some(state.video.border_crop_bottom);
    profile.video_resolution =
        (state.hardware.selected_resolution.0 > 0).then_some(state.hardware.selected_resolution);
    profile.video_framerate =
        (state.hardware.selected_framerate > 0).then_some(state.hardware.selected_framerate);
    profile.fft_filter_enabled = Some(state.video.fft_filter_enabled);
    profile.fft_mask_save_name = sanitized_fft_mask_name(&state.fft_mask_save_name);
}

fn populate_profile_beam_and_cathode_fields(profile: &mut Profile, state: &AppState) {
    profile.beam_frames_per_hz = Some(state.beam.frames_per_hz);
    profile.beam_target_hz = Some(state.beam.target_hz);
    profile.beam_gamma = Some(state.beam.gamma);
    profile.beam_gain_vs_blur = Some(state.beam.gain_vs_blur);
    profile.beam_fps_divisor = Some(state.beam.fps_divisor);
    profile.beam_lcd_anti_retention = Some(state.beam.lcd_anti_retention);
    profile.beam_lcd_inversion_compensation_slew = Some(state.beam.lcd_inversion_compensation_slew);
    profile.beam_scan_direction = Some(state.beam.scan_direction);
    profile.beam_splitscreen = Some(state.beam.splitscreen);
    profile.beam_splitscreen_x = Some(state.beam.splitscreen_x);
    profile.beam_splitscreen_y = Some(state.beam.splitscreen_y);
    profile.beam_splitscreen_border_px = Some(state.beam.splitscreen_border_px);
    profile.beam_splitscreen_match_brightness = Some(state.beam.splitscreen_match_brightness);
    profile.cathode_interference_enabled = Some(state.cathode_interference.enabled);
    profile.cathode_intensity = Some(state.cathode_interference.intensity);
    profile.cathode_frequency = Some(state.cathode_interference.frequency);
    profile.cathode_randomization = Some(state.cathode_interference.randomization);
    profile.cathode_electricity_glow = Some(state.cathode_interference.electricity_glow);
    profile.cathode_flicker_depth = Some(state.cathode_interference.flicker_depth);
    profile.cathode_interference = Some(state.cathode_interference.interference);
    profile.cathode_lightbulb_effect = Some(state.cathode_interference.lightbulb_effect);
}

fn populate_profile_audio_and_ui_fields(profile: &mut Profile, state: &AppState) {
    profile.audio_source = state.hardware.selected_audio_source_name.clone();
    profile.audio_buffer_size = Some(state.hardware.audio_buffer_size);
    profile.audio_sample_rate = Some(state.hardware.audio_sample_rate);
    profile.audio_sample_format = Some(state.hardware.audio_sample_format.clone());
    profile.master_volume = Some(state.hardware.master_volume);
    profile.audio_filter = Some(state.replay.config.audio_filter.clone());
    profile.popup_under_crt = Some(state.dict.popup_under_crt);
}

pub fn build_profile_from_state(state: &AppState) -> Profile {
    let mut profile = Profile::default();
    populate_profile_crt_fields(&mut profile, state);
    populate_profile_frame_and_glass_fields(&mut profile, state);
    populate_profile_video_fields(&mut profile, state);
    populate_profile_beam_and_cathode_fields(&mut profile, state);
    populate_profile_audio_and_ui_fields(&mut profile, state);
    profile
}

pub fn sync_active_profile_in_state(state: &mut AppState) {
    state.webcam.config.sync_active_local_profile();
    state.webcam.config.vtuber.sync_active_profile();
    let current_profile_data = build_profile_from_state(state);
    if state.video_player.is_some() {
        state.video_profile = current_profile_data;
    } else if state.gamescope_hook.as_ref().is_some_and(|g| g.is_active) {
        state.gamescope_profile = current_profile_data;
    } else if state.pc98.is_active {
        state.pc98_profile = current_profile_data;
    } else if state.pc88.is_active {
        state.pc88_profile = current_profile_data;
    } else if state.ps5.is_active {
        state.ps5_profile = current_profile_data;
    } else if let Some(deck) = &state.steam_deck {
        match deck.source {
            crate::steam_deck::Source::Steam => state.gamescope_profile = current_profile_data,
            crate::steam_deck::Source::Pc88 => state.pc88_profile = current_profile_data,
            crate::steam_deck::Source::Pc98 => state.pc98_profile = current_profile_data,
        }
    } else {
        state
            .profiles
            .insert(state.active_profile.clone(), current_profile_data);
    }
}

pub fn save_config(state: &mut AppState) {
    sync_active_profile_in_state(state);
    if state.ui.in_egui_frame {
        state.ui.config_save_pending = true;
        state.ui.config_save_deadline = Some(Instant::now() + CONFIG_SAVE_DEBOUNCE);
        return;
    }
    flush_pending_config(state);
}

pub fn flush_pending_config(state: &mut AppState) {
    state.ui.config_save_pending = false;
    state.ui.config_save_deadline = None;
    if cfg!(test) {
        return;
    }
    if let Some(err) = &state.config_load_error {
        tracing::error!(
            "ABORTING save_config: Configuration loading failed at startup ({}). Overwriting is blocked to protect existing data.",
            err
        );
        return;
    }
    let Ok(path) = configuration_path(state) else {
        tracing::error!("Failed to get configuration file path for save_config");
        return;
    };

    sync_active_profile_in_state(state);

    let mut cfg = match &state.loaded_config_base {
        Some(base) => base.clone(),
        None => match confy::load_path::<MichadameConfig>(&path) {
            Ok(loaded) => loaded,
            Err(e) => {
                tracing::error!("Failed to load existing configuration before save: {}", e);
                return;
            }
        },
    };
    populate_config_from_state(&mut cfg, state);
    state.loaded_config_base = Some(cfg.clone());

    if let Err(e) = config_worker_sender().send(PersistCommand::Save(path, Box::new(cfg))) {
        tracing::error!("Failed to enqueue configuration save: {}", e);
    }
}

#[cfg(test)]
pub fn save_config_at(path: &Path, state: &mut AppState) -> Result<(), confy::ConfyError> {
    if let Some(err) = &state.config_load_error {
        tracing::error!(
            "ABORTING save_config: Configuration loading failed at startup ({}). Overwriting is blocked to protect existing data.",
            err
        );
        return Err(confy::ConfyError::GeneralLoadError(std::io::Error::other(
            format!("Configuration loading failed at startup: {}", err),
        )));
    }

    sync_active_profile_in_state(state);
    save_global_hardware_config_at(path, state)
}

pub fn save_global_hardware_config(state: &mut AppState) {
    save_config(state);
}

fn is_default_capture_mode(state: &AppState) -> bool {
    state.video_player.is_none()
        && state.gamescope_hook.is_none()
        && !state.pc98.is_active
        && !state.pc88.is_active
        && !state.ps5.is_active
}

fn populate_config_hardware_and_audio(cfg: &mut MichadameConfig, state: &AppState) {
    cfg.replay = state.replay.config.clone();
    cfg.video_device = Some(state.hardware.selected_video_device.clone());
    cfg.usb_device = state.hardware.selected_usb_device.clone();
    if is_default_capture_mode(state) {
        cfg.video_resolution = (state.hardware.selected_resolution.0 > 0)
            .then_some(state.hardware.selected_resolution);
        cfg.video_framerate =
            (state.hardware.selected_framerate > 0).then_some(state.hardware.selected_framerate);
    }
    cfg.video_hwdec = Some(state.hardware.video_hwdec);
    cfg.reset_usb_on_startup = Some(state.ui.reset_usb_on_startup);
    cfg.has_shown_first_run_warning = Some(!state.ui.show_first_run_dialog);
    cfg.audio_source = state.hardware.selected_audio_source_name.clone();
    cfg.audio_buffer_size = Some(state.hardware.audio_buffer_size);
    cfg.audio_sample_rate = Some(state.hardware.audio_sample_rate);
    cfg.audio_sample_format = Some(state.hardware.audio_sample_format.clone());
    cfg.master_volume = Some(state.hardware.master_volume);
}

fn populate_config_ocr_and_ui(cfg: &mut MichadameConfig, state: &AppState) {
    cfg.ocr_backend = Some(state.ocr.backend);
    cfg.ocr_sticky_distance = Some(state.ocr.sticky_distance);
    cfg.ocr_hide_overlay = Some(state.ocr.hide_overlay);
    cfg.ocr_timeout_seconds = Some(state.ocr.timeout_seconds);
    cfg.ocr_constant_scanning = Some(state.ocr.constant_scanning);
    cfg.ocr_scan_interval_secs = Some(state.ocr.scan_interval_secs);
    cfg.ocr_max_dropoff_secs = Some(state.ocr.max_dropoff_secs);
    cfg.ocr_jitter_tolerance = Some(state.ocr.jitter_tolerance);
    cfg.bank_current_tag = crate::bank::tags::normalize_tag(&state.bank.current_tag);
    cfg.bank_compact_mode = Some(state.bank.compact_mode);
    cfg.ui_scale = state
        .ui
        .scale
        .manual
        .map(crate::ui::scaling::sanitize_manual_scale);
    cfg.popup_under_crt = Some(state.dict.popup_under_crt);
}

fn populate_config_presets_and_subsystems(cfg: &mut MichadameConfig, state: &AppState) {
    cfg.active_halo_preset = state.active_halo_preset.clone();
    cfg.halo_presets = state.halo_presets.clone();
    cfg.active_beam_preset = state.active_beam_preset.clone();
    cfg.beam_presets = state.beam_presets.clone();
    cfg.default_halo = Some(state.halo.clone());
    cfg.default_beam = Some(state.beam_defaults.clone());
    cfg.default_cathode_interference = Some(state.cathode_interference_defaults.clone());
    cfg.retro_pc_system = state.retro_pc_system;
    cfg.gamescope_launcher_script = Some(state.gamescope_launcher_script.clone());
    cfg.selected_steam_game = state.selected_steam_game.clone();
    cfg.twitch = state.twitch.config.clone();
    cfg.mic = state.mic.config.clone();
    cfg.mic.voice_changer = state.mic.config.voice_changer.sanitized();
    cfg.webcam = state.webcam.config.synced_for_save();
    cfg.pc98 = state.pc98.config.clone();
    cfg.pc88 = state.pc88.config.clone();
    let mut ps5_cfg = state.ps5.config.clone();
    ps5_cfg.normalize_framegen();
    cfg.ps5 = ps5_cfg;
    cfg.audio_reactive = state.audio_reactive.clone();
}

fn populate_config_profiles(cfg: &mut MichadameConfig, state: &AppState) {
    let current_profile_data = build_profile_from_state(state);
    cfg.video_profile = Some(state.video_profile.clone());
    cfg.gamescope_profile = Some(state.gamescope_profile.clone());
    cfg.pc98_profile = Some(state.pc98_profile.clone());
    cfg.pc88_profile = Some(state.pc88_profile.clone());
    cfg.ps5_profile = Some(state.ps5_profile.clone());

    if state.video_player.is_some() {
        cfg.video_profile = Some(current_profile_data);
    } else if state.gamescope_hook.as_ref().is_some_and(|g| g.is_active) {
        cfg.gamescope_profile = Some(current_profile_data);
    } else if state.pc98.is_active {
        cfg.pc98_profile = Some(current_profile_data);
    } else if state.pc88.is_active {
        cfg.pc88_profile = Some(current_profile_data);
    } else if state.ps5.is_active {
        cfg.ps5_profile = Some(current_profile_data);
    } else {
        let mut profiles = state.profiles.clone();
        profiles.insert(state.active_profile.clone(), current_profile_data);
        cfg.active_profile = state.active_profile.clone();
        cfg.profiles = profiles;
    }
}

fn apply_steam_deck_config_overrides(
    cfg: &mut MichadameConfig,
    state: &AppState,
    deck: &crate::steam_deck::SteamDeckState,
) {
    cfg.video_device = None;
    cfg.usb_device = None;
    cfg.video_resolution = None;
    cfg.video_framerate = None;
    cfg.reset_usb_on_startup = Some(false);
    cfg.video_profile = None;
    cfg.gamescope_profile = Some(state.gamescope_profile.clone());
    cfg.pc88_profile = Some(state.pc88_profile.clone());
    cfg.pc98_profile = Some(state.pc98_profile.clone());
    // save_global_hardware_config_at can also be called without sync_active_profile.
    let current_profile_data = build_profile_from_state(state);
    match deck.source {
        crate::steam_deck::Source::Steam => cfg.gamescope_profile = Some(current_profile_data),
        crate::steam_deck::Source::Pc88 => cfg.pc88_profile = Some(current_profile_data),
        crate::steam_deck::Source::Pc98 => cfg.pc98_profile = Some(current_profile_data),
    }
}

fn populate_config_from_state(cfg: &mut MichadameConfig, state: &AppState) {
    populate_config_hardware_and_audio(cfg, state);
    populate_config_ocr_and_ui(cfg, state);
    populate_config_presets_and_subsystems(cfg, state);
    populate_config_profiles(cfg, state);
    if let Some(deck) = &state.steam_deck {
        apply_steam_deck_config_overrides(cfg, state, deck);
    }
}

#[cfg(test)]
pub fn save_global_hardware_config_at(
    path: &Path,
    state: &AppState,
) -> Result<(), confy::ConfyError> {
    if let Some(err) = &state.config_load_error {
        tracing::error!(
            "ABORTING save_global_hardware_config: Configuration loading failed at startup ({}). Overwriting is blocked to protect existing data.",
            err
        );
        return Err(confy::ConfyError::GeneralLoadError(std::io::Error::other(
            format!("Configuration loading failed at startup: {}", err),
        )));
    }

    let mut cfg = confy::load_path::<MichadameConfig>(path)?;
    populate_config_from_state(&mut cfg, state);
    store_config_atomic_at(path, &cfg)
}

fn apply_profile_crt_settings(state: &mut AppState, profile: &Profile) {
    state
        .crt_filter
        .store(profile.crt_filter.unwrap_or(0), Ordering::Relaxed);
    state.selected_crt_filter =
        crate::devices::filter_type::CrtFilter::from_u8(profile.selected_crt_filter.unwrap_or(1));
    state.scaler_filter.store(
        profile
            .scaler_filter
            .unwrap_or(crate::video::types::ScalerFilter::Bicubic as u8),
        Ordering::Relaxed,
    );
    state.color_range.store(
        profile
            .color_range
            .unwrap_or(crate::video::types::ColorRange::Full as u8),
        Ordering::Relaxed,
    );
    state.video.pixelate_filter_enabled = profile.pixelate_filter_enabled.unwrap_or(false);
    state.crt.hard_scan = sanitize_opt_f32(profile.crt_hard_scan, DefaultValue(-8.0), -20.0..=0.0);
    state.crt.hard_pix = sanitize_opt_f32(profile.crt_hard_pix, DefaultValue(-3.0), -20.0..=0.0);
    state.crt.brightboost = sanitize_opt_f32(profile.crt_brightboost, DefaultValue(1.0), 0.0..=4.0);
    state.crt.warp_x = sanitize_opt_f32(profile.crt_warp_x, DefaultValue(0.031), 0.0..=0.5);
    state.crt.warp_y = sanitize_opt_f32(profile.crt_warp_y, DefaultValue(0.041), 0.0..=0.5);
    state.crt.shadow_mask = sanitize_opt_f32(profile.crt_shadow_mask, DefaultValue(3.0), 0.0..=4.0);
    state.crt.hard_bloom_pix =
        sanitize_opt_f32(profile.crt_hard_bloom_pix, DefaultValue(-1.5), -4.0..=0.0);
    state.crt.hard_bloom_scan =
        sanitize_opt_f32(profile.crt_hard_bloom_scan, DefaultValue(-2.0), -8.0..=0.0);
    state.crt.bloom_amount =
        sanitize_opt_f32(profile.crt_bloom_amount, DefaultValue(0.15), 0.0..=2.0);
    state.crt.shape = sanitize_opt_f32(profile.crt_shape, DefaultValue(2.0), 0.0..=10.0);
}

fn apply_profile_frame_and_glass(state: &mut AppState, profile: &Profile) {
    state.video.use_magenta_background = profile.use_magenta_background.unwrap_or(false);
    state.video.retro_pc_frame = profile.retro_pc_frame.unwrap_or(false);
    state.video.retro_pc_frame_dark_mode = profile.retro_pc_frame_dark_mode.unwrap_or(false);
    state.video.retro_pc_ambient_glow =
        sanitize_opt_f32(profile.retro_pc_ambient_glow, DefaultValue(0.55), 0.0..=1.0);
    state.video.retro_software_mouse = profile.retro_software_mouse.unwrap_or(false);
    state.video.lights_off_night_mode = profile.lights_off_night_mode.unwrap_or(false);
    state.video.realistic_light_switch = profile.realistic_light_switch.unwrap_or(false);
    state.video.light_switch_flicker_start = None;
    state.video.night_mode_glow_intensity = sanitize_opt_f32(
        profile.night_mode_glow_intensity,
        DefaultValue(0.0),
        0.0..=1.0,
    );
    state.video.crt_glass_enabled = profile.crt_glass_enabled.unwrap_or(false);
    state.video.crt_glass_intensity =
        sanitize_opt_f32(profile.crt_glass_intensity, DefaultValue(0.25), 0.0..=1.0);
    state.video.crt_glass_glossiness =
        sanitize_opt_f32(profile.crt_glass_glossiness, DefaultValue(0.50), 0.0..=1.0);
    state.video.crt_glass_ceiling_light_enabled =
        profile.crt_glass_ceiling_light_enabled.unwrap_or(true);
    state.video.crt_glass_photographer_enabled =
        profile.crt_glass_photographer_enabled.unwrap_or(false);
    state.video.crt_glass_photographer_intensity = sanitize_opt_f32(
        profile.crt_glass_photographer_intensity,
        DefaultValue(0.50),
        0.0..=1.0,
    );
    state.video.crt_glass_flash_enabled = profile.crt_glass_flash_enabled.unwrap_or(false);
    state.video.crt_glass_flash_intensity = sanitize_opt_f32(
        profile.crt_glass_flash_intensity,
        DefaultValue(0.70),
        0.0..=1.0,
    );
}

fn apply_profile_video_filters(state: &mut AppState, profile: &Profile) {
    state.video.horizontal_stretch =
        sanitize_opt_f32(profile.horizontal_stretch, DefaultValue(1.0), 0.5..=1.5);
    state.video.fsr1_sharpness = sanitize_opt_f32(
        profile.fsr1_sharpness,
        DefaultValue(crate::video::gpu::DEFAULT_FSR1_SHARPNESS),
        0.0..=1.0,
    );
    state.video.median_filter_enabled = profile.median_filter_enabled.unwrap_or(false);
    state.video.median_mix = sanitize_opt_f32(profile.median_mix, DefaultValue(1.0), 0.0..=1.0);
    state.video.deinterlace_filter_enabled = profile.deinterlace_filter_enabled.unwrap_or(false);
    state.video.deinterlace_mode = profile.deinterlace_mode.unwrap_or(0);
    state.video.deinterlace_blend =
        sanitize_opt_f32(profile.deinterlace_blend, DefaultValue(0.5), 0.0..=1.0);
    state.video.deinterlace_motion_threshold = sanitize_opt_f32(
        profile.deinterlace_motion_threshold,
        DefaultValue(0.08),
        0.01..=0.5,
    );
    state.video.deinterlace_line_spacing = sanitize_opt_f32(
        profile.deinterlace_line_spacing,
        DefaultValue(1.0),
        0.5..=3.0,
    );
    state.video.deinterlace_spatial_mix = sanitize_opt_f32(
        profile.deinterlace_spatial_mix,
        DefaultValue(0.75),
        0.0..=1.0,
    );
    state.video.brightness = sanitize_opt_f32(profile.brightness, DefaultValue(1.0), 0.0..=3.0);
    state.video.gamma = sanitize_opt_f32(profile.gamma, DefaultValue(1.0), 0.2..=3.0);
}

fn apply_profile_geometry_and_presets(state: &mut AppState, profile: &Profile) {
    state.video.overscan_x = sanitize_opt_f32(profile.overscan_x, DefaultValue(0.0), -0.2..=0.2);
    state.video.overscan_y = sanitize_opt_f32(profile.overscan_y, DefaultValue(0.0), -0.2..=0.2);
    state.video.underscan_x = sanitize_opt_f32(profile.underscan_x, DefaultValue(0.0), -0.2..=0.3);
    state.video.underscan_y = sanitize_opt_f32(profile.underscan_y, DefaultValue(0.0), -0.2..=0.3);
    state.video.border_crop_left =
        sanitize_opt_f32(profile.border_crop_left, DefaultValue(0.0), 0.0..=0.2);
    state.video.border_crop_right =
        sanitize_opt_f32(profile.border_crop_right, DefaultValue(0.0), 0.0..=0.2);
    state.video.border_crop_top =
        sanitize_opt_f32(profile.border_crop_top, DefaultValue(0.0), 0.0..=0.2);
    state.video.border_crop_bottom =
        sanitize_opt_f32(profile.border_crop_bottom, DefaultValue(0.0), 0.0..=0.2);
    if let Some(ref preset_name) = profile.active_halo_preset {
        state.apply_halo_preset(preset_name);
    }
    if let Some(ref preset_name) = profile.active_beam_preset {
        state.apply_beam_preset(preset_name);
    }
    state.video.vibrance = state.halo.vibrance;
}

fn migrate_legacy_beam_anti_retention(beam: &mut crate::app::models::BeamSettings) {
    if beam.lcd_anti_retention
        && (beam.gain_vs_blur - 0.7).abs() < 1e-4
        && (beam.lcd_inversion_compensation_slew - 0.001).abs() < 1e-5
        && (beam.frames_per_hz - 2.0).abs() < 1e-4
    {
        beam.lcd_anti_retention = false;
        beam.gain_vs_blur = 0.75;
    }
}

fn apply_profile_beam_splitscreen(
    beam: &mut crate::app::models::BeamSettings,
    def: &crate::app::models::BeamSettings,
    profile: &Profile,
) {
    beam.scan_direction = profile
        .beam_scan_direction
        .unwrap_or(def.scan_direction)
        .min(4);
    beam.splitscreen = profile.beam_splitscreen.unwrap_or(def.splitscreen);
    beam.splitscreen_x = sanitize_opt_f32(
        profile.beam_splitscreen_x,
        DefaultValue(def.splitscreen_x),
        0.0..=1.0,
    );
    beam.splitscreen_y = sanitize_opt_f32(
        profile.beam_splitscreen_y,
        DefaultValue(def.splitscreen_y),
        0.0..=1.0,
    );
    beam.splitscreen_border_px = profile
        .beam_splitscreen_border_px
        .unwrap_or(def.splitscreen_border_px)
        .min(32);
    beam.splitscreen_match_brightness = profile
        .beam_splitscreen_match_brightness
        .unwrap_or(def.splitscreen_match_brightness);
}

fn apply_profile_beam_settings(state: &mut AppState, profile: &Profile) {
    let def = state.beam_defaults.clone();
    state.beam.frames_per_hz = sanitize_opt_f32(
        profile.beam_frames_per_hz,
        DefaultValue(def.frames_per_hz),
        1.0..=16.0,
    );
    state.beam.target_hz = profile
        .beam_target_hz
        .unwrap_or(def.target_hz)
        .clamp(60, 480);
    state.beam.gamma = sanitize_opt_f32(profile.beam_gamma, DefaultValue(def.gamma), 1.0..=5.0);
    state.beam.gain_vs_blur = sanitize_opt_f32(
        profile.beam_gain_vs_blur,
        DefaultValue(def.gain_vs_blur),
        0.01..=1.0,
    );
    state.beam.fps_divisor = sanitize_opt_f32(
        profile.beam_fps_divisor,
        DefaultValue(def.fps_divisor),
        0.05..=1.0,
    );
    state.beam.lcd_anti_retention = profile
        .beam_lcd_anti_retention
        .unwrap_or(def.lcd_anti_retention);
    state.beam.lcd_inversion_compensation_slew = sanitize_opt_f32(
        profile.beam_lcd_inversion_compensation_slew,
        DefaultValue(def.lcd_inversion_compensation_slew),
        0.0..=0.05,
    );
    apply_profile_beam_splitscreen(&mut state.beam, &def, profile);
    migrate_legacy_beam_anti_retention(&mut state.beam);
}

fn apply_profile_cathode_settings(state: &mut AppState, profile: &Profile) {
    let def = state.cathode_interference_defaults.clone();
    let unit = |val, default| sanitize_opt_f32(val, DefaultValue(default), 0.0..=1.0);
    let c = &mut state.cathode_interference;
    c.enabled = profile.cathode_interference_enabled.unwrap_or(def.enabled);
    c.intensity = unit(profile.cathode_intensity, def.intensity);
    c.frequency = sanitize_opt_f32(
        profile.cathode_frequency,
        DefaultValue(def.frequency),
        0.1..=5.0,
    );
    c.randomization = unit(profile.cathode_randomization, def.randomization);
    c.electricity_glow = unit(profile.cathode_electricity_glow, def.electricity_glow);
    c.flicker_depth = unit(profile.cathode_flicker_depth, def.flicker_depth);
    c.interference = unit(profile.cathode_interference, def.interference);
    c.lightbulb_effect = unit(profile.cathode_lightbulb_effect, def.lightbulb_effect);
}

fn apply_profile_video_format(state: &mut AppState, profile: &Profile) {
    let Some(fourcc) = &profile.video_format_fourcc else {
        return;
    };
    let Some(idx) = state
        .hardware
        .supported_formats
        .iter()
        .position(|f| f.fourcc == *fourcc)
    else {
        return;
    };
    state.hardware.selected_format_index = idx;
    let Some(res) = profile.video_resolution else {
        return;
    };
    let Some(res_info) = state.hardware.supported_formats[idx]
        .resolutions
        .iter()
        .find(|r| (r.width, r.height) == res)
    else {
        return;
    };
    state.hardware.selected_resolution = res;
    if let Some(fps) = profile
        .video_framerate
        .filter(|fps| res_info.framerates.contains(fps))
    {
        state.hardware.selected_framerate = fps;
    }
}

fn restore_profile_fft_mask(state: &mut AppState, canonical_name: &str) {
    let stream_res = state
        .latest_frame
        .as_ref()
        .map(|f| (f.width, f.height))
        .unwrap_or(state.hardware.selected_resolution);
    if stream_res.0 == 0 || stream_res.1 == 0 {
        return;
    }
    match crate::config::fft_masks::load_mask(canonical_name, stream_res) {
        Ok((data, fft_res, mask_thresh, black_thresh)) => {
            state.fft_mask_data = data;
            state.fft_mask_resolution = fft_res;
            state.fft_mask_threshold = mask_thresh;
            state.fft_black_threshold = black_thresh;
            state.fft_mask_dirty = true;
        }
        Err(e) => {
            tracing::warn!("Failed to restore FFT mask '{}': {}", canonical_name, e);
            state.error(format!(
                "Failed to restore FFT mask '{}': {}",
                canonical_name, e
            ));
        }
    }
}

fn apply_profile_fft_mask(state: &mut AppState, profile: &Profile) {
    state.video.fft_filter_enabled = profile.fft_filter_enabled.unwrap_or(false);
    let Some(mask_name) = &profile.fft_mask_save_name else {
        state.fft_mask_save_name.clear();
        return;
    };
    let canonical_name = crate::config::fft_masks::sanitize_mask_name(mask_name)
        .unwrap_or_else(|_| mask_name.clone());
    state.fft_mask_save_name = canonical_name.clone();
    if state.video.fft_filter_enabled && !canonical_name.is_empty() {
        restore_profile_fft_mask(state, &canonical_name);
    }
}

fn has_audio_source(state: &AppState, name: &str) -> bool {
    state
        .hardware
        .audio_sources
        .iter()
        .any(|(_, source)| source == name)
}

fn apply_profile_audio_source(state: &mut AppState, source: &str) -> bool {
    if state.hardware.selected_audio_source_name.as_deref() == Some(source) {
        return false;
    }
    if !has_audio_source(state, source) {
        return false;
    }
    state.hardware.selected_audio_source_name = Some(source.to_string());
    true
}

fn apply_profile_audio_settings(state: &mut AppState, profile: &Profile) -> bool {
    if let Some(ref filter) = profile.audio_filter {
        state.replay.config.audio_filter = filter.clone();
        state.replay.sync_audio_filter();
    }

    let mut audio_hardware_changed = profile
        .audio_source
        .as_deref()
        .is_some_and(|source| apply_profile_audio_source(state, source));

    if let Some(buf) = profile
        .audio_buffer_size
        .filter(|&buf| state.hardware.audio_buffer_size != buf)
    {
        state.hardware.audio_buffer_size = buf;
        audio_hardware_changed = true;
    }
    if let Some(rate) = profile
        .audio_sample_rate
        .filter(|&rate| state.hardware.audio_sample_rate != rate)
    {
        state.hardware.audio_sample_rate = rate;
        audio_hardware_changed = true;
    }
    if let Some(fmt) = profile
        .audio_sample_format
        .as_ref()
        .filter(|&fmt| &state.hardware.audio_sample_format != fmt)
    {
        state.hardware.audio_sample_format = fmt.clone();
        audio_hardware_changed = true;
    }
    if let Some(vol) = profile.master_volume {
        state.set_master_volume(sanitize_opt_f32(Some(vol), DefaultValue(1.0), 0.0..=1.0));
    }

    audio_hardware_changed
}

pub fn apply_profile_to_state(state: &mut AppState, profile: &Profile) -> bool {
    apply_profile_crt_settings(state, profile);
    apply_profile_frame_and_glass(state, profile);
    apply_profile_video_filters(state, profile);
    apply_profile_geometry_and_presets(state, profile);
    apply_profile_beam_settings(state, profile);
    apply_profile_cathode_settings(state, profile);
    apply_profile_video_format(state, profile);
    apply_profile_fft_mask(state, profile);
    if let Some(under) = profile.popup_under_crt {
        state.dict.popup_under_crt = under;
    }
    apply_profile_audio_settings(state, profile)
}

fn apply_capture_and_audio_devices(state: &mut AppState, cfg: &MichadameConfig) {
    if let Some(dev) = cfg
        .video_device
        .as_ref()
        .filter(|&d| state.hardware.video_devices.contains(d))
    {
        state.hardware.selected_video_device = dev.clone();
    }
    if let Some(usb) = cfg
        .usb_device
        .as_ref()
        .filter(|&u| state.hardware.usb_devices.iter().any(|(id, _)| id == u))
    {
        state.hardware.selected_usb_device = Some(usb.clone());
    }
    if let Some(source) = cfg
        .audio_source
        .as_deref()
        .filter(|&s| has_audio_source(state, s))
    {
        state.hardware.selected_audio_source_name = Some(source.to_string());
    }
    if let Some(mic) = cfg
        .mic
        .device_name
        .as_deref()
        .filter(|&m| has_audio_source(state, m))
    {
        state.mic.config.device_name = Some(mic.to_string());
    }
}

fn trigger_device_probes_and_usb_reset(state: &mut AppState, cfg: &MichadameConfig) {
    if !state.hardware.selected_video_device.is_empty() {
        if cfg!(test) {
            crate::video::types::apply_saved_format_config(state, cfg);
        } else {
            state.request_capture_formats_probe_with_cfg(cfg, None, false);
        }
    }
    state.ui.reset_usb_on_startup = cfg.reset_usb_on_startup.unwrap_or(false);
    if state.ui.reset_usb_on_startup && state.hardware.selected_usb_device.is_some() && !cfg!(test)
    {
        state.start_async_usb_reset(None, true);
    }

    let probe_opts = crate::app::stream::CameraFormatProbeOptions::default();
    if state
        .webcam
        .config
        .device
        .as_ref()
        .is_some_and(|d| state.hardware.video_devices.contains(d) && !cfg!(test))
    {
        state.request_webcam_formats_probe(None, probe_opts);
    }
    if state
        .webcam
        .config
        .vtuber
        .tracking_device
        .as_ref()
        .is_some_and(|tdev| state.hardware.video_devices.contains(tdev) && !cfg!(test))
    {
        state.request_vtuber_formats_probe(None, probe_opts);
    }
}

pub fn apply_hardware_devices_from_config(state: &mut AppState, cfg: &MichadameConfig) {
    if state.steam_deck.is_some() {
        return;
    }
    apply_capture_and_audio_devices(state, cfg);
    trigger_device_probes_and_usb_reset(state, cfg);
}

fn apply_config_profiles_and_modes(state: &mut AppState, cfg: &MichadameConfig) {
    state.hardware.video_hwdec = cfg.video_hwdec.unwrap_or(true);
    state.replay.config = cfg.replay.clone();
    state.replay.sync_audio_filter();
    state.profiles = cfg.profiles.clone();
    state.active_profile = cfg.active_profile.clone();
    state.video_profile = cfg.video_profile.clone().unwrap_or_default();
    state.gamescope_profile = cfg.gamescope_profile.clone().unwrap_or_default();
    state.pc98_profile = cfg
        .pc98_profile
        .clone()
        .unwrap_or_else(super::models::default_pc98_profile);
    state.pc88_profile = cfg
        .pc88_profile
        .clone()
        .or_else(|| cfg.pc98_profile.clone())
        .unwrap_or_else(super::models::default_pc88_profile);
    state.ps5_profile = cfg
        .ps5_profile
        .clone()
        .unwrap_or_else(super::models::default_ps5_profile);
    state.retro_pc_system = cfg.retro_pc_system;
    state.gamescope_launcher_script = cfg
        .gamescope_launcher_script
        .clone()
        .unwrap_or_else(crate::gamescope::steam::default_launcher_script_path);
    state.selected_steam_game = cfg.selected_steam_game.clone();
}

fn apply_config_emulators_and_ps5(state: &mut AppState, cfg: &MichadameConfig) {
    state.pc98.config = cfg.pc98.clone();
    if !state.pc98.config.games_dir.trim().is_empty() {
        if cfg!(test) {
            let _ = state.pc98.refresh_games_list();
        } else {
            let _ = state.pc98.start_background_library_scan(None);
        }
    }
    state.pc88.config = cfg.pc88.clone();
    if !state.pc88.config.games_dir.trim().is_empty() {
        if cfg!(test) {
            let _ = state.pc88.refresh_games_list();
        } else {
            let _ = state.pc88.start_background_library_scan(None);
        }
    }
    state.ps5.config = cfg.ps5.clone();
    state.ps5.config.normalize_framegen();
    if state.ps5.config.psn_account_id_b64.trim().is_empty() {
        if let Some(ref tok) = state.ps5.psn_token {
            state.ps5.config.psn_account_id_b64 = tok.account_id_b64.clone();
        }
    }
}

fn apply_config_audio_and_ocr(state: &mut AppState, cfg: &MichadameConfig) {
    state.hardware.audio_buffer_size = cfg.audio_buffer_size.unwrap_or(1024);
    state.hardware.audio_sample_rate = cfg.audio_sample_rate.unwrap_or(48000);
    state.hardware.audio_sample_format = cfg
        .audio_sample_format
        .clone()
        .unwrap_or_else(|| "S16LE".to_string());
    if let Some(vol) = cfg.master_volume {
        state.set_master_volume(sanitize_opt_f32(Some(vol), DefaultValue(1.0), 0.0..=1.0));
    }

    if !cfg.has_shown_first_run_warning.unwrap_or(false) {
        state.ui.show_first_run_dialog = true;
    }
    state.ocr.set_backend(cfg.ocr_backend.unwrap_or_default());
    state.ocr.sticky_distance =
        sanitize_opt_f32(cfg.ocr_sticky_distance, DefaultValue(0.6), 0.0..=10.0);
    state.ocr.hide_overlay = cfg.ocr_hide_overlay.unwrap_or(false);
    state.ocr.timeout_seconds = cfg.ocr_timeout_seconds.unwrap_or(45);
    state.ocr.constant_scanning = cfg.ocr_constant_scanning.unwrap_or(false);
    state.ocr.scan_interval_secs = sanitize_opt_f32(
        cfg.ocr_scan_interval_secs,
        DefaultValue(crate::ocr::models::DEFAULT_SCAN_INTERVAL_SECS),
        crate::ocr::models::MIN_SCAN_INTERVAL_SECS..=crate::ocr::models::MAX_SCAN_INTERVAL_SECS,
    );
    state.ocr.max_dropoff_secs = sanitize_opt_f32(
        cfg.ocr_max_dropoff_secs,
        DefaultValue(crate::ocr::models::DEFAULT_MAX_DROPOFF_SECS),
        crate::ocr::models::MIN_MAX_DROPOFF_SECS..=crate::ocr::models::MAX_MAX_DROPOFF_SECS,
    )
    .max(state.ocr.scan_interval_secs);
    state.ocr.jitter_tolerance = sanitize_opt_f32(
        cfg.ocr_jitter_tolerance,
        DefaultValue(crate::ocr::models::DEFAULT_JITTER_TOLERANCE),
        crate::ocr::models::MIN_JITTER_TOLERANCE..=crate::ocr::models::MAX_JITTER_TOLERANCE,
    );
    state.ocr.reset_constant_scan_backoff();
}

fn apply_config_ui_and_streaming(state: &mut AppState, cfg: &MichadameConfig) {
    state.dict.popup_under_crt = cfg.popup_under_crt.unwrap_or(false);
    state.bank.current_tag = cfg.bank_current_tag.clone().unwrap_or_default();
    state.bank.saved_current_tag = state.bank.current_tag.clone();
    state.bank.compact_mode = cfg.bank_compact_mode.unwrap_or(false);
    state.ui.scale.manual = cfg.ui_scale.map(crate::ui::scaling::sanitize_manual_scale);
    if state.steam_deck.is_none() {
        state.twitch.apply_config(cfg.twitch.clone());
    }
    state.mic.config = cfg.mic.clone();
    state.mic.config.voice_changer.ensure_builtin_presets();
    state.audio_reactive = cfg.audio_reactive.clone();
    state.audio_reactive.ensure_builtin_presets();
    state
        .replay
        .audio
        .set_reactive_listening(state.audio_reactive.enabled);
    state.webcam.config = cfg.webcam.clone();
    state.webcam.config.ensure_profiles();
}

fn apply_config_shader_presets(state: &mut AppState, cfg: &MichadameConfig) {
    state.halo_presets = cfg.halo_presets.clone();
    state.active_halo_preset = cfg.active_halo_preset.clone();
    state.ensure_halo_presets();
    if let Some(preset) = state.halo_presets.get(&state.active_halo_preset).cloned() {
        state.halo_defaults = preset.clone();
        state.halo = preset;
    }
    if let Some(defaults) = &cfg.default_halo {
        let clean = defaults.sanitized();
        state.halo_defaults = clean.clone();
        state.halo = clean;
    }
    state.video.vibrance = state.halo.vibrance;
    state.beam_presets = cfg.beam_presets.clone();
    state.active_beam_preset = cfg.active_beam_preset.clone();
    state.ensure_beam_presets();
    if let Some(preset) = state.beam_presets.get(&state.active_beam_preset).cloned() {
        state.beam.apply_mask_preset(&preset);
        state.beam_defaults.apply_mask_preset(&preset);
    }
    if let Some(defaults) = &cfg.default_beam {
        let mut clean = defaults.sanitized();
        migrate_legacy_beam_anti_retention(&mut clean);
        state.beam_defaults = clean.clone();
        state.beam = clean;
    }
    if let Some(defaults) = &cfg.default_cathode_interference {
        state.cathode_interference_defaults = defaults.clone();
        state.cathode_interference = defaults.clone();
    }
}

fn reapply_config_preset_defaults(state: &mut AppState, cfg: &MichadameConfig) {
    if let Some(defaults) = cfg
        .default_halo
        .as_ref()
        .filter(|_| state.active_halo_preset == cfg.active_halo_preset)
    {
        let clean = defaults.sanitized();
        state.halo_defaults = clean.clone();
        state.halo = clean;
        state.video.vibrance = state.halo.vibrance;
    }
    if let Some(defaults) = cfg
        .default_beam
        .as_ref()
        .filter(|_| state.active_beam_preset == cfg.active_beam_preset)
    {
        let clean_mask = defaults.mask_preset().sanitized();
        state.beam.apply_mask_preset(&clean_mask);
        state.beam_defaults.apply_mask_preset(&clean_mask);
    }
}

pub fn apply_config(state: &mut AppState, cfg: &MichadameConfig) {
    if state.config_load_error.is_none() {
        state.loaded_config_base = Some(cfg.clone());
    }
    apply_config_profiles_and_modes(state, cfg);
    apply_config_emulators_and_ps5(state, cfg);
    apply_config_audio_and_ocr(state, cfg);
    apply_config_ui_and_streaming(state, cfg);
    apply_config_shader_presets(state, cfg);
    if state.steam_deck.is_some() {
        crate::steam_deck::enforce_restrictions(state);
    }
    apply_hardware_devices_from_config(state, cfg);

    state.active_profile = cfg.active_profile.clone();
    let profile_to_apply = state.profiles.get(&state.active_profile).cloned();
    if let Some(profile) = profile_to_apply {
        apply_profile_to_state(state, &profile);
    }
    reapply_config_preset_defaults(state, cfg);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::models::AppState;
    use crate::config::models::{MichadameConfig, Profile};

    #[test]
    fn replay_settings_survive_disk_reload_without_changing_hardware_or_profiles() {
        let path = std::env::temp_dir().join(format!(
            "michadame-replay-config-{}-{}.toml",
            std::process::id(),
            crate::replay::now_us()
        ));
        let mut existing = MichadameConfig {
            audio_buffer_size: Some(4096),
            audio_sample_rate: Some(44100),
            ..Default::default()
        };
        existing.profiles.insert(
            "Saved CRT".into(),
            Profile {
                crt_hard_scan: Some(-12.),
                ..Default::default()
            },
        );
        confy::store_path(&path, &existing).unwrap();
        let settings = crate::replay::config::ReplayConfig {
            history_seconds: 600,
            memory_mib: 2048,
            work_queue_mib: 768,
            capture_overlays: true,
            directory: "/tmp/my replays".into(),
            render_device: "/dev/dri/renderD129".into(),
            ..Default::default()
        };
        save_replay_config_at(&path, &settings).unwrap();
        let loaded: MichadameConfig = confy::load_path(&path).unwrap();
        existing.replay = settings.clone();
        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value(&existing).unwrap()
        );
        // Applying settings with no enumerated devices cannot access hardware.
        let mut restarted = AppState::default();
        apply_config(&mut restarted, &loaded);
        assert_eq!(
            serde_json::to_value(&restarted.replay.config).unwrap(),
            serde_json::to_value(&settings).unwrap()
        );
        assert!(restarted.replay.runtime.is_none());

        // A malformed existing file must be reported, not overwritten with defaults.
        std::fs::write(&path, "invalid = [").unwrap();
        assert!(save_replay_config_at(&path, &settings).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "invalid = [");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn test_build_profile_from_state() {
        let mut state = AppState::default();
        state.crt.hard_scan = -12.0;
        state.halo.brightboost = 2.1;
        state.selected_crt_filter = crate::devices::filter_type::CrtFilter::Halo;
        state.video.pixelate_filter_enabled = true;
        state.cathode_interference.enabled = true;
        state.cathode_interference.intensity = 0.75;
        state.crt_filter.store(
            crate::devices::filter_type::CrtFilter::Lottes as u8,
            Ordering::Relaxed,
        );
        state.hardware.master_volume = 0.75;

        let profile = build_profile_from_state(&state);
        assert_eq!(profile.master_volume, Some(0.75));
        assert_eq!(profile.crt_hard_scan, Some(-12.0));
        // Halo settings and vibrance are stored in Halo CRT presets, not source profiles
        assert_eq!(profile.halo_brightboost, None);
        assert_eq!(profile.vibrance, None);
        assert_eq!(profile.cathode_interference_enabled, Some(true));
        assert_eq!(profile.cathode_intensity, Some(0.75));
        assert_eq!(profile.cathode_lightbulb_effect, Some(0.35));
        assert_eq!(
            profile.selected_crt_filter,
            Some(crate::devices::filter_type::CrtFilter::Halo as u8)
        );
        assert_eq!(profile.pixelate_filter_enabled, Some(true));
        assert_eq!(
            profile.crt_filter,
            Some(crate::devices::filter_type::CrtFilter::Lottes as u8)
        );
    }

    #[test]
    fn test_apply_profile_to_state() {
        let mut state = AppState::default();
        state.halo.brightboost = 2.1;
        state.halo.vibrance = 1.25;
        let profile = Profile {
            crt_hard_scan: Some(-15.0),
            halo_brightboost: Some(2.5),
            selected_crt_filter: Some(crate::devices::filter_type::CrtFilter::Halo as u8),
            pixelate_filter_enabled: Some(true),
            cathode_interference_enabled: Some(true),
            cathode_intensity: Some(0.9),
            cathode_frequency: Some(2.0),
            cathode_lightbulb_effect: Some(0.65),
            crt_filter: Some(crate::devices::filter_type::CrtFilter::Lottes as u8),
            master_volume: Some(0.6),
            ..Default::default()
        };

        apply_profile_to_state(&mut state, &profile);
        assert_eq!(state.hardware.master_volume, 0.6);
        assert_eq!(state.crt.hard_scan, -15.0);
        // Applying a source profile must NOT overwrite active Halo CRT preset settings
        assert_eq!(state.halo.brightboost, 2.1);
        assert_eq!(state.halo.vibrance, 1.25);
        assert_eq!(state.video.vibrance, 1.25);
        assert!(state.cathode_interference.enabled);
        assert_eq!(state.cathode_interference.intensity, 0.9);
        assert_eq!(state.cathode_interference.frequency, 2.0);
        assert_eq!(state.cathode_interference.lightbulb_effect, 0.65);
        assert_eq!(
            state.selected_crt_filter,
            crate::devices::filter_type::CrtFilter::Halo
        );
        assert!(state.video.pixelate_filter_enabled);
        assert_eq!(
            state.crt_filter.load(Ordering::Relaxed),
            crate::devices::filter_type::CrtFilter::Lottes as u8
        );
    }

    #[test]
    fn test_apply_config_hardware_settings() {
        let mut state = AppState::default();
        state.hardware.video_devices = vec!["/dev/video0".to_string()];
        state.hardware.audio_sources = vec![("id".to_string(), "Mic".to_string())];

        let cfg = MichadameConfig {
            video_device: Some("/dev/video0".to_string()),
            audio_source: Some("Mic".to_string()),
            audio_buffer_size: Some(2048),
            master_volume: Some(0.4),
            ..Default::default()
        };

        apply_config(&mut state, &cfg);
        assert_eq!(state.hardware.master_volume, 0.4);
        assert_eq!(state.hardware.selected_video_device, "/dev/video0");
        assert_eq!(
            state.hardware.selected_audio_source_name,
            Some("Mic".to_string())
        );
        assert_eq!(state.hardware.audio_buffer_size, 2048);
    }

    #[test]
    fn test_apply_config_with_missing_hardware() {
        let mut state = AppState::default();
        state.hardware.video_devices = vec![]; // No devices found during scan

        let cfg = MichadameConfig {
            video_device: Some("/dev/video0".to_string()), // Saved device not present
            ..Default::default()
        };

        apply_config(&mut state, &cfg);
        // Should NOT update if not in list
        assert_eq!(state.hardware.selected_video_device, "");
    }

    #[test]
    fn test_apply_config_ocr_sticky_distance() {
        let mut state = AppState::default();
        assert_eq!(state.ocr.sticky_distance, 0.6);

        let cfg = MichadameConfig {
            ocr_sticky_distance: Some(1.25),
            ..Default::default()
        };
        apply_config(&mut state, &cfg);
        assert!((state.ocr.sticky_distance - 1.25).abs() < f32::EPSILON);
    }

    #[test]
    fn test_ocr_sticky_distance_toml_roundtrip() {
        let path = std::env::temp_dir().join(format!(
            "michadame-ocr-config-{}-{}.toml",
            std::process::id(),
            crate::replay::now_us()
        ));
        let cfg = MichadameConfig {
            ocr_sticky_distance: Some(0.85),
            ..Default::default()
        };
        confy::store_path(&path, &cfg).unwrap();
        let loaded: MichadameConfig = confy::load_path(&path).unwrap();
        assert_eq!(loaded.ocr_sticky_distance, Some(0.85));

        let mut state = AppState::default();
        apply_config(&mut state, &loaded);
        assert!((state.ocr.sticky_distance - 0.85).abs() < f32::EPSILON);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_ocr_hide_overlay_toml_roundtrip() {
        let path = std::env::temp_dir().join(format!(
            "michadame-ocr-hide-config-{}-{}.toml",
            std::process::id(),
            crate::replay::now_us()
        ));
        let cfg = MichadameConfig {
            ocr_hide_overlay: Some(true),
            ..Default::default()
        };
        confy::store_path(&path, &cfg).unwrap();
        let loaded: MichadameConfig = confy::load_path(&path).unwrap();
        assert_eq!(loaded.ocr_hide_overlay, Some(true));

        let mut state = AppState::default();
        apply_config(&mut state, &loaded);
        assert!(state.ocr.hide_overlay);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_apply_config_ocr_timeout_seconds() {
        let mut state = AppState::default();
        assert_eq!(state.ocr.timeout_seconds, 45);

        let cfg = MichadameConfig {
            ocr_timeout_seconds: Some(60),
            ..Default::default()
        };
        apply_config(&mut state, &cfg);
        assert_eq!(state.ocr.timeout_seconds, 60);

        // Test disable (0)
        let cfg_disabled = MichadameConfig {
            ocr_timeout_seconds: Some(0),
            ..Default::default()
        };
        apply_config(&mut state, &cfg_disabled);
        assert_eq!(state.ocr.timeout_seconds, 0);
    }

    #[test]
    fn test_bank_current_tag_toml_roundtrip() {
        let path = std::env::temp_dir().join(format!(
            "michadame-bank-tag-config-{}-{}.toml",
            std::process::id(),
            crate::replay::now_us()
        ));
        let cfg = MichadameConfig {
            bank_current_tag: Some("Final Fantasy 7".into()),
            default_halo: Some(Default::default()),
            ..Default::default()
        };
        confy::store_path(&path, &cfg).unwrap();
        let loaded: MichadameConfig = confy::load_path(&path).unwrap();
        assert_eq!(loaded.bank_current_tag.as_deref(), Some("Final Fantasy 7"));

        let mut state = AppState::default();
        apply_config(&mut state, &loaded);
        assert_eq!(state.bank.current_tag, "Final Fantasy 7");

        // Saving from state writes the (trimmed) tag back; an empty tag is omitted.
        state.bank.current_tag = "  Grandia 2 ".into();
        save_config_at(&path, &mut state).unwrap();
        let loaded: MichadameConfig = confy::load_path(&path).unwrap();
        assert_eq!(loaded.bank_current_tag.as_deref(), Some("Grandia 2"));
        state.bank.current_tag.clear();
        save_config_at(&path, &mut state).unwrap();
        let loaded: MichadameConfig = confy::load_path(&path).unwrap();
        assert_eq!(loaded.bank_current_tag, None);

        // Older configs without the field load with no tag.
        let mut state = AppState::default();
        apply_config(&mut state, &MichadameConfig::default());
        assert_eq!(state.bank.current_tag, "");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("toml.bak"));
    }

    #[test]
    fn test_bank_compact_mode_toml_roundtrip() {
        let path = std::env::temp_dir().join(format!(
            "michadame-bank-compact-config-{}-{}.toml",
            std::process::id(),
            crate::replay::now_us()
        ));
        let cfg = MichadameConfig {
            bank_compact_mode: Some(true),
            default_halo: Some(Default::default()),
            ..Default::default()
        };
        confy::store_path(&path, &cfg).unwrap();
        let loaded: MichadameConfig = confy::load_path(&path).unwrap();
        assert_eq!(loaded.bank_compact_mode, Some(true));

        let mut state = AppState::default();
        apply_config(&mut state, &loaded);
        assert!(state.bank.compact_mode);

        state.bank.compact_mode = false;
        save_config_at(&path, &mut state).unwrap();
        let loaded: MichadameConfig = confy::load_path(&path).unwrap();
        assert_eq!(loaded.bank_compact_mode, Some(false));

        let mut state = AppState::default();
        apply_config(&mut state, &loaded);
        assert!(!state.bank.compact_mode);

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("toml.bak"));
    }

    #[test]
    fn test_ocr_timeout_seconds_toml_roundtrip() {
        let path = std::env::temp_dir().join(format!(
            "michadame-ocr-timeout-config-{}-{}.toml",
            std::process::id(),
            crate::replay::now_us()
        ));
        let cfg = MichadameConfig {
            ocr_timeout_seconds: Some(30),
            ..Default::default()
        };
        confy::store_path(&path, &cfg).unwrap();
        let loaded: MichadameConfig = confy::load_path(&path).unwrap();
        assert_eq!(loaded.ocr_timeout_seconds, Some(30));

        let mut state = AppState::default();
        apply_config(&mut state, &loaded);
        assert_eq!(state.ocr.timeout_seconds, 30);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_ocr_backend_toml_roundtrip() {
        let path = std::env::temp_dir().join(format!(
            "michadame-ocr-backend-config-{}-{}.toml",
            std::process::id(),
            crate::replay::now_us()
        ));
        let cfg = MichadameConfig {
            ocr_backend: Some(crate::ocr::OcrBackend::LocalScreenAi),
            ..Default::default()
        };
        confy::store_path(&path, &cfg).unwrap();
        let loaded: MichadameConfig = confy::load_path(&path).unwrap();
        assert_eq!(
            loaded.ocr_backend,
            Some(crate::ocr::OcrBackend::LocalScreenAi)
        );

        let mut state = AppState::default();
        apply_config(&mut state, &loaded);
        assert_eq!(state.ocr.backend, crate::ocr::OcrBackend::LocalScreenAi);
        assert_eq!(
            crate::ocr::OcrBackend::from_u8(state.ocr.backend_shared.load(Ordering::Acquire)),
            crate::ocr::OcrBackend::LocalScreenAi
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_apply_profile_halo_settings() {
        let mut state = AppState::default();
        assert_eq!(
            state.active_halo_preset,
            crate::app::models::HALO_PRESET_SONY_WEGA
        );
        assert!(state.apply_halo_preset(crate::app::models::HALO_PRESET_SONY_WEGA));
        assert_eq!(
            state.halo,
            crate::app::models::HaloSettings::preset_sony_trinitron_wega()
        );

        // Switch Halo preset to Sony Trinitron (90s)
        assert!(state.apply_halo_preset(crate::app::models::HALO_PRESET_SONY_90S));
        assert_eq!(
            state.active_halo_preset,
            crate::app::models::HALO_PRESET_SONY_90S
        );
        assert!(state.halo.curvature);
        assert_eq!(state.halo.corner_size, 0.025);

        // Switching source profile must preserve the active Halo preset and its parameters
        let profile = Profile {
            selected_crt_filter: Some(crate::devices::filter_type::CrtFilter::Halo as u8),
            brightness: Some(1.4),
            ..Default::default()
        };

        apply_profile_to_state(&mut state, &profile);
        assert_eq!(
            state.selected_crt_filter,
            crate::devices::filter_type::CrtFilter::Halo
        );
        assert_eq!(state.video.brightness, 1.4);
        assert_eq!(
            state.halo,
            crate::app::models::HaloSettings::preset_sony_trinitron_90s()
        );
    }

    #[test]
    fn test_border_crop_profile_roundtrip() {
        let mut state = AppState::default();
        state.video.border_crop_left = 0.05;
        state.video.border_crop_right = 0.06;
        state.video.border_crop_top = 0.07;
        state.video.border_crop_bottom = 0.08;

        let profile = build_profile_from_state(&state);
        assert_eq!(profile.border_crop_left, Some(0.05));
        assert_eq!(profile.border_crop_right, Some(0.06));
        assert_eq!(profile.border_crop_top, Some(0.07));
        assert_eq!(profile.border_crop_bottom, Some(0.08));

        let mut new_state = AppState::default();
        apply_profile_to_state(&mut new_state, &profile);
        assert_eq!(new_state.video.border_crop_left, 0.05);
        assert_eq!(new_state.video.border_crop_right, 0.06);
        assert_eq!(new_state.video.border_crop_top, 0.07);
        assert_eq!(new_state.video.border_crop_bottom, 0.08);
    }

    #[test]
    fn test_underscan_profile_roundtrip() {
        let mut state = AppState::default();
        state.video.underscan_x = 0.045;
        state.video.underscan_y = -0.025;

        let profile = build_profile_from_state(&state);
        assert_eq!(profile.underscan_x, Some(0.045));
        assert_eq!(profile.underscan_y, Some(-0.025));

        let mut new_state = AppState::default();
        apply_profile_to_state(&mut new_state, &profile);
        assert_eq!(new_state.video.underscan_x, 0.045);
        assert_eq!(new_state.video.underscan_y, -0.025);
    }

    #[test]
    fn test_retro_pc_frame_profile_roundtrip() {
        let mut state = AppState::default();
        assert!(!state.video.retro_pc_frame);
        assert!(!state.video.retro_pc_frame_dark_mode);
        assert_eq!(state.video.retro_pc_ambient_glow, 0.55);
        assert!(!state.video.lights_off_night_mode);
        assert_eq!(state.video.night_mode_glow_intensity, 0.0);

        state.video.retro_pc_frame = true;
        state.video.retro_pc_frame_dark_mode = true;
        state.video.retro_pc_ambient_glow = 0.80;
        state.video.lights_off_night_mode = true;
        state.video.night_mode_glow_intensity = 0.75;
        let profile = build_profile_from_state(&state);
        assert_eq!(profile.retro_pc_frame, Some(true));
        assert_eq!(profile.retro_pc_frame_dark_mode, Some(true));
        assert_eq!(profile.retro_pc_ambient_glow, Some(0.80));
        assert_eq!(profile.lights_off_night_mode, Some(true));
        assert_eq!(profile.night_mode_glow_intensity, Some(0.75));

        let mut new_state = AppState::default();
        apply_profile_to_state(&mut new_state, &profile);
        assert!(new_state.video.retro_pc_frame);
        assert!(new_state.video.retro_pc_frame_dark_mode);
        assert_eq!(new_state.video.retro_pc_ambient_glow, 0.80);
        assert!(new_state.video.lights_off_night_mode);
        assert_eq!(new_state.video.night_mode_glow_intensity, 0.75);

        state.video.retro_pc_frame = false;
        state.video.retro_pc_frame_dark_mode = false;
        state.video.retro_pc_ambient_glow = 0.0;
        state.video.lights_off_night_mode = false;
        state.video.night_mode_glow_intensity = 0.0;
        let profile = build_profile_from_state(&state);
        assert_eq!(profile.retro_pc_frame, Some(false));
        assert_eq!(profile.retro_pc_frame_dark_mode, Some(false));
        assert_eq!(profile.retro_pc_ambient_glow, Some(0.0));
        assert_eq!(profile.lights_off_night_mode, Some(false));
        assert_eq!(profile.night_mode_glow_intensity, Some(0.0));

        apply_profile_to_state(&mut new_state, &profile);
        assert!(!new_state.video.retro_pc_frame);
        assert!(!new_state.video.retro_pc_frame_dark_mode);
        assert_eq!(new_state.video.retro_pc_ambient_glow, 0.0);
        assert!(!new_state.video.lights_off_night_mode);
        assert_eq!(new_state.video.night_mode_glow_intensity, 0.0);

        // Realistic light switch persistence roundtrip
        assert!(!state.video.realistic_light_switch);
        state.video.realistic_light_switch = true;
        let profile = build_profile_from_state(&state);
        assert_eq!(profile.realistic_light_switch, Some(true));
        apply_profile_to_state(&mut new_state, &profile);
        assert!(new_state.video.realistic_light_switch);

        state.video.realistic_light_switch = false;
        let profile = build_profile_from_state(&state);
        assert_eq!(profile.realistic_light_switch, Some(false));
        apply_profile_to_state(&mut new_state, &profile);
        assert!(!new_state.video.realistic_light_switch);
    }

    #[test]
    fn test_retro_software_mouse_profile_roundtrip() {
        let mut state = AppState::default();
        assert!(!state.video.retro_software_mouse);

        state.video.retro_software_mouse = true;
        let profile = build_profile_from_state(&state);
        assert_eq!(profile.retro_software_mouse, Some(true));

        let mut new_state = AppState::default();
        apply_profile_to_state(&mut new_state, &profile);
        assert!(new_state.video.retro_software_mouse);

        state.video.retro_software_mouse = false;
        let profile = build_profile_from_state(&state);
        assert_eq!(profile.retro_software_mouse, Some(false));

        apply_profile_to_state(&mut new_state, &profile);
        assert!(!new_state.video.retro_software_mouse);
    }

    #[test]
    fn test_crt_glass_profile_roundtrip() {
        let mut state = AppState::default();
        assert!(!state.video.crt_glass_enabled);
        assert_eq!(state.video.crt_glass_intensity, 0.25);
        assert_eq!(state.video.crt_glass_glossiness, 0.50);
        assert!(state.video.crt_glass_ceiling_light_enabled);
        assert!(!state.video.crt_glass_photographer_enabled);
        assert_eq!(state.video.crt_glass_photographer_intensity, 0.50);
        assert!(!state.video.crt_glass_flash_enabled);
        assert_eq!(state.video.crt_glass_flash_intensity, 0.70);

        state.video.crt_glass_enabled = true;
        state.video.crt_glass_intensity = 0.65;
        state.video.crt_glass_glossiness = 0.85;
        state.video.crt_glass_ceiling_light_enabled = true;
        state.video.crt_glass_photographer_enabled = true;
        state.video.crt_glass_photographer_intensity = 0.80;
        state.video.crt_glass_flash_enabled = true;
        state.video.crt_glass_flash_intensity = 0.90;
        let profile = build_profile_from_state(&state);
        assert_eq!(profile.crt_glass_enabled, Some(true));
        assert_eq!(profile.crt_glass_intensity, Some(0.65));
        assert_eq!(profile.crt_glass_glossiness, Some(0.85));
        assert_eq!(profile.crt_glass_ceiling_light_enabled, Some(true));
        assert_eq!(profile.crt_glass_photographer_enabled, Some(true));
        assert_eq!(profile.crt_glass_photographer_intensity, Some(0.80));
        assert_eq!(profile.crt_glass_flash_enabled, Some(true));
        assert_eq!(profile.crt_glass_flash_intensity, Some(0.90));

        let mut new_state = AppState::default();
        apply_profile_to_state(&mut new_state, &profile);
        assert!(new_state.video.crt_glass_enabled);
        assert_eq!(new_state.video.crt_glass_intensity, 0.65);
        assert_eq!(new_state.video.crt_glass_glossiness, 0.85);
        assert!(new_state.video.crt_glass_ceiling_light_enabled);
        assert!(new_state.video.crt_glass_photographer_enabled);
        assert_eq!(new_state.video.crt_glass_photographer_intensity, 0.80);
        assert!(new_state.video.crt_glass_flash_enabled);
        assert_eq!(new_state.video.crt_glass_flash_intensity, 0.90);

        state.video.crt_glass_enabled = false;
        state.video.crt_glass_intensity = 0.10;
        state.video.crt_glass_glossiness = 0.20;
        state.video.crt_glass_ceiling_light_enabled = false;
        state.video.crt_glass_photographer_enabled = false;
        state.video.crt_glass_photographer_intensity = 0.30;
        state.video.crt_glass_flash_enabled = false;
        state.video.crt_glass_flash_intensity = 0.40;
        let profile = build_profile_from_state(&state);
        assert_eq!(profile.crt_glass_enabled, Some(false));
        assert_eq!(profile.crt_glass_intensity, Some(0.10));
        assert_eq!(profile.crt_glass_glossiness, Some(0.20));
        assert_eq!(profile.crt_glass_ceiling_light_enabled, Some(false));
        assert_eq!(profile.crt_glass_photographer_enabled, Some(false));
        assert_eq!(profile.crt_glass_photographer_intensity, Some(0.30));
        assert_eq!(profile.crt_glass_flash_enabled, Some(false));
        assert_eq!(profile.crt_glass_flash_intensity, Some(0.40));

        apply_profile_to_state(&mut new_state, &profile);
        assert!(!new_state.video.crt_glass_enabled);
        assert_eq!(new_state.video.crt_glass_intensity, 0.10);
        assert_eq!(new_state.video.crt_glass_glossiness, 0.20);
        assert!(!new_state.video.crt_glass_ceiling_light_enabled);
        assert!(!new_state.video.crt_glass_photographer_enabled);
        assert_eq!(new_state.video.crt_glass_photographer_intensity, 0.30);
        assert!(!new_state.video.crt_glass_flash_enabled);
        assert_eq!(new_state.video.crt_glass_flash_intensity, 0.40);
    }

    #[test]
    fn test_popup_under_crt_profile_roundtrip() {
        let mut state = AppState::default();
        assert!(!state.dict.popup_under_crt);

        state.dict.popup_under_crt = true;
        let profile = build_profile_from_state(&state);
        assert_eq!(profile.popup_under_crt, Some(true));

        let mut new_state = AppState::default();
        apply_profile_to_state(&mut new_state, &profile);
        assert!(new_state.dict.popup_under_crt);

        state.dict.popup_under_crt = false;
        let profile = build_profile_from_state(&state);
        assert_eq!(profile.popup_under_crt, Some(false));

        apply_profile_to_state(&mut new_state, &profile);
        assert!(!new_state.dict.popup_under_crt);
    }

    #[test]
    fn test_replay_capture_overlays_roundtrip() {
        let path = std::env::temp_dir().join(format!(
            "michadame-replay-overlay-{}-{}.toml",
            std::process::id(),
            crate::replay::now_us()
        ));
        let mut cfg = MichadameConfig::default();
        assert!(!cfg.replay.capture_overlays);
        cfg.replay.capture_overlays = true;

        confy::store_path(&path, &cfg).unwrap();
        let loaded: MichadameConfig = confy::load_path(&path).unwrap();
        assert!(loaded.replay.capture_overlays);

        let mut state = AppState::default();
        apply_config(&mut state, &loaded);
        assert!(state.replay.config.capture_overlays);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_default_halo_toml_roundtrip() {
        let path = std::env::temp_dir().join(format!(
            "michadame-halo-defaults-{}-{}.toml",
            std::process::id(),
            crate::replay::now_us()
        ));
        let custom_defaults = crate::app::models::HaloSettings {
            brightboost: 2.45,
            h_sharp: 4.8,
            curvature: false,
            ..Default::default()
        };

        let cfg = MichadameConfig {
            default_halo: Some(custom_defaults.clone()),
            ..Default::default()
        };
        confy::store_path(&path, &cfg).unwrap();
        let loaded: MichadameConfig = confy::load_path(&path).unwrap();
        assert_eq!(loaded.default_halo, Some(custom_defaults.clone()));

        let mut state = AppState::default();
        apply_config(&mut state, &loaded);
        assert_eq!(state.halo_defaults, custom_defaults);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn test_save_aborted_when_config_load_error_set() {
        let dir =
            std::env::temp_dir().join(format!("michadame-test-abort-{}", crate::replay::now_us()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("test-config.toml");
        std::fs::write(&path, "original_content = true\n").unwrap();

        let mut state = AppState {
            config_load_error: Some("Failed to parse TOML".to_string()),
            ..Default::default()
        };

        let result = save_config_at(&path, &mut state);
        assert!(
            result.is_err(),
            "save_config_at must return an Err when config_load_error is set"
        );

        // Verify the original file on disk was NOT touched or overwritten
        let current_content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(current_content, "original_content = true\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_save_aborted_when_existing_file_corrupt() {
        let dir = std::env::temp_dir().join(format!(
            "michadame-test-corrupt-{}",
            crate::replay::now_us()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("test-config.toml");
        std::fs::write(&path, "invalid = [[[\n").unwrap();

        let mut state = AppState::default();
        let result = save_config_at(&path, &mut state);
        assert!(
            result.is_err(),
            "save_config_at must refuse to overwrite corrupt config on disk"
        );

        let current_content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(current_content, "invalid = [[[\n");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_quarantine_corrupted_config() {
        let dir = std::env::temp_dir().join(format!(
            "michadame-test-quarantine-{}",
            crate::replay::now_us()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("test-config.toml");
        let corrupted_bytes = b"bad toml content = { [ unclosed";
        std::fs::write(&path, corrupted_bytes).unwrap();

        let quarantined = quarantine_corrupted_config(&path);
        assert!(
            quarantined.is_some(),
            "quarantine_corrupted_config should return a quarantine path"
        );
        let q_path = quarantined.unwrap();
        assert!(q_path.exists(), "quarantine file must exist on disk");
        assert_eq!(std::fs::read(&q_path).unwrap(), corrupted_bytes);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_rotating_backup_and_pruning() {
        let dir =
            std::env::temp_dir().join(format!("michadame-test-backup-{}", crate::replay::now_us()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("default-config.toml");
        std::fs::write(&path, "test = 1\n").unwrap();

        create_rotating_backup(&path);
        let bak_path = dir.join("default-config.toml.bak");
        assert!(bak_path.exists(), ".bak backup should be created");
        assert_eq!(std::fs::read_to_string(&bak_path).unwrap(), "test = 1\n");

        let backups_dir = dir.join("backups");
        assert!(backups_dir.exists(), "backups/ dir should be created");

        // Create 25 dummy backup files in backups_dir
        for i in 0..25 {
            let f = backups_dir.join(format!("config-{}.toml", 1000 + i));
            std::fs::write(&f, format!("backup {}", i)).unwrap();
        }

        prune_old_backups(&backups_dir, 5);

        let count = std::fs::read_dir(&backups_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                name.starts_with("config-") && name.ends_with(".toml")
            })
            .count();
        assert_eq!(
            count, 5,
            "prune_old_backups should reduce count to max_keep"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_legacy_config_missing_fields_deserialization() {
        let dir =
            std::env::temp_dir().join(format!("michadame-test-legacy-{}", crate::replay::now_us()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("test-config.toml");
        let old_toml = r#"
active_profile = "Saturn"

[profiles.Saturn]
crt_hard_scan = -8.0
crt_brightboost = 1.4

[profiles.Dreamcast]
crt_hard_scan = -10.0
crt_brightboost = 1.6
"#;
        std::fs::write(&path, old_toml).unwrap();
        let loaded: MichadameConfig =
            confy::load_path(&path).expect("Old TOML should deserialize cleanly");
        assert_eq!(loaded.active_profile, "Saturn");
        assert!(loaded.profiles.contains_key("Saturn"));
        assert!(loaded.profiles.contains_key("Dreamcast"));

        let saturn = loaded.profiles.get("Saturn").unwrap();
        assert_eq!(saturn.crt_hard_scan, Some(-8.0));
        assert_eq!(saturn.crt_brightboost, Some(1.4));
        assert_eq!(saturn.cathode_lightbulb_effect, None);
        assert_eq!(saturn.cathode_interference_enabled, None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_audio_filter_config_synced_on_startup_and_apply() {
        let mut state = AppState::default();
        assert!(!state.replay.audio.filter.read().unwrap().enabled);

        let mut cfg = MichadameConfig::default();
        cfg.replay.audio_filter.enabled = true;
        cfg.replay.audio_filter.denoise_reduction_db = 18.0;
        cfg.replay.audio_filter.hum_freq = 60.0;

        apply_config(&mut state, &cfg);

        // Verify that state.replay.audio.filter (read by ALSA thread) is immediately enabled and synced!
        let audio_filter = state.replay.audio.filter.read().unwrap();
        assert!(audio_filter.enabled);
        assert_eq!(audio_filter.denoise_reduction_db, 18.0);
        assert_eq!(audio_filter.hum_freq, 60.0);
    }

    #[test]
    fn test_profile_switch_preserves_distinct_crt_and_glass_settings() {
        // 1. Configure Dreamcast profile with CRT Lottes, Glass ON, custom glass intensity
        let mut state = AppState {
            active_profile: "Dreamcast".to_string(),
            selected_crt_filter: crate::devices::filter_type::CrtFilter::Lottes,
            ..Default::default()
        };
        state.crt_filter.store(1, Ordering::Relaxed);
        state.video.crt_glass_enabled = true;
        state.video.crt_glass_intensity = 0.85;

        let dreamcast_profile = build_profile_from_state(&state);
        state
            .profiles
            .insert("Dreamcast".to_string(), dreamcast_profile);

        // 2. Configure PS2 profile with CRT Off, Glass OFF
        let ps2_profile = Profile {
            crt_filter: Some(0),
            crt_glass_enabled: Some(false),
            ..Default::default()
        };
        state.profiles.insert("PS2".to_string(), ps2_profile);

        // 3. Switch to PS2 profile
        let outgoing = build_profile_from_state(&state);
        state.profiles.insert("Dreamcast".to_string(), outgoing);
        state.active_profile = "PS2".to_string();
        let ps2_data = state.profiles.get("PS2").unwrap().clone();
        apply_profile_to_state(&mut state, &ps2_data);

        // Verify PS2 settings
        assert_eq!(state.crt_filter.load(Ordering::Relaxed), 0);
        assert!(!state.video.crt_glass_enabled);

        // 4. Switch back to Dreamcast
        let outgoing_ps2 = build_profile_from_state(&state);
        state.profiles.insert("PS2".to_string(), outgoing_ps2);
        state.active_profile = "Dreamcast".to_string();
        let dreamcast_data = state.profiles.get("Dreamcast").unwrap().clone();
        apply_profile_to_state(&mut state, &dreamcast_data);

        // Verify Dreamcast settings restored
        assert_eq!(state.crt_filter.load(Ordering::Relaxed), 1);
        assert_eq!(
            state.selected_crt_filter,
            crate::devices::filter_type::CrtFilter::Lottes
        );
        assert!(state.video.crt_glass_enabled);
        assert_eq!(state.video.crt_glass_intensity, 0.85);
    }

    #[test]
    fn test_profile_switch_preserves_audio_filter_and_settings() {
        let mut state = AppState::default();

        // Dreamcast audio filter settings
        let mut dc_filter = crate::replay::config::AudioFilterConfig {
            enabled: true,
            ..Default::default()
        };
        dc_filter.apply_preset(crate::replay::config::FilterPreset::DreamcastNtsc);

        let dc_profile = Profile {
            audio_filter: Some(dc_filter.clone()),
            audio_buffer_size: Some(512),
            audio_sample_rate: Some(48000),
            ..Default::default()
        };
        state.profiles.insert("Dreamcast".to_string(), dc_profile);

        // PS2 audio filter settings
        let ps2_filter = crate::replay::config::AudioFilterConfig {
            enabled: false,
            preset: crate::replay::config::FilterPreset::ConsolePal,
            ..Default::default()
        };

        let ps2_profile = Profile {
            audio_filter: Some(ps2_filter.clone()),
            audio_buffer_size: Some(2048),
            audio_sample_rate: Some(44100),
            ..Default::default()
        };
        state.profiles.insert("PS2".to_string(), ps2_profile);

        // Switch to Dreamcast
        let dc_data = state.profiles.get("Dreamcast").unwrap().clone();
        apply_profile_to_state(&mut state, &dc_data);

        assert!(state.replay.config.audio_filter.enabled);
        assert_eq!(
            state.replay.config.audio_filter.preset,
            crate::replay::config::FilterPreset::DreamcastNtsc
        );
        assert_eq!(state.hardware.audio_buffer_size, 512);
        assert_eq!(state.hardware.audio_sample_rate, 48000);
        assert!(state.replay.audio.filter.read().unwrap().enabled);

        // Switch to PS2
        let ps2_data = state.profiles.get("PS2").unwrap().clone();
        apply_profile_to_state(&mut state, &ps2_data);

        assert!(!state.replay.config.audio_filter.enabled);
        assert_eq!(
            state.replay.config.audio_filter.preset,
            crate::replay::config::FilterPreset::ConsolePal
        );
        assert_eq!(state.hardware.audio_buffer_size, 2048);
        assert_eq!(state.hardware.audio_sample_rate, 44100);
        assert!(!state.replay.audio.filter.read().unwrap().enabled);
    }

    #[test]
    fn test_profile_switch_resets_unspecified_settings_to_prevent_leakage() {
        let mut state = AppState::default();

        // Profile A has glass and pixelate enabled
        state.video.crt_glass_enabled = true;
        state.video.pixelate_filter_enabled = true;
        state.crt_filter.store(2, Ordering::Relaxed);

        // Profile B is default (all None)
        let profile_b = Profile::default();
        apply_profile_to_state(&mut state, &profile_b);

        // Settings should be reset to defaults and not leak from Profile A
        assert_eq!(state.crt_filter.load(Ordering::Relaxed), 0);
        assert!(!state.video.crt_glass_enabled);
        assert!(!state.video.pixelate_filter_enabled);
    }

    #[test]
    fn test_profile_switching_without_explicit_save_persists_modifications() {
        let dir = std::env::temp_dir().join(format!(
            "michadame-test-prof-switch-{}",
            crate::replay::now_us()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("test-config.toml");

        let mut state = AppState {
            active_profile: "Dreamcast".to_string(),
            ..Default::default()
        };
        state
            .profiles
            .insert("Dreamcast".to_string(), Profile::default());
        state.profiles.insert("PS2".to_string(), Profile::default());

        save_config_at(&path, &mut state).unwrap();

        // 1. User tweaks settings on Dreamcast (toggles CRT filter and glass shader)
        state.crt_filter.store(1, Ordering::Relaxed);
        state.video.crt_glass_enabled = true;
        state.replay.config.audio_filter.enabled = true;
        state.replay.config.audio_filter.preset =
            crate::replay::config::FilterPreset::DreamcastNtsc;

        // 2. User switches to PS2 WITHOUT clicking "Save Config"
        let pre_selected = state.active_profile.clone();
        let outgoing = build_profile_from_state(&state);
        state.profiles.insert(pre_selected, outgoing);

        state.active_profile = "PS2".to_string();
        let ps2_profile = state.profiles.get("PS2").unwrap().clone();
        apply_profile_to_state(&mut state, &ps2_profile);
        save_config_at(&path, &mut state).unwrap();

        // On PS2, CRT filter is 0, glass is false, audio filter is disabled
        assert_eq!(state.crt_filter.load(Ordering::Relaxed), 0);
        assert!(!state.video.crt_glass_enabled);

        // 3. User tweaks settings on PS2
        state.crt_filter.store(2, Ordering::Relaxed);
        state.selected_crt_filter = crate::devices::filter_type::CrtFilter::Halo;

        // 4. User switches back to Dreamcast WITHOUT clicking "Save Config"
        let pre_selected = state.active_profile.clone();
        let outgoing = build_profile_from_state(&state);
        state.profiles.insert(pre_selected, outgoing);

        state.active_profile = "Dreamcast".to_string();
        let dc_profile = state.profiles.get("Dreamcast").unwrap().clone();
        apply_profile_to_state(&mut state, &dc_profile);
        save_config_at(&path, &mut state).unwrap();

        // Verify Dreamcast retained its tweaked settings
        assert_eq!(state.crt_filter.load(Ordering::Relaxed), 1);
        assert!(state.video.crt_glass_enabled);
        assert!(state.replay.config.audio_filter.enabled);
        assert_eq!(
            state.replay.config.audio_filter.preset,
            crate::replay::config::FilterPreset::DreamcastNtsc
        );

        // 5. User switches back to PS2
        let pre_selected = state.active_profile.clone();
        let outgoing = build_profile_from_state(&state);
        state.profiles.insert(pre_selected, outgoing);

        state.active_profile = "PS2".to_string();
        let ps2_profile = state.profiles.get("PS2").unwrap().clone();
        apply_profile_to_state(&mut state, &ps2_profile);

        // Verify PS2 retained its tweaked settings
        assert_eq!(state.crt_filter.load(Ordering::Relaxed), 2);
        assert_eq!(
            state.selected_crt_filter,
            crate::devices::filter_type::CrtFilter::Halo
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_deinterlace_filter_profile_roundtrip() {
        let mut state = AppState::default();
        state.video.deinterlace_filter_enabled = true;
        state.video.deinterlace_mode = 2;
        state.video.deinterlace_blend = 0.65;
        state.video.deinterlace_motion_threshold = 0.25;
        state.video.deinterlace_line_spacing = 2.0;
        state.video.deinterlace_spatial_mix = 0.95;

        let profile = build_profile_from_state(&state);
        assert_eq!(profile.deinterlace_filter_enabled, Some(true));
        assert_eq!(profile.deinterlace_mode, Some(2));
        assert_eq!(profile.deinterlace_blend, Some(0.65));
        assert_eq!(profile.deinterlace_motion_threshold, Some(0.25));
        assert_eq!(profile.deinterlace_line_spacing, Some(2.0));
        assert_eq!(profile.deinterlace_spatial_mix, Some(0.95));

        let mut loaded_state = AppState::default();
        apply_profile_to_state(&mut loaded_state, &profile);
        assert!(loaded_state.video.deinterlace_filter_enabled);
        assert_eq!(loaded_state.video.deinterlace_mode, 2);
        assert_eq!(loaded_state.video.deinterlace_blend, 0.65);
        assert_eq!(loaded_state.video.deinterlace_motion_threshold, 0.25);
        assert_eq!(loaded_state.video.deinterlace_line_spacing, 2.0);
        assert_eq!(loaded_state.video.deinterlace_spatial_mix, 0.95);
    }

    #[test]
    fn twitch_settings_round_trip_and_old_configs_get_defaults() {
        let path = std::env::temp_dir().join(format!(
            "michadame-twitch-config-{}-{}.toml",
            std::process::id(),
            crate::replay::now_us()
        ));
        // An existing config written before the Twitch table existed.
        std::fs::write(
            &path,
            "active_profile = \"Default\"\nocr_timeout_seconds = 30\n",
        )
        .unwrap();
        let old: MichadameConfig = confy::load_path(&path).unwrap();
        assert_eq!(old.twitch, crate::config::TwitchConfig::default());
        assert_eq!(old.ocr_timeout_seconds, Some(30));

        let mut state = AppState::default();
        apply_config(&mut state, &old);
        state.twitch.config.channel = "some_streamer".into();
        state.twitch.config.chat_overlay_enabled = true;
        state.twitch.config.overlay_width_pct = 0.3;
        state.twitch.config.message_lifetime_secs = 0;
        state.twitch.config.preroll_enabled = true;
        state.twitch.config.preroll_video_path = "/path/to/intro.mp4".into();
        state.twitch.config.outro_enabled = true;
        state.twitch.config.outro_video_path = "/path/to/outro.mp4".into();
        save_config_at(&path, &mut state).unwrap();

        let loaded: MichadameConfig = confy::load_path(&path).unwrap();
        assert_eq!(loaded.twitch, state.twitch.config);
        let mut restarted = AppState::default();
        apply_config(&mut restarted, &loaded);
        assert_eq!(restarted.twitch.config, state.twitch.config);
        assert_eq!(restarted.twitch.channel_input, "some_streamer");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("toml.bak"));
    }

    #[test]
    fn test_video_profile_isolation_in_persistence() {
        let path = std::env::temp_dir().join(format!(
            "michadame-video-profile-test-{}-{}.toml",
            std::process::id(),
            crate::replay::now_us()
        ));

        let mut state = AppState::default();
        let retro_profile = Profile {
            crt_hard_scan: Some(-15.0),
            brightness: Some(1.3),
            video_resolution: Some((640, 480)),
            ..Default::default()
        };
        state.profiles.insert("Retro".to_string(), retro_profile);
        state.active_profile = "Retro".to_string();
        state.crt.hard_scan = -15.0;
        state.video.brightness = 1.3;
        state.hardware.selected_resolution = (640, 480);

        // 1. Normal save: writes to Retro profile
        save_config_at(&path, &mut state).unwrap();
        let loaded: MichadameConfig = confy::load_path(&path).unwrap();
        assert_eq!(loaded.active_profile, "Retro");
        assert_eq!(
            loaded.profiles.get("Retro").unwrap().crt_hard_scan,
            Some(-15.0)
        );

        // 2. Switch to video mode
        let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded();
        state.video_player = Some(crate::app::models::VideoPlayerState {
            file_path: std::path::PathBuf::from("clip.mp4"),
            duration_secs: 10.0,
            current_position_secs: 2.0,
            is_paused: false,
            is_eof: false,
            is_seeking: false,
            was_playing_before_scrub: false,
            command_sender: cmd_tx,
            position_us: std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0)),
            is_paused_shared: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            is_eof_shared: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            stop_requested: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            file_width: 1920,
            file_height: 1080,
            player_thread: None,
        });

        // Tweak settings in video mode
        state.crt.hard_scan = -3.0;
        state.video.brightness = 2.0;

        // Save config in video mode
        save_config_at(&path, &mut state).unwrap();

        // 3. Verify on disk that video_profile received the changes and Retro was untouched
        let reloaded: MichadameConfig = confy::load_path(&path).unwrap();
        assert_eq!(reloaded.active_profile, "Retro");
        assert_eq!(
            reloaded.profiles.get("Retro").unwrap().crt_hard_scan,
            Some(-15.0)
        );
        assert_eq!(
            reloaded.profiles.get("Retro").unwrap().brightness,
            Some(1.3)
        );

        let vid_prof = reloaded.video_profile.expect("video_profile must be saved");
        assert_eq!(vid_prof.crt_hard_scan, Some(-3.0));
        assert_eq!(vid_prof.brightness, Some(2.0));

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("toml.bak"));
    }

    #[test]
    fn test_gamescope_profile_isolation() {
        let path = std::env::temp_dir().join(format!(
            "michadame_gamescope_test_{}_{}.toml",
            std::process::id(),
            crate::replay::now_us()
        ));

        let mut config = MichadameConfig {
            active_profile: "Retro".to_string(),
            ..Default::default()
        };
        let retro_profile = Profile {
            crt_hard_scan: Some(-15.0),
            brightness: Some(1.3),
            ..Default::default()
        };
        config
            .profiles
            .insert("Retro".to_string(), retro_profile.clone());
        store_config_atomic_at(&path, &config).unwrap();

        let mut state = AppState::default();
        apply_config(&mut state, &config);
        assert_eq!(state.active_profile, "Retro");
        assert_eq!(state.crt.hard_scan, -15.0);
        assert_eq!(state.video.brightness, 1.3);

        // Enter Gamescope mode
        state.gamescope_hook = Some(crate::gamescope::GamescopeHookState {
            is_active: true,
            passthrough_enabled: true,
            ..Default::default()
        });

        // Tweak settings in Gamescope mode
        state.crt.hard_scan = -5.0;
        state.video.brightness = 1.8;

        // Save config in Gamescope mode
        save_config_at(&path, &mut state).unwrap();

        // Verify on disk that gamescope_profile received the changes and Retro was untouched
        let reloaded: MichadameConfig = confy::load_path(&path).unwrap();
        assert_eq!(reloaded.active_profile, "Retro");
        assert_eq!(
            reloaded.profiles.get("Retro").unwrap().crt_hard_scan,
            Some(-15.0)
        );
        assert_eq!(
            reloaded.profiles.get("Retro").unwrap().brightness,
            Some(1.3)
        );

        let gs_prof = reloaded
            .gamescope_profile
            .expect("gamescope_profile must be saved");
        assert_eq!(gs_prof.crt_hard_scan, Some(-5.0));
        assert_eq!(gs_prof.brightness, Some(1.8));

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("toml.bak"));
    }

    #[test]
    fn test_webcam_hardware_persistence_roundtrip() {
        let path = std::env::temp_dir().join(format!(
            "michadame_webcam_test_{}_{}.toml",
            std::process::id(),
            crate::replay::now_us()
        ));
        let mut state = AppState::default();
        state.webcam.config.enabled = true;
        state.webcam.config.device = Some("/dev/video2".to_string());
        state.webcam.config.format_fourcc = Some("MJPG".to_string());
        state.webcam.config.resolution = Some((1280, 720));
        state.webcam.config.framerate = Some(30);
        state.webcam.config.pos_x_pct = 0.55;
        state.webcam.config.pos_y_pct = 0.45;
        state.webcam.config.width_pct = 0.30;
        state.webcam.config.cutout.left = 12;
        state.webcam.config.cutout.right = 14;
        state.webcam.config.cutout.top = 16;
        state.webcam.config.cutout.bottom = 18;

        save_global_hardware_config_at(&path, &state).unwrap();

        let loaded: MichadameConfig = confy::load_path(&path).unwrap();
        assert!(loaded.webcam.enabled);
        assert_eq!(loaded.webcam.device, Some("/dev/video2".to_string()));
        assert_eq!(loaded.webcam.format_fourcc, Some("MJPG".to_string()));
        assert_eq!(loaded.webcam.resolution, Some((1280, 720)));
        assert_eq!(loaded.webcam.framerate, Some(30));
        assert!((loaded.webcam.pos_x_pct - 0.55).abs() < 1e-4);
        assert!((loaded.webcam.pos_y_pct - 0.45).abs() < 1e-4);
        assert!((loaded.webcam.width_pct - 0.30).abs() < 1e-4);
        assert_eq!(loaded.webcam.cutout.left, 12);
        assert_eq!(loaded.webcam.cutout.right, 14);
        assert_eq!(loaded.webcam.cutout.top, 16);
        assert_eq!(loaded.webcam.cutout.bottom, 18);

        let mut fresh_state = AppState::default();
        apply_config(&mut fresh_state, &loaded);
        assert!(fresh_state.webcam.config.enabled);
        assert_eq!(
            fresh_state.webcam.config.device,
            Some("/dev/video2".to_string())
        );
        assert_eq!(
            fresh_state.webcam.config.format_fourcc,
            Some("MJPG".to_string())
        );
        assert_eq!(fresh_state.webcam.config.resolution, Some((1280, 720)));
        assert_eq!(fresh_state.webcam.config.framerate, Some(30));
        assert!((fresh_state.webcam.config.pos_x_pct - 0.55).abs() < 1e-4);
        assert!((fresh_state.webcam.config.pos_y_pct - 0.45).abs() < 1e-4);
        assert!((fresh_state.webcam.config.width_pct - 0.30).abs() < 1e-4);
        assert_eq!(fresh_state.webcam.config.cutout.left, 12);
        assert_eq!(fresh_state.webcam.config.cutout.right, 14);
        assert_eq!(fresh_state.webcam.config.cutout.top, 16);
        assert_eq!(fresh_state.webcam.config.cutout.bottom, 18);

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("toml.bak"));
    }

    #[test]
    fn test_gamescope_launcher_script_persistence_roundtrip() {
        let path = std::env::temp_dir().join(format!(
            "michadame_gs_launcher_test_{}_{}.toml",
            std::process::id(),
            crate::replay::now_us()
        ));
        let state = AppState {
            gamescope_launcher_script: "/custom/path/michadame-gamescope-steam.sh".to_string(),
            selected_steam_game: Some("3259780".to_string()),
            ..Default::default()
        };

        save_global_hardware_config_at(&path, &state).unwrap();

        let loaded: MichadameConfig = confy::load_path(&path).unwrap();
        assert_eq!(
            loaded.gamescope_launcher_script.as_deref(),
            Some("/custom/path/michadame-gamescope-steam.sh")
        );
        assert_eq!(loaded.selected_steam_game.as_deref(), Some("3259780"));

        let mut fresh_state = AppState::default();
        apply_config(&mut fresh_state, &loaded);
        assert_eq!(
            fresh_state.gamescope_launcher_script,
            "/custom/path/michadame-gamescope-steam.sh"
        );
        assert_eq!(fresh_state.selected_steam_game.as_deref(), Some("3259780"));

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("toml.bak"));
    }

    #[test]
    fn test_ocr_constant_scanning_persistence_roundtrip() {
        let path = std::env::temp_dir().join(format!(
            "michadame_ocr_constant_scan_test_{}_{}.toml",
            std::process::id(),
            crate::replay::now_us()
        ));
        let mut state = AppState::default();
        state.ocr.set_backend(crate::ocr::OcrBackend::LocalScreenAi);
        state.ocr.constant_scanning = true;
        state.ocr.scan_interval_secs = 0.7;
        state.ocr.max_dropoff_secs = 4.5;
        state.ocr.jitter_tolerance = 0.25;

        save_global_hardware_config_at(&path, &state).unwrap();

        let loaded: MichadameConfig = confy::load_path(&path).unwrap();
        assert_eq!(
            loaded.ocr_backend,
            Some(crate::ocr::OcrBackend::LocalScreenAi)
        );
        assert_eq!(loaded.ocr_constant_scanning, Some(true));
        assert!((loaded.ocr_scan_interval_secs.unwrap() - 0.7).abs() < 1e-4);
        assert!((loaded.ocr_max_dropoff_secs.unwrap() - 4.5).abs() < 1e-4);
        assert!((loaded.ocr_jitter_tolerance.unwrap() - 0.25).abs() < 1e-4);

        let mut fresh_state = AppState::default();
        apply_config(&mut fresh_state, &loaded);
        assert_eq!(
            fresh_state.ocr.backend,
            crate::ocr::OcrBackend::LocalScreenAi
        );
        assert!(fresh_state.ocr.constant_scanning);
        assert!(fresh_state.ocr.is_constant_scanning_active());
        assert!((fresh_state.ocr.scan_interval_secs - 0.7).abs() < 1e-4);
        assert!((fresh_state.ocr.max_dropoff_secs - 4.5).abs() < 1e-4);
        assert!((fresh_state.ocr.jitter_tolerance - 0.25).abs() < 1e-4);

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("toml.bak"));
    }

    #[test]
    fn test_apply_config_sanitizes_non_finite_floats() {
        for non_finite in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut state = AppState::default();
            let cfg = MichadameConfig {
                master_volume: Some(non_finite),
                ocr_sticky_distance: Some(non_finite),
                ocr_scan_interval_secs: Some(non_finite),
                ocr_max_dropoff_secs: Some(non_finite),
                ocr_jitter_tolerance: Some(non_finite),
                ..Default::default()
            };

            apply_config(&mut state, &cfg);

            assert!(state.hardware.master_volume.is_finite());
            assert_eq!(state.hardware.master_volume, 1.0);
            assert!(state.ocr.sticky_distance.is_finite());
            assert!((state.ocr.sticky_distance - 0.6).abs() < 1e-5);
            assert!(state.ocr.scan_interval_secs.is_finite());
            assert_eq!(
                state.ocr.scan_interval_secs,
                crate::ocr::models::DEFAULT_SCAN_INTERVAL_SECS
            );
            assert!(state.ocr.max_dropoff_secs.is_finite());
            assert_eq!(
                state.ocr.max_dropoff_secs,
                crate::ocr::models::DEFAULT_MAX_DROPOFF_SECS
            );
            assert!(state.ocr.jitter_tolerance.is_finite());
            assert_eq!(
                state.ocr.jitter_tolerance,
                crate::ocr::models::DEFAULT_JITTER_TOLERANCE
            );

            for step in 0..=10 {
                let delay_secs = crate::ocr::OcrState::calculate_dropoff_delay_secs(
                    crate::ocr::models::DropoffDelayInput {
                        scan_interval_secs: state.ocr.scan_interval_secs,
                        max_dropoff_secs: state.ocr.max_dropoff_secs,
                        consecutive_same_scans: step,
                    },
                );
                assert!(delay_secs.is_finite() && delay_secs > 0.0);
                state.ocr.consecutive_same_scans = step;
                let duration = state.ocr.current_constant_scan_delay();
                assert!(duration > std::time::Duration::ZERO);
            }
        }
    }

    #[test]
    fn test_apply_profile_sanitizes_non_finite_floats_and_normalizes_fft_mask_name() {
        let mut state = AppState::default();
        let profile = Profile {
            crt_hard_scan: Some(f32::NAN),
            crt_brightboost: Some(f32::INFINITY),
            vibrance: Some(f32::NEG_INFINITY),
            brightness: Some(f32::NAN),
            gamma: Some(f32::NEG_INFINITY),
            horizontal_stretch: Some(f32::NAN),
            halo_brightboost: Some(f32::NAN),
            cathode_intensity: Some(f32::INFINITY),
            master_volume: Some(f32::NAN),
            fft_filter_enabled: Some(false),
            fft_mask_save_name: Some("my custom mask".to_string()),
            ..Default::default()
        };

        apply_profile_to_state(&mut state, &profile);

        assert_eq!(state.crt.hard_scan, -8.0);
        assert_eq!(state.crt.brightboost, 1.0);
        assert_eq!(state.video.vibrance, state.halo.vibrance);
        assert_eq!(state.video.brightness, 1.0);
        assert_eq!(state.video.gamma, 1.0);
        assert_eq!(state.video.horizontal_stretch, 1.0);
        assert_eq!(state.halo.brightboost, state.halo_defaults.brightboost);
        assert_eq!(
            state.cathode_interference.intensity,
            state.cathode_interference_defaults.intensity
        );
        assert_eq!(state.hardware.master_volume, 1.0);
        assert_eq!(state.fft_mask_save_name, "my_custom_mask");

        let built = build_profile_from_state(&state);
        assert_eq!(built.fft_mask_save_name.as_deref(), Some("my_custom_mask"));
    }

    #[test]
    fn test_halo_presets_roundtrip_and_override() {
        let path = std::env::temp_dir().join(format!(
            "michadame-halo-presets-test-{}-{}.toml",
            std::process::id(),
            crate::replay::now_us()
        ));

        let mut state = AppState::default();
        assert!(state
            .halo_presets
            .contains_key(crate::app::models::HALO_PRESET_SONY_WEGA));
        assert!(state
            .halo_presets
            .contains_key(crate::app::models::HALO_PRESET_SONY_90S));

        // 1. Modify Sony Trinitron (90s) and override it
        state.apply_halo_preset(crate::app::models::HALO_PRESET_SONY_90S);
        state.halo.vibrance = 1.45;
        state.halo.beam_min = 1.95;
        state.video.vibrance = state.halo.vibrance;
        state.halo_presets.insert(
            crate::app::models::HALO_PRESET_SONY_90S.to_string(),
            state.halo.clone(),
        );

        // 2. Create a custom preset "PVM-20M2MDU"
        let mut pvm = state.halo.clone();
        pvm.h_sharp = 6.5;
        pvm.vibrance = 1.25;
        state
            .halo_presets
            .insert("PVM-20M2MDU".to_string(), pvm.clone());
        state.apply_halo_preset("PVM-20M2MDU");

        save_config_at(&path, &mut state).unwrap();

        let loaded: MichadameConfig = confy::load_path(&path).unwrap();
        let mut fresh_state = AppState::default();
        apply_config(&mut fresh_state, &loaded);

        assert_eq!(fresh_state.active_halo_preset, "PVM-20M2MDU");
        assert_eq!(fresh_state.halo.h_sharp, 6.5);
        assert_eq!(fresh_state.halo.vibrance, 1.25);
        assert_eq!(fresh_state.video.vibrance, 1.25);

        // Verify overridden built-in preset kept its overridden values
        let sony_90s = fresh_state
            .halo_presets
            .get(crate::app::models::HALO_PRESET_SONY_90S)
            .unwrap();
        assert_eq!(sony_90s.vibrance, 1.45);
        assert_eq!(sony_90s.beam_min, 1.95);

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("toml.bak"));
    }

    #[test]
    fn test_beam_presets_roundtrip_and_override() {
        let path = std::env::temp_dir().join(format!(
            "michadame-beam-presets-test-{}-{}.toml",
            std::process::id(),
            crate::replay::now_us()
        ));

        let mut state = AppState::default();
        assert!(state
            .beam_presets
            .contains_key(crate::app::models::HALO_PRESET_SONY_WEGA));
        assert!(state
            .beam_presets
            .contains_key(crate::app::models::HALO_PRESET_TOSHIBA_AF));

        // Set custom Stage 1 Beam simulator parameters on the profile
        state.beam.frames_per_hz = 3.0;
        state.beam.target_hz = 180;
        state.beam.gain_vs_blur = 0.65;

        // 1. Modify Sony Trinitron (90s) Beam preset and override it
        assert!(state.apply_beam_preset(crate::app::models::HALO_PRESET_SONY_90S));
        // Stage 1 parameters must be untouched when switching Beam presets
        assert_eq!(state.beam.frames_per_hz, 3.0);
        assert_eq!(state.beam.target_hz, 180);
        assert_eq!(state.beam.gain_vs_blur, 0.65);

        state.beam.scanline_strength = 0.58;
        state.beam.beam_min = 1.92;
        let updated_90s = state.beam.mask_preset().sanitized();
        state.beam_presets.insert(
            crate::app::models::HALO_PRESET_SONY_90S.to_string(),
            updated_90s,
        );

        // 2. Create a custom Beam preset "Custom Trinitron RGB"
        let mut custom = state.beam.mask_preset();
        custom.h_sharp = 6.2;
        custom.slot_mask = 0.0;
        custom.shadow_mask = 6.0;
        state
            .beam_presets
            .insert("Custom Trinitron RGB".to_string(), custom.clone());
        assert!(state.apply_beam_preset("Custom Trinitron RGB"));

        save_config_at(&path, &mut state).unwrap();

        let loaded: MichadameConfig = confy::load_path(&path).unwrap();
        let mut fresh_state = AppState::default();
        apply_config(&mut fresh_state, &loaded);

        assert_eq!(fresh_state.active_beam_preset, "Custom Trinitron RGB");
        assert_eq!(fresh_state.beam.h_sharp, 6.2);
        assert_eq!(fresh_state.beam.frames_per_hz, 3.0);
        assert_eq!(fresh_state.beam.target_hz, 180);
        assert_eq!(fresh_state.beam.gain_vs_blur, 0.65);

        let sony_90s = fresh_state
            .beam_presets
            .get(crate::app::models::HALO_PRESET_SONY_90S)
            .unwrap();
        assert_eq!(sony_90s.scanline_strength, 0.58);
        assert_eq!(sony_90s.beam_min, 1.92);

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("toml.bak"));
    }

    #[test]
    fn test_profile_switching_restores_per_profile_halo_and_beam_presets() {
        // Configure "PS2" profile with Sony Trinitron (90s) for both Halo and Beam, and 120Hz 2.0 fph
        let mut state = AppState {
            active_profile: "PS2".to_string(),
            ..Default::default()
        };
        assert!(state.apply_halo_preset(crate::app::models::HALO_PRESET_SONY_90S));
        assert!(state.apply_beam_preset(crate::app::models::HALO_PRESET_SONY_90S));
        state.beam.frames_per_hz = 2.0;
        state.beam.target_hz = 120;
        let ps2_profile = build_profile_from_state(&state);
        state.profiles.insert("PS2".to_string(), ps2_profile);

        // Configure "Local game" profile with Toshiba AF Series for both Halo and Beam, and 240Hz 4.0 fph
        state.active_profile = "Local game".to_string();
        assert!(state.apply_halo_preset(crate::app::models::HALO_PRESET_TOSHIBA_AF));
        assert!(state.apply_beam_preset(crate::app::models::HALO_PRESET_TOSHIBA_AF));
        state.beam.frames_per_hz = 4.0;
        state.beam.target_hz = 240;
        let local_profile = build_profile_from_state(&state);
        state
            .profiles
            .insert("Local game".to_string(), local_profile);

        // Switch back to "PS2" profile
        let ps2_to_apply = state.profiles.get("PS2").unwrap().clone();
        apply_profile_to_state(&mut state, &ps2_to_apply);
        assert_eq!(
            state.active_halo_preset,
            crate::app::models::HALO_PRESET_SONY_90S
        );
        assert_eq!(
            state.halo,
            crate::app::models::HaloSettings::preset_sony_trinitron_90s()
        );
        assert_eq!(
            state.active_beam_preset,
            crate::app::models::HALO_PRESET_SONY_90S
        );
        assert_eq!(
            state.beam.mask_preset(),
            crate::app::models::BeamMaskPreset::preset_sony_trinitron_90s()
        );
        assert_eq!(state.beam.frames_per_hz, 2.0);
        assert_eq!(state.beam.target_hz, 120);

        // Switch to "Local game" profile
        let local_to_apply = state.profiles.get("Local game").unwrap().clone();
        apply_profile_to_state(&mut state, &local_to_apply);
        assert_eq!(
            state.active_halo_preset,
            crate::app::models::HALO_PRESET_TOSHIBA_AF
        );
        assert_eq!(
            state.halo,
            crate::app::models::HaloSettings::preset_toshiba_af()
        );
        assert_eq!(
            state.active_beam_preset,
            crate::app::models::HALO_PRESET_TOSHIBA_AF
        );
        assert_eq!(
            state.beam.mask_preset(),
            crate::app::models::BeamMaskPreset::preset_toshiba_af()
        );
        assert_eq!(state.beam.frames_per_hz, 4.0);
        assert_eq!(state.beam.target_hz, 240);
    }

    #[test]
    fn test_video_hwdec_default_and_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        let mut state = AppState::default();
        assert!(state.hardware.video_hwdec);

        apply_config(&mut state, &MichadameConfig::default());
        assert!(state.hardware.video_hwdec);

        state.hardware.video_hwdec = false;
        save_config_at(&path, &mut state).unwrap();

        let loaded_cfg: MichadameConfig = confy::load_path(&path).unwrap();
        assert_eq!(loaded_cfg.video_hwdec, Some(false));

        let mut restored = AppState::default();
        apply_config(&mut restored, &loaded_cfg);
        assert!(!restored.hardware.video_hwdec);
    }

    #[test]
    fn test_persistence_worker_coalesces_queued_saves_and_flushes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("coalesced.toml");
        let (tx, rx) = mpsc::channel::<PersistCommand>();
        let (first_started_tx, first_started_rx) = mpsc::sync_channel::<()>(1);
        let (release_first_tx, release_first_rx) = mpsc::sync_channel::<()>(1);
        let write_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let write_count_worker = write_count.clone();

        let handle = std::thread::spawn(move || {
            run_persistence_worker_loop(rx, |p, cfg| {
                let idx = write_count_worker.fetch_add(1, Ordering::SeqCst);
                if idx == 0 {
                    let _ = first_started_tx.send(());
                    let _ = release_first_rx.recv();
                }
                store_config_atomic_at(p, cfg).expect("worker store_config_atomic_at failed");
            });
        });

        let cfg0 = MichadameConfig {
            master_volume: Some(0.10),
            ..Default::default()
        };
        tx.send(PersistCommand::Save(path.clone(), Box::new(cfg0)))
            .unwrap();

        first_started_rx.recv().unwrap();

        for step in 1..=5 {
            let cfg = MichadameConfig {
                master_volume: Some(step as f32 * 0.15),
                video_hwdec: Some(step % 2 == 0),
                ..Default::default()
            };
            tx.send(PersistCommand::Save(path.clone(), Box::new(cfg)))
                .unwrap();
        }
        let (ack_tx, ack_rx) = mpsc::sync_channel(0);
        tx.send(PersistCommand::Flush(ack_tx)).unwrap();

        release_first_tx.send(()).unwrap();
        ack_rx.recv().unwrap();

        // First write ran while blocked; the 5 queued updates coalesced into 1 write.
        assert_eq!(write_count.load(Ordering::SeqCst), 2);
        let loaded: MichadameConfig = confy::load_path(&path).unwrap();
        assert_eq!(loaded.master_volume, Some(0.75));
        assert_eq!(loaded.video_hwdec, Some(false));

        drop(tx);
        handle.join().unwrap();
    }

    #[test]
    fn test_vtuber_webcam_config_roundtrip_toml_serialization() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vtuber_roundtrip.toml");

        let mut state = AppState::default();
        state.webcam.config.enabled = true;
        state.webcam.config.source_mode = crate::config::WebcamSourceMode::VtuberAvatar;
        state.webcam.config.vtuber = crate::config::VtuberConfig {
            active_profile: crate::config::VTUBER_PROFILE_CUTOUT.to_string(),
            model_path: Some("/tmp/avatar.vrm".to_string()),
            tracking_device: Some("/dev/video2".to_string()),
            tracking_format_fourcc: Some("MJPG".to_string()),
            tracking_resolution: Some((1280, 720)),
            tracking_framerate: Some(60),
            display_style: crate::config::VtuberDisplayStyle::BorderlessCutout,
            background_kind: crate::config::VtuberBackgroundKind::StaticImage,
            background_color: [12, 34, 56, 255],
            background_image_path: Some("/tmp/room_bg.png".to_string()),
            camera_zoom: 1.35,
            camera_offset_y: -0.08,
            smoothing: 0.70,
            blink_sensitivity: 1.25,
            mouth_sensitivity: 1.40,
            movement_scale: 0.90,
            mirror_tracking: false,
            mic_lipsync_assist: true,
            neutral_head_quat: Some([0.0, 0.05, 0.0, 0.9987]),
            framed_layout: crate::config::VtuberOverlayLayout {
                pos_x_pct: 0.68,
                pos_y_pct: 0.61,
                width_pct: 0.27,
                aspect_preset: crate::config::VtuberAspectPreset::Wide16x9,
                cutout: crate::config::WebcamCutout {
                    left: 10,
                    right: 12,
                    top: 6,
                    bottom: 8,
                },
            },
            cutout_layout: crate::config::VtuberOverlayLayout {
                pos_x_pct: 0.79,
                pos_y_pct: 0.44,
                width_pct: 0.21,
                aspect_preset: crate::config::VtuberAspectPreset::Portrait3x4,
                cutout: crate::config::WebcamCutout {
                    left: 20,
                    right: 20,
                    top: 0,
                    bottom: 45,
                },
            },
            profiles: std::collections::BTreeMap::new(),
        };
        state.webcam.config.ensure_profiles();
        state.webcam.config.vtuber.sync_active_profile();

        save_config_at(&path, &mut state).expect("TOML save with VtuberConfig must succeed");
        let loaded_cfg: MichadameConfig =
            confy::load_path(&path).expect("TOML reload with VtuberConfig must succeed");

        let mut restored = AppState::default();
        apply_config(&mut restored, &loaded_cfg);

        assert!(restored.webcam.config.enabled);
        assert_eq!(
            restored.webcam.config.source_mode,
            crate::config::WebcamSourceMode::VtuberAvatar
        );
        assert_eq!(restored.webcam.config.vtuber, state.webcam.config.vtuber);
    }

    #[test]
    fn test_local_webcam_and_vtuber_profiles_stay_completely_independent_and_remember_cycles() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("webcam_vtuber_independence.toml");

        let mut state = AppState::default();
        state.webcam.config.ensure_profiles();
        state.webcam.config.enabled = true;

        // 1. Configure Local Webcam "Default" profile + a second "CloseUp" local profile
        state.webcam.config.source_mode = crate::config::WebcamSourceMode::LocalCamera;
        state.webcam.config.device = Some("/dev/video0".to_string());
        state.webcam.config.resolution = Some((1920, 1080));
        state.webcam.config.framerate = Some(60);
        state.webcam.config.pos_x_pct = 0.11;
        state.webcam.config.pos_y_pct = 0.22;
        state.webcam.config.width_pct = 0.31;
        state.webcam.config.cutout = crate::config::WebcamCutout {
            left: 120,
            right: 80,
            top: 40,
            bottom: 60,
        };
        state.webcam.config.sync_active_local_profile();

        // Add "CloseUp" local profile and switch to it, then customize it
        state.webcam.config.local_profiles.insert(
            "CloseUp".to_string(),
            state.webcam.config.snapshot_local_profile(),
        );
        assert!(state.webcam.config.switch_to_local_profile("CloseUp"));
        state.webcam.config.pos_x_pct = 0.55;
        state.webcam.config.width_pct = 0.18;
        state.webcam.config.cutout.left = 300;
        state.webcam.config.sync_active_local_profile();

        // Switch back to "Default" local profile and verify "Default" stayed intact
        assert!(state
            .webcam
            .config
            .switch_to_local_profile(crate::config::DEFAULT_LOCAL_WEBCAM_PROFILE));
        assert_eq!(
            state.webcam.config.local_active_profile,
            crate::config::DEFAULT_LOCAL_WEBCAM_PROFILE
        );
        assert_eq!(state.webcam.config.pos_x_pct, 0.11);
        assert_eq!(state.webcam.config.width_pct, 0.31);
        assert_eq!(state.webcam.config.cutout.left, 120);

        // 2. Toggle to VTuber Avatar mode and customize BOTH "Framed Webcam" and "Borderless Cutout"
        state.webcam.config.source_mode = crate::config::WebcamSourceMode::VtuberAvatar;
        assert_eq!(
            state.webcam.config.vtuber.active_profile,
            crate::config::VTUBER_PROFILE_FRAMED
        );
        // Verify VTuber mode did NOT inherit Local Webcam's cutout/pos/size/device
        assert_eq!(state.webcam.config.vtuber.tracking_device, None);
        assert_eq!(state.webcam.config.vtuber.active_layout().cutout.left, 0);
        assert_ne!(state.webcam.config.vtuber.active_layout().pos_x_pct, 0.11);

        state
            .webcam
            .config
            .vtuber
            .propagate_initial_model_path("/models/hero.vrm");
        state.webcam.config.vtuber.tracking_device = Some("/dev/video4".to_string());
        state.webcam.config.vtuber.active_layout_mut().pos_x_pct = 0.64;
        state.webcam.config.vtuber.active_layout_mut().width_pct = 0.26;
        state.webcam.config.vtuber.active_layout_mut().cutout.right = 55;
        state.webcam.config.vtuber.sync_active_profile();

        // Switch to "Borderless Cutout" VTuber profile and customize it independently
        assert!(state
            .webcam
            .config
            .vtuber
            .switch_to_profile(crate::config::VTUBER_PROFILE_CUTOUT));
        assert_eq!(
            state.webcam.config.vtuber.active_profile,
            crate::config::VTUBER_PROFILE_CUTOUT
        );
        assert_eq!(
            state.webcam.config.vtuber.display_style,
            crate::config::VtuberDisplayStyle::BorderlessCutout
        );
        assert_eq!(
            state.webcam.config.vtuber.model_path.as_deref(),
            Some("/models/hero.vrm")
        );
        assert_eq!(state.webcam.config.vtuber.active_layout().cutout.right, 0);
        state.webcam.config.vtuber.active_layout_mut().pos_x_pct = 0.81;
        state.webcam.config.vtuber.active_layout_mut().pos_y_pct = 0.42;
        state.webcam.config.vtuber.active_layout_mut().width_pct = 0.19;
        state.webcam.config.vtuber.active_layout_mut().cutout.bottom = 90;
        state.webcam.config.vtuber.sync_active_profile();

        // 3. Persist to TOML, reload into fresh AppState, and verify BOTH Local Webcam profiles
        //    and BOTH VTuber profiles were preserved without any cross-contamination!
        save_config_at(&path, &mut state).expect("TOML save must succeed");
        let loaded_cfg: MichadameConfig = confy::load_path(&path).expect("TOML load must succeed");
        let mut restored = AppState::default();
        apply_config(&mut restored, &loaded_cfg);

        // Toggle back to Local Webcam: must still have /dev/video0, (0.11, 0.22), width 0.31, left=120
        restored.webcam.config.source_mode = crate::config::WebcamSourceMode::LocalCamera;
        assert_eq!(
            restored.webcam.config.device.as_deref(),
            Some("/dev/video0")
        );
        assert_eq!(restored.webcam.config.pos_x_pct, 0.11);
        assert_eq!(restored.webcam.config.pos_y_pct, 0.22);
        assert_eq!(restored.webcam.config.width_pct, 0.31);
        assert_eq!(restored.webcam.config.cutout.left, 120);
        assert_eq!(restored.webcam.config.cutout.bottom, 60);

        // Cycle Local Webcam to "CloseUp": must remember 0.55, width 0.18, left=300
        assert!(restored.webcam.config.switch_to_local_profile("CloseUp"));
        assert_eq!(restored.webcam.config.pos_x_pct, 0.55);
        assert_eq!(restored.webcam.config.width_pct, 0.18);
        assert_eq!(restored.webcam.config.cutout.left, 300);

        // Toggle back to VTuber Avatar: active is "Borderless Cutout" at (0.81, 0.42), bottom=90
        restored.webcam.config.source_mode = crate::config::WebcamSourceMode::VtuberAvatar;
        assert_eq!(
            restored.webcam.config.vtuber.active_profile,
            crate::config::VTUBER_PROFILE_CUTOUT
        );
        assert_eq!(
            restored.webcam.config.vtuber.active_layout().pos_x_pct,
            0.81
        );
        assert_eq!(
            restored.webcam.config.vtuber.active_layout().pos_y_pct,
            0.42
        );
        assert_eq!(
            restored.webcam.config.vtuber.active_layout().width_pct,
            0.19
        );
        assert_eq!(
            restored.webcam.config.vtuber.active_layout().cutout.bottom,
            90
        );

        // Switch VTuber back to "Framed Webcam": must remember /dev/video4, 0.64, width 0.26, right=55
        assert!(restored
            .webcam
            .config
            .vtuber
            .switch_to_profile(crate::config::VTUBER_PROFILE_FRAMED));
        assert_eq!(
            restored.webcam.config.vtuber.active_profile,
            crate::config::VTUBER_PROFILE_FRAMED
        );
        assert_eq!(
            restored.webcam.config.vtuber.tracking_device.as_deref(),
            Some("/dev/video4")
        );
        assert_eq!(
            restored.webcam.config.vtuber.active_layout().pos_x_pct,
            0.64
        );
        assert_eq!(
            restored.webcam.config.vtuber.active_layout().width_pct,
            0.26
        );
        assert_eq!(
            restored.webcam.config.vtuber.active_layout().cutout.right,
            55
        );
    }
}
