use crate::{
    app::{
        models::{
            AudioReactiveConfig, AudioReactiveParams, BeamMaskPreset, BeamSettings,
            CathodeInterferenceSettings, CrtSettings, HaloSettings, VideoSettings,
            AUDIO_REACTIVE_DEFAULT_PRESET, BEAM_DEFAULT_PRESET, HALO_DEFAULT_PRESET,
        },
        AppState,
    },
    config,
    devices::filter_type::CrtFilter,
    ui::controls::{
        mult_slider, percent_slider, percent_slider_range, slider_item, sub_heading,
        technical_group, technical_separator, two_columns,
    },
    video::types::{ColorRange, ScalerFilter},
};
use eframe::egui;
use std::ops::RangeInclusive;
use std::sync::atomic::Ordering;

#[derive(Clone, Copy)]
struct FftResolutions {
    stream: (u32, u32),
    fft: (u32, u32),
}

struct MeterSpec {
    label: &'static str,
    fill_color: egui::Color32,
}

const METER_LOW: MeterSpec = MeterSpec {
    label: "LOW",
    fill_color: egui::Color32::from_rgb(235, 85, 65),
};
const METER_MID: MeterSpec = MeterSpec {
    label: "MID",
    fill_color: egui::Color32::from_rgb(75, 210, 120),
};
const METER_HIGH: MeterSpec = MeterSpec {
    label: "HIGH",
    fill_color: egui::Color32::from_rgb(80, 175, 245),
};
const METER_IMPULSE: MeterSpec = MeterSpec {
    label: "IMPULSE",
    fill_color: egui::Color32::from_rgb(245, 195, 60),
};

// --- Pure Slider Parsers & Builders ---

fn parse_percent_threshold(s: &str, threshold: f64) -> Option<f64> {
    let s = s.trim().trim_end_matches('%').trim();
    s.parse::<f64>()
        .ok()
        .map(|v| if v > threshold { v / 100.0 } else { v })
}

fn parse_signed_percent(s: &str, abs_threshold: f64) -> Option<f64> {
    let s = s.trim().trim_end_matches('%').trim();
    s.parse::<f64>().ok().map(|v| {
        if v.abs() > abs_threshold {
            v / 100.0
        } else {
            v
        }
    })
}

fn parse_underscan_percent(s: &str) -> Option<f64> {
    let s = s.trim().trim_end_matches('%').trim();
    s.parse::<f64>()
        .ok()
        .map(|p| if p > 50.0 { p / 100.0 - 1.0 } else { p })
}

fn parse_off_or_percent(s: &str) -> Option<f64> {
    let s = s.trim().trim_end_matches('%').trim();
    if s.eq_ignore_ascii_case("off") {
        Some(0.0)
    } else {
        s.parse::<f64>()
            .ok()
            .map(|v| if v > 1.0 { v / 100.0 } else { v })
    }
}

fn format_off_or_percent(n: f64, _range: RangeInclusive<usize>) -> String {
    if n <= 0.001 {
        "Off".to_string()
    } else {
        format!("{:.0}%", n * 100.0)
    }
}

fn overscan_slider(value: &mut f32, step: f64) -> egui::Slider<'_> {
    egui::Slider::new(value, -0.2..=0.2)
        .step_by(step)
        .custom_formatter(|n, _| format!("{:.1}%", n * 100.0))
        .custom_parser(|s| parse_signed_percent(s, 0.2))
}

fn underscan_slider(value: &mut f32, step: f64) -> egui::Slider<'_> {
    egui::Slider::new(value, -0.2..=0.3)
        .step_by(step)
        .custom_formatter(|n, _| format!("{:.1}%", (1.0 + n) * 100.0))
        .custom_parser(parse_underscan_percent)
}

fn border_crop_slider(value: &mut f32) -> egui::Slider<'_> {
    egui::Slider::new(value, 0.0..=0.2)
        .step_by(0.001)
        .custom_formatter(|n, _| format!("{:.1}%", n * 100.0))
        .custom_parser(|s| parse_percent_threshold(s, 0.2))
}

fn off_percent_slider(value: &mut f32) -> egui::Slider<'_> {
    egui::Slider::new(value, 0.0..=1.0)
        .step_by(0.05)
        .custom_formatter(format_off_or_percent)
        .custom_parser(parse_off_or_percent)
}

fn draw_field_label(ui: &mut egui::Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .monospace()
            .size(11.0)
            .color(egui::Color32::from_rgb(170, 170, 170)),
    );
}

fn draw_panel_title(ui: &mut egui::Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .monospace()
            .size(11.0)
            .strong()
            .color(egui::Color32::from_rgb(224, 224, 224)),
    );
}

fn draw_combo_label(ui: &mut egui::Ui, text: &str) {
    ui.add_sized(
        [130.0, 18.0],
        egui::Label::new(
            egui::RichText::new(text)
                .monospace()
                .size(11.0)
                .color(egui::Color32::from_rgb(153, 153, 153)),
        ),
    );
}

// --- Shaders Tab: Appearance Group ---

fn draw_crt_filter_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    draw_field_label(ui, "Filter:");
    let current_filter = state.crt_filter.load(Ordering::Relaxed);
    let selected_text = CrtFilter::from_u8(current_filter).to_string();
    let options: [(u8, Option<CrtFilter>, &str); 4] = [
        (0, None, "None"),
        (1, Some(CrtFilter::Lottes), "Lottes"),
        (2, Some(CrtFilter::Halo), "Halo"),
        (3, Some(CrtFilter::Beam), "Beam (Experimental)"),
    ];
    egui::ComboBox::from_id_source("filter_selector")
        .selected_text(selected_text)
        .show_ui(ui, |ui| {
            for (val, selected, label) in options {
                if ui.selectable_label(current_filter == val, label).clicked() {
                    if let Some(filter) = selected {
                        state.selected_crt_filter = filter;
                    }
                    state.crt_filter.store(val, Ordering::Relaxed);
                    config::save_config(state);
                    changed = true;
                }
            }
        });
    changed
}

fn draw_scaler_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.add_space(8.0);
    draw_field_label(ui, "Scaler:");
    let current_scaler = state.scaler_filter.load(Ordering::Relaxed);
    let scaler_text = ScalerFilter::from_u8(current_scaler).to_string();
    egui::ComboBox::from_id_source("scaler_selector")
        .selected_text(scaler_text)
        .show_ui(ui, |ui| {
            for &scaler in &ScalerFilter::ALL {
                let i = scaler as u8;
                if ui
                    .selectable_label(current_scaler == i, scaler.to_string())
                    .clicked()
                {
                    state.scaler_filter.store(i, Ordering::Relaxed);
                    config::save_config(state);
                    changed = true;
                }
            }
        });
    changed
}

fn draw_color_range_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.add_space(8.0);
    draw_field_label(ui, "Range:");
    let current_range = state.color_range.load(Ordering::Relaxed);
    let range_text = ColorRange::from_u8(current_range).to_string();
    let ranges = [(0u8, "Full (PC)"), (1u8, "Limited (TV)")];
    egui::ComboBox::from_id_source("range_selector")
        .selected_text(range_text)
        .show_ui(ui, |ui| {
            for (val, label) in ranges {
                if ui.selectable_label(current_range == val, label).clicked() {
                    state.color_range.store(val, Ordering::Relaxed);
                    config::save_config(state);
                    changed = true;
                }
            }
        });
    changed
}

fn draw_fsr1_sharpness_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    if ScalerFilter::from_u8(state.scaler_filter.load(Ordering::Relaxed)) != ScalerFilter::Fsr1 {
        return false;
    }
    let mut changed = false;
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        draw_field_label(ui, "FSR 1.0 Sharpness:");
        let slider = percent_slider(&mut state.video.fsr1_sharpness, 0.0..=1.0);
        if ui.add(slider).changed() {
            config::save_config(state);
            changed = true;
        }
    });
    changed
}

fn save_current_fft_mask(state: &mut AppState, res: FftResolutions) -> bool {
    let meta = config::fft_masks::FftMaskMetadata {
        stream_resolution: res.stream,
        fft_resolution: res.fft,
        mask_threshold: state.fft_mask_threshold,
        black_threshold: state.fft_black_threshold,
    };
    match config::fft_masks::save_mask(&state.fft_mask_save_name, meta, &state.fft_mask_data) {
        Ok(canonical_name) => {
            state.fft_mask_save_name = canonical_name.clone();
            state.fft_available_masks = config::fft_masks::list_masks_for_resolution(res.stream);
            state.fft_masks_scanned_res = Some(res.stream);
            config::persistence::sync_active_profile_in_state(state);
            config::save_config(state);
            state.info(format!("Saved FFT mask '{}'", canonical_name));
            true
        }
        Err(e) => {
            state.error(format!("Failed to save mask: {}", e));
            false
        }
    }
}

fn load_fft_mask_into_state(state: &mut AppState, mask_name: &str, res: FftResolutions) -> bool {
    match config::fft_masks::load_mask(mask_name, res.stream) {
        Ok((data, fft_res, mask_thresh, black_thresh)) if fft_res == res.fft => {
            let canonical_name = config::fft_masks::sanitize_mask_name(mask_name)
                .unwrap_or_else(|_| mask_name.to_string());
            state.fft_mask_data = data;
            state.fft_mask_threshold = mask_thresh;
            state.fft_black_threshold = black_thresh;
            state.fft_mask_save_name = canonical_name.clone();
            state.fft_mask_dirty = true;
            config::persistence::sync_active_profile_in_state(state);
            state.info(format!("Loaded FFT mask '{}'", canonical_name));
            true
        }
        Ok((_, fft_res, _, _)) => {
            state.error(format!(
                "FFT size mismatch: mask is {}x{} but current is {}x{}",
                fft_res.0, fft_res.1, res.fft.0, res.fft.1
            ));
            false
        }
        Err(e) => {
            state.error(format!("Failed to load mask: {}", e));
            false
        }
    }
}

fn draw_fft_mask_load_buttons(
    ui: &mut egui::Ui,
    state: &mut AppState,
    res: FftResolutions,
) -> bool {
    if state.fft_masks_scanned_res != Some(res.stream) {
        state.fft_available_masks = config::fft_masks::list_masks_for_resolution(res.stream);
        state.fft_masks_scanned_res = Some(res.stream);
    }
    if state.fft_available_masks.is_empty() {
        return false;
    }
    let mut changed = false;
    ui.add_space(4.0);
    draw_field_label(ui, "Load:");
    for mask_name in state.fft_available_masks.clone() {
        if ui.button(&mask_name).clicked() {
            changed |= load_fft_mask_into_state(state, &mask_name, res);
        }
    }
    changed
}

