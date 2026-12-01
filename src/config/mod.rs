pub mod fft_masks;
pub mod models;
pub mod persistence;

pub use models::*;
pub use persistence::*;

use std::collections::BTreeMap;

fn populate_legacy_crt_fields(profile: &mut Profile, legacy: &LegacyConfig) {
    profile.video_format_fourcc = legacy.video_format_fourcc.clone();
    profile.crt_filter = legacy.crt_filter;
    profile.scaler_filter = legacy.scaler_filter;
    profile.color_range = legacy.color_range;
    profile.pixelate_filter_enabled = legacy.pixelate_filter_enabled;
    profile.selected_crt_filter = legacy.selected_crt_filter;
    profile.crt_hard_scan = legacy.crt_hard_scan;
    profile.crt_warp_x = legacy.crt_warp_x;
    profile.crt_warp_y = legacy.crt_warp_y;
    profile.crt_shadow_mask = legacy.crt_shadow_mask;
    profile.crt_brightboost = legacy.crt_brightboost;
    profile.crt_hard_bloom_pix = legacy.crt_hard_bloom_pix;
    profile.crt_hard_bloom_scan = legacy.crt_hard_bloom_scan;
    profile.crt_bloom_amount = legacy.crt_bloom_amount;
    profile.crt_shape = legacy.crt_shape;
    profile.crt_hard_pix = legacy.crt_hard_pix;
}

fn populate_legacy_frame_and_glass_fields(profile: &mut Profile, legacy: &LegacyConfig) {
    profile.use_magenta_background = legacy.use_magenta_background;
    profile.retro_pc_frame = legacy.retro_pc_frame;
    profile.retro_pc_frame_dark_mode = legacy.retro_pc_frame_dark_mode;
    profile.retro_pc_ambient_glow = legacy.retro_pc_ambient_glow;
    profile.retro_software_mouse = legacy.retro_software_mouse;
    profile.lights_off_night_mode = legacy.lights_off_night_mode;
    profile.realistic_light_switch = legacy.realistic_light_switch;
    profile.night_mode_glow_intensity = legacy.night_mode_glow_intensity;
    profile.crt_glass_enabled = legacy.crt_glass_enabled;
    profile.crt_glass_intensity = legacy.crt_glass_intensity;
    profile.crt_glass_glossiness = legacy.crt_glass_glossiness;
    profile.crt_glass_ceiling_light_enabled = legacy.crt_glass_ceiling_light_enabled;
    profile.crt_glass_photographer_enabled = legacy.crt_glass_photographer_enabled;
    profile.crt_glass_photographer_intensity = legacy.crt_glass_photographer_intensity;
    profile.crt_glass_flash_enabled = legacy.crt_glass_flash_enabled;
    profile.crt_glass_flash_intensity = legacy.crt_glass_flash_intensity;
}

fn populate_legacy_video_fields(profile: &mut Profile, legacy: &LegacyConfig) {
    profile.horizontal_stretch = legacy.horizontal_stretch;
    profile.median_filter_enabled = legacy.median_filter_enabled;
    profile.median_mix = legacy.median_mix;
    profile.deinterlace_filter_enabled = legacy.deinterlace_filter_enabled;
    profile.deinterlace_mode = legacy.deinterlace_mode;
    profile.deinterlace_blend = legacy.deinterlace_blend;
    profile.deinterlace_motion_threshold = legacy.deinterlace_motion_threshold;
    profile.deinterlace_line_spacing = legacy.deinterlace_line_spacing;
    profile.deinterlace_spatial_mix = legacy.deinterlace_spatial_mix;
    profile.vibrance = legacy.vibrance;
    profile.brightness = legacy.brightness;
    profile.gamma = legacy.gamma;
    profile.overscan_x = legacy.overscan_x;
    profile.overscan_y = legacy.overscan_y;
    profile.underscan_x = legacy.underscan_x;
    profile.underscan_y = legacy.underscan_y;
    profile.video_resolution = legacy.video_resolution;
    profile.video_framerate = legacy.video_framerate;
}

