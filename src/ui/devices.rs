use crate::{
    app::AppState,
    config::{
        self, LocalWebcamProfile, VtuberAspectPreset, VtuberBackgroundKind, VtuberConfig,
        VtuberDisplayStyle, VtuberOverlayLayout, VtuberProfile, WebcamCutout, WebcamSourceMode,
        DEFAULT_LOCAL_WEBCAM_PROFILE, VTUBER_PROFILE_CUTOUT, VTUBER_PROFILE_FRAMED,
    },
    ui::controls::{technical_group, technical_separator},
    video::types::{Resolution, VideoFormat},
    vtuber::tracker::VtuberTrackerStatus,
};
use eframe::egui;

#[derive(Clone, Copy)]
struct CutoutBounds {
    max_x: u32,
    max_y: u32,
}

struct RigSliderSpec {
    label: &'static str,
    min: f32,
    max: f32,
    speed: f64,
}

const RIG_ZOOM: RigSliderSpec = RigSliderSpec {
    label: "Zoom:",
    min: 0.5,
    max: 2.5,
    speed: 0.02,
};
const RIG_Y_OFFSET: RigSliderSpec = RigSliderSpec {
    label: "Y Offset:",
    min: -0.5,
    max: 0.5,
    speed: 0.005,
};
const RIG_SMOOTHING: RigSliderSpec = RigSliderSpec {
    label: "Smoothing:",
    min: 0.0,
    max: 0.95,
    speed: 0.01,
};
const RIG_MOTION: RigSliderSpec = RigSliderSpec {
    label: "Motion:",
    min: 0.2,
    max: 2.0,
    speed: 0.02,
};
const RIG_BLINK: RigSliderSpec = RigSliderSpec {
    label: "Blink:",
    min: 0.4,
    max: 2.0,
    speed: 0.02,
};
const RIG_MOUTH: RigSliderSpec = RigSliderSpec {
    label: "Mouth:",
    min: 0.4,
    max: 2.5,
    speed: 0.02,
};

fn draw_field_label(ui: &mut egui::Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .monospace()
            .size(11.0)
            .color(egui::Color32::from_rgb(170, 170, 170)),
    );
}

fn draw_section_label(ui: &mut egui::Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .monospace()
            .size(11.0)
            .strong()
            .color(egui::Color32::from_rgb(153, 153, 153)),
    );
}

fn save_all_configs(state: &mut AppState) {
    config::save_config(state);
    config::save_global_hardware_config(state);
}

fn save_local_webcam_and_sync(state: &mut AppState, ctx: &egui::Context) {
    state.webcam.config.sync_active_local_profile();
    save_all_configs(state);
    state.sync_webcam_stream(Some(ctx));
}

fn save_vtuber_and_sync(state: &mut AppState, ctx: &egui::Context) {
    state.webcam.config.vtuber.sync_active_profile();
    save_all_configs(state);
    state.sync_webcam_stream(Some(ctx));
}

fn save_audio_and_restart(state: &mut AppState, ctx: &egui::Context) {
    save_all_configs(state);
    if state.hardware.active_audio_stream.is_some() {
        state.restart_audio_stream(ctx);
    }
}

fn format_resolution_label(res: (u32, u32)) -> String {
    if res.0 > 0 {
        format!("{}x{}", res.0, res.1)
    } else {
        "Default".to_string()
    }
}

fn format_fps_label(fps: u32) -> String {
    if fps > 0 {
        format!("{} fps", fps)
    } else {
        "Default".to_string()
    }
}

fn draw_cutout_axis_value(ui: &mut egui::Ui, label: &str, value: &mut u32, max_val: u32) -> bool {
    draw_field_label(ui, label);
    let mut cur = *value;
    let changed = ui
        .add(
            egui::DragValue::new(&mut cur)
                .clamp_range(0..=max_val)
                .speed(1.0),
        )
        .changed();
    if changed {
        *value = cur;
    }
    changed
}

fn draw_cutout_drag_values(
    ui: &mut egui::Ui,
    cutout: &mut WebcamCutout,
    bounds: CutoutBounds,
) -> bool {
    let max_l = bounds.max_x.saturating_sub(cutout.right);
    let mut changed = draw_cutout_axis_value(ui, "Left:", &mut cutout.left, max_l);

    ui.add_space(4.0);
    let max_r = bounds.max_x.saturating_sub(cutout.left);
    changed |= draw_cutout_axis_value(ui, "Right:", &mut cutout.right, max_r);

    ui.add_space(4.0);
    let max_t = bounds.max_y.saturating_sub(cutout.bottom);
    changed |= draw_cutout_axis_value(ui, "Top:", &mut cutout.top, max_t);

    ui.add_space(4.0);
    let max_b = bounds.max_y.saturating_sub(cutout.top);
    changed |= draw_cutout_axis_value(ui, "Bottom:", &mut cutout.bottom, max_b);
    changed
}

fn draw_rig_drag_value(ui: &mut egui::Ui, spec: &RigSliderSpec, value: &mut f32) -> bool {
    draw_field_label(ui, spec.label);
    ui.add(
        egui::DragValue::new(value)
            .clamp_range(spec.min..=spec.max)
            .speed(spec.speed)
            .fixed_decimals(2),
    )
    .changed()
}

// --- HDMI Capture Card & USB Reset ---

fn draw_capture_video_device_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    draw_field_label(ui, "Video Device:");
    egui::ComboBox::from_id_source("video_device_selector")
        .selected_text(state.hardware.selected_video_device.as_str())
        .show_ui(ui, |ui| {
            let mut combo_changed = false;
            for device in &state.hardware.video_devices {
                combo_changed |= ui
                    .selectable_value(
                        &mut state.hardware.selected_video_device,
                        device.clone(),
                        device.as_str(),
                    )
                    .changed();
            }
            if combo_changed && !state.hardware.selected_video_device.is_empty() {
                state.request_capture_formats_probe(Some(ui.ctx().clone()), true);
                config::save_global_hardware_config(state);
                changed = true;
            }
        });
    changed
}

fn draw_capture_format_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    let selected_desc = state.hardware.supported_formats[state.hardware.selected_format_index]
        .description
        .clone();
    let format_descriptions: Vec<(usize, String)> = state
        .hardware
        .supported_formats
        .iter()
        .enumerate()
        .map(|(i, f)| (i, f.description.clone()))
        .collect();

    draw_field_label(ui, "Format:");
    egui::ComboBox::from_id_source("format_selector")
        .selected_text(selected_desc)
        .show_ui(ui, |ui| {
            for (i, desc) in format_descriptions {
                if ui
                    .selectable_value(&mut state.hardware.selected_format_index, i, desc)
                    .changed()
                {
                    if let Some(res) = state.hardware.supported_formats[i].resolutions.first() {
                        state.hardware.selected_resolution = (res.width, res.height);
                        state.hardware.selected_framerate =
                            res.framerates.first().copied().unwrap_or(0);
                    }
                    save_all_configs(state);
                    changed = true;
                }
            }
        });
    changed
}

fn draw_capture_resolution_combo(
    ui: &mut egui::Ui,
    state: &mut AppState,
    resolutions: &[Resolution],
) -> bool {
    let mut changed = false;
    draw_field_label(ui, "Resolution:");
    let label = format!(
        "{}x{}",
        state.hardware.selected_resolution.0, state.hardware.selected_resolution.1
    );
    egui::ComboBox::from_id_source("resolution_selector")
        .selected_text(label)
        .show_ui(ui, |ui| {
            for res in resolutions {
                if ui
                    .selectable_value(
                        &mut state.hardware.selected_resolution,
                        (res.width, res.height),
                        format!("{}x{}", res.width, res.height),
                    )
                    .changed()
                {
                    state.hardware.selected_framerate =
                        res.framerates.first().copied().unwrap_or(0);
                    save_all_configs(state);
                    changed = true;
                }
            }
        });
    changed
}