fn draw_fft_mask_inline_controls(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    if ui.button("Edit Mask…").clicked() {
        state.video.fft_mask_window_open = true;
    }
    let (fft_w, fft_h) = state.fft_mask_resolution;
    let stream_res = state
        .latest_frame
        .as_ref()
        .map(|f| (f.width, f.height))
        .unwrap_or((0, 0));
    if fft_w == 0 || fft_h == 0 || stream_res.0 == 0 {
        return false;
    }
    let res = FftResolutions {
        stream: stream_res,
        fft: (fft_w, fft_h),
    };
    ui.add_space(4.0);
    draw_field_label(ui, "Mask:");
    ui.text_edit_singleline(&mut state.fft_mask_save_name);
    if ui.button("Save").clicked() && !state.fft_mask_save_name.is_empty() {
        changed |= save_current_fft_mask(state, res);
    }
    changed |= draw_fft_mask_load_buttons(ui, state, res);
    changed
}

fn draw_median_filter_controls(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = ui
        .checkbox(&mut state.video.median_filter_enabled, "Median Filter 3x1")
        .changed();
    if state.video.median_filter_enabled {
        ui.add_space(4.0);
        ui.label(
            egui::RichText::new("Intensity:")
                .monospace()
                .size(11.0)
                .color(egui::Color32::from_rgb(153, 153, 153)),
        );
        let slider = percent_slider(&mut state.video.median_mix, 0.0..=1.0);
        changed |= ui.add(slider).changed();
    }
    if changed {
        config::save_config(state);
    }
    changed
}

fn draw_post_filter_toggles(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        if ui
            .checkbox(&mut state.video.pixelate_filter_enabled, "Pixelate")
            .changed()
        {
            config::save_config(state);
            changed = true;
        }
        ui.add_space(6.0);
        changed |= draw_median_filter_controls(ui, state);
        ui.add_space(6.0);
        if ui
            .checkbox(&mut state.video.fft_filter_enabled, "FFT Mask Filter")
            .changed()
        {
            if state.video.fft_filter_enabled {
                state.fft_masks_scanned_res = None;
            }
            config::save_config(state);
            changed = true;
        }
        if state.video.fft_filter_enabled {
            changed |= draw_fft_mask_inline_controls(ui, state);
        }
    });
    changed
}

fn draw_appearance_group(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    technical_group(ui, "Appearance:", |ui| {
        ui.horizontal_wrapped(|ui| {
            changed |= draw_crt_filter_combo(ui, state);
            changed |= draw_scaler_combo(ui, state);
            changed |= draw_color_range_combo(ui, state);
        });
        changed |= draw_fsr1_sharpness_row(ui, state);
        technical_separator(ui);
        changed |= draw_post_filter_toggles(ui, state);
    });
    changed
}

// --- Shaders Tab: Halo CRT Panel ---

fn collect_halo_preset_names(state: &AppState) -> Vec<String> {
    let builtins = HaloSettings::builtin_preset_list()
        .into_iter()
        .filter_map(|(name, _)| {
            state
                .halo_presets
                .contains_key(name)
                .then(|| name.to_string())
        });
    let custom = state
        .halo_presets
        .keys()
        .filter(|key| !HaloSettings::is_builtin_preset(key))
        .cloned();
    builtins.chain(custom).collect()
}

fn draw_halo_preset_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    let is_modified = state.halo_presets.get(&state.active_halo_preset) != Some(&state.halo);
    let combo_label = if is_modified {
        format!("{} *", state.active_halo_preset)
    } else {
        state.active_halo_preset.clone()
    };
    let preset_names = collect_halo_preset_names(state);
    let mut selected_preset = state.active_halo_preset.clone();
    egui::ComboBox::from_id_source("halo_preset_selector")
        .width(235.0)
        .selected_text(combo_label)
        .show_ui(ui, |ui| {
            for name in &preset_names {
                if ui
                    .selectable_value(&mut selected_preset, name.clone(), name)
                    .clicked()
                    && state.apply_halo_preset(name)
                {
                    state.info(format!("Loaded Halo CRT preset '{}'", name));
                    changed = true;
                }
            }
        });
    changed
}

fn draw_halo_save_preset(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let name_resp = ui.add(
        egui::TextEdit::singleline(&mut state.new_halo_preset_name)
            .hint_text("New preset name (optional)")
            .desired_width(155.0),
    );
    let trimmed_new = state.new_halo_preset_name.trim().to_string();
    let enter_pressed = !trimmed_new.is_empty()
        && name_resp.lost_focus()
        && ui.input(|i| i.key_pressed(egui::Key::Enter));
    let save_hover = if trimmed_new.is_empty() {
        "Override the currently selected preset with current Halo CRT settings"
    } else {
        "Save current Halo CRT settings as a new preset"
    };
    if !ui.button("Save Preset").on_hover_text(save_hover).clicked() && !enter_pressed {
        return false;
    }

    let target_name = if trimmed_new.is_empty() {
        state.active_halo_preset.clone()
    } else {
        trimmed_new.clone()
    };
    let clean = state.halo.sanitized();
    state.halo = clean.clone();
    state.halo_defaults = clean.clone();
    state.video.vibrance = clean.vibrance;
    state.halo_presets.insert(target_name.clone(), clean);
    state.active_halo_preset = target_name.clone();
    if trimmed_new.is_empty() {
        state.info(format!("Updated Halo CRT preset '{}'", target_name));
    } else {
        state.new_halo_preset_name.clear();
        state.info(format!("Created Halo CRT preset '{}'", target_name));
    }
    true
}

fn draw_halo_reset_preset_button(
    ui: &mut egui::Ui,
    state: &mut AppState,
    is_builtin: bool,
) -> bool {
    let tip = if is_builtin {
        "Reset this built-in preset to its factory defaults"
    } else {
        "Revert unsaved changes back to the stored preset"
    };
    if !ui.button("Reset").on_hover_text(tip).clicked() {
        return false;
    }
    let active_name = state.active_halo_preset.clone();
    if let Some(factory) = HaloSettings::builtin_preset(&active_name) {
        state
            .halo_presets
            .insert(active_name.clone(), factory.clone());
        state.halo = factory.clone();
        state.halo_defaults = factory.clone();
        state.video.vibrance = factory.vibrance;
        state.info(format!(
            "Reset Halo CRT preset '{}' to factory defaults",
            active_name
        ));
        return true;
    }
    if let Some(saved) = state.halo_presets.get(&active_name).cloned() {
        state.halo = saved.clone();
        state.halo_defaults = saved.clone();
        state.video.vibrance = saved.vibrance;
        return true;
    }
    false
}

fn draw_halo_delete_preset_button(
    ui: &mut egui::Ui,
    state: &mut AppState,
    is_builtin: bool,
) -> bool {
    let tip = if is_builtin {
        "Built-in presets cannot be deleted (use Save Preset to override or Reset to restore)"
    } else {
        "Delete this custom preset"
    };
    if !ui
        .add_enabled(!is_builtin, egui::Button::new("Delete"))
        .on_hover_text(tip)
        .clicked()
    {
        return false;
    }
    let removed = state.active_halo_preset.clone();
    state.halo_presets.remove(&removed);
    state.ensure_halo_presets();
    let fallback = HALO_DEFAULT_PRESET.to_string();
    state.apply_halo_preset(&fallback);
    state.info(format!("Deleted Halo CRT preset '{}'", removed));
    true
}

fn draw_halo_preset_bar(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        draw_panel_title(ui, "Halo CRT Preset:");
        changed |= draw_halo_preset_combo(ui, state);
        changed |= draw_halo_save_preset(ui, state);
        let is_builtin = HaloSettings::is_builtin_preset(&state.active_halo_preset);
        changed |= draw_halo_reset_preset_button(ui, state, is_builtin);
        changed |= draw_halo_delete_preset_button(ui, state, is_builtin);
    });
    changed
}

fn draw_halo_beam_brightness_rows(ui: &mut egui::Ui, halo: &mut HaloSettings) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        let s1 = egui::Slider::new(&mut halo.brightboost, 0.5..=3.0).step_by(0.05);
        let s2 = egui::Slider::new(&mut halo.brightboost1, 0.5..=3.0).step_by(0.05);
        changed |= slider_item(c1, "Brightboost (Dark):", s1, None).changed();
        changed |= slider_item(c2, "Brightboost (Bright):", s2, None).changed();
    });
    two_columns(ui, |c1, c2| {
        let s1 = egui::Slider::new(&mut halo.beam_min, 0.5..=3.0).step_by(0.05);
        let s2 = egui::Slider::new(&mut halo.beam_max, 0.2..=2.0).step_by(0.05);
        changed |= slider_item(c1, "Beam Min:", s1, None).changed();
        changed |= slider_item(c2, "Beam Max:", s2, None).changed();
    });
    changed
}

fn draw_halo_beam_dynamics(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    sub_heading(ui, "Beam Dynamics & Brightness:");
    let mut changed = draw_halo_beam_brightness_rows(ui, &mut state.halo);
    two_columns(ui, |c1, c2| {
        let s1 = egui::Slider::new(&mut state.halo.beam_size, 0.0..=2.0).step_by(0.05);
        let s2 = egui::Slider::new(&mut state.halo.h_sharp, 1.0..=10.0).step_by(0.1);
        changed |= slider_item(c1, "Beam Size:", s1, None).changed();
        changed |= slider_item(
            c2,
            "Sharpness:",
            s2,
            Some("Horizontal sharpness (1.0 = soft analog CRT, 3.5 = Trinitron, 10.0 = razor-sharp PVM)"),
        )
        .changed();
    });
    two_columns(ui, |c1, _| {
        let slider = percent_slider_range(&mut state.halo.vibrance, 0.0..=3.0, 3.0);
        if slider_item(c1, "Vibrance (Saturation):", slider, None).changed() {
            state.video.vibrance = state.halo.vibrance;
            changed = true;
        }
    });
    changed
}

fn draw_halo_shadow_mask_combo(ui: &mut egui::Ui, shadow_mask: &mut f32) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        draw_combo_label(ui, "Shadow Mask:");
        let mask_names = [
            (0.0, "0: None"),
            (1.0, "1: CGWG"),
            (2.0, "2: Lottes"),
            (3.0, "3: Stretched"),
            (4.0, "4: VGA"),
            (5.0, "5: Fine"),
            (6.0, "6: Trinitron"),
        ];
        let cur_val = shadow_mask.round();
        let cur_text = mask_names
            .iter()
            .find(|(v, _)| *v == cur_val)
            .map(|(_, t)| *t)
            .unwrap_or("Custom");
        let avail_w = (ui.available_width() - 4.0).max(60.0);
        egui::ComboBox::from_id_source("halo_shadow_mask_combo")
            .selected_text(cur_text)
            .width(avail_w)
            .show_ui(ui, |ui| {
                for (val, text) in mask_names {
                    changed |= ui.selectable_value(shadow_mask, val, text).clicked();
                }
            });
    });
    changed
}