fn populate_legacy_halo_fields(profile: &mut Profile, legacy: &LegacyConfig) {
    profile.halo_brightboost = legacy.halo_brightboost;
    profile.halo_brightboost1 = legacy.halo_brightboost1;
    profile.halo_beam_min = legacy.halo_beam_min;
    profile.halo_beam_max = legacy.halo_beam_max;
    profile.halo_beam_size = legacy.halo_beam_size;
    profile.halo_h_sharp = legacy.halo_h_sharp;
    profile.halo_glow = legacy.halo_glow;
    profile.halo_bloom = legacy.halo_bloom;
    profile.halo_halation = legacy.halo_halation;
    profile.halo_shadow_mask = legacy.halo_shadow_mask;
    profile.halo_masksize = legacy.halo_masksize;
    profile.halo_maskstr = legacy.halo_maskstr;
    profile.halo_mcut = legacy.halo_mcut;
    profile.halo_slotmask = legacy.halo_slotmask;
    profile.halo_slotmask1 = legacy.halo_slotmask1;
    profile.halo_double_slot = legacy.halo_double_slot;
    profile.halo_smoothmask = legacy.halo_smoothmask;
    profile.halo_zoom = legacy.halo_zoom;
    profile.halo_intensity = legacy.halo_intensity;
    profile.halo_corner_size = legacy.halo_corner_size;
    profile.halo_curvature = legacy.halo_curvature;
}

fn populate_legacy_cathode_and_audio_fields(profile: &mut Profile, legacy: &LegacyConfig) {
    profile.cathode_interference_enabled = legacy.cathode_interference_enabled;
    profile.cathode_intensity = legacy.cathode_intensity;
    profile.cathode_frequency = legacy.cathode_frequency;
    profile.cathode_randomization = legacy.cathode_randomization;
    profile.cathode_electricity_glow = legacy.cathode_electricity_glow;
    profile.cathode_flicker_depth = legacy.cathode_flicker_depth;
    profile.cathode_interference = legacy.cathode_interference;
    profile.cathode_lightbulb_effect = legacy.cathode_lightbulb_effect;
    profile.audio_source = legacy.audio_source.clone();
    profile.audio_buffer_size = legacy.audio_buffer_size;
    profile.audio_sample_rate = legacy.audio_sample_rate;
    profile.audio_sample_format = legacy.audio_sample_format.clone();
    profile.audio_filter = Some(legacy.replay.audio_filter.clone());
    profile.master_volume = legacy.master_volume;
    profile.popup_under_crt = legacy.popup_under_crt;
}

fn build_legacy_profile(legacy: &LegacyConfig) -> Profile {
    let mut profile = Profile::default();
    populate_legacy_crt_fields(&mut profile, legacy);
    populate_legacy_frame_and_glass_fields(&mut profile, legacy);
    populate_legacy_video_fields(&mut profile, legacy);
    populate_legacy_halo_fields(&mut profile, legacy);
    populate_legacy_cathode_and_audio_fields(&mut profile, legacy);
    profile
}

fn resolve_legacy_profiles(legacy: &mut LegacyConfig) -> (BTreeMap<String, Profile>, String) {
    let mut profiles = std::mem::take(&mut legacy.profiles);
    let mut active_profile = std::mem::take(&mut legacy.active_profile);
    if profiles.is_empty() {
        profiles.insert("Default".to_string(), build_legacy_profile(legacy));
        active_profile = "Default".to_string();
    }
    (profiles, active_profile)
}

fn resolve_legacy_halo_presets(
    legacy: &mut LegacyConfig,
) -> (BTreeMap<String, crate::app::models::HaloSettings>, String) {
    let mut presets = std::mem::take(&mut legacy.halo_presets);
    for (name, preset) in crate::app::models::HaloSettings::builtin_presets() {
        presets.entry(name).or_insert(preset);
    }
    for preset in presets.values_mut() {
        *preset = preset.sanitized();
    }
    let active = if presets.contains_key(&legacy.active_halo_preset) {
        std::mem::take(&mut legacy.active_halo_preset)
    } else {
        crate::app::models::HALO_DEFAULT_PRESET.to_string()
    };
    (presets, active)
}