fn draw_capture_framerate_combo(
    ui: &mut egui::Ui,
    state: &mut AppState,
    framerates: &[u32],
) -> bool {
    let mut changed = false;
    ui.add_space(6.0);
    draw_field_label(ui, "Framerate:");
    egui::ComboBox::from_id_source("framerate_selector")
        .selected_text(format!("{} fps", state.hardware.selected_framerate))
        .show_ui(ui, |ui| {
            for &fps in framerates {
                if ui
                    .selectable_value(
                        &mut state.hardware.selected_framerate,
                        fps,
                        format!("{} fps", fps),
                    )
                    .changed()
                {
                    save_all_configs(state);
                    changed = true;
                }
            }
        });
    changed
}

fn draw_capture_format_controls(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    if state.hardware.supported_formats.is_empty() {
        return false;
    }
    ui.add_space(6.0);
    let resolutions = state.hardware.supported_formats[state.hardware.selected_format_index]
        .resolutions
        .clone();
    let mut changed = draw_capture_format_combo(ui, state);
    ui.add_space(6.0);
    changed |= draw_capture_resolution_combo(ui, state, &resolutions);

    let selected_fps = resolutions
        .iter()
        .find(|r| {
            r.width == state.hardware.selected_resolution.0
                && r.height == state.hardware.selected_resolution.1
        })
        .map(|r| r.framerates.as_slice())
        .unwrap_or(&[]);
    if !selected_fps.is_empty() {
        changed |= draw_capture_framerate_combo(ui, state, selected_fps);
    }
    changed
}

fn draw_hwdec_checkbox(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        if ui
            .checkbox(
                &mut state.hardware.video_hwdec,
                "Hardware Video Decoding (VAAPI / NVDEC)",
            )
            .on_hover_text(
                "Accelerates compressed video decoding (H.264, HEVC, AV1, VP9, MJPEG) on the GPU via VAAPI/NVDEC/DRM with automatic fallback to CPU software decoding.",
            )
            .changed()
        {
            crate::video::player::set_default_video_hwdec(state.hardware.video_hwdec);
            save_all_configs(state);
            changed = true;
        }
    });
    changed
}

fn draw_usb_device_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    draw_field_label(ui, "USB Device to Reset:");
    let selected_text = state
        .hardware
        .selected_usb_device
        .as_ref()
        .and_then(|selected_id| {
            state
                .hardware
                .usb_devices
                .iter()
                .find(|(id, _)| id == selected_id)
                .map(|(id, name)| format!("{} {}", id, name))
        })
        .unwrap_or_else(|| "None".to_string());
    egui::ComboBox::from_id_source("usb_device_selector")
        .selected_text(selected_text)
        .show_ui(ui, |ui| {
            let mut combo_changed = ui
                .selectable_value(&mut state.hardware.selected_usb_device, None, "None")
                .changed();
            for (id, name) in &state.hardware.usb_devices {
                combo_changed |= ui
                    .selectable_value(
                        &mut state.hardware.selected_usb_device,
                        Some(id.clone()),
                        format!("{} {}", id, name),
                    )
                    .changed();
            }
            if combo_changed {
                config::save_global_hardware_config(state);
                changed = true;
            }
        });
    changed
}

fn draw_usb_reset_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        changed |= draw_usb_device_combo(ui, state);

        let has_usb = state.hardware.selected_usb_device.is_some();
        let reset_label = if state.usb_reset_in_progress {
            "Resetting USB..."
        } else {
            "Reset USB Device"
        };
        if ui
            .add_enabled(
                has_usb && !state.usb_reset_in_progress,
                egui::Button::new(reset_label),
            )
            .clicked()
        {
            state.start_async_usb_reset(Some(ui.ctx().clone()), false);
        }
        if state.usb_reset_in_progress {
            ui.spinner();
        }
        if ui
            .add_enabled(
                has_usb,
                egui::Checkbox::new(&mut state.ui.reset_usb_on_startup, "Reset on startup"),
            )
            .on_hover_text("Requires pkexec to be configured for usbreset without a password prompt for automatic startup reset.")
            .changed()
        {
            config::save_global_hardware_config(state);
            changed = true;
        }
    });
    changed
}

fn draw_capture_card_section(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    technical_group(ui, "HDMI Capture Card & USB Reset:", |ui| {
        ui.horizontal_wrapped(|ui| {
            changed |= draw_capture_video_device_combo(ui, state);
            if state.capture_format_probing {
                ui.add_space(4.0);
                ui.spinner();
            }
            changed |= draw_capture_format_controls(ui, state);
        });
        changed |= draw_hwdec_checkbox(ui, state);
        technical_separator(ui);
        changed |= draw_usb_reset_row(ui, state);
    });
    changed
}

// --- Local Game Launcher ---

fn draw_game_launcher_section(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    technical_group(ui, "Local Game Launcher:", |ui| {
        ui.horizontal(|ui| {
            draw_field_label(ui, "Launcher Script:");
            let avail = (ui.available_width() - 135.0).max(120.0);
            if ui
                .add_sized(
                    [avail, 20.0],
                    egui::TextEdit::singleline(&mut state.gamescope_launcher_script)
                        .hint_text("/path/to/michadame-gamescope-steam.sh"),
                )
                .changed()
            {
                save_all_configs(state);
                changed = true;
            }
            if ui
                .add_enabled(
                    !state.ui.is_file_dialog_open(),
                    egui::Button::new("Browse..."),
                )
                .clicked()
            {
                state.open_gamescope_script_dialog(ui.ctx());
            }
            let has_path = !state.gamescope_launcher_script.is_empty();
            if ui
                .add_enabled(has_path, egui::Button::new("Clear"))
                .clicked()
            {
                state.gamescope_launcher_script.clear();
                save_all_configs(state);
                changed = true;
            }
        });
    });
    changed
}

// --- Webcam Overlay Header ---

fn ensure_default_local_webcam_device(state: &mut AppState, ctx: &egui::Context) {
    if state.webcam.config.device.is_some() {
        return;
    }
    state.webcam.config.device = state.hardware.video_devices.first().cloned();
    state.webcam.config.sync_active_local_profile();
    if state.webcam.config.device.is_some() {
        state.request_webcam_formats_probe(
            Some(ctx.clone()),
            crate::app::stream::CameraFormatProbeOptions {
                select_first_defaults: true,
                announce_errors: false,
            },
        );
    }
}

fn on_webcam_source_mode_changed(state: &mut AppState, ctx: &egui::Context) {
    state.webcam.config.sync_active_local_profile();
    state.webcam.config.vtuber.sync_active_profile();
    if state.webcam.config.enabled
        && state.webcam.config.source_mode == WebcamSourceMode::LocalCamera
    {
        ensure_default_local_webcam_device(state, ctx);
    }
    save_all_configs(state);
    state.sync_webcam_stream(Some(ctx));
}

fn draw_webcam_source_mode_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    draw_field_label(ui, "Source:");
    let source_label = match state.webcam.config.source_mode {
        WebcamSourceMode::LocalCamera => "Local Webcam",
        WebcamSourceMode::VtuberAvatar => "VTuber Avatar (.vrm)",
    };
    let modes = [
        (WebcamSourceMode::LocalCamera, "Local Webcam"),
        (WebcamSourceMode::VtuberAvatar, "VTuber Avatar (.vrm)"),
    ];
    egui::ComboBox::from_id_source("webcam_source_mode_selector")
        .selected_text(source_label)
        .show_ui(ui, |ui| {
            let prev_mode = state.webcam.config.source_mode;
            let mut mode_changed = false;
            for (mode, label) in modes {
                mode_changed |= ui
                    .selectable_value(&mut state.webcam.config.source_mode, mode, label)
                    .changed();
            }
            if mode_changed && state.webcam.config.source_mode != prev_mode {
                on_webcam_source_mode_changed(state, ui.ctx());
                changed = true;
            }
        });
    changed
}