fn draw_halo_slot_mask_rows(ui: &mut egui::Ui, halo: &mut HaloSettings) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        let s1 = percent_slider(&mut halo.slotmask, 0.0..=1.0);
        let s2 = percent_slider(&mut halo.slotmask1, 0.0..=1.0);
        changed |= slider_item(c1, "Slot Mask (Bright):", s1, None).changed();
        changed |= slider_item(c2, "Slot Mask (Dark):", s2, None).changed();
    });
    two_columns(ui, |c1, c2| {
        let s1 = egui::Slider::new(&mut halo.double_slot, 1.0..=4.0).step_by(1.0);
        let s2 = egui::Slider::new(&mut halo.smoothmask, 0.0..=2.0).step_by(0.05);
        changed |= slider_item(c1, "Double Slot:", s1, None).changed();
        changed |= slider_item(c2, "Smooth Mask:", s2, None).changed();
    });
    changed
}

fn draw_halo_shadow_mask_section(ui: &mut egui::Ui, halo: &mut HaloSettings) -> bool {
    let mut changed = false;
    sub_heading(ui, "Shadow Mask:");
    two_columns(ui, |c1, c2| {
        changed |= draw_halo_shadow_mask_combo(c1, &mut halo.shadow_mask);
        let s2 = percent_slider(&mut halo.maskstr, 0.0..=1.0);
        changed |= slider_item(c2, "Mask Strength:", s2, None).changed();
    });
    two_columns(ui, |c1, c2| {
        let s1 = egui::Slider::new(&mut halo.masksize, 1.0..=4.0).step_by(1.0);
        let s2 = percent_slider(&mut halo.mcut, 0.0..=1.0);
        changed |= slider_item(c1, "Mask Size:", s1, None).changed();
        changed |= slider_item(c2, "Mask Cutoff:", s2, None).changed();
    });
    changed |= draw_halo_slot_mask_rows(ui, halo);
    changed
}

fn draw_halo_glow_curvature_section(ui: &mut egui::Ui, halo: &mut HaloSettings) -> bool {
    let mut changed = false;
    sub_heading(ui, "Glow & Curvature:");
    two_columns(ui, |c1, c2| {
        let s1 = percent_slider(&mut halo.glow, 0.0..=1.0);
        let s2 = percent_slider(&mut halo.bloom, 0.0..=1.0);
        changed |= slider_item(c1, "Glow:", s1, None).changed();
        changed |= slider_item(c2, "Bloom:", s2, None).changed();
    });
    two_columns(ui, |c1, c2| {
        let s1 = percent_slider(&mut halo.halation, 0.0..=0.5);
        let s2 = egui::Slider::new(&mut halo.halo_intensity, 0.0..=2.0).step_by(0.05);
        changed |= slider_item(c1, "Halation:", s1, None).changed();
        changed |= slider_item(c2, "Halo Glow:", s2, None).changed();
    });
    two_columns(ui, |c1, c2| {
        let s1 = percent_slider_range(&mut halo.halo_zoom, 50.0..=100.0, 100.0);
        let s2 = egui::Slider::new(&mut halo.corner_size, 0.0..=0.1).step_by(0.005);
        changed |= slider_item(
            c1,
            "Screen Scale %:",
            s1,
            Some(
                "Scales the CRT screen within the viewport to create bezel room for the halo glow.",
            ),
        )
        .changed();
        changed |= slider_item(c2, "Corner Size:", s2, None).changed();
    });
    ui.add_space(3.0);
    changed |= ui.checkbox(&mut halo.curvature, "Curvature").changed();
    changed
}

fn draw_halo_crt_panel(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    state.ensure_halo_presets();
    let mut changed = false;
    technical_group(ui, "", |ui| {
        changed |= draw_halo_preset_bar(ui, state);
        ui.add_space(4.0);
        changed |= draw_halo_beam_dynamics(ui, state);
        technical_separator(ui);
        changed |= draw_halo_shadow_mask_section(ui, &mut state.halo);
        technical_separator(ui);
        changed |= draw_halo_glow_curvature_section(ui, &mut state.halo);
    });
    ui.add_space(4.0);
    changed
}

// --- Shaders Tab: Lottes CRT Panel ---

fn draw_lottes_header(ui: &mut egui::Ui, crt: &mut CrtSettings) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        draw_panel_title(ui, "Lottes CRT Parameters:");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("Reset Defaults").clicked() {
                crt.hard_scan = -8.0;
                crt.hard_pix = -3.0;
                crt.brightboost = 1.0;
                crt.warp_x = 0.031;
                crt.warp_y = 0.041;
                crt.shadow_mask = 3.0;
                crt.hard_bloom_pix = -1.5;
                crt.hard_bloom_scan = -2.0;
                crt.bloom_amount = 0.15;
                crt.shape = 2.0;
                changed = true;
            }
        });
    });
    changed
}

fn draw_lottes_sliders_top(ui: &mut egui::Ui, crt: &mut CrtSettings) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        let s1 = egui::Slider::new(&mut crt.hard_scan, -20.0..=0.0).step_by(0.5);
        let s2 = egui::Slider::new(&mut crt.hard_pix, -20.0..=0.0).step_by(0.5);
        changed |= slider_item(c1, "HardScan:", s1, None).changed();
        changed |= slider_item(c2, "HardPix:", s2, None).changed();
    });
    two_columns(ui, |c1, c2| {
        let s1 = egui::Slider::new(&mut crt.brightboost, 0.5..=2.0).step_by(0.05);
        let s2 = egui::Slider::new(&mut crt.bloom_amount, 0.0..=1.0).step_by(0.01);
        changed |= slider_item(c1, "Brightboost:", s1, None).changed();
        changed |= slider_item(c2, "Bloom Amount:", s2, None).changed();
    });
    two_columns(ui, |c1, c2| {
        let s1 = egui::Slider::new(&mut crt.warp_x, 0.0..=0.125).step_by(0.001);
        let s2 = egui::Slider::new(&mut crt.warp_y, 0.0..=0.125).step_by(0.001);
        changed |= slider_item(c1, "WarpX:", s1, None).changed();
        changed |= slider_item(c2, "WarpY:", s2, None).changed();
    });
    changed
}

fn draw_lottes_sliders_bottom(ui: &mut egui::Ui, crt: &mut CrtSettings) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        changed |= slider_item(
            c1,
            "ShadowMask:",
            egui::Slider::new(&mut crt.shadow_mask, 0.0..=4.0).step_by(1.0),
            Some("0=None, 1=Compressed TV, 2=Aperture-grille, 3=Stretched VGA, 4=VGA"),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Shape:",
            egui::Slider::new(&mut crt.shape, 0.0..=10.0).step_by(0.05),
            Some("Kernel exponent. The original Lottes default is 2.0."),
        )
        .changed();
    });
    two_columns(ui, |c1, c2| {
        changed |= slider_item(
            c1,
            "BloomPix:",
            egui::Slider::new(&mut crt.hard_bloom_pix, -2.0..=-0.5).step_by(0.05),
            None,
        )
        .changed();
        changed |= slider_item(
            c2,
            "BloomScan:",
            egui::Slider::new(&mut crt.hard_bloom_scan, -4.0..=-1.0).step_by(0.05),
            None,
        )
        .changed();
    });
    changed
}

fn draw_lottes_crt_panel(ui: &mut egui::Ui, crt: &mut CrtSettings) -> bool {
    let mut changed = false;
    technical_group(ui, "", |ui| {
        changed |= draw_lottes_header(ui, crt);
        ui.add_space(4.0);
        changed |= draw_lottes_sliders_top(ui, crt);
        changed |= draw_lottes_sliders_bottom(ui, crt);
    });
    ui.add_space(4.0);
    changed
}

// --- Shaders Tab: Beam CRT Simulator Panel ---

fn reset_beam_simulator_defaults(beam: &mut BeamSettings) {
    let def = BeamSettings::default();
    beam.frames_per_hz = def.frames_per_hz;
    beam.target_hz = def.target_hz;
    beam.gamma = def.gamma;
    beam.gain_vs_blur = def.gain_vs_blur;
    beam.fps_divisor = def.fps_divisor;
    beam.lcd_anti_retention = def.lcd_anti_retention;
    beam.lcd_inversion_compensation_slew = def.lcd_inversion_compensation_slew;
    beam.scan_direction = def.scan_direction;
    beam.splitscreen = def.splitscreen;
    beam.splitscreen_x = def.splitscreen_x;
    beam.splitscreen_y = def.splitscreen_y;
    beam.splitscreen_border_px = def.splitscreen_border_px;
    beam.splitscreen_match_brightness = def.splitscreen_match_brightness;
}

fn draw_beam_header(ui: &mut egui::Ui, beam: &mut BeamSettings) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        draw_panel_title(ui, "Beam CRT Simulator (Blur Busters):");
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .button("Reset Simulator Defaults")
                .on_hover_text("Reset Stage 1 CRT Beam Simulator parameters without changing the Stage 2 CRT tube/mask preset")
                .clicked()
            {
                reset_beam_simulator_defaults(beam);
                changed = true;
            }
        });
    });
    changed
}

const BEAM_RATE_PRESETS: [(u32, f32, &str); 7] = [
    (
        120,
        2.0,
        "2x Source Lockstep (~120Hz VRR for 59.94/60fps - Recommended)",
    ),
    (144, 2.4, "144 Hz Native (2.4x 60Hz Fixed Refresh)"),
    (180, 3.0, "3x Source Lockstep (~180Hz VRR)"),
    (240, 4.0, "4x Source Lockstep (~240Hz VRR)"),
    (300, 5.0, "5x Source Lockstep (~300Hz VRR)"),
    (360, 6.0, "6x Source Lockstep (~360Hz VRR)"),
    (480, 8.0, "8x Source Lockstep (~480Hz VRR)"),
];

fn draw_beam_vrr_rate_combo(ui: &mut egui::Ui, beam: &mut BeamSettings) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        ui.label(
            egui::RichText::new("Refresh Mode:")
                .monospace()
                .size(11.0)
                .color(egui::Color32::from_rgb(153, 153, 153)),
        );
        let current_preset_text = BEAM_RATE_PRESETS
            .iter()
            .find(|(hz, fph, _)| *hz == beam.target_hz && (*fph - beam.frames_per_hz).abs() < 0.01)
            .map(|(_, _, label)| *label)
            .unwrap_or("Custom");
        egui::ComboBox::from_id_source("beam_vrr_rate_preset")
            .width(340.0)
            .selected_text(current_preset_text)
            .show_ui(ui, |ui| {
                for (hz, fph, label) in BEAM_RATE_PRESETS {
                    let is_sel = hz == beam.target_hz && (fph - beam.frames_per_hz).abs() < 0.01;
                    if ui.selectable_label(is_sel, label).clicked() {
                        beam.target_hz = hz;
                        beam.frames_per_hz = fph;
                        changed = true;
                    }
                }
            });
    });
    changed
}

