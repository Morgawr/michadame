use crate::app::AppState;
use crate::config::{
    CompressorConfig, GainConfig, NoiseGateConfig, VcExecutionProvider, VoiceChangerConfig,
    VoiceChangerPreset, VoiceModelId, VoiceModelKind, VALID_VC_CHUNK_MS,
    VOICE_CHANGER_DEFAULT_PRESET,
};
use crate::devices::voice_changer::model_sync::{
    delete_builtin_voice_model, query_vc_install_status, resolve_voice_changer_directory,
    VcInstallStatus, VcSyncTarget,
};
use crate::devices::voice_changer::VoiceChangerStatus;
use crate::ui::controls::{sub_heading, technical_group, technical_separator, two_columns};
use eframe::egui;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectedFilterTab {
    NoiseGate,
    Gain,
    VoiceChanger,
    Compressor,
}

#[derive(Clone, Copy)]
struct DbMeterReading {
    current_db: f32,
    peak_db: f32,
    clipping: bool,
}

#[derive(Default)]
struct VcModelActions {
    download_target: Option<VcSyncTarget>,
    delete_model: Option<VoiceModelId>,
}

struct FilterRowSpec {
    tab: SelectedFilterTab,
    label: &'static str,
    tooltip: Option<&'static str>,
}

struct MeterSegment {
    start_frac: f32,
    end_frac: f32,
    color: egui::Color32,
}

const DB_METER_GREEN_END: f32 = 40.0 / 60.0;
const DB_METER_ORANGE_END: f32 = 51.0 / 60.0;

const DB_METER_SEGMENTS: [MeterSegment; 3] = [
    MeterSegment {
        start_frac: 0.0,
        end_frac: DB_METER_GREEN_END,
        color: egui::Color32::from_rgb(46, 204, 113),
    },
    MeterSegment {
        start_frac: DB_METER_GREEN_END,
        end_frac: DB_METER_ORANGE_END,
        color: egui::Color32::from_rgb(243, 156, 18),
    },
    MeterSegment {
        start_frac: DB_METER_ORANGE_END,
        end_frac: 1.0,
        color: egui::Color32::from_rgb(231, 76, 60),
    },
];

fn mic_meters_need_repaint(state: &AppState) -> bool {
    let vc_active = state.mic.config.voice_changer.enabled && state.mic.active_stream.is_some();
    (state.mic.config.enabled && state.mic.active_stream.is_some())
        || state.mic.vc_sync_in_progress
        || vc_active
        || state.hardware.live_mic_peak > 0.001
        || state.has_active_av_source()
        || state.hardware.live_audio_peak > 0.001
}

fn ordered_vc_preset_names(vc: &VoiceChangerConfig) -> Vec<String> {
    let builtins = VoiceChangerPreset::builtin_preset_list()
        .into_iter()
        .filter_map(|(name, _)| vc.presets.contains_key(name).then(|| name.to_string()));
    let custom = vc
        .presets
        .keys()
        .filter(|key| !VoiceChangerPreset::is_builtin_preset(key))
        .cloned();
    builtins.chain(custom).collect()
}

fn format_db_readout(reading: DbMeterReading) -> String {
    let level_display = if reading.current_db < -70.0 {
        "-inf dB".to_string()
    } else {
        format!("{:.1} dB", reading.current_db)
    };
    let peak_display = if reading.peak_db < -70.0 {
        "-inf".to_string()
    } else {
        format!("{:.1}", reading.peak_db)
    };
    format!("{level_display} (Peak: {peak_display})")
}

fn mono_label(text: &str) -> egui::RichText {
    egui::RichText::new(text)
        .monospace()
        .size(11.0)
        .color(egui::Color32::from_rgb(170, 170, 170))
}

fn draw_mono_slider_row(ui: &mut egui::Ui, label: &str, slider: egui::Slider<'_>) -> bool {
    ui.horizontal(|ui| {
        ui.label(mono_label(label));
        ui.add(slider).changed()
    })
    .inner
}

pub fn draw_mic_tab(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    if mic_meters_need_repaint(state) {
        ui.ctx().request_repaint_after(Duration::from_millis(16));
    }
    technical_group(ui, "Microphone & Voice Filters:", |ui| {
        changed |= draw_mic_header_row(ui, state);
        ui.add_space(4.0);
        changed |= draw_mic_volume_and_meter_row(ui, state);
        changed |= draw_mic_filters_section(ui, state);
    });
    changed
}

fn draw_mic_header_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        changed |= draw_mic_enable_checkbox(ui, state);
        ui.add_space(6.0);
        changed |= draw_mic_device_combo(ui, state);
        ui.add_space(6.0);
        changed |= draw_mic_monitor_checkbox(ui, state);
        draw_mic_status_indicator(ui, state);
    });
    changed
}

fn draw_mic_enable_checkbox(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut mic_enabled = state.mic.config.enabled;
    let resp = ui
        .checkbox(&mut mic_enabled, "Enable Microphone")
        .on_hover_text(
            "Enables microphone audio input capture and recording into the replay buffer.",
        );
    if !resp.changed() {
        return false;
    }
    state.mic.config.enabled = mic_enabled;
    if mic_enabled && state.mic.config.device_name.is_none() {
        state.mic.config.device_name = state
            .hardware
            .audio_sources
            .first()
            .map(|(_, name)| name.clone());
    }
    crate::config::save_config(state);
    crate::config::save_global_hardware_config(state);
    state.sync_mic_stream();
    true
}