fn draw_webcam_header_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    let is_vtuber_mode = state.webcam.config.source_mode == WebcamSourceMode::VtuberAvatar;
    ui.horizontal_wrapped(|ui| {
        let mut webcam_enabled = state.webcam.config.enabled;
        if ui
            .checkbox(&mut webcam_enabled, "Enable Webcam")
            .on_hover_text("Enables the webcam or VTuber avatar overlay on the video stream.")
            .changed()
        {
            state.webcam.config.enabled = webcam_enabled;
            if webcam_enabled && !is_vtuber_mode {
                ensure_default_local_webcam_device(state, ui.ctx());
            }
            save_all_configs(state);
            state.sync_webcam_stream(Some(ui.ctx()));
            changed = true;
        }
        ui.add_space(6.0);
        changed |= draw_webcam_source_mode_combo(ui, state);
    });
    changed
}

// --- Local Webcam Controls ---

fn draw_local_webcam_profile_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let local_names: Vec<String> = state.webcam.config.local_profiles.keys().cloned().collect();
    let mut switched = false;
    egui::ComboBox::from_id_source("local_webcam_profile_selector")
        .selected_text(state.webcam.config.local_active_profile.as_str())
        .show_ui(ui, |ui| {
            for name in &local_names {
                let is_sel = &state.webcam.config.local_active_profile == name;
                if ui.selectable_label(is_sel, name).clicked() && !is_sel {
                    switched |= state.webcam.config.switch_to_local_profile(name);
                }
            }
        });
    switched
}

fn draw_local_webcam_add_profile(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    ui.add_space(6.0);
    draw_field_label(ui, "New:");
    let enter_pressed = ui
        .add(
            egui::TextEdit::singleline(&mut state.webcam.new_local_profile_name)
                .desired_width(96.0)
                .hint_text("Profile name"),
        )
        .lost_focus()
        && ui.input(|i| i.key_pressed(egui::Key::Enter));

    let trimmed_new = state.webcam.new_local_profile_name.trim().to_string();
    let clicked = ui
        .add_enabled(!trimmed_new.is_empty(), egui::Button::new("Add"))
        .on_hover_text("Save current local webcam settings as a new profile and switch to it")
        .clicked();
    if trimmed_new.is_empty() || (!clicked && !enter_pressed) {
        return false;
    }

    state.webcam.config.sync_active_local_profile();
    let snap = state.webcam.config.snapshot_local_profile();
    state
        .webcam
        .config
        .local_profiles
        .insert(trimmed_new.clone(), snap);
    state.webcam.config.local_active_profile = trimmed_new;
    state.webcam.new_local_profile_name.clear();
    save_all_configs(state);
    true
}

fn draw_local_webcam_reset_button(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    if !ui
        .button("Reset")
        .on_hover_text("Reset this local webcam profile's cutout, position, and size to defaults")
        .clicked()
    {
        return false;
    }
    let def = LocalWebcamProfile::default();
    state.webcam.config.pos_x_pct = def.pos_x_pct;
    state.webcam.config.pos_y_pct = def.pos_y_pct;
    state.webcam.config.width_pct = def.width_pct;
    state.webcam.config.cutout = def.cutout;
    state.webcam.config.sync_active_local_profile();
    save_all_configs(state);
    true
}

fn draw_local_webcam_delete_button(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    if !ui
        .add_enabled(
            state.webcam.config.local_profiles.len() > 1,
            egui::Button::new("Delete"),
        )
        .on_hover_text("Delete the active local webcam profile")
        .clicked()
    {
        return false;
    }
    let removed = state.webcam.config.local_active_profile.clone();
    state.webcam.config.local_profiles.remove(&removed);
    let next_name = if state
        .webcam
        .config
        .local_profiles
        .contains_key(DEFAULT_LOCAL_WEBCAM_PROFILE)
    {
        DEFAULT_LOCAL_WEBCAM_PROFILE.to_string()
    } else {
        state
            .webcam
            .config
            .local_profiles
            .keys()
            .next()
            .cloned()
            .unwrap_or_else(|| DEFAULT_LOCAL_WEBCAM_PROFILE.to_string())
    };
    state.webcam.config.local_active_profile = next_name.clone();
    if let Some(p) = state.webcam.config.local_profiles.get(&next_name).cloned() {
        state.webcam.config.apply_local_profile(&p);
    }
    true
}

fn apply_local_webcam_profile_switch(
    state: &mut AppState,
    ctx: &egui::Context,
    prev_dev: Option<String>,
) {
    if state.webcam.config.device != prev_dev {
        state.webcam.supported_formats.clear();
        state.webcam.selected_format_index = 0;
        if state.webcam.config.device.is_some() {
            state.request_webcam_formats_probe(
                Some(ctx.clone()),
                crate::app::stream::CameraFormatProbeOptions::default(),
            );
        } else {
            state.webcam.formats_probed_for_device = None;
        }
    }
    save_all_configs(state);
    state.sync_webcam_stream(Some(ctx));
}

fn draw_local_webcam_profile_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        draw_section_label(ui, "Webcam Profile:");
        let prev_dev = state.webcam.config.device.clone();
        let mut switched_local = draw_local_webcam_profile_combo(ui, state);
        changed |= draw_local_webcam_add_profile(ui, state);
        changed |= draw_local_webcam_reset_button(ui, state);
        switched_local |= draw_local_webcam_delete_button(ui, state);
        if switched_local {
            apply_local_webcam_profile_switch(state, ui.ctx(), prev_dev);
            changed = true;
        }
    });
    changed
}

fn draw_local_webcam_device_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    draw_field_label(ui, "Webcam Device:");
    let selected_dev_text = state.webcam.config.device.as_deref().unwrap_or("None");
    egui::ComboBox::from_id_source("webcam_device_selector")
        .selected_text(selected_dev_text)
        .show_ui(ui, |ui| {
            let mut dev_changed = ui
                .selectable_value(&mut state.webcam.config.device, None, "None")
                .changed();
            for device in &state.hardware.video_devices {
                dev_changed |= ui
                    .selectable_value(
                        &mut state.webcam.config.device,
                        Some(device.clone()),
                        device.as_str(),
                    )
                    .changed();
            }
            if dev_changed {
                on_local_webcam_device_changed(state, ui.ctx());
                changed = true;
            }
        });
    changed
}

fn on_local_webcam_device_changed(state: &mut AppState, ctx: &egui::Context) {
    state.webcam.supported_formats.clear();
    state.webcam.selected_format_index = 0;
    if state.webcam.config.device.is_some() {
        state.request_webcam_formats_probe(
            Some(ctx.clone()),
            crate::app::stream::CameraFormatProbeOptions {
                select_first_defaults: true,
                announce_errors: true,
            },
        );
    } else {
        state.webcam.formats_probed_for_device = None;
        state.webcam.config.format_fourcc = None;
        state.webcam.config.resolution = None;
        state.webcam.config.framerate = None;
    }
    save_local_webcam_and_sync(state, ctx);
}

fn maybe_probe_local_webcam_formats(state: &mut AppState, ctx: &egui::Context) {
    if !state.webcam.supported_formats.is_empty() || state.webcam_format_probing {
        return;
    }
    let Some(dev) = state.webcam.config.device.as_deref() else {
        return;
    };
    if state.webcam.formats_probed_for_device.as_deref() != Some(dev) {
        state.request_webcam_formats_probe(
            Some(ctx.clone()),
            crate::app::stream::CameraFormatProbeOptions::default(),
        );
    }
}

fn draw_local_webcam_format_combo(
    ui: &mut egui::Ui,
    state: &mut AppState,
    formats: &[VideoFormat],
    selected_desc: &str,
) -> bool {
    let mut changed = false;
    draw_field_label(ui, "Format:");
    egui::ComboBox::from_id_source("webcam_format_selector")
        .selected_text(selected_desc)
        .show_ui(ui, |ui| {
            for (i, f) in formats.iter().enumerate() {
                let is_selected = state.webcam.selected_format_index == i;
                if ui.selectable_label(is_selected, &f.description).clicked() {
                    state.webcam.selected_format_index = i;
                    state.webcam.config.format_fourcc = Some(f.fourcc.clone());
                    if let Some(res) = f.resolutions.first() {
                        state.webcam.config.resolution = Some((res.width, res.height));
                        state.webcam.config.framerate = res.framerates.first().copied();
                    }
                    save_local_webcam_and_sync(state, ui.ctx());
                    changed = true;
                }
            }
        });
    changed
}