fn draw_beam_scan_direction_combo(ui: &mut egui::Ui, scan_direction: &mut u8) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        draw_combo_label(ui, "Scan Direction:");
        let scan_dirs: [(u8, &str); 5] = [
            (0, "0: Global (No Sweep)"),
            (1, "1: Top to Bottom"),
            (2, "2: Bottom to Top"),
            (3, "3: Left to Right"),
            (4, "4: Right to Left"),
        ];
        let cur_text = scan_dirs
            .iter()
            .find(|(v, _)| *v == *scan_direction)
            .map(|(_, t)| *t)
            .unwrap_or("1: Top to Bottom");
        let avail_w = (ui.available_width() - 4.0).max(60.0);
        egui::ComboBox::from_id_source("beam_scan_dir_combo")
            .selected_text(cur_text)
            .width(avail_w)
            .show_ui(ui, |ui| {
                for (val, text) in scan_dirs {
                    changed |= ui.selectable_value(scan_direction, val, text).clicked();
                }
            });
    });
    changed
}

fn draw_beam_vrr_sweep_rows(ui: &mut egui::Ui, beam: &mut BeamSettings) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        let s1 = percent_slider(&mut beam.gain_vs_blur, 0.05..=1.0);
        let s2 = egui::Slider::new(&mut beam.gamma, 1.0..=5.0).step_by(0.05);
        changed |= slider_item(
            c1,
            "Gain vs Blur:",
            s1,
            Some("Brightness vs motion blur reduction tradeoff (lower = sharper motion clarity, higher = brighter image)."),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Phosphor Gamma:",
            s2,
            Some("Simulated CRT phosphor gamma (default 2.4)."),
        )
        .changed();
    });
    two_columns(ui, |c1, c2| {
        changed |= draw_beam_scan_direction_combo(c1, &mut beam.scan_direction);
        let s2 = egui::Slider::new(&mut beam.fps_divisor, 0.05..=1.0).step_by(0.05);
        changed |= slider_item(
            c2,
            "FPS Divisor:",
            s2,
            Some("Slow-motion inspection of the sweeping CRT beam (1.0 = normal real-time speed)."),
        )
        .changed();
    });
    changed
}

fn draw_beam_vrr_sweep_section(ui: &mut egui::Ui, beam: &mut BeamSettings) -> bool {
    sub_heading(ui, "VRR Display Refresh & Beam Sweep:");
    let mut changed = draw_beam_vrr_rate_combo(ui, beam);
    ui.add_space(2.0);
    two_columns(ui, |c1, c2| {
        let s1 = egui::Slider::new(&mut beam.target_hz, 60..=480).suffix(" Hz");
        let s2 = egui::Slider::new(&mut beam.frames_per_hz, 1.0..=16.0).step_by(0.1);
        changed |= slider_item(
            c1,
            "Target VRR Hz:",
            s1,
            Some("Target presentation rate when no source stream interval is locked or in non-integer fixed-refresh mode."),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Frames Per Hz:",
            s2,
            Some("Sub-frames per simulated CRT sweep (integer 2.0/3.0/4.0 locks in exact phase lockstep with 59.94/60fps source; 2.4 runs at 144Hz)."),
        )
        .changed();
    });
    changed |= draw_beam_vrr_sweep_rows(ui, beam);
    changed
}

fn draw_beam_splitscreen_controls(ui: &mut egui::Ui, beam: &mut BeamSettings) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        changed |= ui
            .checkbox(&mut beam.splitscreen, "Splitscreen Comparison")
            .changed();
        if beam.splitscreen {
            ui.add_space(8.0);
            changed |= ui
                .checkbox(
                    &mut beam.splitscreen_match_brightness,
                    "Match Unstrobed Brightness",
                )
                .changed();
        }
    });
    if beam.splitscreen {
        two_columns(ui, |c1, c2| {
            let s1 = percent_slider(&mut beam.splitscreen_x, 0.0..=1.0);
            let s2 = percent_slider(&mut beam.splitscreen_y, 0.0..=1.0);
            changed |= slider_item(c1, "Split X:", s1, None).changed();
            changed |= slider_item(c2, "Split Y:", s2, None).changed();
        });
    }
    changed
}

fn draw_beam_lcd_splitscreen_section(ui: &mut egui::Ui, beam: &mut BeamSettings) -> bool {
    let mut changed = false;
    sub_heading(ui, "LCD Anti-Retention & Splitscreen:");
    two_columns(ui, |c1, c2| {
        changed |= c1
            .checkbox(&mut beam.lcd_anti_retention, "LCD Anti-Retention Slew")
            .on_hover_text(
                "Prevents LCD voltage polarity inversion image retention on even integer Frames Per Hz (e.g. 2.0 at 120Hz).",
            )
            .changed();
        let s2 = egui::Slider::new(&mut beam.lcd_inversion_compensation_slew, 0.0..=0.02)
            .step_by(0.0005);
        changed |= slider_item(
            c2,
            "Inversion Slew:",
            s2,
            Some("Fractional slew added to even integer Frames Per Hz when LCD Anti-Retention is enabled."),
        )
        .changed();
    });
    changed |= draw_beam_splitscreen_controls(ui, beam);
    changed
}

fn collect_beam_preset_names(state: &AppState) -> Vec<String> {
    let builtins = BeamMaskPreset::builtin_preset_list()
        .into_iter()
        .filter_map(|(name, _)| {
            state
                .beam_presets
                .contains_key(name)
                .then(|| name.to_string())
        });
    let custom = state
        .beam_presets
        .keys()
        .filter(|key| !BeamMaskPreset::is_builtin_preset(key))
        .cloned();
    builtins.chain(custom).collect()
}

fn draw_beam_preset_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    let current_mask = state.beam.mask_preset();
    let is_modified = state.beam_presets.get(&state.active_beam_preset) != Some(&current_mask);
    let combo_label = if is_modified {
        format!("{} *", state.active_beam_preset)
    } else {
        state.active_beam_preset.clone()
    };
    let preset_names = collect_beam_preset_names(state);
    let mut selected_preset = state.active_beam_preset.clone();
    egui::ComboBox::from_id_source("beam_preset_selector")
        .width(235.0)
        .selected_text(combo_label)
        .show_ui(ui, |ui| {
            for name in &preset_names {
                if ui
                    .selectable_value(&mut selected_preset, name.clone(), name)
                    .clicked()
                    && state.apply_beam_preset(name)
                {
                    state.info(format!("Loaded Beam CRT preset '{}'", name));
                    changed = true;
                }
            }
        });
    changed
}

fn draw_beam_save_preset(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let name_resp = ui.add(
        egui::TextEdit::singleline(&mut state.new_beam_preset_name)
            .hint_text("New preset name (optional)")
            .desired_width(155.0),
    );
    let trimmed_new = state.new_beam_preset_name.trim().to_string();
    let enter_pressed = !trimmed_new.is_empty()
        && name_resp.lost_focus()
        && ui.input(|i| i.key_pressed(egui::Key::Enter));
    let save_hover = if trimmed_new.is_empty() {
        "Override the currently selected preset with current Beam CRT scanline/mask/curvature settings"
    } else {
        "Save current Beam CRT scanline/mask/curvature settings as a new preset"
    };
    if !ui.button("Save Preset").on_hover_text(save_hover).clicked() && !enter_pressed {
        return false;
    }

    let target_name = if trimmed_new.is_empty() {
        state.active_beam_preset.clone()
    } else {
        trimmed_new.clone()
    };
    let clean = state.beam.mask_preset().sanitized();
    state.beam.apply_mask_preset(&clean);
    state.beam_defaults.apply_mask_preset(&clean);
    state.beam_presets.insert(target_name.clone(), clean);
    state.active_beam_preset = target_name.clone();
    if trimmed_new.is_empty() {
        state.info(format!("Updated Beam CRT preset '{}'", target_name));
    } else {
        state.new_beam_preset_name.clear();
        state.info(format!("Created Beam CRT preset '{}'", target_name));
    }
    true
}

fn draw_beam_reset_preset_button(
    ui: &mut egui::Ui,
    state: &mut AppState,
    is_builtin: bool,
) -> bool {
    let tip = if is_builtin {
        "Reset this built-in preset to its factory defaults"
    } else {
        "Revert unsaved changes back to the stored preset"
    };
    if !ui.button("Reset").on_hover_text(tip).clicked() {
        return false;
    }
    let active_name = state.active_beam_preset.clone();
    if let Some(factory) = BeamMaskPreset::builtin_preset(&active_name) {
        state
            .beam_presets
            .insert(active_name.clone(), factory.clone());
        state.beam.apply_mask_preset(&factory);
        state.beam_defaults.apply_mask_preset(&factory);
        state.info(format!(
            "Reset Beam CRT preset '{}' to factory defaults",
            active_name
        ));
        return true;
    }
    if let Some(saved) = state.beam_presets.get(&active_name).cloned() {
        state.beam.apply_mask_preset(&saved);
        state.beam_defaults.apply_mask_preset(&saved);
        return true;
    }
    false
}

fn draw_beam_delete_preset_button(
    ui: &mut egui::Ui,
    state: &mut AppState,
    is_builtin: bool,
) -> bool {
    let tip = if is_builtin {
        "Built-in presets cannot be deleted (use Save Preset to override or Reset to restore)"
    } else {
        "Delete this custom preset"
    };
    if !ui
        .add_enabled(!is_builtin, egui::Button::new("Delete"))
        .on_hover_text(tip)
        .clicked()
    {
        return false;
    }
    let removed = state.active_beam_preset.clone();
    state.beam_presets.remove(&removed);
    state.ensure_beam_presets();
    let fallback = BEAM_DEFAULT_PRESET.to_string();
    state.apply_beam_preset(&fallback);
    state.info(format!("Deleted Beam CRT preset '{}'", removed));
    true
}

fn draw_beam_preset_bar(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        draw_panel_title(ui, "Beam CRT Preset:");
        changed |= draw_beam_preset_combo(ui, state);
        changed |= draw_beam_save_preset(ui, state);
        let is_builtin = BeamMaskPreset::is_builtin_preset(&state.active_beam_preset);
        changed |= draw_beam_reset_preset_button(ui, state, is_builtin);
        changed |= draw_beam_delete_preset_button(ui, state, is_builtin);
    });
    changed
}

fn draw_beam_scanline_focus_row(ui: &mut egui::Ui, beam: &mut BeamSettings) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        let s1 = egui::Slider::new(&mut beam.beam_min, 0.3..=3.0).step_by(0.05);
        let s2 = egui::Slider::new(&mut beam.beam_max, 0.2..=3.0).step_by(0.05);
        changed |= slider_item(
            c1,
            "Beam Min:",
            s1,
            Some("Scanline beam focus on dark pixels (higher = thinner dark scanlines)."),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Beam Max:",
            s2,
            Some("Scanline beam focus on bright pixels (lower = wider bright scanline bloom)."),
        )
        .changed();
    });
    changed
}

fn draw_beam_scanline_halation_row(ui: &mut egui::Ui, beam: &mut BeamSettings) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        let s1 = percent_slider(&mut beam.scanline_strength, 0.0..=1.0);
        let s2 = percent_slider(&mut beam.halation, 0.0..=1.0);
        changed |= slider_item(
            c1,
            "Scanlines:",
            s1,
            Some("Gamma-curve-preserving CRT scanline depth (mean-normalized in linear light so Talbot-Plateau brightness is preserved)."),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Halation:",
            s2,
            Some("Linear-light optical glass backscatter halation across the CRT faceplate."),
        )
        .changed();
    });
    changed
}

