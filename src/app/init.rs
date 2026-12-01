use crate::app::models::AppState;
use crate::config;
use eframe::egui;
use std::path::Path;
use std::sync::{Arc, Mutex};

pub(crate) enum StartupLogo {
    Embedded,
    Rgba {
        width: u32,
        height: u32,
        bytes: Vec<u8>,
    },
}

pub(crate) struct InitOptions {
    pub steam_deck: bool,
    pub init_ps5_desktop: bool,
}

pub fn init_app_state(cc: &eframe::CreationContext, steam_deck: bool) -> AppState {
    init_app_state_internal(
        cc,
        StartupLogo::Embedded,
        InitOptions {
            steam_deck,
            init_ps5_desktop: false,
        },
    )
}

pub(crate) fn init_app_state_internal(
    cc: &eframe::CreationContext,
    logo: StartupLogo,
    options: InitOptions,
) -> AppState {
    let mut state = AppState::default();
    if options.steam_deck {
        state.steam_deck = Some(crate::steam_deck::SteamDeckState::default());
    }

    configure_initial_style(&cc.egui_ctx, options.steam_deck);
    state.logo_texture = Some(load_logo_texture(&cc.egui_ctx, logo));
    load_and_apply_config(&mut state);
    configure_ui_scaling(&mut state, &cc.egui_ctx, options.steam_deck);
    backfill_startup_pitches(&mut state);
    init_steam_games(&mut state);

    state.ocr.start_worker(Some(cc.egui_ctx.clone()));
    if !options.steam_deck {
        start_desktop_services(&mut state, &cc.egui_ctx, options.init_ps5_desktop);
    }

    state.video_texture = Some(alloc_video_texture(&cc.egui_ctx));
    init_gpu_renderers(&mut state, cc.gl.as_deref());
    state
}

fn configure_initial_style(ctx: &egui::Context, steam_deck: bool) {
    crate::ui::setup_style(ctx);
    if !steam_deck {
        // The desktop UI scale is managed by `ui::scaling` (auto by resolution or the manual
        // "UI Scale" setting); egui's built-in Ctrl +/- zoom would fight with it.
        ctx.options_mut(|o| o.zoom_with_keyboard = false);
    }
}

fn load_logo_texture(ctx: &egui::Context, logo: StartupLogo) -> egui::TextureHandle {
    let color_image = match logo {
        StartupLogo::Embedded => {
            let logo_image = image::load_from_memory(include_bytes!("../../assets/logo.png"))
                .expect("Failed to load logo");
            let logo_size = [logo_image.width() as _, logo_image.height() as _];
            let logo_rgba = logo_image.to_rgba8();
            let logo_pixels = logo_rgba.as_flat_samples();
            egui::ColorImage::from_rgba_unmultiplied(logo_size, logo_pixels.as_slice())
        }
        StartupLogo::Rgba {
            width,
            height,
            bytes,
        } => egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &bytes),
    };
    ctx.load_texture("logo", color_image, Default::default())
}

fn load_and_apply_config(state: &mut AppState) {
    let config_path = config::configuration_path(state).ok();
    let load_result = config_path
        .as_ref()
        .ok_or_else(|| "Could not locate configuration".to_string())
        .and_then(|path| {
            confy::load_path::<config::MichadameConfig>(path).map_err(|e| e.to_string())
        });

    match load_result {
        Ok(loaded_cfg) => {
            if let Some(ref path) = config_path {
                config::persistence::create_rotating_backup(path);
            }
            config::apply_config(state, &loaded_cfg);
        }
        Err(err_msg) => {
            handle_config_load_error(state, config_path.as_deref(), err_msg);
        }
    }
}

fn handle_config_load_error(state: &mut AppState, config_path: Option<&Path>, err_msg: String) {
    tracing::error!("Failed to load configuration: {}", err_msg);
    if let Some(quarantine) = config_path.and_then(config::persistence::quarantine_corrupted_config)
    {
        state.config_quarantine_path = Some(quarantine);
    }
    state.config_load_error = Some(err_msg);
    let default_cfg = config::MichadameConfig::default();
    config::apply_config(state, &default_cfg);
}

fn configure_ui_scaling(state: &mut AppState, ctx: &egui::Context, steam_deck: bool) {
    if steam_deck {
        crate::steam_deck::configure(state, ctx);
    } else if let Some(manual) = state.ui.scale.manual {
        ctx.set_zoom_factor(crate::ui::scaling::sanitize_manual_scale(manual));
    }
}

fn backfill_startup_pitches(state: &mut AppState) {
    let Ok(pitch_guard) = state.dict.pitch_db.lock() else {
        return;
    };
    let Some(ref pitch_db) = *pitch_guard else {
        return;
    };
    let backfilled = state.bank.backfill_pitches(pitch_db);
    if backfilled > 0 {
        tracing::info!(
            "Backfilled pitch accents for {} existing mined words on startup",
            backfilled
        );
    }
}

fn init_steam_games(state: &mut AppState) {
    crate::gamescope::steam::restore_steam_launch_wrappers();
    state.steam_games = crate::gamescope::steam::scan_steam_games();
    if state
        .selected_steam_game
        .as_ref()
        .is_some_and(|selected| !state.steam_games.iter().any(|g| &g.appid == selected))
    {
        state.selected_steam_game = None;
    }
}

fn start_desktop_services(state: &mut AppState, ctx: &egui::Context, init_ps5: bool) {
    if init_ps5 {
        state.ps5.load_saved_psn_token();
        let ps5_repaint_ctx = ctx.clone();
        state.ps5.ensure_controller_monitor(Some(Arc::new(move || {
            ps5_repaint_ctx.request_repaint();
        })));
    }
    state.device_scan_receiver = Some(spawn_device_scan(ctx.clone()));
}

fn spawn_device_scan(
    egui_ctx: egui::Context,
) -> crossbeam_channel::Receiver<crate::devices::DeviceScanResult> {
    let (tx, rx) = crossbeam_channel::unbounded();
    std::thread::spawn(move || {
        let result = run_device_scan();
        if let Err(e) = &result {
            tracing::error!("Device scan failed: {:?}", e);
        }
        let _ = tx.send(result);
        egui_ctx.request_repaint();
    });
    rx
}

fn run_device_scan() -> crate::devices::DeviceScanResult {
    let video_result = crate::devices::video::find_video_devices();
    let audio_result = crate::devices::audio::find_audio_devices();
    let usb_result = crate::devices::usb::find_usb_devices();
    Ok((video_result?, audio_result?, usb_result?))
}

fn alloc_video_texture(ctx: &egui::Context) -> egui::TextureHandle {
    let tex_manager = ctx.tex_manager();
    let tex_id = tex_manager.write().alloc(
        "video_stream".to_string(),
        egui::ImageData::Color(egui::ColorImage::new([1, 1], egui::Color32::BLACK).into()),
        egui::TextureOptions::LINEAR,
    );
    egui::TextureHandle::new(tex_manager, tex_id)
}

fn init_gpu_renderers(state: &mut AppState, gl: Option<&eframe::glow::Context>) {
    let Some(gl) = gl else {
        return;
    };
    state.crt_renderer = Some(Arc::new(Mutex::new(
        crate::video::gpu::CrtFilterRenderer::new(gl),
    )));
    state.fft_filter = Some(Arc::new(Mutex::new(crate::video::gpu::FftFilter::new(gl))));
}