fn draw_local_webcam_resolution_combo(
    ui: &mut egui::Ui,
    state: &mut AppState,
    resolutions: &[Resolution],
) -> bool {
    let mut changed = false;
    draw_field_label(ui, "Resolution:");
    let current_res = state.webcam.config.resolution.unwrap_or((0, 0));
    egui::ComboBox::from_id_source("webcam_resolution_selector")
        .selected_text(format_resolution_label(current_res))
        .show_ui(ui, |ui| {
            for res in resolutions {
                let is_selected = current_res == (res.width, res.height);
                if ui
                    .selectable_label(is_selected, format!("{}x{}", res.width, res.height))
                    .clicked()
                {
                    state.webcam.config.resolution = Some((res.width, res.height));
                    state.webcam.config.framerate = res.framerates.first().copied();
                    save_local_webcam_and_sync(state, ui.ctx());
                    changed = true;
                }
            }
        });
    changed
}

fn draw_local_webcam_framerate_combo(
    ui: &mut egui::Ui,
    state: &mut AppState,
    framerates: &[u32],
) -> bool {
    let mut changed = false;
    ui.add_space(6.0);
    draw_field_label(ui, "Framerate:");
    let current_fps = state.webcam.config.framerate.unwrap_or(0);
    egui::ComboBox::from_id_source("webcam_framerate_selector")
        .selected_text(format_fps_label(current_fps))
        .show_ui(ui, |ui| {
            for &fps in framerates {
                if ui
                    .selectable_label(current_fps == fps, format!("{} fps", fps))
                    .clicked()
                {
                    state.webcam.config.framerate = Some(fps);
                    save_local_webcam_and_sync(state, ui.ctx());
                    changed = true;
                }
            }
        });
    changed
}

fn draw_local_webcam_format_controls(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    if state.webcam.supported_formats.is_empty() {
        return false;
    }
    ui.add_space(6.0);
    let formats = state.webcam.supported_formats.clone();
    let fmt_idx = state
        .webcam
        .selected_format_index
        .min(formats.len().saturating_sub(1));
    let selected_desc = formats[fmt_idx].description.clone();
    let resolutions = formats[fmt_idx].resolutions.clone();

    let mut changed = draw_local_webcam_format_combo(ui, state, &formats, &selected_desc);
    ui.add_space(6.0);
    changed |= draw_local_webcam_resolution_combo(ui, state, &resolutions);

    let selected_framerates = resolutions
        .iter()
        .find(|r| Some((r.width, r.height)) == state.webcam.config.resolution)
        .map(|r| r.framerates.as_slice())
        .unwrap_or(&[]);
    if !selected_framerates.is_empty() {
        changed |= draw_local_webcam_framerate_combo(ui, state, selected_framerates);
    }
    changed
}

fn draw_local_webcam_device_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        changed |= draw_local_webcam_device_combo(ui, state);
        maybe_probe_local_webcam_formats(state, ui.ctx());
        if state.webcam_format_probing {
            ui.add_space(4.0);
            ui.spinner();
        }
        changed |= draw_local_webcam_format_controls(ui, state);
    });
    changed
}

fn draw_local_webcam_cutout_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        draw_section_label(ui, "Cut Out (px):");
        let (raw_w, raw_h) = state.webcam.config.resolution.unwrap_or((640, 480));
        let bounds = CutoutBounds {
            max_x: raw_w.saturating_sub(16),
            max_y: raw_h.saturating_sub(16),
        };
        let mut cut_changed = draw_cutout_drag_values(ui, &mut state.webcam.config.cutout, bounds);

        ui.add_space(8.0);
        if ui
            .button("Reset Cutout")
            .on_hover_text("Reset shaved pixels on all sides back to 0")
            .clicked()
        {
            state.webcam.config.cutout = WebcamCutout::default();
            cut_changed = true;
        }
        if ui
            .button("Reset Overlay Position")
            .on_hover_text("Reset local webcam overlay screen position and dimensions to default")
            .clicked()
        {
            state.webcam.config.pos_x_pct = 0.72;
            state.webcam.config.pos_y_pct = 0.65;
            state.webcam.config.width_pct = 0.24;
            cut_changed = true;
        }
        if cut_changed {
            state.webcam.config.sync_active_local_profile();
            save_all_configs(state);
            changed = true;
        }
    });
    changed
}

fn draw_local_webcam_controls(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.push_id("local_webcam_controls", |ui| {
        changed |= draw_local_webcam_profile_row(ui, state);
        technical_separator(ui);
        changed |= draw_local_webcam_device_row(ui, state);
        technical_separator(ui);
        changed |= draw_local_webcam_cutout_row(ui, state);
    });
    changed
}

// --- VTuber Avatar Controls ---

fn draw_vtuber_profile_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let vtuber_names: Vec<String> = state
        .webcam
        .config
        .vtuber
        .profiles
        .keys()
        .cloned()
        .collect();
    let mut switched = false;
    egui::ComboBox::from_id_source("vtuber_profile_selector")
        .selected_text(state.webcam.config.vtuber.active_profile.as_str())
        .show_ui(ui, |ui| {
            for name in &vtuber_names {
                let is_sel = &state.webcam.config.vtuber.active_profile == name;
                if ui.selectable_label(is_sel, name).clicked() && !is_sel {
                    switched |= state.webcam.config.vtuber.switch_to_profile(name);
                }
            }
        });
    switched
}

fn draw_vtuber_add_profile(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    ui.add_space(6.0);
    draw_field_label(ui, "New:");
    let enter_pressed = ui
        .add(
            egui::TextEdit::singleline(&mut state.webcam.new_vtuber_profile_name)
                .desired_width(96.0)
                .hint_text("Profile name"),
        )
        .lost_focus()
        && ui.input(|i| i.key_pressed(egui::Key::Enter));

    let trimmed_new = state.webcam.new_vtuber_profile_name.trim().to_string();
    let clicked = ui
        .add_enabled(!trimmed_new.is_empty(), egui::Button::new("Add"))
        .on_hover_text(
            "Save current VTuber avatar settings and layout as a new profile and switch to it",
        )
        .clicked();
    if trimmed_new.is_empty() || (!clicked && !enter_pressed) {
        return false;
    }

    state.webcam.config.vtuber.sync_active_profile();
    let snap = state.webcam.config.vtuber.snapshot_profile();
    state
        .webcam
        .config
        .vtuber
        .profiles
        .insert(trimmed_new.clone(), snap);
    state.webcam.config.vtuber.active_profile = trimmed_new;
    state.webcam.new_vtuber_profile_name.clear();
    save_all_configs(state);
    true
}

fn build_reset_vtuber_profile(vtuber: &VtuberConfig) -> VtuberProfile {
    let use_cutout_defaults = vtuber.active_profile == VTUBER_PROFILE_CUTOUT
        || (vtuber.active_profile != VTUBER_PROFILE_FRAMED
            && vtuber.display_style == VtuberDisplayStyle::BorderlessCutout);
    let mut def = if use_cutout_defaults {
        VtuberProfile::default_cutout()
    } else {
        VtuberProfile::default_framed()
    };
    def.model_path = vtuber.model_path.clone();
    def.tracking_device = vtuber.tracking_device.clone();
    def.tracking_format_fourcc = vtuber.tracking_format_fourcc.clone();
    def.tracking_resolution = vtuber.tracking_resolution;
    def.tracking_framerate = vtuber.tracking_framerate;
    def
}

fn draw_vtuber_reset_profile_button(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    if !ui
        .button("Reset")
        .on_hover_text(
            "Reset this VTuber profile's style, rig, cutout, and overlay layout (keeps VRM model and tracking camera)",
        )
        .clicked()
    {
        return false;
    }
    let def = build_reset_vtuber_profile(&state.webcam.config.vtuber);
    state.webcam.config.vtuber.apply_profile(&def);
    state.webcam.config.vtuber.sync_active_profile();
    state
        .webcam
        .vtuber
        .sync_assets_with_config(&state.webcam.config.vtuber, Some(ui.ctx().clone()));
    save_all_configs(state);
    true
}