fn draw_beam_scanlines_section(ui: &mut egui::Ui, beam: &mut BeamSettings) -> bool {
    let mut changed = false;
    sub_heading(ui, "Scanlines, Sharpness & Brightness (Gamma-Preserving):");
    two_columns(ui, |c1, c2| {
        let s1 = egui::Slider::new(&mut beam.brightboost, 0.5..=2.5).step_by(0.05);
        let s2 = egui::Slider::new(&mut beam.h_sharp, 1.0..=10.0).step_by(0.25);
        changed |= slider_item(
            c1,
            "BrightBoost:",
            s1,
            Some("Talbot-Plateau temporal photon budget boost (widens phosphor emission window before applying post-gain)."),
        )
        .changed();
        changed |= slider_item(
            c2,
            "H-Sharpness:",
            s2,
            Some("Analog CRT horizontal video bandwidth sharpness and edge peaking."),
        )
        .changed();
    });
    changed |= draw_beam_scanline_halation_row(ui, beam);
    changed |= draw_beam_scanline_focus_row(ui, beam);
    changed
}

fn draw_beam_mask_combo(ui: &mut egui::Ui, shadow_mask: &mut f32) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        draw_combo_label(ui, "Mask Type:");
        let mask_options: [(f32, &str); 7] = [
            (0.0, "0: None"),
            (1.0, "1: CGWG (2-Subpixel)"),
            (2.0, "2: Lottes (Aperture)"),
            (3.0, "3: Stretched (Shadow)"),
            (4.0, "4: VGA (Staggered)"),
            (5.0, "5: Fine (Aperture)"),
            (6.0, "6: Trinitron (RGB)"),
        ];
        let current_text = mask_options
            .iter()
            .find(|(v, _)| (*v - *shadow_mask).abs() < 0.1)
            .map(|(_, t)| *t)
            .unwrap_or("6: Trinitron (RGB)");
        let avail_w = (ui.available_width() - 4.0).max(60.0);
        egui::ComboBox::from_id_source("beam_mask_combo")
            .selected_text(current_text)
            .width(avail_w)
            .show_ui(ui, |ui| {
                for (val, text) in mask_options {
                    changed |= ui.selectable_value(shadow_mask, val, text).clicked();
                }
            });
    });
    changed
}

fn draw_beam_mask_slot_rows(ui: &mut egui::Ui, beam: &mut BeamSettings) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        let s1 = percent_slider(&mut beam.slot_mask, 0.0..=1.0);
        let s2 = egui::Slider::new(&mut beam.double_slot, 1.0..=4.0).step_by(1.0);
        changed |= slider_item(
            c1,
            "Slot Mask:",
            s1,
            Some("Staggered horizontal slot-mask bridge strength."),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Slot Height:",
            s2,
            Some("Vertical height multiplier of slot-mask cells."),
        )
        .changed();
    });
    two_columns(ui, |c1, _| {
        let s1 = percent_slider(&mut beam.smooth_mask, 0.0..=1.0);
        changed |= slider_item(
            c1,
            "Mask Smooth:",
            s1,
            Some("Smooths phosphor triad edges on bright highlights."),
        )
        .changed();
    });
    changed
}

fn draw_beam_mask_section(ui: &mut egui::Ui, beam: &mut BeamSettings) -> bool {
    let mut changed = false;
    sub_heading(ui, "Phosphor Aperture & Shadow Mask:");
    two_columns(ui, |c1, c2| {
        changed |= draw_beam_mask_combo(c1, &mut beam.shadow_mask);
        let s2 = percent_slider(&mut beam.mask_strength, 0.0..=1.0);
        changed |= slider_item(
            c2,
            "Mask Strength:",
            s2,
            Some("Phosphor mask contrast (energy-normalized so macroscopic brightness and gamma curve remain invariant)."),
        )
        .changed();
    });
    two_columns(ui, |c1, c2| {
        let s1 = egui::Slider::new(&mut beam.mask_size, 1.0..=4.0).step_by(1.0);
        let s2 = percent_slider(&mut beam.mask_cutoff, 0.0..=1.0);
        changed |= slider_item(
            c1,
            "Mask Scale:",
            s1,
            Some("Physical sub-pixel scale of the phosphor triad (1x for 1080p, 2x for 1440p/4K)."),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Mask Cutoff:",
            s2,
            Some("Bright-pixel phosphor bloom across mask gaps."),
        )
        .changed();
    });
    changed |= draw_beam_mask_slot_rows(ui, beam);
    changed
}

fn draw_beam_warp_rows(ui: &mut egui::Ui, beam: &mut BeamSettings) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        let s1 = egui::Slider::new(&mut beam.warp_x, 0.0..=0.15).step_by(0.002);
        let s2 = egui::Slider::new(&mut beam.warp_y, 0.0..=0.15).step_by(0.002);
        changed |= slider_item(
            c1,
            "Warp X:",
            s1,
            Some("Horizontal CRT tube curvature amount."),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Warp Y:",
            s2,
            Some("Vertical CRT tube curvature amount."),
        )
        .changed();
    });
    two_columns(ui, |c1, _| {
        let s1 = egui::Slider::new(&mut beam.corner_size, 0.0..=0.10).step_by(0.002);
        changed |= slider_item(
            c1,
            "Corner Size:",
            s1,
            Some("Rounded CRT tube corner radius."),
        )
        .changed();
    });
    changed
}

fn draw_beam_geometry_section(ui: &mut egui::Ui, beam: &mut BeamSettings) -> bool {
    let mut changed = false;
    sub_heading(ui, "CRT Tube Geometry & Curvature:");
    two_columns(ui, |c1, c2| {
        changed |= c1
            .checkbox(&mut beam.curvature, "Enable Tube Curvature")
            .on_hover_text("Applies barrel distortion and rounded CRT bezel corners after the electron beam stage.")
            .changed();
        let s2 = egui::Slider::new(&mut beam.screen_scale, 50.0..=100.0)
            .step_by(0.5)
            .suffix("%");
        changed |=
            slider_item(c2, "Screen Scale:", s2, Some("CRT tube screen zoom scale.")).changed();
    });
    changed |= draw_beam_warp_rows(ui, beam);
    changed
}

fn draw_beam_crt_panel(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    state.ensure_beam_presets();
    let mut changed = false;
    technical_group(ui, "", |ui| {
        let mut sim_or_slider_changed = draw_beam_header(ui, &mut state.beam);
        ui.add_space(4.0);
        sim_or_slider_changed |= draw_beam_vrr_sweep_section(ui, &mut state.beam);
        technical_separator(ui);
        sim_or_slider_changed |= draw_beam_lcd_splitscreen_section(ui, &mut state.beam);
        if sim_or_slider_changed {
            state.beam_defaults = state.beam.clone();
            changed = true;
        }
        technical_separator(ui);
        changed |= draw_beam_preset_bar(ui, state);
        ui.add_space(4.0);
        let mut mask_sliders_changed = draw_beam_scanlines_section(ui, &mut state.beam);
        technical_separator(ui);
        mask_sliders_changed |= draw_beam_mask_section(ui, &mut state.beam);
        technical_separator(ui);
        mask_sliders_changed |= draw_beam_geometry_section(ui, &mut state.beam);
        if mask_sliders_changed {
            state.beam_defaults = state.beam.clone();
            changed = true;
        }
    });
    ui.add_space(4.0);
    changed
}

pub fn draw_shaders_tab(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = draw_appearance_group(ui, state);
    ui.add_space(4.0);

    match CrtFilter::from_u8(state.crt_filter.load(Ordering::Relaxed)) {
        CrtFilter::Halo => changed |= draw_halo_crt_panel(ui, state),
        CrtFilter::Lottes => changed |= draw_lottes_crt_panel(ui, &mut state.crt),
        CrtFilter::Beam => changed |= draw_beam_crt_panel(ui, state),
        CrtFilter::Off => {
            technical_group(ui, "", |ui| {
                ui.label(
                    egui::RichText::new("Filter is set to None. CRT post-processing is disabled.")
                        .monospace()
                        .size(11.0)
                        .color(egui::Color32::from_rgb(102, 102, 102)),
                );
            });
            ui.add_space(4.0);
        }
    }

    if changed {
        config::save_config(state);
    }
    changed
}

// --- Geometry & Bezel Tab ---

fn draw_deinterlace_mode_combo(ui: &mut egui::Ui, mode: &mut u8) -> bool {
    let mut changed = false;
    ui.add_space(8.0);
    draw_field_label(ui, "Mode:");
    let selected = match *mode {
        0 => "0: Motion Adaptive",
        1 => "1: Bob Dejitter (50% Weave)",
        2 => "2: Vertical FIR",
        3 => "3: Vertical Median",
        4 => "4: Motion Map (Debug)",
        _ => "Unknown",
    };
    let modes: [(u8, &str, &str); 5] = [
        (0, "0: Motion Adaptive", "Same-parity 3-frame motion adaptive weave; completely stops bob flicker on static edges while filtering motion"),
        (1, "1: Bob Dejitter (50% Weave)", "Pure 50% inter-frame weave; 100% cure for 30/60Hz bob jitter everywhere"),
        (2, "2: Vertical FIR", "3-tap lowpass vertical blur on current frame to reduce scanline comb artifacts"),
        (3, "3: Vertical Median", "3x1 vertical median filter on current frame to remove single-line artifacts"),
        (4, "4: Motion Map (Debug)", "Highlights static fields (green) vs detected motion (magenta/red)"),
    ];
    egui::ComboBox::from_id_source("deinterlace_mode")
        .selected_text(selected)
        .show_ui(ui, |ui| {
            for (mode_idx, label, tip) in modes {
                let resp = ui.selectable_value(mode, mode_idx, label);
                resp.clone().on_hover_text(tip);
                changed |= resp.changed();
            }
        });
    changed
}

fn motion_threshold_slider(value: &mut f32) -> egui::Slider<'_> {
    egui::Slider::new(value, 0.01..=0.5)
        .step_by(0.01)
        .custom_formatter(|n, _| format!("{:.2}", n))
}

fn draw_deinterlace_adaptive_spatial_row(ui: &mut egui::Ui, video: &mut VideoSettings) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        let s1 = percent_slider(&mut video.deinterlace_spatial_mix, 0.0..=1.0);
        let s2 = mult_slider(&mut video.deinterlace_line_spacing, 0.5..=3.0);
        changed |= slider_item(
            c1,
            "Spatial Strength:",
            s1,
            Some("Strength of vertical FIR/median filter in moving areas to eliminate comb lines"),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Line Pitch Scale:",
            s2,
            Some(
                "Scale factor for scanline pitch (1.0x automatically targets 1 full 480i scanline)",
            ),
        )
        .changed();
    });
    changed
}