fn draw_mic_device_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    ui.label(mono_label("Mic Input:"));
    let selected_mic_desc = state
        .hardware
        .audio_sources
        .iter()
        .find(|(_, name)| Some(name) == state.mic.config.device_name.as_ref())
        .map(|(desc, _)| desc.clone())
        .unwrap_or_else(|| "Select a Microphone".to_string());

    let mut combo_changed = false;
    egui::ComboBox::from_id_source("mic_device_selector")
        .selected_text(selected_mic_desc)
        .width(230.0)
        .show_ui(ui, |ui| {
            for (desc, name) in &state.hardware.audio_sources {
                combo_changed |= ui
                    .selectable_value(&mut state.mic.config.device_name, Some(name.clone()), desc)
                    .changed();
            }
        });
    if combo_changed {
        crate::config::save_config(state);
        crate::config::save_global_hardware_config(state);
        state.sync_mic_stream();
    }
    combo_changed
}

fn draw_mic_monitor_checkbox(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut monitor = state.mic.config.monitor;
    if ui
        .checkbox(&mut monitor, "Monitor")
        .on_hover_text("Live listen to the microphone")
        .changed()
    {
        state.mic.config.monitor = monitor;
        sync_mic_config_to_stream(state);
        crate::config::save_global_hardware_config(state);
        return true;
    }
    false
}

fn draw_mic_status_indicator(ui: &mut egui::Ui, state: &AppState) {
    let is_stream_active = state.mic.active_stream.is_some();
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let (text, color, strong) = if is_stream_active {
            ("● Mic Active", egui::Color32::from_rgb(46, 204, 113), true)
        } else if state.mic.config.enabled {
            (
                "○ Mic Connecting...",
                egui::Color32::from_rgb(241, 196, 15),
                false,
            )
        } else {
            (
                "○ Mic Disabled",
                egui::Color32::from_rgb(149, 165, 166),
                false,
            )
        };
        let mut rich = egui::RichText::new(text)
            .color(color)
            .monospace()
            .size(11.0);
        if strong {
            rich = rich.strong();
        }
        ui.label(rich);
    });
}

fn draw_mic_volume_and_meter_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    two_columns(ui, |col1, col2| {
        col1.horizontal(|ui| {
            ui.label(mono_label("Volume:"));
            let mut vol_percent = (state.mic.config.volume * 100.0).round();
            let slider = egui::Slider::new(&mut vol_percent, 0.0..=150.0)
                .custom_formatter(|val, _| format!("{:.0}%", val));
            if ui.add(slider).changed() {
                state.mic.config.volume = (vol_percent / 100.0).clamp(0.0, 2.0);
                sync_mic_config_to_stream(state);
                crate::config::save_global_hardware_config(state);
                changed = true;
            }
        });

        let current_db = f32::from_bits(state.mic.current_level_db.load(Ordering::Relaxed));
        let peak_db = f32::from_bits(state.mic.peak_level_db.load(Ordering::Relaxed));
        let clipping = state.mic.is_clipping.load(Ordering::Relaxed) || current_db >= 0.0;
        draw_db_meter(
            col2,
            DbMeterReading {
                current_db,
                peak_db,
                clipping,
            },
        );
    });
    changed
}

fn draw_mic_filters_section(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let show_voice_changer = state.steam_deck.is_none();
    technical_separator(ui);
    let heading = if show_voice_changer {
        "Audio Filters (In Order: Gate -> Gain -> Voice Changer -> Compressor):"
    } else {
        "Audio Filters (In Order: Gate -> Gain -> Compressor):"
    };
    sub_heading(ui, heading);

    let filter_tab_id = ui.id().with("selected_mic_filter_tab");
    let mut selected_tab = ui.data_mut(|d| {
        d.get_temp::<SelectedFilterTab>(filter_tab_id)
            .unwrap_or(SelectedFilterTab::NoiseGate)
    });
    if !show_voice_changer && selected_tab == SelectedFilterTab::VoiceChanger {
        selected_tab = SelectedFilterTab::NoiseGate;
    }

    let mut changed = false;
    ui.horizontal(|ui| {
        changed |= draw_filter_list_sidebar(ui, state, &mut selected_tab);
        ui.separator();
        ui.vertical(|ui| {
            changed |= draw_selected_filter_panel(ui, state, selected_tab);
        });
    });

    ui.data_mut(|d| d.insert_temp(filter_tab_id, selected_tab));
    changed
}

fn filter_enabled_mut(state: &mut AppState, tab: SelectedFilterTab) -> &mut bool {
    match tab {
        SelectedFilterTab::NoiseGate => &mut state.mic.config.noise_gate.enabled,
        SelectedFilterTab::Gain => &mut state.mic.config.gain.enabled,
        SelectedFilterTab::VoiceChanger => &mut state.mic.config.voice_changer.enabled,
        SelectedFilterTab::Compressor => &mut state.mic.config.compressor.enabled,
    }
}

const FILTER_ROW_SPECS: [FilterRowSpec; 4] = [
    FilterRowSpec {
        tab: SelectedFilterTab::NoiseGate,
        label: "Noise Gate",
        tooltip: None,
    },
    FilterRowSpec {
        tab: SelectedFilterTab::Gain,
        label: "Gain",
        tooltip: None,
    },
    FilterRowSpec {
        tab: SelectedFilterTab::VoiceChanger,
        label: "Voice Changer",
        tooltip: Some("Enable real-time neural RVC v2 voice conversion in the mic chain"),
    },
    FilterRowSpec {
        tab: SelectedFilterTab::Compressor,
        label: "Compressor",
        tooltip: None,
    },
];