fn pick_next_vtuber_profile(vtuber: &VtuberConfig) -> String {
    if vtuber.profiles.contains_key(VTUBER_PROFILE_FRAMED) {
        VTUBER_PROFILE_FRAMED.to_string()
    } else if vtuber.profiles.contains_key(VTUBER_PROFILE_CUTOUT) {
        VTUBER_PROFILE_CUTOUT.to_string()
    } else {
        vtuber
            .profiles
            .keys()
            .next()
            .cloned()
            .unwrap_or_else(|| VTUBER_PROFILE_FRAMED.to_string())
    }
}

fn draw_vtuber_delete_profile_button(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    if !ui
        .add_enabled(
            state.webcam.config.vtuber.profiles.len() > 1,
            egui::Button::new("Delete"),
        )
        .on_hover_text("Delete the active VTuber profile")
        .clicked()
    {
        return false;
    }
    let removed = state.webcam.config.vtuber.active_profile.clone();
    state.webcam.config.vtuber.profiles.remove(&removed);
    let next_name = pick_next_vtuber_profile(&state.webcam.config.vtuber);
    state.webcam.config.vtuber.active_profile = next_name.clone();
    if let Some(p) = state.webcam.config.vtuber.profiles.get(&next_name).cloned() {
        state.webcam.config.vtuber.apply_profile(&p);
    }
    true
}

fn apply_vtuber_profile_switch(
    state: &mut AppState,
    ctx: &egui::Context,
    prev_tracking_dev: Option<String>,
) {
    if state.webcam.config.vtuber.tracking_device != prev_tracking_dev {
        state.webcam.vtuber_supported_formats.clear();
        state.webcam.vtuber_selected_format_index = 0;
        if state.webcam.config.vtuber.tracking_device.is_some() {
            state.request_vtuber_formats_probe(
                Some(ctx.clone()),
                crate::app::stream::CameraFormatProbeOptions::default(),
            );
        } else {
            state.webcam.vtuber_formats_probed_for_device = None;
        }
    }
    state
        .webcam
        .vtuber
        .sync_assets_with_config(&state.webcam.config.vtuber, Some(ctx.clone()));
    save_all_configs(state);
    state.sync_webcam_stream(Some(ctx));
}

fn draw_vtuber_profile_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        draw_section_label(ui, "VTuber Profile:");
        let prev_tracking_dev = state.webcam.config.vtuber.tracking_device.clone();
        let mut switched_vtuber = draw_vtuber_profile_combo(ui, state);
        changed |= draw_vtuber_add_profile(ui, state);
        changed |= draw_vtuber_reset_profile_button(ui, state);
        switched_vtuber |= draw_vtuber_delete_profile_button(ui, state);
        if switched_vtuber {
            apply_vtuber_profile_switch(state, ui.ctx(), prev_tracking_dev);
            changed = true;
        }
    });
    changed
}

fn on_vtuber_tracking_device_changed(state: &mut AppState, ctx: &egui::Context) {
    state.webcam.vtuber_supported_formats.clear();
    state.webcam.vtuber_selected_format_index = 0;
    if state.webcam.config.vtuber.tracking_device.is_some() {
        state.request_vtuber_formats_probe(
            Some(ctx.clone()),
            crate::app::stream::CameraFormatProbeOptions {
                select_first_defaults: true,
                announce_errors: true,
            },
        );
    } else {
        state.webcam.vtuber_formats_probed_for_device = None;
        state.webcam.config.vtuber.tracking_format_fourcc = None;
        state.webcam.config.vtuber.tracking_resolution = None;
        state.webcam.config.vtuber.tracking_framerate = None;
    }
    save_vtuber_and_sync(state, ctx);
}

fn draw_vtuber_tracking_device_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    draw_field_label(ui, "Tracking Camera:");
    let none_label = "None (Idle / Mic)";
    let selected_dev_text = state
        .webcam
        .config
        .vtuber
        .tracking_device
        .as_deref()
        .unwrap_or(none_label);

    egui::ComboBox::from_id_source("vtuber_tracking_device_selector")
        .selected_text(selected_dev_text)
        .show_ui(ui, |ui| {
            let mut dev_changed = ui
                .selectable_value(
                    &mut state.webcam.config.vtuber.tracking_device,
                    None,
                    none_label,
                )
                .changed();
            for device in &state.hardware.video_devices {
                dev_changed |= ui
                    .selectable_value(
                        &mut state.webcam.config.vtuber.tracking_device,
                        Some(device.clone()),
                        device.as_str(),
                    )
                    .changed();
            }
            if dev_changed {
                on_vtuber_tracking_device_changed(state, ui.ctx());
                changed = true;
            }
        });
    changed
}

fn maybe_probe_vtuber_formats(state: &mut AppState, ctx: &egui::Context) {
    if !state.webcam.vtuber_supported_formats.is_empty() || state.webcam.vtuber_format_probing {
        return;
    }
    let Some(dev) = state.webcam.config.vtuber.tracking_device.as_deref() else {
        return;
    };
    if state.webcam.vtuber_formats_probed_for_device.as_deref() != Some(dev) {
        state.request_vtuber_formats_probe(
            Some(ctx.clone()),
            crate::app::stream::CameraFormatProbeOptions::default(),
        );
    }
}

fn draw_vtuber_format_combo(
    ui: &mut egui::Ui,
    state: &mut AppState,
    formats: &[VideoFormat],
    selected_desc: &str,
) -> bool {
    let mut changed = false;
    draw_field_label(ui, "Format:");
    egui::ComboBox::from_id_source("vtuber_format_selector")
        .selected_text(selected_desc)
        .show_ui(ui, |ui| {
            for (i, f) in formats.iter().enumerate() {
                let is_selected = state.webcam.vtuber_selected_format_index == i;
                if ui.selectable_label(is_selected, &f.description).clicked() {
                    state.webcam.vtuber_selected_format_index = i;
                    state.webcam.config.vtuber.tracking_format_fourcc = Some(f.fourcc.clone());
                    if let Some(res) = f.resolutions.first() {
                        state.webcam.config.vtuber.tracking_resolution =
                            Some((res.width, res.height));
                        state.webcam.config.vtuber.tracking_framerate =
                            res.framerates.first().copied();
                    }
                    save_vtuber_and_sync(state, ui.ctx());
                    changed = true;
                }
            }
        });
    changed
}

fn draw_vtuber_resolution_combo(
    ui: &mut egui::Ui,
    state: &mut AppState,
    resolutions: &[Resolution],
) -> bool {
    let mut changed = false;
    draw_field_label(ui, "Resolution:");
    let current_res = state
        .webcam
        .config
        .vtuber
        .tracking_resolution
        .unwrap_or((0, 0));
    egui::ComboBox::from_id_source("vtuber_resolution_selector")
        .selected_text(format_resolution_label(current_res))
        .show_ui(ui, |ui| {
            for res in resolutions {
                let is_selected = current_res == (res.width, res.height);
                if ui
                    .selectable_label(is_selected, format!("{}x{}", res.width, res.height))
                    .clicked()
                {
                    state.webcam.config.vtuber.tracking_resolution = Some((res.width, res.height));
                    state.webcam.config.vtuber.tracking_framerate = res.framerates.first().copied();
                    save_vtuber_and_sync(state, ui.ctx());
                    changed = true;
                }
            }
        });
    changed
}

fn draw_vtuber_framerate_combo(
    ui: &mut egui::Ui,
    state: &mut AppState,
    framerates: &[u32],
) -> bool {
    let mut changed = false;
    ui.add_space(6.0);
    draw_field_label(ui, "Framerate:");
    let current_fps = state.webcam.config.vtuber.tracking_framerate.unwrap_or(0);
    egui::ComboBox::from_id_source("vtuber_framerate_selector")
        .selected_text(format_fps_label(current_fps))
        .show_ui(ui, |ui| {
            for &fps in framerates {
                if ui
                    .selectable_label(current_fps == fps, format!("{} fps", fps))
                    .clicked()
                {
                    state.webcam.config.vtuber.tracking_framerate = Some(fps);
                    save_vtuber_and_sync(state, ui.ctx());
                    changed = true;
                }
            }
        });
    changed
}