fn draw_deinterlace_motion_adaptive(ui: &mut egui::Ui, video: &mut VideoSettings) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        let s1 = percent_slider(&mut video.deinterlace_blend, 0.0..=1.0);
        let s2 = motion_threshold_slider(&mut video.deinterlace_motion_threshold);
        changed |= slider_item(
            c1,
            "Blend Amount:",
            s1,
            Some("Temporal mix between fields (50% is mathematical weave, completely cures bob bounce)"),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Motion Sensitivity:",
            s2,
            Some("Threshold to distinguish moving objects from static field jitter (higher = more areas treated as static weave)"),
        )
        .changed();
    });
    changed |= draw_deinterlace_adaptive_spatial_row(ui, video);
    changed
}

fn draw_deinterlace_fir_median(ui: &mut egui::Ui, video: &mut VideoSettings) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        let s1 = percent_slider(&mut video.deinterlace_spatial_mix, 0.0..=1.0);
        let s2 = mult_slider(&mut video.deinterlace_line_spacing, 0.5..=3.0);
        changed |= slider_item(
            c1,
            "Spatial Strength:",
            s1,
            Some("Strength of vertical FIR/median filter"),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Line Pitch Scale:",
            s2,
            Some("Scale factor for scanline pitch"),
        )
        .changed();
    });
    changed
}

fn draw_deinterlace_params(ui: &mut egui::Ui, video: &mut VideoSettings) -> bool {
    if !video.deinterlace_filter_enabled {
        return false;
    }
    let mut changed = false;
    ui.add_space(4.0);
    match video.deinterlace_mode {
        0 => changed |= draw_deinterlace_motion_adaptive(ui, video),
        1 => two_columns(ui, |c1, _| {
            let s1 = percent_slider(&mut video.deinterlace_blend, 0.0..=1.0);
            changed |= slider_item(
                c1,
                "Blend Amount:",
                s1,
                Some("Temporal mix between fields (50% is mathematical weave, completely cures bob bounce)"),
            )
            .changed();
        }),
        2 | 3 => changed |= draw_deinterlace_fir_median(ui, video),
        4 => two_columns(ui, |c1, _| {
            let s1 = motion_threshold_slider(&mut video.deinterlace_motion_threshold);
            changed |= slider_item(
                c1,
                "Motion Sensitivity:",
                s1,
                Some("Threshold to distinguish moving objects from static field jitter"),
            )
            .changed();
        }),
        _ => {}
    }
    changed
}

fn draw_overscan_underscan_rows(ui: &mut egui::Ui, video: &mut VideoSettings) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        let s1 = overscan_slider(&mut video.overscan_x, 0.0005);
        let s2 = overscan_slider(&mut video.overscan_y, 0.001);
        changed |= slider_item(c1, "Overscan X:", s1, None).changed();
        changed |= slider_item(c2, "Overscan Y:", s2, None).changed();
    });
    two_columns(ui, |c1, c2| {
        let s1 = underscan_slider(&mut video.underscan_x, 0.0005);
        let s2 = underscan_slider(&mut video.underscan_y, 0.001);
        changed |= slider_item(
            c1,
            "Underscan Stretch X:",
            s1,
            Some("Stretches the image raster horizontally inside the rendering surface without changing screen boundaries, cutting off excess edges."),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Underscan Stretch Y:",
            s2,
            Some("Stretches the image raster vertically inside the rendering surface without changing screen boundaries, cutting off excess edges."),
        )
        .changed();
    });
    changed
}

fn draw_aspect_scaling_section(ui: &mut egui::Ui, video: &mut VideoSettings) -> bool {
    let mut changed = false;
    sub_heading(ui, "Aspect & Scaling:");
    two_columns(ui, |c1, c2| {
        let s1 = percent_slider_range(&mut video.brightness, 0.0..=3.0, 3.0);
        let s2 = egui::Slider::new(&mut video.gamma, 0.2..=3.0)
            .step_by(0.01)
            .custom_formatter(|n, _| format!("{:.2}", n));
        changed |= slider_item(c1, "Brightness:", s1, None).changed();
        changed |= slider_item(c2, "Gamma:", s2, None).changed();
    });
    two_columns(ui, |c1, _| {
        let slider = egui::Slider::new(&mut video.horizontal_stretch, 0.5..=1.5)
            .step_by(0.001)
            .custom_formatter(|n, _| format!("{:.1}%", n * 100.0))
            .custom_parser(|s| parse_percent_threshold(s, 1.5));
        changed |= slider_item(c1, "Horizontal Stretch:", slider, None).changed();
    });
    changed |= draw_overscan_underscan_rows(ui, video);
    changed
}

fn draw_border_cutoff_section(ui: &mut egui::Ui, video: &mut VideoSettings) -> bool {
    let mut changed = false;
    sub_heading(ui, "Border Cut-off (Pillowing Mask):");
    two_columns(ui, |c1, c2| {
        changed |= slider_item(
            c1,
            "Top Cut-off:",
            border_crop_slider(&mut video.border_crop_top),
            None,
        )
        .changed();
        changed |= slider_item(
            c2,
            "Bottom Cut-off:",
            border_crop_slider(&mut video.border_crop_bottom),
            None,
        )
        .changed();
    });
    two_columns(ui, |c1, c2| {
        changed |= slider_item(
            c1,
            "Left Cut-off:",
            border_crop_slider(&mut video.border_crop_left),
            None,
        )
        .changed();
        changed |= slider_item(
            c2,
            "Right Cut-off:",
            border_crop_slider(&mut video.border_crop_right),
            None,
        )
        .changed();
    });
    changed
}

fn draw_geometry_deinterlace_group(ui: &mut egui::Ui, video: &mut VideoSettings) -> bool {
    let mut changed = false;
    technical_group(ui, "Geometry, Cropping & Deinterlace:", |ui| {
        ui.horizontal_wrapped(|ui| {
            changed |= ui
                .checkbox(&mut video.deinterlace_filter_enabled, "Deinterlace Filter")
                .changed();
            if video.deinterlace_filter_enabled {
                changed |= draw_deinterlace_mode_combo(ui, &mut video.deinterlace_mode);
            }
        });
        changed |= draw_deinterlace_params(ui, video);
        technical_separator(ui);
        changed |= draw_aspect_scaling_section(ui, video);
        technical_separator(ui);
        changed |= draw_border_cutoff_section(ui, video);
    });
    changed
}

fn draw_bezel_aux_toggles(ui: &mut egui::Ui, video: &mut VideoSettings) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        changed |= c1
            .checkbox(&mut video.crt_glass_enabled, "Glossy Screen Glass Effect")
            .on_hover_text(
                "Simulates a photorealistic curved CRT glass patina, refractions, and reflections reacting to screen light (requires CRT shader).",
            )
            .changed();
        changed |= c2
            .checkbox(&mut video.retro_software_mouse, "Retro Software Mouse Pointer")
            .on_hover_text(
                "Renders a vintage pixelated software mouse cursor directly inside the CRT video feed with scanlines and glass effects while hovering the screen.\nThe real hardware cursor is automatically restored outside the CRT surface or when the foreground dictionary popup is active.",
            )
            .changed();
    });
    two_columns(ui, |c1, c2| {
        changed |= c1
            .checkbox(&mut video.use_magenta_background, "Magenta Background")
            .on_hover_text("Uses a magenta background around the video stream instead of black.")
            .changed();
        if c2
            .checkbox(&mut video.realistic_light_switch, "Realistic Light Switch")
            .on_hover_text(
                "Plays an audible mechanical switch clack when toggling room lights (K) and simulates overhead ceiling tube flickering when turning lights back on.",
            )
            .changed()
        {
            if !video.realistic_light_switch {
                video.light_switch_flicker_start = None;
            }
            changed = true;
        }
    });
    changed
}

fn draw_bezel_main_toggles(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        changed |= c1
            .checkbox(&mut state.video.retro_pc_frame, "Retro PC Monitor Frame")
            .on_hover_text(
                "Displays a vintage NEC PC-98 CRT monitor casing in empty areas around the screen (requires CRT shader).",
            )
            .changed();
        if c2
            .checkbox(&mut state.video.lights_off_night_mode, "Lights Off Night Mode (K)")
            .on_hover_text(
                "Simulates turning off room lights: darkens CRT bezels, enhances ambient glow reflections, and disables ceiling/camera flash reflections (press 'K').",
            )
            .changed()
        {
            state.on_lights_off_night_mode_changed();
            changed = true;
        }
    });
    changed |= draw_bezel_aux_toggles(ui, &mut state.video);
    changed
}

fn draw_bezel_night_lighting_section(ui: &mut egui::Ui, video: &mut VideoSettings) -> bool {
    if !video.retro_pc_frame && !video.lights_off_night_mode {
        return false;
    }
    let mut changed = false;
    technical_separator(ui);
    sub_heading(ui, "Bezel & Night Mode Lighting:");
    if video.retro_pc_frame {
        two_columns(ui, |c1, c2| {
            changed |= slider_item(
                c1,
                "Bezel Ambient Glow:",
                off_percent_slider(&mut video.retro_pc_ambient_glow),
                Some("Controls the intensity of the real-time diffuse halo glow reflecting from the active video feed onto the deep inner bezel sides (0% = Off)."),
            )
            .changed();
            c2.horizontal(|ui| {
                changed |= ui
                    .checkbox(&mut video.retro_pc_frame_dark_mode, "Dark Room Bezel")
                    .on_hover_text(
                        "Tones down bezel brightness as if room lights are turned off (automatically enabled during Lights Off Night Mode).",
                    )
                    .changed();
            });
        });
    }
    if video.lights_off_night_mode {
        two_columns(ui, |c1, _| {
            changed |= slider_item(
                c1,
                "Night Halo Glow:",
                off_percent_slider(&mut video.night_mode_glow_intensity),
                Some("Extra ambient halo glow intensity when Lights Off Night Mode is active (0% = Off)."),
            )
            .changed();
        });
    }
    changed
}

fn draw_crt_glass_reflection_toggles(ui: &mut egui::Ui, video: &mut VideoSettings) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        c1.horizontal(|ui| {
            changed |= ui
                .checkbox(&mut video.crt_glass_ceiling_light_enabled, "Ceiling Light Reflections")
                .on_hover_text(
                    "Simulates overhead twin-tube fluorescent office light reflections on the glass surface.",
                )
                .changed();
        });
        c2.horizontal(|ui| {
            changed |= ui
                .checkbox(&mut video.crt_glass_photographer_enabled, "Photographer Reflection")
                .on_hover_text(
                    "Simulates an anonymous, diffuse dark silhouette reflection of a person taking a photo with a smartphone.",
                )
                .changed();
        });
    });
    two_columns(ui, |c1, c2| {
        c1.horizontal(|ui| {
            changed |= ui
                .checkbox(&mut video.crt_glass_flash_enabled, "Camera Flash Reflection")
                .on_hover_text(
                    "Simulates a warm diffuse camera flash reflection on the lower-right area of the screen.",
                )
                .changed();
        });
        if video.crt_glass_photographer_enabled {
            let slider = percent_slider(&mut video.crt_glass_photographer_intensity, 0.0..=1.0);
            changed |= slider_item(c2, "Photographer Int.:", slider, None).changed();
        }
    });
    changed
}