fn draw_filter_list_sidebar(
    ui: &mut egui::Ui,
    state: &mut AppState,
    selected_tab: &mut SelectedFilterTab,
) -> bool {
    let show_voice_changer = state.steam_deck.is_none();
    let mut toggled = false;
    ui.vertical(|ui| {
        ui.set_width(170.0);
        for (idx, spec) in FILTER_ROW_SPECS
            .into_iter()
            .filter(|s| show_voice_changer || s.tab != SelectedFilterTab::VoiceChanger)
            .enumerate()
        {
            if idx > 0 {
                ui.add_space(2.0);
            }
            let enabled = filter_enabled_mut(state, spec.tab);
            toggled |= draw_filter_list_item(ui, enabled, selected_tab, spec);
        }
    });
    if toggled {
        sync_mic_config_to_stream(state);
        crate::config::save_global_hardware_config(state);
    }
    toggled
}

fn draw_filter_list_item(
    ui: &mut egui::Ui,
    enabled: &mut bool,
    selected_tab: &mut SelectedFilterTab,
    spec: FilterRowSpec,
) -> bool {
    let mut toggled = false;
    ui.horizontal(|ui| {
        let mut check_resp = ui.checkbox(enabled, "");
        if let Some(tip) = spec.tooltip {
            check_resp = check_resp.on_hover_text(tip);
        }
        toggled = check_resp.changed();

        let is_active = *selected_tab == spec.tab;
        let text = egui::RichText::new(spec.label).monospace().size(11.0);
        let btn = egui::Button::new(if is_active {
            text.strong().color(egui::Color32::WHITE)
        } else {
            text.color(egui::Color32::from_rgb(170, 170, 170))
        })
        .fill(if is_active {
            egui::Color32::from_rgb(33, 97, 159)
        } else {
            egui::Color32::from_rgb(34, 34, 34)
        });
        if ui.add(btn).clicked() {
            *selected_tab = spec.tab;
        }
    });
    toggled
}

fn draw_selected_filter_panel(
    ui: &mut egui::Ui,
    state: &mut AppState,
    selected_tab: SelectedFilterTab,
) -> bool {
    let slider_changed = match selected_tab {
        SelectedFilterTab::NoiseGate => draw_noise_gate_panel(ui, &mut state.mic.config.noise_gate),
        SelectedFilterTab::Gain => draw_gain_panel(ui, &mut state.mic.config.gain),
        SelectedFilterTab::VoiceChanger => {
            let mut changed = false;
            draw_voice_changer_panel(ui, state, &mut changed);
            changed
        }
        SelectedFilterTab::Compressor => {
            draw_compressor_panel(ui, &mut state.mic.config.compressor)
        }
    };
    if slider_changed {
        sync_mic_config_to_stream(state);
        crate::config::save_global_hardware_config(state);
    }
    slider_changed
}

fn db_slider<'a>(value: &'a mut f32, range: std::ops::RangeInclusive<f32>) -> egui::Slider<'a> {
    egui::Slider::new(value, range)
        .suffix(" dB")
        .custom_formatter(|v, _| format!("{:.2} dB", v))
}

fn ms_slider<'a>(value: &'a mut f32, range: std::ops::RangeInclusive<f32>) -> egui::Slider<'a> {
    egui::Slider::new(value, range)
        .suffix(" ms")
        .custom_formatter(|v, _| format!("{:.0} ms", v))
}

fn draw_noise_gate_panel(ui: &mut egui::Ui, gate: &mut NoiseGateConfig) -> bool {
    let mut changed = draw_mono_slider_row(
        ui,
        "Close Threshold:",
        db_slider(&mut gate.close_threshold_db, -96.0..=0.0),
    );
    ui.add_space(2.0);
    changed |= draw_mono_slider_row(
        ui,
        "Open Threshold: ",
        db_slider(&mut gate.open_threshold_db, -96.0..=0.0),
    );
    ui.add_space(2.0);
    changed |= draw_mono_slider_row(
        ui,
        "Attack Time:    ",
        ms_slider(&mut gate.attack_time_ms, 0.0..=500.0),
    );
    ui.add_space(2.0);
    changed |= draw_mono_slider_row(
        ui,
        "Hold Time:      ",
        ms_slider(&mut gate.hold_time_ms, 0.0..=2000.0),
    );
    ui.add_space(2.0);
    changed |= draw_mono_slider_row(
        ui,
        "Release Time:   ",
        ms_slider(&mut gate.release_time_ms, 0.0..=1000.0),
    );
    changed
}

fn draw_gain_panel(ui: &mut egui::Ui, gain: &mut GainConfig) -> bool {
    draw_mono_slider_row(ui, "Gain:", db_slider(&mut gain.gain_db, -30.0..=30.0))
}

fn draw_compressor_panel(ui: &mut egui::Ui, comp: &mut CompressorConfig) -> bool {
    let mut changed = draw_mono_slider_row(
        ui,
        "Ratio:      ",
        egui::Slider::new(&mut comp.ratio, 1.0..=32.0)
            .custom_formatter(|v, _| format!("{:.2}:1", v)),
    );
    ui.add_space(2.0);
    changed |= draw_mono_slider_row(
        ui,
        "Threshold:  ",
        db_slider(&mut comp.threshold_db, -60.0..=0.0),
    );
    ui.add_space(2.0);
    changed |= draw_mono_slider_row(
        ui,
        "Attack:     ",
        ms_slider(&mut comp.attack_time_ms, 1.0..=500.0),
    );
    ui.add_space(2.0);
    changed |= draw_mono_slider_row(
        ui,
        "Release:    ",
        ms_slider(&mut comp.release_time_ms, 1.0..=1000.0),
    );
    ui.add_space(2.0);
    changed |= draw_mono_slider_row(
        ui,
        "Output Gain:",
        db_slider(&mut comp.output_gain_db, -32.0..=32.0),
    );
    changed
}