fn draw_vtuber_format_controls(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    if state.webcam.vtuber_supported_formats.is_empty() {
        return false;
    }
    ui.add_space(6.0);
    let formats = state.webcam.vtuber_supported_formats.clone();
    let fmt_idx = state
        .webcam
        .vtuber_selected_format_index
        .min(formats.len().saturating_sub(1));
    let selected_desc = formats[fmt_idx].description.clone();
    let resolutions = formats[fmt_idx].resolutions.clone();

    let mut changed = draw_vtuber_format_combo(ui, state, &formats, &selected_desc);
    ui.add_space(6.0);
    changed |= draw_vtuber_resolution_combo(ui, state, &resolutions);

    let selected_framerates = resolutions
        .iter()
        .find(|r| Some((r.width, r.height)) == state.webcam.config.vtuber.tracking_resolution)
        .map(|r| r.framerates.as_slice())
        .unwrap_or(&[]);
    if !selected_framerates.is_empty() {
        changed |= draw_vtuber_framerate_combo(ui, state, selected_framerates);
    }
    changed
}

fn draw_vtuber_tracking_camera_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        changed |= draw_vtuber_tracking_device_combo(ui, state);
        maybe_probe_vtuber_formats(state, ui.ctx());
        if state.webcam.vtuber_format_probing {
            ui.add_space(4.0);
            ui.spinner();
        }
        changed |= draw_vtuber_format_controls(ui, state);
    });
    changed
}

fn vtuber_model_display(state: &AppState) -> (String, egui::Color32) {
    if let Some(title) = &state.webcam.vtuber.avatar_title {
        return (title.clone(), egui::Color32::from_rgb(140, 225, 165));
    }
    if let Some(path_str) = &state.webcam.config.vtuber.model_path {
        let fname = std::path::Path::new(path_str)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(path_str.as_str())
            .to_string();
        return (fname, egui::Color32::from_rgb(215, 215, 225));
    }
    (
        "None (.vrm)".to_string(),
        egui::Color32::from_rgb(135, 135, 145),
    )
}

fn draw_vtuber_model_status(ui: &mut egui::Ui, state: &AppState) {
    if state.webcam.vtuber.loading_model_path.is_some() {
        ui.spinner();
        ui.label(
            egui::RichText::new("Loading...")
                .monospace()
                .size(11.0)
                .color(egui::Color32::from_rgb(225, 195, 120)),
        );
        return;
    }
    let (model_text, model_color) = vtuber_model_display(state);
    ui.label(
        egui::RichText::new(model_text)
            .monospace()
            .size(11.0)
            .color(model_color),
    );
}

fn draw_vtuber_model_controls(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    draw_section_label(ui, "VRM Avatar:");
    draw_vtuber_model_status(ui, state);

    let can_open_dialog = !state.ui.is_file_dialog_open() && state.steam_deck.is_none();
    if ui
        .add_enabled(can_open_dialog, egui::Button::new("Select VRM..."))
        .on_hover_text(
            "Pick a VRM 0.x or VRM 1.0 (.vrm) 3D avatar file, or drag & drop a .vrm onto the app window.",
        )
        .clicked()
    {
        state.open_vtuber_model_dialog(ui.ctx());
    }

    if !ui
        .add_enabled(
            state.webcam.config.vtuber.model_path.is_some(),
            egui::Button::new("Clear"),
        )
        .clicked()
    {
        return false;
    }
    state.webcam.config.vtuber.model_path = None;
    state.webcam.config.vtuber.sync_active_profile();
    state
        .webcam
        .vtuber
        .sync_assets_with_config(&state.webcam.config.vtuber, Some(ui.ctx().clone()));
    save_all_configs(state);
    true
}

fn vtuber_tracker_status_color(status: &VtuberTrackerStatus) -> egui::Color32 {
    match status {
        VtuberTrackerStatus::Tracking => egui::Color32::from_rgb(120, 225, 150),
        VtuberTrackerStatus::AcquiringFace | VtuberTrackerStatus::LoadingModels => {
            egui::Color32::from_rgb(235, 195, 110)
        }
        VtuberTrackerStatus::IdleNoCamera => egui::Color32::from_rgb(155, 160, 180),
        VtuberTrackerStatus::ModelsMissing | VtuberTrackerStatus::Error(_) => {
            egui::Color32::from_rgb(235, 125, 125)
        }
    }
}

fn draw_vtuber_tracker_download_controls(ui: &mut egui::Ui, state: &mut AppState) {
    if state.webcam.vtuber.sync_in_progress {
        ui.spinner();
        if let Some((msg, prog)) = &state.webcam.vtuber.sync_progress {
            ui.label(
                egui::RichText::new(format!("{} ({:.0}%)", msg, (prog * 100.0).clamp(0.0, 100.0)))
                    .monospace()
                    .size(10.5)
                    .color(egui::Color32::from_rgb(210, 195, 140)),
            );
        }
    } else if ui
        .button("Download Face Tracker")
        .on_hover_text(
            "Download BlazeFace + MediaPipe 478-landmark ONNX face tracking weights (~5.2 MB) for camera head/eye/mouth tracking.",
        )
        .clicked()
    {
        state
            .webcam
            .vtuber
            .start_model_download(Some(ui.ctx().clone()));
    }
}

fn draw_vtuber_tracker_calibration_buttons(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    if ui
        .button("Calibrate Neutral")
        .on_hover_text("Set your current camera head posture as the forward-facing neutral pose.")
        .clicked()
    {
        state.webcam.config.vtuber.neutral_head_quat = Some(
            state
                .webcam
                .vtuber
                .rig_animator
                .current_raw_head_quat_array(),
        );
        state.webcam.config.vtuber.sync_active_profile();
        save_all_configs(state);
        changed = true;
    }
    if ui
        .add_enabled(
            state.webcam.config.vtuber.neutral_head_quat.is_some(),
            egui::Button::new("Reset Neutral"),
        )
        .clicked()
    {
        state.webcam.config.vtuber.neutral_head_quat = None;
        state.webcam.config.vtuber.sync_active_profile();
        save_all_configs(state);
        changed = true;
    }
    changed
}

fn draw_vtuber_tracker_controls(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    ui.add_space(8.0);
    draw_field_label(ui, "Tracker:");

    let tracker_status = state
        .webcam
        .vtuber
        .tracker_status(state.webcam.config.vtuber.tracking_device.is_some());
    let status_resp = ui.label(
        egui::RichText::new(tracker_status.short_label())
            .monospace()
            .size(11.0)
            .color(vtuber_tracker_status_color(&tracker_status)),
    );
    if let VtuberTrackerStatus::Error(err) = &tracker_status {
        status_resp.on_hover_text(err);
    }

    if state.webcam.vtuber.are_models_installed() {
        draw_vtuber_tracker_calibration_buttons(ui, state)
    } else {
        draw_vtuber_tracker_download_controls(ui, state);
        false
    }
}

fn draw_vtuber_error_banners(ui: &mut egui::Ui, state: &AppState) {
    if let Some(err) = &state.webcam.vtuber.model_error {
        ui.label(
            egui::RichText::new(format!("Model Error: {err}"))
                .monospace()
                .size(10.5)
                .color(egui::Color32::from_rgb(235, 115, 115)),
        );
    }
    if let Some(err) = &state.webcam.vtuber.sync_error {
        ui.label(
            egui::RichText::new(format!("Tracker Download Error: {err}"))
                .monospace()
                .size(10.5)
                .color(egui::Color32::from_rgb(235, 115, 115)),
        );
    }
}