fn resolve_legacy_beam_presets(
    legacy: &mut LegacyConfig,
) -> (BTreeMap<String, crate::app::models::BeamMaskPreset>, String) {
    let mut presets = std::mem::take(&mut legacy.beam_presets);
    for (name, preset) in crate::app::models::BeamMaskPreset::builtin_presets() {
        presets.entry(name).or_insert(preset);
    }
    for preset in presets.values_mut() {
        *preset = preset.sanitized();
    }
    let active = if presets.contains_key(&legacy.active_beam_preset) {
        std::mem::take(&mut legacy.active_beam_preset)
    } else {
        crate::app::models::BEAM_DEFAULT_PRESET.to_string()
    };
    (presets, active)
}

fn migrate_legacy_hardware_and_audio(cfg: &mut MichadameConfig, legacy: &mut LegacyConfig) {
    cfg.replay = std::mem::take(&mut legacy.replay);
    cfg.video_device = legacy.video_device.take();
    cfg.usb_device = legacy.usb_device.take();
    cfg.video_resolution = legacy.video_resolution;
    cfg.video_framerate = legacy.video_framerate;
    cfg.video_hwdec = legacy.video_hwdec;
    cfg.reset_usb_on_startup = legacy.reset_usb_on_startup;
    cfg.has_shown_first_run_warning = legacy.has_shown_first_run_warning;
    cfg.audio_source = legacy.audio_source.take();
    cfg.audio_buffer_size = legacy.audio_buffer_size;
    cfg.audio_sample_rate = legacy.audio_sample_rate;
    cfg.audio_sample_format = legacy.audio_sample_format.take();
    cfg.master_volume = legacy.master_volume;
}

fn migrate_legacy_ocr_and_ui(cfg: &mut MichadameConfig, legacy: &mut LegacyConfig) {
    cfg.ocr_backend = legacy.ocr_backend;
    cfg.ocr_sticky_distance = legacy.ocr_sticky_distance;
    cfg.ocr_hide_overlay = legacy.ocr_hide_overlay;
    cfg.ocr_timeout_seconds = legacy.ocr_timeout_seconds;
    cfg.ocr_constant_scanning = legacy.ocr_constant_scanning;
    cfg.ocr_scan_interval_secs = legacy.ocr_scan_interval_secs;
    cfg.ocr_max_dropoff_secs = legacy.ocr_max_dropoff_secs;
    cfg.ocr_jitter_tolerance = legacy.ocr_jitter_tolerance;
    cfg.default_halo = legacy.default_halo.take();
    cfg.default_beam = legacy.default_beam.take();
    cfg.default_cathode_interference = legacy.default_cathode_interference.take();
    cfg.bank_current_tag = legacy.bank_current_tag.take();
    cfg.bank_compact_mode = legacy.bank_compact_mode;
    cfg.ui_scale = legacy.ui_scale;
    cfg.popup_under_crt = legacy.popup_under_crt;
    cfg.retro_pc_system = legacy.retro_pc_system;
    cfg.gamescope_launcher_script = legacy.gamescope_launcher_script.take();
    cfg.selected_steam_game = legacy.selected_steam_game.take();
}

fn migrate_legacy_subconfigs(cfg: &mut MichadameConfig, legacy: &mut LegacyConfig) {
    cfg.twitch = std::mem::take(&mut legacy.twitch);
    cfg.mic = std::mem::take(&mut legacy.mic);
    cfg.webcam = std::mem::take(&mut legacy.webcam);
    cfg.pc98 = std::mem::take(&mut legacy.pc98);
    cfg.pc88 = std::mem::take(&mut legacy.pc88);
    cfg.ps5 = std::mem::take(&mut legacy.ps5);
    cfg.video_profile = legacy.video_profile.take();
    cfg.gamescope_profile = legacy.gamescope_profile.take();
    cfg.pc98_profile = legacy.pc98_profile.take();
    cfg.pc88_profile = legacy.pc88_profile.take();
    cfg.ps5_profile = legacy.ps5_profile.take();
    let mut audio_reactive = std::mem::take(&mut legacy.audio_reactive);
    audio_reactive.ensure_builtin_presets();
    cfg.audio_reactive = audio_reactive;
}