fn sync_mic_config_to_stream(state: &AppState) {
    if let Some(stream) = &state.mic.active_stream {
        if let Ok(mut w) = stream.config.write() {
            *w = state.mic.config.clone();
        }
    }
}

fn draw_voice_changer_panel(ui: &mut egui::Ui, state: &mut AppState, slider_changed: &mut bool) {
    state.mic.config.voice_changer.ensure_builtin_presets();
    let vc_dir = resolve_voice_changer_directory();
    let install_status = query_vc_install_status(&vc_dir);
    let mut toast_info: Option<String> = None;

    *slider_changed |= draw_vc_preset_bar(ui, state, &mut toast_info);
    draw_vc_sync_banner(ui, state);
    ui.add_space(4.0);
    *slider_changed |= draw_vc_source_and_device_row(ui, state);
    ui.add_space(3.0);

    let mut actions = VcModelActions::default();
    *slider_changed |= draw_vc_model_section(ui, state, &install_status, &mut actions);
    apply_vc_model_actions(ui, state, actions, &vc_dir);
    if let Some(msg) = toast_info {
        state.info(msg);
    }

    ui.add_space(4.0);
    technical_separator(ui);
    *slider_changed |= draw_vc_sliders(ui, &mut state.mic.config.voice_changer.current);
    ui.add_space(4.0);
    draw_vc_telemetry_footer(ui, state);
}

fn draw_vc_preset_bar(
    ui: &mut egui::Ui,
    state: &mut AppState,
    toast_info: &mut Option<String>,
) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        ui.label(
            egui::RichText::new("Voice Preset:")
                .monospace()
                .size(11.0)
                .strong()
                .color(egui::Color32::from_rgb(224, 224, 224)),
        );
        changed |= draw_vc_preset_combo(ui, state, toast_info);
        changed |= draw_vc_preset_save_controls(ui, state, toast_info);
        changed |= draw_vc_preset_reset_button(ui, state, toast_info);
        changed |= draw_vc_preset_delete_button(ui, state, toast_info);
    });
    changed
}

fn draw_vc_preset_combo(
    ui: &mut egui::Ui,
    state: &mut AppState,
    toast_info: &mut Option<String>,
) -> bool {
    let vc = &state.mic.config.voice_changer;
    let is_modified = vc
        .presets
        .get(&vc.active_preset)
        .is_none_or(|saved| *saved != vc.current);
    let combo_label = if is_modified {
        format!("{} *", vc.active_preset)
    } else {
        vc.active_preset.clone()
    };
    let preset_names = ordered_vc_preset_names(vc);
    let mut selected_preset = vc.active_preset.clone();
    let mut changed = false;

    egui::ComboBox::from_id_source("vc_global_preset_selector")
        .width(215.0)
        .selected_text(combo_label)
        .show_ui(ui, |ui| {
            for name in &preset_names {
                if ui
                    .selectable_value(&mut selected_preset, name.clone(), name)
                    .clicked()
                    && state.mic.config.voice_changer.apply_preset(name)
                {
                    *toast_info = Some(format!("Loaded global voice preset '{name}'"));
                    changed = true;
                }
            }
        });
    changed
}

fn draw_vc_preset_save_controls(
    ui: &mut egui::Ui,
    state: &mut AppState,
    toast_info: &mut Option<String>,
) -> bool {
    let name_resp = ui.add(
        egui::TextEdit::singleline(&mut state.mic.new_vc_preset_name)
            .hint_text("New preset name (optional)")
            .desired_width(145.0),
    );
    let trimmed_new = state.mic.new_vc_preset_name.trim().to_string();
    let enter_pressed = !trimmed_new.is_empty()
        && name_resp.lost_focus()
        && ui.input(|i| i.key_pressed(egui::Key::Enter));
    let save_hover = if trimmed_new.is_empty() {
        "Overwrite the selected global voice preset with current slider & model settings"
    } else {
        "Save current voice model and sliders as a new global preset"
    };
    if !ui.button("Save Preset").on_hover_text(save_hover).clicked() && !enter_pressed {
        return false;
    }
    commit_vc_preset_save(state, &trimmed_new, toast_info);
    true
}

fn commit_vc_preset_save(state: &mut AppState, trimmed_new: &str, toast_info: &mut Option<String>) {
    let vc = &mut state.mic.config.voice_changer;
    let target_name = if trimmed_new.is_empty() {
        vc.active_preset.clone()
    } else {
        trimmed_new.to_string()
    };
    let clean = vc.current.sanitized();
    vc.current = clean.clone();
    vc.presets.insert(target_name.clone(), clean);
    vc.active_preset = target_name.clone();
    if trimmed_new.is_empty() {
        *toast_info = Some(format!("Saved global voice preset '{target_name}'"));
    } else {
        state.mic.new_vc_preset_name.clear();
        *toast_info = Some(format!("Created global voice preset '{target_name}'"));
    }
}