fn draw_vtuber_model_and_tracker_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        changed |= draw_vtuber_model_controls(ui, state);
        changed |= draw_vtuber_tracker_controls(ui, state);
    });
    draw_vtuber_error_banners(ui, state);
    changed
}

fn draw_vtuber_style_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    draw_section_label(ui, "Style:");
    let style_label = match state.webcam.config.vtuber.display_style {
        VtuberDisplayStyle::FramedWebcam => "Framed Webcam",
        VtuberDisplayStyle::BorderlessCutout => "Borderless Cutout",
    };
    egui::ComboBox::from_id_source("vtuber_display_style_selector")
        .selected_text(style_label)
        .show_ui(ui, |ui| {
            let mut style_changed = ui
                .selectable_value(
                    &mut state.webcam.config.vtuber.display_style,
                    VtuberDisplayStyle::FramedWebcam,
                    "Framed Webcam",
                )
                .on_hover_text(
                    "Draws the VTuber avatar inside the retro window frame over your chosen background.",
                )
                .changed();
            style_changed |= ui
                .selectable_value(
                    &mut state.webcam.config.vtuber.display_style,
                    VtuberDisplayStyle::BorderlessCutout,
                    "Borderless Cutout",
                )
                .on_hover_text(
                    "Greenscreen-free character cutout with zero window borders (drag/resize handles stay hidden on stream & replays).",
                )
                .changed();
            if style_changed {
                state.webcam.config.vtuber.sync_active_profile();
                save_all_configs(state);
                changed = true;
            }
        });
    changed
}

fn draw_vtuber_aspect_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.add_space(6.0);
    draw_field_label(ui, "Aspect:");
    let current_aspect = state.webcam.config.vtuber.active_layout().aspect_preset;
    egui::ComboBox::from_id_source("vtuber_aspect_preset_selector")
        .selected_text(current_aspect.label())
        .show_ui(ui, |ui| {
            let mut aspect_changed = false;
            let mut next_aspect = current_aspect;
            for preset in VtuberAspectPreset::ALL {
                aspect_changed |= ui
                    .selectable_value(&mut next_aspect, preset, preset.label())
                    .changed();
            }
            if aspect_changed {
                state.webcam.config.vtuber.active_layout_mut().aspect_preset = next_aspect;
                state.webcam.config.vtuber.sync_active_profile();
                save_all_configs(state);
                changed = true;
            }
        });
    changed
}

fn draw_vtuber_bg_kind_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    draw_field_label(ui, "Background:");
    let bg_label = match state.webcam.config.vtuber.background_kind {
        VtuberBackgroundKind::SolidColor => "Solid Color",
        VtuberBackgroundKind::StaticImage => "Static Image",
        VtuberBackgroundKind::Transparent => "Transparent",
    };
    let kinds = [
        (VtuberBackgroundKind::SolidColor, "Solid Color"),
        (VtuberBackgroundKind::StaticImage, "Static Image"),
        (VtuberBackgroundKind::Transparent, "Transparent"),
    ];
    egui::ComboBox::from_id_source("vtuber_background_kind_selector")
        .selected_text(bg_label)
        .show_ui(ui, |ui| {
            let mut bg_changed = false;
            for (kind, label) in kinds {
                bg_changed |= ui
                    .selectable_value(&mut state.webcam.config.vtuber.background_kind, kind, label)
                    .changed();
            }
            if bg_changed {
                state.webcam.config.vtuber.sync_active_profile();
                save_all_configs(state);
                changed = true;
            }
        });
    changed
}

fn draw_vtuber_static_bg_status(ui: &mut egui::Ui, state: &AppState) {
    if state.webcam.vtuber.loading_bg_path.is_some() {
        ui.spinner();
        return;
    }
    let bg_name = state
        .webcam
        .config
        .vtuber
        .background_image_path
        .as_deref()
        .and_then(|p| std::path::Path::new(p).file_name())
        .and_then(|s| s.to_str())
        .unwrap_or("None");
    ui.label(
        egui::RichText::new(bg_name)
            .monospace()
            .size(11.0)
            .color(egui::Color32::from_rgb(200, 200, 210)),
    );
}

fn draw_vtuber_static_bg_picker(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    draw_vtuber_static_bg_status(ui, state);
    let can_open_bg = !state.ui.is_file_dialog_open() && state.steam_deck.is_none();
    if ui
        .add_enabled(can_open_bg, egui::Button::new("Select Image..."))
        .on_hover_text("Choose a .png, .jpg, or .webp background image")
        .clicked()
    {
        state.open_vtuber_background_dialog(ui.ctx());
    }
    if !ui
        .add_enabled(
            state.webcam.config.vtuber.background_image_path.is_some(),
            egui::Button::new("Clear"),
        )
        .clicked()
    {
        return false;
    }
    state.webcam.config.vtuber.background_image_path = None;
    state.webcam.config.vtuber.sync_active_profile();
    state
        .webcam
        .vtuber
        .sync_assets_with_config(&state.webcam.config.vtuber, Some(ui.ctx().clone()));
    save_all_configs(state);
    true
}

fn draw_vtuber_background_controls(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    ui.add_space(6.0);
    if state.webcam.config.vtuber.display_style != VtuberDisplayStyle::FramedWebcam {
        ui.label(
            egui::RichText::new("Transparent alpha cutout (borderless)")
                .monospace()
                .size(10.5)
                .color(egui::Color32::from_rgb(145, 150, 168)),
        );
        return false;
    }

    let mut changed = draw_vtuber_bg_kind_combo(ui, state);
    match state.webcam.config.vtuber.background_kind {
        VtuberBackgroundKind::SolidColor => {
            if ui
                .color_edit_button_srgba_unmultiplied(
                    &mut state.webcam.config.vtuber.background_color,
                )
                .changed()
            {
                state.webcam.config.vtuber.sync_active_profile();
                save_all_configs(state);
                changed = true;
            }
        }
        VtuberBackgroundKind::StaticImage => {
            changed |= draw_vtuber_static_bg_picker(ui, state);
        }
        VtuberBackgroundKind::Transparent => {}
    }
    changed
}

fn draw_vtuber_style_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        changed |= draw_vtuber_style_combo(ui, state);
        changed |= draw_vtuber_aspect_combo(ui, state);
        changed |= draw_vtuber_background_controls(ui, state);
    });
    if let Some(bg_err) = &state.webcam.vtuber.bg_error {
        ui.label(
            egui::RichText::new(format!("Background Image Error: {bg_err}"))
                .monospace()
                .size(10.5)
                .color(egui::Color32::from_rgb(235, 115, 115)),
        );
    }
    changed
}

fn draw_vtuber_rig_sliders(ui: &mut egui::Ui, vtuber: &mut VtuberConfig) -> bool {
    let mut changed = draw_rig_drag_value(ui, &RIG_ZOOM, &mut vtuber.camera_zoom);
    ui.add_space(4.0);
    changed |= draw_rig_drag_value(ui, &RIG_Y_OFFSET, &mut vtuber.camera_offset_y);
    ui.add_space(4.0);
    changed |= draw_rig_drag_value(ui, &RIG_SMOOTHING, &mut vtuber.smoothing);
    ui.add_space(4.0);
    changed |= draw_rig_drag_value(ui, &RIG_MOTION, &mut vtuber.movement_scale);
    ui.add_space(4.0);
    changed |= draw_rig_drag_value(ui, &RIG_BLINK, &mut vtuber.blink_sensitivity);
    ui.add_space(4.0);
    changed |= draw_rig_drag_value(ui, &RIG_MOUTH, &mut vtuber.mouth_sensitivity);
    changed
}