impl From<LegacyConfig> for MichadameConfig {
    fn from(mut legacy: LegacyConfig) -> Self {
        let (profiles, active_profile) = resolve_legacy_profiles(&mut legacy);
        let (halo_presets, active_halo_preset) = resolve_legacy_halo_presets(&mut legacy);
        let (beam_presets, active_beam_preset) = resolve_legacy_beam_presets(&mut legacy);

        let mut cfg = MichadameConfig::blank();
        cfg.profiles = profiles;
        cfg.active_profile = active_profile;
        cfg.halo_presets = halo_presets;
        cfg.active_halo_preset = active_halo_preset;
        cfg.beam_presets = beam_presets;
        cfg.active_beam_preset = active_beam_preset;
        migrate_legacy_hardware_and_audio(&mut cfg, &mut legacy);
        migrate_legacy_ocr_and_ui(&mut cfg, &mut legacy);
        migrate_legacy_subconfigs(&mut cfg, &mut legacy);
        cfg
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn test_legacy_config_conversion() {
        let legacy = LegacyConfig {
            replay: Default::default(),
            video_device: Some("/dev/video0".to_string()),
            usb_device: None,
            video_resolution: Some((640, 480)),
            video_framerate: Some(60),
            video_hwdec: None,
            reset_usb_on_startup: Some(true),
            has_shown_first_run_warning: Some(true),
            active_profile: "Default".to_string(),
            active_halo_preset: crate::app::models::HALO_DEFAULT_PRESET.to_string(),
            active_beam_preset: crate::app::models::BEAM_DEFAULT_PRESET.to_string(),
            halo_presets: BTreeMap::new(),
            beam_presets: BTreeMap::new(),
            profiles: BTreeMap::new(),
            audio_source: Some("mic".to_string()),
            video_format_fourcc: Some("MJPG".to_string()),
            crt_filter: Some(1),
            scaler_filter: Some(2),
            color_range: Some(0),
            pixelate_filter_enabled: Some(true),
            audio_buffer_size: Some(1024),
            audio_sample_rate: Some(48000),
            audio_sample_format: Some("S16LE".to_string()),
            master_volume: Some(0.8),
            crt_hard_scan: Some(-8.0),
            crt_warp_x: Some(0.031),
            crt_warp_y: Some(0.041),
            crt_shadow_mask: Some(3.0),
            crt_brightboost: Some(1.0),
            crt_hard_bloom_pix: Some(-1.5),
            crt_hard_bloom_scan: Some(-2.0),
            crt_bloom_amount: Some(0.15),
            crt_shape: Some(2.0),
            crt_hard_pix: Some(-3.0),
            use_magenta_background: Some(false),
            retro_pc_frame: Some(false),
            retro_pc_frame_dark_mode: Some(false),
            retro_pc_ambient_glow: Some(0.55),
            retro_software_mouse: Some(false),
            lights_off_night_mode: Some(false),
            realistic_light_switch: Some(false),
            night_mode_glow_intensity: Some(0.0),
            crt_glass_enabled: Some(false),
            crt_glass_intensity: Some(0.25),
            crt_glass_glossiness: Some(0.50),
            crt_glass_ceiling_light_enabled: Some(true),
            crt_glass_photographer_enabled: Some(false),
            crt_glass_photographer_intensity: Some(0.50),
            crt_glass_flash_enabled: Some(false),
            crt_glass_flash_intensity: Some(0.70),
            horizontal_stretch: Some(1.0),
            median_filter_enabled: Some(false),
            median_mix: Some(1.0),
            deinterlace_filter_enabled: Some(false),
            deinterlace_mode: Some(0),
            deinterlace_blend: Some(0.5),
            deinterlace_motion_threshold: Some(0.15),
            deinterlace_line_spacing: Some(1.0),
            deinterlace_spatial_mix: Some(0.8),
            vibrance: Some(1.0),
            brightness: Some(1.0),
            gamma: Some(1.0),
            overscan_x: Some(0.0),
            overscan_y: Some(0.0),
            underscan_x: Some(0.0),
            underscan_y: Some(0.0),
            selected_crt_filter: Some(2),
            halo_brightboost: Some(1.9),
            halo_brightboost1: Some(1.8),
            halo_beam_min: Some(1.6),
            halo_beam_max: Some(0.85),
            halo_beam_size: Some(0.85),
            halo_h_sharp: Some(3.5),
            halo_glow: Some(0.1),
            halo_bloom: Some(0.15),
            halo_halation: Some(0.03),
            halo_shadow_mask: Some(6.0),
            halo_masksize: Some(3.0),
            halo_maskstr: Some(0.35),
            halo_mcut: Some(0.55),
            halo_slotmask: Some(0.15),
            halo_slotmask1: Some(0.3),
            halo_double_slot: Some(2.0),
            halo_smoothmask: Some(1.0),
            halo_zoom: Some(85.0),
            halo_intensity: Some(0.75),
            halo_corner_size: Some(0.02),
            halo_curvature: Some(true),
            ocr_backend: None,
            ocr_sticky_distance: None,
            ocr_hide_overlay: None,
            ocr_timeout_seconds: None,
            ocr_constant_scanning: None,
            ocr_scan_interval_secs: None,
            ocr_max_dropoff_secs: None,
            ocr_jitter_tolerance: None,
            default_halo: None,
            default_beam: None,
            cathode_interference_enabled: None,
            cathode_intensity: None,
            cathode_frequency: None,
            cathode_randomization: None,
            cathode_electricity_glow: None,
            cathode_flicker_depth: None,
            cathode_interference: None,
            cathode_lightbulb_effect: None,
            default_cathode_interference: None,
            bank_current_tag: None,
            bank_compact_mode: None,
            ui_scale: None,
            popup_under_crt: Some(false),
            retro_pc_system: Default::default(),
            gamescope_launcher_script: None,
            selected_steam_game: None,
            video_profile: None,
            gamescope_profile: None,
            pc98_profile: None,
            pc88_profile: None,
            ps5_profile: None,
            pc98: Default::default(),
            pc88: Default::default(),
            ps5: Default::default(),
            twitch: Default::default(),
            mic: Default::default(),
            webcam: Default::default(),
            audio_reactive: Default::default(),
        };

        let config: MichadameConfig = MichadameConfig::from(legacy);
        assert_eq!(config.video_device, Some("/dev/video0".to_string()));
        assert_eq!(config.default_halo, None);
        assert_eq!(config.profiles.len(), 1);
        let profile = config.profiles.get("Default").unwrap();
        assert_eq!(profile.video_format_fourcc, Some("MJPG".to_string()));
        assert_eq!(profile.crt_filter, Some(1));
        assert_eq!(profile.selected_crt_filter, Some(2));
        assert_eq!(profile.halo_brightboost, Some(1.9));
        assert_eq!(profile.pixelate_filter_enabled, Some(true));
        assert_eq!(profile.crt_hard_scan, Some(-8.0));
        assert_eq!(profile.crt_warp_x, Some(0.031));
        assert_eq!(profile.video_resolution, Some((640, 480)));
        assert_eq!(profile.video_framerate, Some(60));
        assert_eq!(profile.audio_source, Some("mic".to_string()));
        assert_eq!(profile.audio_buffer_size, Some(1024));
        assert_eq!(profile.audio_sample_rate, Some(48000));
        assert_eq!(profile.master_volume, Some(0.8));
        assert_eq!(config.master_volume, Some(0.8));
        assert!(profile.audio_filter.is_some());
    }

    #[test]
    fn test_legacy_config_with_existing_profiles() {
        let mut profiles = BTreeMap::new();
        profiles.insert(
            "Custom".to_string(),
            Profile {
                crt_hard_scan: Some(-10.0),
                ..Default::default()
            },
        );

        let legacy = LegacyConfig {
            replay: Default::default(),
            active_profile: "Custom".to_string(),
            active_halo_preset: crate::app::models::HALO_DEFAULT_PRESET.to_string(),
            active_beam_preset: crate::app::models::BEAM_DEFAULT_PRESET.to_string(),
            halo_presets: BTreeMap::new(),
            beam_presets: BTreeMap::new(),
            profiles,
            video_device: None,
            usb_device: None,
            video_resolution: None,
            video_framerate: None,
            video_hwdec: None,
            reset_usb_on_startup: None,
            has_shown_first_run_warning: None,
            audio_source: None,
            video_format_fourcc: None,
            crt_filter: None,
            selected_crt_filter: None,
            scaler_filter: None,
            color_range: None,
            pixelate_filter_enabled: None,
            audio_buffer_size: None,
            audio_sample_rate: None,
            audio_sample_format: None,
            master_volume: None,
            crt_hard_scan: None,
            crt_warp_x: None,
            crt_warp_y: None,
            crt_shadow_mask: None,
            crt_brightboost: None,
            crt_hard_bloom_pix: None,
            crt_hard_bloom_scan: None,
            crt_bloom_amount: None,
            crt_shape: None,
            crt_hard_pix: None,
            use_magenta_background: None,
            retro_pc_frame: None,
            retro_pc_frame_dark_mode: None,
            retro_pc_ambient_glow: None,
            retro_software_mouse: None,
            lights_off_night_mode: None,
            realistic_light_switch: None,
            night_mode_glow_intensity: None,
            crt_glass_enabled: None,
            crt_glass_intensity: None,
            crt_glass_glossiness: None,
            crt_glass_ceiling_light_enabled: None,
            crt_glass_photographer_enabled: None,
            crt_glass_photographer_intensity: None,
            crt_glass_flash_enabled: None,
            crt_glass_flash_intensity: None,
            horizontal_stretch: None,
            median_filter_enabled: None,
            median_mix: None,
            deinterlace_filter_enabled: None,
            deinterlace_mode: None,
            deinterlace_blend: None,
            deinterlace_motion_threshold: None,
            deinterlace_line_spacing: None,
            deinterlace_spatial_mix: None,
            vibrance: None,
            brightness: None,
            gamma: None,
            overscan_x: None,
            overscan_y: None,
            underscan_x: None,
            underscan_y: None,
            halo_brightboost: None,
            halo_brightboost1: None,
            halo_beam_min: None,
            halo_beam_max: None,
            halo_beam_size: None,
            halo_h_sharp: None,
            halo_glow: None,
            halo_bloom: None,
            halo_halation: None,
            halo_shadow_mask: None,
            halo_masksize: None,
            halo_maskstr: None,
            halo_mcut: None,
            halo_slotmask: None,
            halo_slotmask1: None,
            halo_double_slot: None,
            halo_smoothmask: None,
            halo_zoom: None,
            halo_intensity: None,
            halo_corner_size: None,
            halo_curvature: None,
            ocr_backend: None,
            ocr_sticky_distance: None,
            ocr_hide_overlay: None,
            ocr_timeout_seconds: None,
            ocr_constant_scanning: None,
            ocr_scan_interval_secs: None,
            ocr_max_dropoff_secs: None,
            ocr_jitter_tolerance: None,
            default_halo: None,
            default_beam: None,
            cathode_interference_enabled: None,
            cathode_intensity: None,
            cathode_frequency: None,
            cathode_randomization: None,
            cathode_electricity_glow: None,
            cathode_flicker_depth: None,
            cathode_interference: None,
            cathode_lightbulb_effect: None,
            default_cathode_interference: None,
            bank_current_tag: None,
            bank_compact_mode: None,
            ui_scale: None,
            popup_under_crt: None,
            retro_pc_system: Default::default(),
            gamescope_launcher_script: None,
            selected_steam_game: None,
            video_profile: None,
            gamescope_profile: None,
            pc98_profile: None,
            pc88_profile: None,
            ps5_profile: None,
            pc98: Default::default(),
            pc88: Default::default(),
            ps5: Default::default(),
            twitch: Default::default(),
            mic: Default::default(),
            webcam: Default::default(),
            audio_reactive: Default::default(),
        };

        let config: MichadameConfig = MichadameConfig::from(legacy);
        assert_eq!(config.active_profile, "Custom");
        assert_eq!(config.profiles.len(), 1);
        assert_eq!(
            config.profiles.get("Custom").unwrap().crt_hard_scan,
            Some(-10.0)
        );
    }

    #[test]
    fn test_audio_reactive_config_toml_roundtrip_and_presets() {
        let mut cfg = MichadameConfig::default();
        cfg.audio_reactive.enabled = true;
        cfg.audio_reactive.active_preset = "Custom Cyber Bass".to_string();
        let mut custom = crate::app::models::AudioReactiveParams::preset_max_cyber_overload();
        custom.deflection_shake = 1.42;
        cfg.audio_reactive.current = custom.clone();
        cfg.audio_reactive
            .presets
            .insert("Custom Cyber Bass".to_string(), custom.clone());

        let path = std::env::temp_dir().join(format!(
            "michadame-ar-roundtrip-{}-{}.toml",
            std::process::id(),
            crate::replay::now_us()
        ));
        store_config_atomic_at(&path, &cfg).expect("Failed to store config with audio_reactive");
        let loaded: MichadameConfig =
            confy::load_path(&path).expect("Failed to load config with audio_reactive");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("toml.bak"));

        assert!(loaded.audio_reactive.enabled);
        assert_eq!(loaded.audio_reactive.active_preset, "Custom Cyber Bass");
        assert_eq!(loaded.audio_reactive.current.deflection_shake, 1.42);
        assert!(loaded
            .audio_reactive
            .presets
            .contains_key("Custom Cyber Bass"));
        assert!(loaded
            .audio_reactive
            .presets
            .contains_key("Arcade Woofer Punch"));
    }