fn draw_vc_preset_reset_button(
    ui: &mut egui::Ui,
    state: &mut AppState,
    toast_info: &mut Option<String>,
) -> bool {
    let active_name = state.mic.config.voice_changer.active_preset.clone();
    let is_builtin = VoiceChangerPreset::is_builtin_preset(&active_name);
    let tip = if is_builtin {
        "Reset this built-in voice preset to factory defaults"
    } else {
        "Revert unsaved slider edits back to the saved preset"
    };
    if !ui.button("Reset").on_hover_text(tip).clicked() {
        return false;
    }
    let vc = &mut state.mic.config.voice_changer;
    if let Some(factory) = VoiceChangerPreset::builtin_preset(&active_name) {
        vc.presets.insert(active_name.clone(), factory.clone());
        vc.current = factory;
        *toast_info = Some(format!(
            "Reset voice preset '{active_name}' to factory defaults"
        ));
        return true;
    }
    if let Some(saved) = vc.presets.get(&active_name).cloned() {
        vc.current = saved;
        return true;
    }
    false
}

fn draw_vc_preset_delete_button(
    ui: &mut egui::Ui,
    state: &mut AppState,
    toast_info: &mut Option<String>,
) -> bool {
    let active_name = state.mic.config.voice_changer.active_preset.clone();
    let is_builtin = VoiceChangerPreset::is_builtin_preset(&active_name);
    let tip = if is_builtin {
        "Built-in presets cannot be deleted (use Save Preset to override or Reset to restore)"
    } else {
        "Delete this custom global voice preset"
    };
    if !ui
        .add_enabled(!is_builtin, egui::Button::new("Delete"))
        .on_hover_text(tip)
        .clicked()
    {
        return false;
    }
    let vc = &mut state.mic.config.voice_changer;
    vc.presets.remove(&active_name);
    vc.ensure_builtin_presets();
    vc.apply_preset(VOICE_CHANGER_DEFAULT_PRESET);
    *toast_info = Some(format!("Deleted voice preset '{active_name}'"));
    true
}

fn draw_vc_sync_banner(ui: &mut egui::Ui, state: &mut AppState) {
    if state.mic.vc_sync_in_progress {
        ui.add_space(4.0);
        let (msg, prog) = state
            .mic
            .vc_sync_progress
            .clone()
            .unwrap_or_else(|| ("Downloading...".to_string(), 0.0));
        ui.add(
            egui::ProgressBar::new(prog.clamp(0.0, 1.0))
                .text(msg)
                .animate(true),
        );
        return;
    }
    if let Some(err) = state.mic.vc_sync_error.clone() {
        ui.add_space(3.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new(format!("⚠ {err}"))
                    .monospace()
                    .size(10.5)
                    .color(egui::Color32::from_rgb(231, 76, 60)),
            );
            if ui.small_button("Dismiss").clicked() {
                state.mic.vc_sync_error = None;
            }
        });
    }
}

fn draw_vc_source_and_device_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        ui.label(mono_label("Source:      "));
        let kind = &mut state.mic.config.voice_changer.current.model_kind;
        if ui
            .selectable_value(kind, VoiceModelKind::BuiltIn, "Built-In Catalog")
            .clicked()
            || ui
                .selectable_value(kind, VoiceModelKind::CustomOnnx, "Custom (.onnx)")
                .clicked()
        {
            changed = true;
        }
        ui.add_space(8.0);
        ui.label(mono_label("Device:"));
        let ep = &mut state.mic.config.voice_changer.execution_provider;
        egui::ComboBox::from_id_source("vc_ep_selector")
            .width(190.0)
            .selected_text(ep.label())
            .show_ui(ui, |ui| {
                for cand in VcExecutionProvider::ALL {
                    changed |= ui.selectable_value(ep, cand, cand.label()).changed();
                }
            });
    });
    changed
}

fn draw_vc_model_section(
    ui: &mut egui::Ui,
    state: &mut AppState,
    install_status: &VcInstallStatus,
    actions: &mut VcModelActions,
) -> bool {
    match state.mic.config.voice_changer.current.model_kind {
        VoiceModelKind::BuiltIn => draw_vc_builtin_model_row(ui, state, install_status, actions),
        VoiceModelKind::CustomOnnx => {
            draw_vc_custom_onnx_row(ui, state, install_status.is_engine_ready(), actions)
        }
    }
}

fn draw_vc_builtin_model_row(
    ui: &mut egui::Ui,
    state: &mut AppState,
    install_status: &VcInstallStatus,
    actions: &mut VcModelActions,
) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        ui.label(mono_label("Voice Model: "));
        changed |= draw_vc_builtin_model_combo(ui, state, install_status);
        draw_vc_builtin_model_actions(ui, state, install_status, actions);
    });
    changed
}

fn draw_vc_builtin_model_combo(
    ui: &mut egui::Ui,
    state: &mut AppState,
    install_status: &VcInstallStatus,
) -> bool {
    let current_id = state.mic.config.voice_changer.current.builtin_model;
    let selected_label = if install_status.is_voice_installed(current_id) {
        format!("✓ {}", current_id.label())
    } else {
        format!("⬇ {}", current_id.label())
    };
    let mut changed = false;
    egui::ComboBox::from_id_source("vc_builtin_voice_selector")
        .width(265.0)
        .selected_text(selected_label)
        .show_ui(ui, |ui| {
            for cand in VoiceModelId::ALL {
                let tag = if install_status.is_voice_installed(cand) {
                    "✓"
                } else {
                    "⬇"
                };
                let resp = ui
                    .selectable_value(
                        &mut state.mic.config.voice_changer.current.builtin_model,
                        cand,
                        format!("{tag} {}", cand.label()),
                    )
                    .on_hover_text(cand.credit_notice());
                changed |= resp.changed();
            }
        });
    changed
}