fn draw_vtuber_rig_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        draw_section_label(ui, "Avatar Rig:");
        let vtuber = &mut state.webcam.config.vtuber;
        let mut rig_changed = draw_vtuber_rig_sliders(ui, vtuber);

        ui.add_space(6.0);
        rig_changed |= ui
            .checkbox(&mut vtuber.mirror_tracking, "Mirror")
            .on_hover_text("Mirror head, eye, and blink movements like a mirror.")
            .changed();
        rig_changed |= ui
            .checkbox(&mut vtuber.mic_lipsync_assist, "Mic Lip-Sync")
            .on_hover_text("Blends active microphone voice energy into avatar mouth movement.")
            .changed();
        if ui
            .button("Reset Rig")
            .on_hover_text("Reset avatar camera framing and tracking sensitivities")
            .clicked()
        {
            let def = VtuberConfig::default();
            vtuber.camera_zoom = def.camera_zoom;
            vtuber.camera_offset_y = def.camera_offset_y;
            vtuber.smoothing = def.smoothing;
            vtuber.movement_scale = def.movement_scale;
            vtuber.blink_sensitivity = def.blink_sensitivity;
            vtuber.mouth_sensitivity = def.mouth_sensitivity;
            rig_changed = true;
        }
        if rig_changed {
            vtuber.sync_active_profile();
            save_all_configs(state);
            changed = true;
        }
    });
    changed
}

fn reset_vtuber_overlay_position(vtuber: &mut VtuberConfig) {
    let def_layout = match vtuber.display_style {
        VtuberDisplayStyle::FramedWebcam => VtuberOverlayLayout::default_framed(),
        VtuberDisplayStyle::BorderlessCutout => VtuberOverlayLayout::default_cutout(),
    };
    let layout = vtuber.active_layout_mut();
    layout.pos_x_pct = def_layout.pos_x_pct;
    layout.pos_y_pct = def_layout.pos_y_pct;
    layout.width_pct = def_layout.width_pct;
}

fn draw_vtuber_cutout_reset_buttons(ui: &mut egui::Ui, vtuber: &mut VtuberConfig) -> bool {
    let mut changed = false;
    ui.add_space(8.0);
    if ui
        .button("Reset Cutout")
        .on_hover_text("Reset VTuber shaved pixels on all sides back to 0")
        .clicked()
    {
        vtuber.active_layout_mut().cutout = WebcamCutout::default();
        changed = true;
    }
    if ui
        .button("Reset Overlay Position")
        .on_hover_text("Reset VTuber overlay screen position and dimensions to default")
        .clicked()
    {
        reset_vtuber_overlay_position(vtuber);
        changed = true;
    }
    changed
}

fn draw_vtuber_cutout_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        draw_section_label(ui, "VTuber Cut Out (px):");
        let vtuber = &mut state.webcam.config.vtuber;
        let (raw_w, raw_h) = vtuber.active_layout().aspect_preset.virtual_dimensions();
        let bounds = CutoutBounds {
            max_x: raw_w.saturating_sub(16),
            max_y: raw_h.saturating_sub(16),
        };
        let mut vcut_changed =
            draw_cutout_drag_values(ui, &mut vtuber.active_layout_mut().cutout, bounds);
        vcut_changed |= draw_vtuber_cutout_reset_buttons(ui, vtuber);
        if vcut_changed {
            vtuber.sync_active_profile();
            save_all_configs(state);
            changed = true;
        }
    });
    changed
}

fn draw_vtuber_avatar_controls(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.push_id("vtuber_avatar_controls", |ui| {
        changed |= draw_vtuber_profile_row(ui, state);
        technical_separator(ui);
        changed |= draw_vtuber_tracking_camera_row(ui, state);
        technical_separator(ui);
        changed |= draw_vtuber_model_and_tracker_row(ui, state);
        technical_separator(ui);
        changed |= draw_vtuber_style_row(ui, state);
        technical_separator(ui);
        changed |= draw_vtuber_rig_row(ui, state);
        technical_separator(ui);
        changed |= draw_vtuber_cutout_row(ui, state);
    });
    changed
}

fn draw_webcam_overlay_section(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    technical_group(ui, "Webcam Overlay:", |ui| {
        state.webcam.config.ensure_profiles();
        changed |= draw_webcam_header_row(ui, state);
        let is_vtuber_now = state.webcam.config.source_mode == WebcamSourceMode::VtuberAvatar;
        technical_separator(ui);
        if is_vtuber_now {
            changed |= draw_vtuber_avatar_controls(ui, state);
        } else {
            changed |= draw_local_webcam_controls(ui, state);
        }
    });
    changed
}

pub fn draw_capture_and_webcam_selectors(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = draw_capture_card_section(ui, state);
    ui.add_space(4.0);
    changed |= draw_game_launcher_section(ui, state);
    ui.add_space(4.0);
    changed |= draw_webcam_overlay_section(ui, state);
    changed
}

// --- Audio Device Controls ---

fn draw_audio_source_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    let selected_source_desc = state
        .hardware
        .audio_sources
        .iter()
        .find(|(_, name)| Some(name) == state.hardware.selected_audio_source_name.as_ref())
        .map(|(desc, _)| desc.clone())
        .unwrap_or_else(|| "Select an Input".to_string());

    draw_field_label(ui, "Input (Source):");
    egui::ComboBox::from_id_source("audio_source_selector")
        .selected_text(selected_source_desc)
        .show_ui(ui, |ui| {
            let mut combo_changed = false;
            for (desc, name) in &state.hardware.audio_sources {
                combo_changed |= ui
                    .selectable_value(
                        &mut state.hardware.selected_audio_source_name,
                        Some(name.clone()),
                        desc,
                    )
                    .changed();
            }
            if combo_changed {
                save_audio_and_restart(state, ui.ctx());
                changed = true;
            }
        });
    changed
}

fn draw_audio_buffer_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    draw_field_label(ui, "Buffer:");
    let buffer_sizes = [32, 64, 128, 256, 512, 1024, 2048, 4096];
    egui::ComboBox::from_id_source("audio_buffer_size")
        .selected_text(format!("{} smp", state.hardware.audio_buffer_size))
        .width(82.0)
        .show_ui(ui, |ui| {
            let mut combo_changed = false;
            for &size in &buffer_sizes {
                combo_changed |= ui
                    .selectable_value(
                        &mut state.hardware.audio_buffer_size,
                        size,
                        format!("{}", size),
                    )
                    .changed();
            }
            if combo_changed {
                save_audio_and_restart(state, ui.ctx());
                changed = true;
            }
        });
    changed
}

fn draw_audio_rate_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    draw_field_label(ui, "Rate:");
    let sample_rates = [44100, 48000];
    egui::ComboBox::from_id_source("audio_sample_rate")
        .selected_text(format!("{} Hz", state.hardware.audio_sample_rate))
        .width(82.0)
        .show_ui(ui, |ui| {
            let mut combo_changed = false;
            for &rate in &sample_rates {
                combo_changed |= ui
                    .selectable_value(
                        &mut state.hardware.audio_sample_rate,
                        rate,
                        format!("{} Hz", rate),
                    )
                    .changed();
            }
            if combo_changed {
                save_audio_and_restart(state, ui.ctx());
                changed = true;
            }
        });
    changed
}

fn draw_audio_format_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    draw_field_label(ui, "Format:");
    let formats = ["S16LE", "S32LE", "F32LE"];
    egui::ComboBox::from_id_source("audio_sample_format")
        .selected_text(&state.hardware.audio_sample_format)
        .width(70.0)
        .show_ui(ui, |ui| {
            let mut combo_changed = false;
            for &fmt in &formats {
                combo_changed |= ui
                    .selectable_value(
                        &mut state.hardware.audio_sample_format,
                        fmt.to_string(),
                        fmt,
                    )
                    .changed();
            }
            if combo_changed {
                save_audio_and_restart(state, ui.ctx());
                changed = true;
            }
        });
    changed
}

pub fn draw_audio_device_controls(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        changed |= draw_audio_source_combo(ui, state);
        ui.add_space(6.0);
        changed |= draw_audio_buffer_combo(ui, state);
        ui.add_space(6.0);
        changed |= draw_audio_rate_combo(ui, state);
        ui.add_space(6.0);
        changed |= draw_audio_format_combo(ui, state);
        ui.add_space(6.0);
        if ui.button("Refresh").clicked() {
            state.info("Refresh clicked. Please restart the app to re-scan devices.");
            changed = true;
        }
    });
    changed
}