fn draw_crt_glass_intensity_row(ui: &mut egui::Ui, video: &mut VideoSettings) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        let s1 = percent_slider(&mut video.crt_glass_intensity, 0.0..=1.0);
        let s2 = percent_slider(&mut video.crt_glass_glossiness, 0.0..=1.0);
        changed |= slider_item(
            c1,
            "Glass Intensity:",
            s1,
            Some("Controls the intensity of the glass patina, refractions, and reflections."),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Glass Glossiness:",
            s2,
            Some("Controls specular sharpness and surface glossiness of the glass patina."),
        )
        .changed();
    });
    changed
}

fn draw_crt_glass_section(ui: &mut egui::Ui, video: &mut VideoSettings) -> bool {
    if !video.crt_glass_enabled {
        return false;
    }
    technical_separator(ui);
    sub_heading(ui, "CRT Glass & Reflections:");
    let mut changed = draw_crt_glass_intensity_row(ui, video);
    ui.add_space(2.0);
    changed |= draw_crt_glass_reflection_toggles(ui, video);
    if video.crt_glass_flash_enabled {
        two_columns(ui, |c1, _| {
            let slider = percent_slider(&mut video.crt_glass_flash_intensity, 0.0..=1.0);
            changed |= slider_item(c1, "Flash Intensity:", slider, None).changed();
        });
    }
    if video.lights_off_night_mode {
        ui.label(
            egui::RichText::new(
                "🌙 Ceiling & camera reflections are suspended by Lights Off Night Mode.",
            )
            .weak()
            .small(),
        );
    }
    changed
}

fn draw_bezel_glass_group(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    technical_group(ui, "Monitor Bezel, Glass & Ambient Effects:", |ui| {
        changed |= draw_bezel_main_toggles(ui, state);
        changed |= draw_bezel_night_lighting_section(ui, &mut state.video);
        changed |= draw_crt_glass_section(ui, &mut state.video);
    });
    changed
}

pub fn draw_geometry_bezel_tab(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = draw_geometry_deinterlace_group(ui, &mut state.video);
    ui.add_space(4.0);
    changed |= draw_bezel_glass_group(ui, state);
    if changed {
        config::save_config(state);
    }
    changed
}

// --- Special FX Tab ---

fn draw_mini_level_bar(ui: &mut egui::Ui, spec: &MeterSpec, value: f32) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.label(
            egui::RichText::new(spec.label)
                .monospace()
                .size(10.0)
                .color(egui::Color32::from_rgb(165, 165, 165)),
        );
        let (rect, _) = ui.allocate_exact_size(egui::vec2(78.0, 10.0), egui::Sense::hover());
        ui.painter().rect_filled(
            rect,
            egui::Rounding::ZERO,
            egui::Color32::from_rgb(15, 15, 15),
        );
        let frac = (value / 1.5).clamp(0.0, 1.0);
        if frac > 0.002 {
            let mut fill_rect = rect;
            fill_rect.set_width(rect.width() * frac);
            ui.painter()
                .rect_filled(fill_rect, egui::Rounding::ZERO, spec.fill_color);
        }
        ui.painter().rect_stroke(
            rect,
            egui::Rounding::ZERO,
            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(58, 58, 58)),
        );
    });
}

fn draw_audio_reactive_preset_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut ar_changed = false;
    ui.add_space(8.0);
    draw_field_label(ui, "Preset:");
    let is_modified = state
        .audio_reactive
        .presets
        .get(&state.audio_reactive.active_preset)
        != Some(&state.audio_reactive.current);
    let combo_label = if is_modified {
        format!("{} *", state.audio_reactive.active_preset)
    } else {
        state.audio_reactive.active_preset.clone()
    };
    let preset_names: Vec<String> = state.audio_reactive.presets.keys().cloned().collect();
    let mut selected_preset = state.audio_reactive.active_preset.clone();
    egui::ComboBox::from_id_source("audio_reactive_preset_combo")
        .width(195.0)
        .selected_text(combo_label)
        .show_ui(ui, |ui| {
            for name in &preset_names {
                if !ui
                    .selectable_value(&mut selected_preset, name.clone(), name)
                    .clicked()
                {
                    continue;
                }
                if let Some(p) = state.audio_reactive.presets.get(name).cloned() {
                    state.audio_reactive.active_preset = name.clone();
                    state.audio_reactive.current = p;
                    ar_changed = true;
                }
            }
        });
    ar_changed
}

fn draw_audio_reactive_reset_button(
    ui: &mut egui::Ui,
    state: &mut AppState,
    is_builtin: bool,
) -> bool {
    let tip = if is_builtin {
        "Reset this built-in preset to its factory defaults"
    } else {
        "Revert unsaved changes back to the stored preset"
    };
    if !ui.button("Reset").on_hover_text(tip).clicked() {
        return false;
    }
    let active_name = state.audio_reactive.active_preset.clone();
    if let Some(factory) = AudioReactiveConfig::builtin_preset(&active_name) {
        state
            .audio_reactive
            .presets
            .insert(active_name.clone(), factory.clone());
        state.audio_reactive.current = factory;
        state.info(format!(
            "Reset preset '{}' to factory defaults.",
            active_name
        ));
        return true;
    }
    if let Some(saved) = state.audio_reactive.presets.get(&active_name).cloned() {
        state.audio_reactive.current = saved;
        return true;
    }
    false
}

fn draw_audio_reactive_delete_button(
    ui: &mut egui::Ui,
    state: &mut AppState,
    is_builtin: bool,
) -> bool {
    let tip = if is_builtin {
        "Built-in presets cannot be deleted"
    } else {
        "Delete this custom preset"
    };
    if !ui
        .add_enabled(!is_builtin, egui::Button::new("Delete"))
        .on_hover_text(tip)
        .clicked()
    {
        return false;
    }
    let removed = state.audio_reactive.active_preset.clone();
    state.audio_reactive.presets.remove(&removed);
    state.audio_reactive.ensure_builtin_presets();
    let fallback = AUDIO_REACTIVE_DEFAULT_PRESET.to_string();
    state.audio_reactive.active_preset = fallback.clone();
    if let Some(p) = state.audio_reactive.presets.get(&fallback).cloned() {
        state.audio_reactive.current = p;
    }
    state.info(format!("Deleted custom preset '{}'.", removed));
    true
}

fn draw_audio_reactive_save_button(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    if !ui
        .button("Save")
        .on_hover_text("Overwrite the active preset with current slider values")
        .clicked()
    {
        return false;
    }
    let active_name = state.audio_reactive.active_preset.clone();
    state
        .audio_reactive
        .presets
        .insert(active_name.clone(), state.audio_reactive.current.clone());
    state.info(format!("Saved Audio-Reactive preset '{}'.", active_name));
    true
}

fn draw_audio_reactive_preset_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut ar_changed = false;
    ui.horizontal_wrapped(|ui| {
        if ui
            .checkbox(
                &mut state.audio_reactive.enabled,
                egui::RichText::new("Enable Audio-Reactive CRT Interference (J)")
                    .strong()
                    .color(egui::Color32::from_rgb(230, 230, 230)),
            )
            .on_hover_text(
                "Modulates the CRT electron beam, deflection coils, high-voltage flyback transformer, and RGB convergence in real time using game/video audio (press 'J' to toggle).",
            )
            .changed()
        {
            state
                .replay
                .audio
                .set_reactive_listening(state.audio_reactive.enabled);
            ar_changed = true;
        }
        ar_changed |= draw_audio_reactive_preset_combo(ui, state);
        ar_changed |= draw_audio_reactive_save_button(ui, state);
        let is_builtin = AudioReactiveConfig::is_builtin_preset(&state.audio_reactive.active_preset);
        ar_changed |= draw_audio_reactive_reset_button(ui, state, is_builtin);
        ar_changed |= draw_audio_reactive_delete_button(ui, state, is_builtin);
    });
    ar_changed
}

fn draw_audio_reactive_save_new_preset(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    ui.label(
        egui::RichText::new("Save New Preset:")
            .monospace()
            .size(11.0)
            .color(egui::Color32::from_rgb(150, 150, 150)),
    );
    let name_resp = ui.add_sized(
        [150.0, 20.0],
        egui::TextEdit::singleline(&mut state.audio_reactive_runtime.new_preset_name)
            .hint_text("Custom preset name..."),
    );
    let trimmed_name = state
        .audio_reactive_runtime
        .new_preset_name
        .trim()
        .to_string();
    let can_save_new = !trimmed_name.is_empty();
    let enter_pressed =
        can_save_new && name_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
    if !ui
        .add_enabled(can_save_new, egui::Button::new("Save As New"))
        .clicked()
        && !enter_pressed
    {
        return false;
    }
    state
        .audio_reactive
        .presets
        .insert(trimmed_name.clone(), state.audio_reactive.current.clone());
    state.audio_reactive.active_preset = trimmed_name.clone();
    state.audio_reactive_runtime.new_preset_name.clear();
    state.info(format!("Created Audio-Reactive preset '{}'.", trimmed_name));
    true
}

fn draw_audio_reactive_new_preset_and_meters(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut ar_changed = false;
    ui.add_space(2.0);
    ui.horizontal_wrapped(|ui| {
        ar_changed |= draw_audio_reactive_save_new_preset(ui, state);
        ui.separator();
        draw_mini_level_bar(ui, &METER_LOW, state.audio_reactive_runtime.low_env);
        draw_mini_level_bar(ui, &METER_MID, state.audio_reactive_runtime.mid_env);
        draw_mini_level_bar(ui, &METER_HIGH, state.audio_reactive_runtime.high_env);
        draw_mini_level_bar(
            ui,
            &METER_IMPULSE,
            state.audio_reactive_runtime.transient_env,
        );
    });
    ar_changed
}

fn draw_audio_reactive_mid_treble_row(ui: &mut egui::Ui, cur: &mut AudioReactiveParams) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        let s1 = mult_slider(&mut cur.mid_weight, 0.0..=2.5);
        let s2 = mult_slider(&mut cur.high_weight, 0.0..=2.5);
        changed |= slider_item(
            c1,
            "Mid Weight (180–2.4k):",
            s1,
            Some("Sensitivity to FM synth leads, guitars, and voices (drives Scanline Voice-Coil Wave)."),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Treble Weight (>2.4k):",
            s2,
            Some("Sensitivity to hi-hats, cymbals, sibilance, and sharp chiptune arpeggios (drives RGB Deconvergence and RF Sparks)."),
        )
        .changed();
    });
    changed
}