fn draw_vc_builtin_model_actions(
    ui: &mut egui::Ui,
    state: &AppState,
    install_status: &VcInstallStatus,
    actions: &mut VcModelActions,
) {
    let updated_id = state.mic.config.voice_changer.current.builtin_model;
    let updated_installed = install_status.is_voice_installed(updated_id);
    let engine_ready = install_status.is_engine_ready();
    if !updated_installed || !engine_ready {
        draw_vc_builtin_download_button(ui, state, install_status, actions);
    } else {
        draw_vc_builtin_ready_actions(ui, state, updated_id, actions);
    }
}

fn draw_vc_builtin_download_button(
    ui: &mut egui::Ui,
    state: &AppState,
    install_status: &VcInstallStatus,
    actions: &mut VcModelActions,
) {
    let updated_id = state.mic.config.voice_changer.current.builtin_model;
    let updated_installed = install_status.is_voice_installed(updated_id);
    let engine_ready = install_status.is_engine_ready();
    let dl_label = if !engine_ready && !updated_installed {
        "⬇ Download Engine + Voice"
    } else if !engine_ready {
        "⬇ Download Base Engine"
    } else {
        "⬇ Download Voice (~105 MB)"
    };
    let target = if !updated_installed {
        VcSyncTarget::VoiceModel(updated_id)
    } else {
        VcSyncTarget::BaseEngine
    };
    if ui
        .add_enabled(
            !state.mic.vc_sync_in_progress,
            green_download_button(dl_label),
        )
        .on_hover_text(
            "Downloads verified ONNX model files into ~/.config/michadame/voice_changer/",
        )
        .clicked()
    {
        actions.download_target = Some(target);
    }
}

fn draw_vc_builtin_ready_actions(
    ui: &mut egui::Ui,
    state: &AppState,
    updated_id: VoiceModelId,
    actions: &mut VcModelActions,
) {
    ui.label(
        egui::RichText::new("● Ready")
            .monospace()
            .size(11.0)
            .color(egui::Color32::from_rgb(46, 204, 113)),
    )
    .on_hover_text(updated_id.credit_notice());

    if ui
        .add_enabled(
            !state.mic.vc_sync_in_progress,
            egui::Button::new(egui::RichText::new("Remove").size(10.5)),
        )
        .on_hover_text("Delete this downloaded voice file from local disk")
        .clicked()
    {
        actions.delete_model = Some(updated_id);
    }
}

fn green_download_button(label: &str) -> egui::Button<'_> {
    egui::Button::new(
        egui::RichText::new(label)
            .monospace()
            .size(11.0)
            .strong()
            .color(egui::Color32::WHITE),
    )
    .fill(egui::Color32::from_rgb(39, 134, 84))
}

fn draw_vc_custom_onnx_row(
    ui: &mut egui::Ui,
    state: &mut AppState,
    engine_ready: bool,
    actions: &mut VcModelActions,
) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        ui.label(mono_label("ONNX File:   "));
        draw_custom_onnx_filename(ui, &state.mic.config.voice_changer.current.custom_model_path);
        if ui.button("Browse .onnx...").clicked() {
            changed |= pick_custom_onnx_model(state);
        }
        if !engine_ready {
            let btn = green_download_button("⬇ Download Base Engine");
            if ui
                .add_enabled(!state.mic.vc_sync_in_progress, btn)
                .on_hover_text(
                    "Downloads ONNX Runtime + ContentVec + RMVPE required to run custom .onnx models",
                )
                .clicked()
            {
                actions.download_target = Some(VcSyncTarget::BaseEngine);
            }
        }
    });
    changed
}

fn draw_custom_onnx_filename(ui: &mut egui::Ui, raw_path: &str) {
    let cur_path = raw_path.trim();
    let display_name = if cur_path.is_empty() {
        "No .onnx file selected"
    } else {
        Path::new(cur_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(cur_path)
    };
    let tip = if cur_path.is_empty() {
        "Choose any RVC v2 .onnx generator model (40k or 48k, FP32 or FP16)"
    } else {
        cur_path
    };
    ui.label(
        egui::RichText::new(display_name)
            .monospace()
            .size(11.0)
            .color(egui::Color32::from_rgb(210, 210, 210)),
    )
    .on_hover_text(tip);
}

fn pick_custom_onnx_model(state: &mut AppState) -> bool {
    let Some(picked) = rfd::FileDialog::new()
        .add_filter("RVC ONNX Voice Model", &["onnx"])
        .pick_file()
    else {
        return false;
    };
    state.mic.config.voice_changer.current.custom_model_path = picked.to_string_lossy().to_string();
    true
}

fn apply_vc_model_actions(
    ui: &egui::Ui,
    state: &mut AppState,
    actions: VcModelActions,
    vc_dir: &Path,
) {
    if let Some(target) = actions.download_target {
        state.mic.start_vc_download(target, Some(ui.ctx().clone()));
    }
    if let Some(del_id) = actions.delete_model {
        match delete_builtin_voice_model(vc_dir, del_id) {
            Ok(()) => {
                state.mic.vc_telemetry.request_reload();
                state.info(format!(
                    "Removed downloaded model '{}'",
                    del_id.short_label()
                ));
            }
            Err(e) => state.error(e),
        }
    }
}

fn draw_vc_sliders(ui: &mut egui::Ui, preset: &mut VoiceChangerPreset) -> bool {
    let mut changed = draw_vc_pitch_row(ui, preset);
    ui.add_space(2.0);
    changed |= draw_vc_formant_protect_rows(ui, preset);
    ui.add_space(2.0);
    changed |= draw_vc_chunk_context_row(ui, preset);
    ui.add_space(2.0);
    changed |= draw_vc_silence_row(ui, preset);
    ui.add_space(2.0);
    changed |= draw_vc_output_mix_row(ui, preset);
    changed
}

fn draw_vc_pitch_row(ui: &mut egui::Ui, preset: &mut VoiceChangerPreset) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(mono_label("Pitch Shift: ")).on_hover_text(
            "Shifts fundamental vocal pitch in semitones (+12 st = Male -> Girl octave)",
        );
        changed |= ui
            .add(
                egui::Slider::new(&mut preset.pitch_shift_semitones, -24.0..=24.0)
                    .step_by(0.1)
                    .custom_formatter(|v, _| format!("{:+.1} st", v)),
            )
            .changed();
        for (lbl, st) in [("-12", -12.0f32), ("0", 0.0), ("+6", 6.0), ("+12", 12.0)] {
            if ui.small_button(lbl).clicked() {
                preset.pitch_shift_semitones = st;
                changed = true;
            }
        }
    });
    changed
}