    #[test]
    fn test_voice_changer_global_presets_toml_roundtrip_and_profile_independence() {
        let mut cfg = MichadameConfig::default();
        cfg.mic.voice_changer.enabled = true;
        cfg.mic.voice_changer.execution_provider = VcExecutionProvider::WebGpuVulkan;
        cfg.mic.voice_changer.active_preset = "Cute Anime Custom".to_string();

        let mut custom = VoiceChangerPreset::preset_girl_cute_amitaro();
        custom.pitch_shift_semitones = 11.5;
        custom.formant_shift_semitones = 1.75;
        custom.chunk_ms = 50;
        custom.pre_denoise = true;
        custom.output_gain_db = 2.5;
        cfg.mic.voice_changer.current = custom.clone();
        cfg.mic
            .voice_changer
            .presets
            .insert("Cute Anime Custom".to_string(), custom.clone());

        let path = std::env::temp_dir().join(format!(
            "michadame-vc-roundtrip-{}-{}.toml",
            std::process::id(),
            crate::replay::now_us()
        ));
        store_config_atomic_at(&path, &cfg).expect("Failed to store config with voice_changer");
        let loaded: MichadameConfig =
            confy::load_path(&path).expect("Failed to load config with voice_changer");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("toml.bak"));

        assert!(loaded.mic.voice_changer.enabled);
        assert_eq!(
            loaded.mic.voice_changer.execution_provider,
            VcExecutionProvider::WebGpuVulkan
        );
        assert_eq!(loaded.mic.voice_changer.active_preset, "Cute Anime Custom");
        assert_eq!(loaded.mic.voice_changer.current, custom);
        assert_eq!(
            loaded.mic.voice_changer.presets.get("Cute Anime Custom"),
            Some(&custom)
        );
        assert!(loaded
            .mic
            .voice_changer
            .presets
            .contains_key("Girl — Soft / Gentle (Kurage)"));

        // Verify capture/source profile switching (`Default` HDMI, Video, Gamescope, PC-98, PC-88)
        // leaves global user Voice Changer settings and presets 100% untouched.
        let mut state = crate::app::models::AppState::default();
        apply_config(&mut state, &loaded);
        let snapshot = state.mic.config.voice_changer.clone();

        let hdmi_profile = Profile {
            crt_hard_scan: Some(-8.0),
            ..Default::default()
        };
        let video_profile = Profile {
            crt_hard_scan: Some(-10.0),
            ..Default::default()
        };
        let gamescope_profile = Profile {
            crt_hard_scan: Some(-6.0),
            ..Default::default()
        };
        let pc98_profile = Profile {
            crt_hard_scan: Some(-12.0),
            ..Default::default()
        };
        let pc88_profile = Profile {
            crt_hard_scan: Some(-14.0),
            ..Default::default()
        };

        for profile in [
            &hdmi_profile,
            &video_profile,
            &gamescope_profile,
            &pc98_profile,
            &pc88_profile,
        ] {
            apply_profile_to_state(&mut state, profile);
            assert_eq!(state.mic.config.voice_changer, snapshot);
        }
    }
}