fn draw_audio_reactive_band_weights(ui: &mut egui::Ui, cur: &mut AudioReactiveParams) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        let s1 = egui::Slider::new(&mut cur.release_ms, 20.0..=500.0)
            .step_by(5.0)
            .suffix(" ms");
        let s2 = mult_slider(&mut cur.low_weight, 0.0..=2.5);
        changed |= slider_item(
            c1,
            "Envelope Release:",
            s1,
            Some("How smoothly the CRT recovers after a beat or explosion subsides."),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Bass Weight (<180Hz):",
            s2,
            Some("Sensitivity to bass drums, explosions, and low synth notes (drives Flyback Sag and Deflection Shake)."),
        )
        .changed();
    });
    changed |= draw_audio_reactive_mid_treble_row(ui, cur);
    changed
}

fn draw_audio_reactive_gate_attack_row(ui: &mut egui::Ui, cur: &mut AudioReactiveParams) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        let s1 = percent_slider(&mut cur.gate_threshold, 0.0..=0.25);
        let s2 = egui::Slider::new(&mut cur.attack_ms, 1.0..=50.0)
            .step_by(0.5)
            .suffix(" ms");
        changed |= slider_item(
            c1,
            "Noise Gate:",
            s1,
            Some("Audio levels below this threshold are ignored so quiet dialogue or background hiss leaves the CRT rock-solid."),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Envelope Attack:",
            s2,
            Some("How quickly the CRT reacts to sudden audio peaks (lower = sharper transient snap)."),
        )
        .changed();
    });
    changed
}

fn draw_audio_reactive_envelope_section(ui: &mut egui::Ui, cur: &mut AudioReactiveParams) -> bool {
    let mut changed = false;
    sub_heading(ui, "Audio Envelope & Band Weights:");
    two_columns(ui, |c1, c2| {
        let s1 = percent_slider_range(&mut cur.master_intensity, 0.0..=2.0, 2.0);
        let s2 = mult_slider(&mut cur.input_gain, 0.1..=4.0);
        changed |= slider_item(
            c1,
            "Master Intensity:",
            s1,
            Some("Global strength multiplier for all audio-reactive CRT distortions."),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Input Gain:",
            s2,
            Some("Pre-amplifies incoming audio before band splitting and envelope detection."),
        )
        .changed();
    });
    changed |= draw_audio_reactive_gate_attack_row(ui, cur);
    changed |= draw_audio_reactive_band_weights(ui, cur);
    changed
}

fn draw_audio_reactive_effects_lower(ui: &mut egui::Ui, cur: &mut AudioReactiveParams) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        let s1 = percent_slider_range(&mut cur.scanline_wave, 0.0..=2.0, 2.0);
        let s2 = percent_slider_range(&mut cur.phosphor_surge, 0.0..=2.0, 2.0);
        changed |= slider_item(
            c1,
            "Scanline Voice-Coil Wave:",
            s1,
            Some("Modulates horizontal scanline phase like an oscilloscope trace driven by mid-frequency audio."),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Phosphor Overdrive Surge:",
            s2,
            Some("Surges beam current on loud beats, boosting halation bloom and phosphor highlight energy."),
        )
        .changed();
    });
    two_columns(ui, |c1, _| {
        let s1 = percent_slider_range(&mut cur.sync_tear, 0.0..=2.0, 2.0);
        changed |= slider_item(
            c1,
            "H-Sync Tear & RF Spark:",
            s1,
            Some("Triggers localized horizontal sync-loss tear bands and bright analog RF spark dots on sharp volume impulses."),
        )
        .changed();
    });
    changed
}

fn draw_audio_reactive_flyback_row(ui: &mut egui::Ui, cur: &mut AudioReactiveParams) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        let s1 = percent_slider_range(&mut cur.flyback_pump, 0.0..=2.0, 2.0);
        let s2 = percent_slider_range(&mut cur.rgb_deconvergence, 0.0..=2.0, 2.0);
        changed |= slider_item(
            c1,
            "Flyback Voltage Sag:",
            s1,
            Some("Simulates unregulated high-voltage anode sag on heavy bass hits: the raster momentarily inflates/pumps outward and corners flex."),
        )
        .changed();
        changed |= slider_item(
            c2,
            "RGB Deconvergence:",
            s2,
            Some("Splits the Red, Green, and Blue electron beams radially and horizontally on sharp treble and percussive transients."),
        )
        .changed();
    });
    changed
}

fn draw_audio_reactive_effects_section(ui: &mut egui::Ui, cur: &mut AudioReactiveParams) -> bool {
    let mut changed = false;
    sub_heading(ui, "CRT Magnetic & High-Voltage Interference Effects:");
    two_columns(ui, |c1, c2| {
        let s1 = percent_slider_range(&mut cur.deflection_shake, 0.0..=2.0, 2.0);
        let s2 = percent_slider_range(&mut cur.stereo_tug, 0.0..=2.0, 2.0);
        changed |= slider_item(
            c1,
            "Deflection Yoke Shake:",
            s1,
            Some("Underdamped harmonic spring shake and S-wave horizontal shear caused by speaker magnet fields tugging on the deflection yoke."),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Stereo Coil Tug (L/R):",
            s2,
            Some("Pulls the electron beam horizontally toward whichever stereo speaker channel is hitting harder."),
        )
        .changed();
    });
    changed |= draw_audio_reactive_flyback_row(ui, cur);
    changed |= draw_audio_reactive_effects_lower(ui, cur);
    changed
}

fn draw_audio_reactive_group(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut ar_changed = false;
    technical_group(ui, "Audio-Reactive CRT Interference:", |ui| {
        ar_changed |= draw_audio_reactive_preset_row(ui, state);
        ar_changed |= draw_audio_reactive_new_preset_and_meters(ui, state);
        technical_separator(ui);
        ar_changed |= draw_audio_reactive_envelope_section(ui, &mut state.audio_reactive.current);
        technical_separator(ui);
        ar_changed |= draw_audio_reactive_effects_section(ui, &mut state.audio_reactive.current);
    });
    ar_changed
}

fn draw_cathode_header(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        changed |= ui
            .checkbox(
                &mut state.cathode_interference.enabled,
                egui::RichText::new("Enable Cathode Glow & Interference")
                    .strong()
                    .color(egui::Color32::from_rgb(230, 230, 230)),
            )
            .on_hover_text(
                "Simulates CRT cathode ray flickering, electrical bloom, and subtle analog RF interference.",
            )
            .changed();
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("Save as Defaults").clicked() {
                state.cathode_interference_defaults = state.cathode_interference.clone();
                let current_profile_data = config::build_profile_from_state(state);
                state
                    .profiles
                    .insert(state.active_profile.clone(), current_profile_data);
                config::save_config(state);
                state.info("Saved current cathode settings as default");
                changed = true;
            }
            if ui.button("Reset Defaults").clicked() {
                state.cathode_interference = state.cathode_interference_defaults.clone();
                changed = true;
            }
        });
    });
    changed
}

fn draw_cathode_sliders_lower(
    ui: &mut egui::Ui,
    cathode: &mut CathodeInterferenceSettings,
) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        let s1 = percent_slider(&mut cathode.flicker_depth, 0.0..=1.0);
        let s2 = percent_slider(&mut cathode.interference, 0.0..=1.0);
        changed |= slider_item(
            c1,
            "Flicker Depth:",
            s1,
            Some("Depth of rolling AC power hum and high-frequency cathode phosphor flutter."),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Interference / Noise:",
            s2,
            Some("Analog RF static noise and intermittent horizontal scanline micro-glitches."),
        )
        .changed();
    });
    two_columns(ui, |c1, _| {
        let s1 = percent_slider(&mut cathode.lightbulb_effect, 0.0..=1.0);
        changed |= slider_item(
            c1,
            "Lightbulb Effect:",
            s1,
            Some("Pulsating lightbulb breathing that makes the brightness of bright areas and darkness of dark areas glow up and down."),
        )
        .changed();
    });
    changed
}

fn draw_cathode_randomization_row(
    ui: &mut egui::Ui,
    cathode: &mut CathodeInterferenceSettings,
) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        let s1 = percent_slider(&mut cathode.randomization, 0.0..=1.0);
        let s2 = percent_slider(&mut cathode.electricity_glow, 0.0..=1.0);
        changed |= slider_item(
            c1,
            "Randomization:",
            s1,
            Some("Unpredictability and jitteriness of flicker and micro-glitches."),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Electricity Glow:",
            s2,
            Some("Lightbulb/cathode bloom that selectively energizes highlights and dynamically modulates dark areas."),
        )
        .changed();
    });
    changed
}

fn draw_cathode_sliders(ui: &mut egui::Ui, cathode: &mut CathodeInterferenceSettings) -> bool {
    let mut changed = false;
    two_columns(ui, |c1, c2| {
        let s1 = percent_slider(&mut cathode.intensity, 0.0..=1.0);
        let s2 = mult_slider(&mut cathode.frequency, 0.1..=5.0);
        changed |= slider_item(
            c1,
            "Intensity:",
            s1,
            Some("Master intensity of cathode glow, flicker, and interference."),
        )
        .changed();
        changed |= slider_item(
            c2,
            "Frequency:",
            s2,
            Some("Speed of AC hum ripple, flicker rate, and glitch frequency."),
        )
        .changed();
    });
    changed |= draw_cathode_randomization_row(ui, cathode);
    changed |= draw_cathode_sliders_lower(ui, cathode);
    changed
}

fn draw_cathode_interference_group(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    technical_group(ui, "Cathode Glow & Interference:", |ui| {
        changed |= draw_cathode_header(ui, state);
        technical_separator(ui);
        changed |= draw_cathode_sliders(ui, &mut state.cathode_interference);
    });
    changed
}

pub fn draw_special_fx_tab(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let special_fx_meters_active = state.has_active_av_source()
        || state.hardware.live_audio_peak > 0.001
        || state.audio_reactive_runtime.has_active_energy(0.001);
    if special_fx_meters_active {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(16));
    }

    state.audio_reactive.ensure_builtin_presets();

    let ar_changed = draw_audio_reactive_group(ui, state);
    ui.add_space(4.0);
    let mut changed = draw_cathode_interference_group(ui, state);

    if ar_changed {
        config::save_global_hardware_config(state);
        changed = true;
    } else if changed {
        config::save_config(state);
    }

    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_parsers_handle_suffixes_and_thresholds() {
        assert_eq!(parse_percent_threshold("120%", 1.5), Some(1.2));
        assert_eq!(parse_percent_threshold("1.2", 1.5), Some(1.2));
        assert_eq!(parse_signed_percent("-10%", 0.2), Some(-0.1));
        assert_eq!(parse_signed_percent("-0.1", 0.2), Some(-0.1));
        assert!((parse_underscan_percent("110%").unwrap() - 0.1).abs() < 1e-12);
        assert_eq!(parse_underscan_percent("0.1"), Some(0.1));
        assert_eq!(parse_off_or_percent("Off"), Some(0.0));
        assert_eq!(parse_off_or_percent("50%"), Some(0.5));
        assert_eq!(parse_off_or_percent("0.5"), Some(0.5));
    }
}