fn draw_vc_formant_protect_rows(ui: &mut egui::Ui, preset: &mut VoiceChangerPreset) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(mono_label("Formant:     ")).on_hover_text(
            "Independent vocal-tract resonance shift: positive = brighter/cuter, negative = warmer/deeper",
        );
        changed |= ui
            .add(
                egui::Slider::new(&mut preset.formant_shift_semitones, -4.0..=4.0)
                    .step_by(0.1)
                    .custom_formatter(|v, _| format!("{:+.1} st", v)),
            )
            .changed();
    });
    ui.add_space(2.0);
    ui.horizontal(|ui| {
        ui.label(mono_label("Protect:     ")).on_hover_text(
            "Protects breathy consonants (s, sh, t, k, h) from artificial pitch buzz (0.33 recommended)",
        );
        changed |= ui
            .add(
                egui::Slider::new(&mut preset.protect, 0.0..=0.5)
                    .step_by(0.01)
                    .custom_formatter(|v, _| format!("{:.2}", v)),
            )
            .changed();
    });
    changed
}

fn draw_vc_chunk_context_row(ui: &mut egui::Ui, preset: &mut VoiceChangerPreset) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(mono_label("Chunk Size:  "))
            .on_hover_text("Smaller chunks reduce monitor latency; larger chunks reduce GPU load");
        for ms in VALID_VC_CHUNK_MS {
            changed |= ui
                .selectable_value(&mut preset.chunk_ms, ms, format!("{ms} ms"))
                .changed();
        }
        ui.add_space(8.0);
        ui.label(mono_label("Context:")).on_hover_text(
            "Past phonetic context window (adds zero algorithmic latency; increases GPU work)",
        );
        changed |= ui
            .add(
                egui::Slider::new(&mut preset.extra_context_ms, 160..=800)
                    .step_by(20.0)
                    .custom_formatter(|v, _| format!("{:.0} ms", v)),
            )
            .changed();
    });
    changed
}

fn draw_vc_silence_row(ui: &mut egui::Ui, preset: &mut VoiceChangerPreset) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(mono_label("Silence Gate:")).on_hover_text(
            "Skips neural synthesis when input falls below this level to prevent room-floor whispers",
        );
        changed |= ui
            .add(
                egui::Slider::new(&mut preset.silence_threshold_db, -70.0..=-20.0)
                    .custom_formatter(|v, _| format!("{:.1} dB", v)),
            )
            .changed();
        ui.add_space(6.0);
        changed |= ui
            .checkbox(&mut preset.pre_denoise, "Pre-Clean (RNNoise)")
            .on_hover_text(
                "Runs neural mic denoising before RVC feature extraction for cleaner vowels",
            )
            .changed();
    });
    changed
}

fn draw_vc_output_mix_row(ui: &mut egui::Ui, preset: &mut VoiceChangerPreset) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(mono_label("Output Gain: "));
        changed |= ui
            .add(
                egui::Slider::new(&mut preset.output_gain_db, -18.0..=18.0)
                    .custom_formatter(|v, _| format!("{:+.1} dB", v)),
            )
            .changed();
        ui.add_space(6.0);
        ui.label(mono_label("Mix:"));
        let mut mix_pct = (preset.dry_wet * 100.0).round();
        if ui
            .add(
                egui::Slider::new(&mut mix_pct, 0.0..=100.0)
                    .custom_formatter(|v, _| format!("{:.0}%", v)),
            )
            .changed()
        {
            preset.dry_wet = (mix_pct / 100.0).clamp(0.0, 1.0);
            changed = true;
        }
    });
    changed
}

fn vc_status_badge(state: &AppState, status: VoiceChangerStatus) -> (&'static str, egui::Color32) {
    if !state.mic.config.voice_changer.enabled {
        return ("○ Filter Disabled", egui::Color32::from_rgb(140, 140, 140));
    }
    if !state.mic.config.enabled {
        return (
            "○ Enable Mic to Start",
            egui::Color32::from_rgb(160, 160, 160),
        );
    }
    match status {
        VoiceChangerStatus::Active => ("● Active", egui::Color32::from_rgb(46, 204, 113)),
        VoiceChangerStatus::Loading => ("◌ Loading ONNX...", egui::Color32::from_rgb(241, 196, 15)),
        VoiceChangerStatus::MissingModels => (
            "○ Download Voice to Activate (Passing Dry Mic)",
            egui::Color32::from_rgb(243, 156, 18),
        ),
        VoiceChangerStatus::Error => ("⚠ Engine Error", egui::Color32::from_rgb(231, 76, 60)),
        VoiceChangerStatus::Disabled => ("○ Standby", egui::Color32::from_rgb(140, 140, 140)),
    }
}

fn draw_vc_telemetry_footer(ui: &mut egui::Ui, state: &AppState) {
    let telem = &state.mic.vc_telemetry;
    let status = telem.status();
    let (status_txt, status_col) = vc_status_badge(state, status);
    ui.horizontal_wrapped(|ui| {
        ui.label(
            egui::RichText::new(status_txt)
                .monospace()
                .size(10.5)
                .strong()
                .color(status_col),
        );
        draw_vc_telemetry_details(ui, state, status);
    });
}

fn draw_vc_telemetry_details(ui: &mut egui::Ui, state: &AppState, status: VoiceChangerStatus) {
    let telem = &state.mic.vc_telemetry;
    if status == VoiceChangerStatus::Active && state.mic.config.voice_changer.enabled {
        let ep_lbl = telem.active_ep_label();
        let lat_ms = telem.latency_ms();
        let inf_ms = telem.inference_ms();
        ui.label(
            egui::RichText::new(format!(
                "| {ep_lbl} | Latency: {lat_ms:.0} ms | Infer: {inf_ms:.1} ms"
            ))
            .monospace()
            .size(10.5)
            .color(egui::Color32::from_rgb(175, 175, 175)),
        );
        if telem.is_xrun() {
            ui.label(
                egui::RichText::new("⚠ XRUN (Increase Chunk Size)")
                    .monospace()
                    .size(10.5)
                    .color(egui::Color32::from_rgb(231, 76, 60)),
            );
        }
    } else if status == VoiceChangerStatus::Error {
        if let Some(err) = telem.last_error() {
            ui.label(
                egui::RichText::new(err)
                    .monospace()
                    .size(10.0)
                    .color(egui::Color32::from_rgb(231, 76, 60)),
            );
        }
    }
}

/// Custom colored dB Volume Meter with green/orange/red segments, peak hold indicator, and clipping LED
fn draw_db_meter(ui: &mut egui::Ui, reading: DbMeterReading) {
    ui.horizontal(|ui| {
        ui.label(mono_label("Level:"));
        let (rect, _response) =
            ui.allocate_exact_size(egui::vec2(240.0, 14.0), egui::Sense::hover());
        if ui.is_rect_visible(rect) {
            paint_db_meter_bar(ui.painter(), rect, reading);
        }
        draw_db_meter_readout(ui, reading);
    });
}

fn paint_db_meter_bar(painter: &egui::Painter, rect: egui::Rect, reading: DbMeterReading) {
    painter.rect_filled(
        rect,
        egui::Rounding::ZERO,
        egui::Color32::from_rgb(17, 17, 17),
    );
    painter.rect_stroke(
        rect,
        egui::Rounding::ZERO,
        egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(53, 53, 53)),
    );
    let norm_level = crate::devices::audio::dbfs_to_vu_level(reading.current_db);
    let norm_peak = crate::devices::audio::dbfs_to_vu_level(reading.peak_db);
    paint_db_meter_segments(painter, rect, norm_level * rect.width());
    paint_db_meter_peak_and_ticks(painter, rect, norm_peak);
}

fn paint_db_meter_segments(painter: &egui::Painter, rect: egui::Rect, fill_width: f32) {
    if fill_width <= 0.0 {
        return;
    }
    for seg in DB_METER_SEGMENTS {
        let seg_start_w = seg.start_frac * rect.width();
        if fill_width <= seg_start_w {
            continue;
        }
        let max_seg_w = (seg.end_frac - seg.start_frac) * rect.width();
        let seg_w = (fill_width - seg_start_w).min(max_seg_w);
        let seg_rect = egui::Rect::from_min_size(
            egui::pos2(rect.min.x + seg_start_w, rect.min.y),
            egui::vec2(seg_w, rect.height()),
        );
        painter.rect_filled(seg_rect, egui::Rounding::ZERO, seg.color);
    }
}

fn paint_db_meter_peak_and_ticks(painter: &egui::Painter, rect: egui::Rect, norm_peak: f32) {
    if norm_peak > 0.01 {
        let peak_x = rect.min.x + norm_peak * rect.width();
        let peak_line = egui::Rect::from_min_size(
            egui::pos2((peak_x - 1.0).max(rect.min.x), rect.min.y),
            egui::vec2(2.0, rect.height()),
        );
        let peak_color = if norm_peak >= DB_METER_ORANGE_END {
            egui::Color32::from_rgb(255, 80, 80)
        } else if norm_peak >= DB_METER_GREEN_END {
            egui::Color32::from_rgb(255, 200, 80)
        } else {
            egui::Color32::WHITE
        };
        painter.rect_filled(peak_line, egui::Rounding::ZERO, peak_color);
    }

    let tick_stroke = egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(30, 30, 30));
    for frac in [DB_METER_GREEN_END, DB_METER_ORANGE_END] {
        let x = rect.min.x + frac * rect.width();
        painter.line_segment(
            [egui::pos2(x, rect.min.y), egui::pos2(x, rect.max.y)],
            tick_stroke,
        );
    }
}

fn draw_db_meter_readout(ui: &mut egui::Ui, reading: DbMeterReading) {
    let (clip_text, clip_color) = if reading.clipping {
        ("CLIP!", egui::Color32::from_rgb(255, 50, 50))
    } else {
        ("CLIP", egui::Color32::from_rgb(60, 20, 20))
    };
    ui.label(
        egui::RichText::new(clip_text)
            .monospace()
            .size(10.0)
            .color(clip_color)
            .strong(),
    );
    ui.label(
        egui::RichText::new(format_db_readout(reading))
            .monospace()
            .size(10.0)
            .color(egui::Color32::from_rgb(180, 180, 180)),
    );
}
