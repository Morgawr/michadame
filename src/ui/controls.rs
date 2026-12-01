use crate::app::{models::SettingsTab, AppState};
use eframe::egui;
use std::sync::atomic::Ordering;

use crate::ui::{devices, filters, profiles};

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveStreamSource {
    Gamescope,
    Pc98,
    Pc88,
    Ps5,
    VideoFile,
    Stream,
}

impl ActiveStreamSource {
    fn from_state(state: &AppState) -> Self {
        if state.gamescope_hook.as_ref().is_some_and(|h| h.is_active) {
            Self::Gamescope
        } else if state.pc98.is_active {
            Self::Pc98
        } else if state.pc88.is_active {
            Self::Pc88
        } else if state.ps5.is_active {
            Self::Ps5
        } else if state.video_player.is_some() {
            Self::VideoFile
        } else {
            Self::Stream
        }
    }

    fn stop_label(self) -> &'static str {
        match self {
            Self::Gamescope => "Stop Gamescope",
            Self::Pc98 => "Stop PC-98",
            Self::Pc88 => "Stop PC-88",
            Self::Ps5 => "Stop PS5",
            Self::VideoFile => "Stop Video",
            Self::Stream => "Stop Stream",
        }
    }

    fn stopped_message(self) -> &'static str {
        match self {
            Self::Gamescope => "Gamescope hook stopped.",
            Self::Pc98 => "PC-98 emulator stopped.",
            Self::Pc88 => "PC-88 emulator stopped.",
            Self::Ps5 => "PS5 Remote Play stopped.",
            Self::VideoFile => "Video playback stopped.",
            Self::Stream => "Stream stopped.",
        }
    }
}

struct StyledButtonSpec {
    label: &'static str,
    text: egui::Color32,
    fill: egui::Color32,
    stroke: egui::Color32,
}

struct TabButtonSpec {
    tab: SettingsTab,
    label: &'static str,
    width: f32,
}

struct PassthroughBadge {
    enabled: bool,
    active_icon: &'static str,
}

#[derive(Clone, Copy)]
struct HotkeyEntry {
    key: &'static str,
    action: &'static str,
}

const SETTINGS_TABS: [(SettingsTab, &str); 10] = [
    (SettingsTab::Shaders, "Shaders"),
    (SettingsTab::GeometryBezel, "Geometry & Bezel"),
    (SettingsTab::SpecialFx, "Special FX"),
    (SettingsTab::CaptureReplay, "Capture & Replay"),
    (SettingsTab::AudioMic, "Audio & Mic"),
    (SettingsTab::Pc98, "PC-98 / PC-88"),
    (SettingsTab::Ps5, "PS5"),
    (SettingsTab::OcrDict, "OCR & Dict"),
    (SettingsTab::Twitch, "Twitch"),
    (SettingsTab::Hotkeys, "Hotkeys"),
];

const KEYBOARD_SHORTCUTS: [HotkeyEntry; 28] = [
    HotkeyEntry {
        key: "F",
        action: "Toggle Fullscreen",
    },
    HotkeyEntry {
        key: "M",
        action: "Toggle Controls (Settings Window)",
    },
    HotkeyEntry {
        key: "B",
        action: "Toggle Mining Bank Window",
    },
    HotkeyEntry {
        key: "L",
        action: "Toggle Studio Window",
    },
    HotkeyEntry {
        key: "H",
        action: "Toggle Drawing Whiteboard",
    },
    HotkeyEntry {
        key: "Ctrl + Z",
        action: "Undo Drawing (Whiteboard)",
    },
    HotkeyEntry {
        key: "Ctrl + Y",
        action: "Redo Drawing (Whiteboard)",
    },
    HotkeyEntry {
        key: "C",
        action: "Cycle CRT Filter (Off / Lottes / Halo)",
    },
    HotkeyEntry {
        key: "J",
        action: "Toggle Audio-Reactive CRT Interference",
    },
    HotkeyEntry {
        key: "K",
        action: "Toggle Lights Off Night Mode",
    },
    HotkeyEntry {
        key: "G",
        action: "Toggle 480p Pixelate Filter",
    },
    HotkeyEntry {
        key: "Q",
        action: "Stop Stream Confirmation Dialog",
    },
    HotkeyEntry {
        key: "T",
        action: "Hide / Show Twitch Chat Overlay",
    },
    HotkeyEntry {
        key: "Escape",
        action: "Exit Fullscreen / Dismiss Popups",
    },
    HotkeyEntry {
        key: "P",
        action: "Toggle Play / Pause (Video Player)",
    },
    HotkeyEntry {
        key: "← / →",
        action: "Seek -5s / +5s (Video Player)",
    },
    HotkeyEntry {
        key: "Space",
        action: "Capture OCR (Google Lens)",
    },
    HotkeyEntry {
        key: "Shift + Space",
        action: "Clear OCR Bounding Boxes",
    },
    HotkeyEntry {
        key: "Shift + Tab",
        action: "Toggle Gamescope / PC-98 / PC-88 Input",
    },
    HotkeyEntry {
        key: "Shift + F5",
        action: "Quick Save State (PC-98 / PC-88)",
    },
    HotkeyEntry {
        key: "Shift + F9",
        action: "Quick Load State (PC-98 / PC-88)",
    },
    HotkeyEntry {
        key: "Shift + F6 / F7",
        action: "Prev / Next Save Slot (PC-98 / PC-88)",
    },
    HotkeyEntry {
        key: "F12",
        action: "Open / Close NP2 / Quasi88 Menu",
    },
    HotkeyEntry {
        key: "S",
        action: "Copy Screenshot to Clipboard",
    },
    HotkeyEntry {
        key: "Ctrl + S",
        action: "Copy Smartphone Photo of Monitor",
    },
    HotkeyEntry {
        key: "Ctrl + C",
        action: "Export 15s Replay Clip to Clipboard",
    },
    HotkeyEntry {
        key: "Ctrl + Shift + C",
        action: "Export 7s Audio Clip to Clipboard",
    },
    HotkeyEntry {
        key: "F5",
        action: "Open Clip Trimmer",
    },
];

fn styled_action_button(spec: StyledButtonSpec) -> egui::Button<'static> {
    egui::Button::new(egui::RichText::new(spec.label).size(11.0).color(spec.text))
        .fill(spec.fill)
        .stroke(egui::Stroke::new(1.0_f32, spec.stroke))
        .rounding(egui::Rounding::ZERO)
}

fn read_progress(
    progress: &std::sync::Mutex<Option<(String, f32)>>,
    fallback: &str,
) -> (String, f32) {
    progress
        .lock()
        .ok()
        .and_then(|lock| lock.clone())
        .unwrap_or_else(|| (fallback.to_string(), 0.0))
}

fn format_ui_scale_label(scale: Option<f32>, auto_pct: f32) -> String {
    match scale {
        None => format!("Auto ({auto_pct:.0}%)"),
        Some(s) => format!("{:.0}%", s * 100.0),
    }
}

pub fn technical_group<R>(
    ui: &mut egui::Ui,
    title: &str,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    egui::Frame::none()
        .fill(egui::Color32::from_rgb(22, 22, 22)) // #161616
        .stroke(egui::Stroke::new(
            1.0_f32,
            egui::Color32::from_rgb(53, 53, 53),
        )) // #353535
        .inner_margin(egui::Margin::symmetric(10.0, 8.0))
        .rounding(egui::Rounding::ZERO)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if !title.is_empty() {
                ui.label(
                    egui::RichText::new(title)
                        .monospace()
                        .size(11.0)
                        .strong()
                        .color(egui::Color32::from_rgb(224, 224, 224)),
                );
                ui.add_space(4.0);
            }
            add_contents(ui)
        })
        .inner
}

pub fn slider_item(
    ui: &mut egui::Ui,
    label: &str,
    slider: egui::Slider,
    tip: Option<&str>,
) -> egui::Response {
    ui.horizontal(|ui| {
        let lbl = ui.add_sized(
            [130.0, 18.0],
            egui::Label::new(
                egui::RichText::new(label)
                    .monospace()
                    .size(11.0)
                    .color(egui::Color32::from_rgb(153, 153, 153)),
            ),
        );
        if let Some(t) = tip {
            lbl.on_hover_text(t);
        }
        let avail_w = (ui.available_width() - 4.0).max(60.0);
        let mut resp = ui.add_sized([avail_w, 18.0], slider);
        if let Some(t) = tip {
            resp = resp.on_hover_text(t);
        }
        resp
    })
    .inner
}

pub fn two_columns<R>(
    ui: &mut egui::Ui,
    add_contents: impl FnOnce(&mut egui::Ui, &mut egui::Ui) -> R,
) -> R {
    ui.columns(2, |cols| {
        cols[0].spacing_mut().item_spacing = egui::vec2(6.0, 3.0);
        cols[1].spacing_mut().item_spacing = egui::vec2(6.0, 3.0);
        let (c0, rest) = cols.split_at_mut(1);
        let c1 = &mut rest[0];
        add_contents(&mut c0[0], c1)
    })
}

pub fn percent_slider<'a>(
    value: &'a mut f32,
    range: std::ops::RangeInclusive<f32>,
) -> egui::Slider<'a> {
    egui::Slider::new(value, range)
        .step_by(0.01)
        .custom_formatter(|n, _| format!("{:.0}%", n * 100.0))
        .custom_parser(|s| {
            let s = s.trim().trim_end_matches('%').trim();
            s.parse::<f64>()
                .ok()
                .map(|v| if v > 1.0 { v / 100.0 } else { v })
        })
}

pub fn percent_slider_range<'a>(
    value: &'a mut f32,
    range: std::ops::RangeInclusive<f32>,
    max_pct: f64,
) -> egui::Slider<'a> {
    egui::Slider::new(value, range)
        .step_by(0.01)
        .custom_formatter(|n, _| format!("{:.0}%", n * 100.0))
        .custom_parser(move |s| {
            let s = s.trim().trim_end_matches('%').trim();
            s.parse::<f64>()
                .ok()
                .map(|v| if v > max_pct { v / 100.0 } else { v })
        })
}

pub fn mult_slider<'a>(
    value: &'a mut f32,
    range: std::ops::RangeInclusive<f32>,
) -> egui::Slider<'a> {
    egui::Slider::new(value, range)
        .step_by(0.05)
        .custom_formatter(|n, _| format!("{:.2}x", n))
        .custom_parser(|s| {
            let s = s.trim().trim_end_matches('x').trim();
            s.parse::<f64>().ok()
        })
}

pub fn sub_heading(ui: &mut egui::Ui, title: &str) {
    ui.add_space(3.0);
    ui.label(
        egui::RichText::new(title)
            .monospace()
            .size(11.0)
            .strong()
            .color(egui::Color32::from_rgb(153, 153, 153)),
    );
    ui.add_space(2.0);
}

pub fn technical_separator(ui: &mut egui::Ui) {
    ui.add_space(4.0);
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter().hline(
        rect.x_range(),
        rect.top(),
        egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(40, 40, 40)),
    );
    ui.add_space(4.0);
}

pub fn layout_top_ui(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = draw_header_panel(ui, state);
    ui.add_space(6.0);
    draw_settings_tab_bar(ui, state);
    ui.add_space(4.0);
    changed |= draw_active_tab_body(ui, state);
    changed
}

fn draw_header_panel(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    egui::Frame::none()
        .fill(egui::Color32::from_rgb(30, 30, 30)) // #1e1e1e
        .stroke(egui::Stroke::new(
            1.0_f32,
            egui::Color32::from_rgb(51, 51, 51),
        )) // #333333
        .inner_margin(egui::Margin::symmetric(10.0, 8.0))
        .rounding(egui::Rounding::ZERO)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                draw_header_logo(ui, state);
                ui.add_space(12.0);
                ui.vertical(|ui| {
                    changed |= draw_header_controls_column(ui, state);
                });
            });
        });
    changed
}

fn draw_header_logo(ui: &mut egui::Ui, state: &AppState) {
    let Some(logo) = &state.logo_texture else {
        return;
    };
    egui::Frame::none()
        .fill(egui::Color32::from_rgb(10, 10, 10)) // #0a0a0a
        .stroke(egui::Stroke::new(
            1.0_f32,
            egui::Color32::from_rgb(51, 51, 51),
        ))
        .inner_margin(1.0)
        .rounding(egui::Rounding::ZERO)
        .show(ui, |ui| {
            ui.add(egui::Image::new(logo).max_height(160.0));
        });
}

fn draw_header_controls_column(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = draw_header_title_row(ui, state);
    ui.add_space(6.0);
    draw_stream_controls_row(ui, state);
    ui.add_space(5.0);
    changed |= profiles::draw_profile_management(ui, state);
    ui.add_space(5.0);
    changed |= super::bank::draw_tag_setting(ui, state);
    ui.add_space(5.0);
    changed |= draw_master_volume_row(ui, state);
    ui.add_space(5.0);
    changed |= draw_steam_game_row(ui, state);
    ui.add_space(5.0);
    changed |= draw_ps5_console_row(ui, state);
    changed
}

fn draw_header_title_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("Michadame Viewer")
                .size(16.0)
                .strong()
                .color(egui::Color32::from_rgb(238, 238, 238)),
        );
        ui.add_space(10.0);
        draw_header_audio_meter(ui, state.hardware.live_audio_peak);
        ui.add_space(8.0);
        crate::replay::ui::draw_toggle(&mut state.replay, ui, state.ui.video_window_open);
        ui.add_space(8.0);
        changed |= draw_studio_toggle_button(ui, state);
    });
    changed
}

fn draw_header_audio_meter(ui: &mut egui::Ui, peak: f32) {
    let color = if peak > 0.9 {
        egui::Color32::RED
    } else if peak > 0.7 {
        egui::Color32::YELLOW
    } else {
        egui::Color32::from_rgb(42, 122, 42) // #2a7a2a
    };
    let meter = egui::ProgressBar::new(peak.min(1.0))
        .text(
            egui::RichText::new(format!("Audio: {:.0}%", peak * 100.0))
                .monospace()
                .strong()
                .size(10.0)
                .color(egui::Color32::WHITE),
        )
        .fill(color)
        .desired_width(120.0)
        .rounding(egui::Rounding::ZERO);
    ui.add(meter);
}

fn draw_studio_toggle_button(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let open = state.ui.studio_window_open;
    let (text, fill, stroke) = if open {
        (
            egui::Color32::from_rgb(190, 150, 255),
            egui::Color32::from_rgb(60, 20, 100),
            egui::Color32::from_rgb(145, 70, 255),
        )
    } else {
        (
            egui::Color32::from_rgb(208, 208, 208),
            egui::Color32::from_rgb(44, 44, 44),
            egui::Color32::from_rgb(72, 72, 72),
        )
    };
    let studio_btn = egui::Button::new(
        egui::RichText::new("Studio (L)")
            .monospace()
            .strong()
            .size(10.5)
            .color(text),
    )
    .fill(fill)
    .stroke(egui::Stroke::new(1.0_f32, stroke))
    .rounding(egui::Rounding::ZERO);
    if ui
        .add(studio_btn)
        .on_hover_text("Open Twitch Studio dashboard window (hotkey: L)")
        .clicked()
    {
        state.ui.studio_window_open = !state.ui.studio_window_open;
        return true;
    }
    false
}

fn draw_stream_controls_row(ui: &mut egui::Ui, state: &mut AppState) {
    ui.horizontal(|ui| {
        if state.ui.video_window_open {
            draw_active_stream_controls(ui, state);
        } else {
            draw_idle_stream_launchers(ui, state);
        }
    });
}

fn draw_active_stream_controls(ui: &mut egui::Ui, state: &mut AppState) {
    let source = ActiveStreamSource::from_state(state);
    let stop_btn = styled_action_button(StyledButtonSpec {
        label: source.stop_label(),
        text: egui::Color32::from_rgb(255, 204, 204),
        fill: egui::Color32::from_rgb(90, 24, 24), // #5a1818
        stroke: egui::Color32::from_rgb(122, 40, 40),
    });
    if ui.add(stop_btn).clicked() {
        state.stop_stream(ui.ctx());
        state.info(source.stopped_message());
    }
    draw_active_source_status(ui, state, source);
}

fn draw_active_source_status(ui: &mut egui::Ui, state: &mut AppState, source: ActiveStreamSource) {
    match source {
        ActiveStreamSource::Gamescope => draw_gamescope_active_status(ui, state),
        ActiveStreamSource::Pc98 => draw_pc98_active_controls(ui, state),
        ActiveStreamSource::Pc88 => draw_pc88_active_controls(ui, state),
        ActiveStreamSource::Ps5 => draw_ps5_active_controls(ui, state),
        ActiveStreamSource::VideoFile | ActiveStreamSource::Stream => {}
    }
}

fn draw_passthrough_badge(ui: &mut egui::Ui, badge: PassthroughBadge) {
    let (icon, input_label, color) = if badge.enabled {
        (
            badge.active_icon,
            "Passthrough",
            egui::Color32::from_rgb(140, 240, 140),
        )
    } else {
        ("🚫", "Input Paused", egui::Color32::from_rgb(255, 120, 120))
    };
    ui.label(
        egui::RichText::new(format!("{icon} {input_label}"))
            .monospace()
            .size(10.5)
            .color(color),
    );
}

fn draw_gamescope_active_status(ui: &mut egui::Ui, state: &AppState) {
    if let Some(hook) = &state.gamescope_hook {
        draw_passthrough_badge(
            ui,
            PassthroughBadge {
                enabled: hook.passthrough_enabled,
                active_icon: "🎮",
            },
        );
    }
}

fn draw_pc98_active_controls(ui: &mut egui::Ui, state: &mut AppState) {
    draw_passthrough_badge(
        ui,
        PassthroughBadge {
            enabled: state.pc98.passthrough_enabled,
            active_icon: "⌨",
        },
    );
    if ui
        .small_button("Reset")
        .on_hover_text("Warm-reset PC-98")
        .clicked()
    {
        state.pc98.send_command(crate::pc98::Pc98Command::Reset);
    }
    if ui
        .small_button("NP2 Menu")
        .on_hover_text("Toggle Neko Project II OSD menu (F12)")
        .clicked()
    {
        state
            .pc98
            .send_command(crate::pc98::Pc98Command::TriggerMenu);
    }
}

fn draw_pc88_active_controls(ui: &mut egui::Ui, state: &mut AppState) {
    draw_passthrough_badge(
        ui,
        PassthroughBadge {
            enabled: state.pc88.passthrough_enabled,
            active_icon: "⌨",
        },
    );
    if ui
        .small_button("Reset")
        .on_hover_text("Warm-reset PC-88")
        .clicked()
    {
        state.pc88.send_command(crate::pc88::Pc88Command::Reset);
    }
    if ui
        .small_button("Quasi88 Menu")
        .on_hover_text("Toggle Quasi88 OSD menu (F12)")
        .clicked()
    {
        state
            .pc88
            .send_command(crate::pc88::Pc88Command::TriggerMenu);
    }
}

fn draw_ps5_active_controls(ui: &mut egui::Ui, state: &mut AppState) {
    let (label, color) = if state.ps5.is_controller_connected() {
        (
            state.ps5.controller_status.short_label(),
            egui::Color32::from_rgb(130, 215, 255),
        )
    } else {
        (
            crate::ps5::PS5_CONTROLLER_REQUIRED_ERROR.to_string(),
            egui::Color32::from_rgb(255, 120, 120),
        )
    };
    ui.label(
        egui::RichText::new(label)
            .monospace()
            .size(10.5)
            .color(color),
    );
    if ui
        .small_button("PS Home")
        .on_hover_text("Open PlayStation Home screen")
        .clicked()
    {
        state.ps5.send_command(crate::ps5::Ps5Command::GoHome);
    }
    if ui
        .small_button("Sleep PS5")
        .on_hover_text("Put PS5 into Rest Mode")
        .clicked()
    {
        state.ps5.send_command(crate::ps5::Ps5Command::GotoBed);
    }
}

fn draw_idle_stream_launchers(ui: &mut egui::Ui, state: &mut AppState) {
    draw_hdmi_and_video_launchers(ui, state);
    draw_gamescope_and_retro_launchers(ui, state);
    draw_ps5_launch_button(ui, state);
}

fn draw_hdmi_and_video_launchers(ui: &mut egui::Ui, state: &mut AppState) {
    let can_stream = !state.hardware.selected_video_device.is_empty()
        && state.hardware.selected_resolution.0 > 0;
    let start_btn = styled_action_button(StyledButtonSpec {
        label: "HDMI",
        text: egui::Color32::from_rgb(204, 255, 204),
        fill: egui::Color32::from_rgb(26, 74, 26), // #1a4a1a
        stroke: egui::Color32::from_rgb(40, 106, 40),
    });
    if ui
        .add_enabled(can_stream, start_btn)
        .on_disabled_hover_text(
            "Select a capture card & video format in Capture & Replay to stream HDMI.",
        )
        .clicked()
    {
        state.start_stream(ui.ctx());
        state.info("Stream starting...");
    }

    let open_btn = styled_action_button(StyledButtonSpec {
        label: "Video File",
        text: egui::Color32::from_rgb(204, 230, 255),
        fill: egui::Color32::from_rgb(24, 50, 80), // #183250
        stroke: egui::Color32::from_rgb(40, 80, 130),
    });
    if ui
        .add_enabled(!state.ui.is_file_dialog_open(), open_btn)
        .clicked()
    {
        state.open_video_file_dialog(ui.ctx());
    }
}

fn draw_gamescope_and_retro_launchers(ui: &mut egui::Ui, state: &mut AppState) {
    let gamescope_btn = styled_action_button(StyledButtonSpec {
        label: "Local Game",
        text: egui::Color32::from_rgb(255, 230, 150),
        fill: egui::Color32::from_rgb(80, 60, 20),
        stroke: egui::Color32::from_rgb(130, 100, 30),
    });
    if ui.add(gamescope_btn).clicked() {
        state.start_gamescope_hook(ui.ctx());
    }
    draw_retro_pc_launchers(ui, state);
}

fn draw_retro_pc_launchers(ui: &mut egui::Ui, state: &mut AppState) {
    let retro_style = |label| StyledButtonSpec {
        label,
        text: egui::Color32::from_rgb(210, 255, 220),
        fill: egui::Color32::from_rgb(24, 72, 42),
        stroke: egui::Color32::from_rgb(42, 118, 68),
    };
    if ui
        .add(styled_action_button(retro_style("PC98 Game")))
        .on_hover_text("Boot embedded NEC PC-98 emulator (Neko Project II Kai) inside CRT monitor")
        .clicked()
    {
        state.retro_pc_system = crate::pc88::RetroPcSystem::Pc98;
        state.start_pc98_mode(ui.ctx());
    }
    if ui
        .add(styled_action_button(retro_style("PC88 Game")))
        .on_hover_text("Boot embedded NEC PC-88 emulator (Quasi88) inside CRT monitor")
        .clicked()
    {
        state.retro_pc_system = crate::pc88::RetroPcSystem::Pc88;
        state.start_pc88_mode(ui.ctx());
    }
}

fn draw_ps5_launch_button(ui: &mut egui::Ui, state: &mut AppState) {
    let controller_ok = state.ps5.is_controller_connected();
    let backend_ok = crate::ps5::ffi::is_backend_compiled();
    let ready = controller_ok && backend_ok;
    let (text, fill, stroke) = if ready {
        (
            egui::Color32::from_rgb(208, 232, 255),
            egui::Color32::from_rgb(20, 56, 108),
            egui::Color32::from_rgb(56, 118, 205),
        )
    } else {
        (
            egui::Color32::from_rgb(130, 130, 130),
            egui::Color32::from_rgb(38, 38, 38),
            egui::Color32::from_rgb(65, 65, 65),
        )
    };
    let ps5_btn = styled_action_button(StyledButtonSpec {
        label: "PS5 Remote Play",
        text,
        fill,
        stroke,
    });
    let resp = ui.add_enabled(ready, ps5_btn);
    let resp = if !controller_ok {
        resp.on_disabled_hover_text(crate::ps5::PS5_CONTROLLER_REQUIRED_ERROR)
    } else if !backend_ok {
        resp.on_disabled_hover_text("PS5 Remote Play disabled at compile time")
    } else {
        resp.on_hover_text("Connect to the selected PS5 console via Remote Play")
    };
    if resp.clicked() {
        let _ = state.start_ps5_mode(ui.ctx());
    }
}

fn draw_master_volume_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("Master Volume:")
                .monospace()
                .size(11.0)
                .color(egui::Color32::from_rgb(150, 150, 150)),
        );
        let mut vol = state.hardware.master_volume;
        let slider = percent_slider(&mut vol, 0.0..=1.0);
        if ui
            .add(slider)
            .on_hover_text("Controls the overall master volume of the stream (both live stream and file playback streams)")
            .changed()
        {
            state.set_master_volume(vol);
            crate::config::save_config(state);
            crate::config::save_global_hardware_config(state);
            changed = true;
        }
    });
    changed
}

fn selected_steam_game_name(state: &AppState) -> &str {
    state
        .selected_steam_game
        .as_ref()
        .and_then(|appid| {
            state
                .steam_games
                .iter()
                .find(|g| &g.appid == appid)
                .map(|g| g.name.as_str())
        })
        .unwrap_or("None")
}

fn draw_steam_game_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("Steam Game:")
                .monospace()
                .size(11.0)
                .color(egui::Color32::from_rgb(150, 150, 150)),
        );
        if draw_steam_game_combo(ui, state) {
            crate::config::save_config(state);
            crate::config::save_global_hardware_config(state);
            changed = true;
        }
        if ui.button("Refresh").clicked() {
            state.refresh_steam_games();
            changed = true;
        }
    });
    changed
}

fn draw_steam_game_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let selected_text = selected_steam_game_name(state).to_string();
    let mut game_changed = false;
    egui::ComboBox::from_id_source("steam_game_selector")
        .selected_text(selected_text)
        .width(240.0)
        .show_ui(ui, |ui| {
            game_changed |= ui
                .selectable_value(&mut state.selected_steam_game, None, "None")
                .changed();
            for game in &state.steam_games {
                game_changed |= ui
                    .selectable_value(
                        &mut state.selected_steam_game,
                        Some(game.appid.clone()),
                        &game.name,
                    )
                    .changed();
            }
        });
    game_changed
}

fn draw_ps5_console_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("PS5 Console:")
                .monospace()
                .size(11.0)
                .color(egui::Color32::from_rgb(150, 150, 150)),
        );
        changed |=
            super::ps5::draw_ps5_console_dropdown(ui, state, "header_ps5_console_selector", 240.0);
        draw_ps5_discover_button(ui, state);
        draw_ps5_controller_status_label(ui, state);
    });
    changed
}

fn draw_ps5_discover_button(ui: &mut egui::Ui, state: &mut AppState) {
    let disc_label = if state.ps5.discovery_in_progress {
        "Scanning..."
    } else {
        "Discover"
    };
    let can_discover = !state.ps5.discovery_in_progress && crate::ps5::ffi::is_backend_compiled();
    if ui
        .add_enabled(can_discover, egui::Button::new(disc_label))
        .on_hover_text("Discover PlayStation 5 consoles on the local network")
        .clicked()
    {
        let rctx = ui.ctx().clone();
        state.ps5.start_discovery(Some(std::sync::Arc::new(move || {
            rctx.request_repaint();
        })));
    }
}

fn draw_ps5_controller_status_label(ui: &mut egui::Ui, state: &AppState) {
    let (text, color) = if state.ps5.is_controller_connected() {
        (
            state.ps5.controller_status.short_label(),
            egui::Color32::from_rgb(145, 235, 165),
        )
    } else {
        (
            format!("⚠ {}", crate::ps5::PS5_CONTROLLER_REQUIRED_ERROR),
            egui::Color32::from_rgb(255, 145, 145),
        )
    };
    ui.label(
        egui::RichText::new(text)
            .monospace()
            .size(10.5)
            .color(color),
    );
}

fn measure_tab_widths(ui: &egui::Ui, avail_w: f32, spacing: f32) -> (Vec<f32>, f32) {
    let font_id = egui::FontId::monospace(10.5);
    let text_widths: Vec<f32> = ui.fonts(|f| {
        SETTINGS_TABS
            .iter()
            .map(|(_, label)| {
                f.layout_no_wrap((*label).to_string(), font_id.clone(), egui::Color32::WHITE)
                    .size()
                    .x
            })
            .collect()
    });
    let total_text_w: f32 = text_widths.iter().sum();
    let total_spacing = spacing * (SETTINGS_TABS.len().saturating_sub(1) as f32);
    let usable_w = (avail_w - 2.0).max(0.0);
    let extra = ((usable_w - total_text_w - total_spacing) / (SETTINGS_TABS.len() as f32)).max(4.0);
    (text_widths, extra)
}

fn draw_settings_tab_bar(ui: &mut egui::Ui, state: &mut AppState) {
    egui::Frame::none()
        .fill(egui::Color32::from_rgb(20, 20, 20)) // #141414
        .stroke(egui::Stroke::new(
            1.0_f32,
            egui::Color32::from_rgb(58, 58, 58),
        )) // #3a3a3a
        .inner_margin(egui::Margin {
            left: 4.0,
            right: 4.0,
            top: 4.0,
            bottom: 0.0,
        })
        .rounding(egui::Rounding::ZERO)
        .show(ui, |ui| {
            let avail_w = ui.available_width();
            ui.set_width(avail_w);
            ui.horizontal(|ui| {
                let spacing = 2.0;
                ui.spacing_mut().item_spacing = egui::vec2(spacing, 0.0);
                let (text_widths, extra_per_tab) = measure_tab_widths(ui, avail_w, spacing);
                for ((tab, label), text_w) in SETTINGS_TABS.into_iter().zip(text_widths) {
                    draw_settings_tab_button(
                        ui,
                        state,
                        TabButtonSpec {
                            tab,
                            label,
                            width: text_w + extra_per_tab,
                        },
                    );
                }
            });
        });
}

fn draw_settings_tab_button(ui: &mut egui::Ui, state: &mut AppState, spec: TabButtonSpec) {
    let is_active = state.ui.active_settings_tab == spec.tab;
    let tab_btn = if is_active {
        egui::Button::new(
            egui::RichText::new(spec.label)
                .monospace()
                .size(10.5)
                .strong()
                .color(egui::Color32::WHITE),
        )
        .fill(egui::Color32::from_rgb(26, 26, 26)) // #1a1a1a
        .stroke(egui::Stroke::new(
            1.0_f32,
            egui::Color32::from_rgb(84, 136, 184),
        ))
        .rounding(egui::Rounding::ZERO)
    } else {
        egui::Button::new(
            egui::RichText::new(spec.label)
                .monospace()
                .size(10.5)
                .color(egui::Color32::from_rgb(148, 148, 148)),
        )
        .fill(egui::Color32::from_rgb(34, 34, 34)) // #222222
        .stroke(egui::Stroke::new(
            1.0_f32,
            egui::Color32::from_rgb(56, 56, 56),
        )) // #383838
        .rounding(egui::Rounding::ZERO)
    };
    if ui.add_sized([spec.width, 24.0], tab_btn).clicked() {
        state.ui.active_settings_tab = spec.tab;
    }
}

fn draw_active_tab_body(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    egui::Frame::none()
        .fill(egui::Color32::from_rgb(26, 26, 26)) // #1a1a1a
        .inner_margin(egui::Margin::symmetric(2.0, 4.0))
        .rounding(egui::Rounding::ZERO)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            changed |= dispatch_settings_tab(ui, state);
        });
    changed
}

fn dispatch_settings_tab(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    match state.ui.active_settings_tab {
        SettingsTab::Shaders => filters::draw_shaders_tab(ui, state),
        SettingsTab::GeometryBezel => filters::draw_geometry_bezel_tab(ui, state),
        SettingsTab::SpecialFx => filters::draw_special_fx_tab(ui, state),
        SettingsTab::CaptureReplay => draw_capture_replay_tab(ui, state),
        SettingsTab::AudioMic => draw_audio_mic_tab(ui, state),
        SettingsTab::Pc98 => super::pc98::draw_pc98_tab(ui, state),
        SettingsTab::Ps5 => super::ps5::draw_ps5_tab(ui, state),
        SettingsTab::OcrDict => {
            let mut changed = false;
            draw_ocr_dict_tab(ui, state, &mut changed);
            changed
        }
        SettingsTab::Twitch => super::twitch::draw_twitch_tab(ui, state),
        SettingsTab::Hotkeys => {
            let changed = draw_interface_scale_group(ui, state);
            ui.add_space(4.0);
            draw_hotkeys_tab(ui);
            changed
        }
    }
}

fn draw_capture_replay_tab(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = devices::draw_capture_and_webcam_selectors(ui, state);
    ui.add_space(4.0);
    let options = crate::replay::ui::ReplayGroupOptions {
        streaming: state.ui.video_window_open,
        steam_deck: state.steam_deck.is_some(),
    };
    if crate::replay::ui::draw_replay_buffer_group(&mut state.replay, ui, options) {
        changed = true;
        crate::config::save_config(state);
    }
    changed
}

fn draw_audio_mic_tab(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    technical_group(ui, "Game Audio Input & Noise Filter:", |ui| {
        changed |= devices::draw_audio_device_controls(ui, state);
        technical_separator(ui);
        if crate::replay::ui::draw_audio_filter_contents(&mut state.replay, ui) {
            crate::config::save_config(state);
            changed = true;
        }
    });
    ui.add_space(4.0);
    changed |= crate::ui::mic::draw_mic_tab(ui, state);
    changed
}

pub(crate) fn draw_ocr_dict_tab(ui: &mut egui::Ui, state: &mut AppState, changed: &mut bool) {
    *changed |= draw_quick_ocr_group(ui, state);
    ui.add_space(4.0);
    two_columns(ui, |col1, col2| {
        draw_jitendex_dict_group(col1, state);
        draw_freq_dict_group(col2, state);
        col2.add_space(4.0);
        draw_pitch_dict_group(col2, state);
    });
}

fn draw_quick_ocr_group(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    technical_group(ui, "Quick OCR:", |ui| {
        changed |= draw_ocr_backend_row(ui, state);
        changed |= draw_local_screen_ai_section(ui, state);
        technical_separator(ui);
        let constant_scan_active = state.ocr.is_constant_scanning_active();
        changed |= draw_ocr_box_and_timeout_row(ui, state, constant_scan_active);
        ui.add_space(4.0);
        changed |= draw_ocr_overlay_toggles_row(ui, state);
        changed |= draw_twitch_mined_words_row(ui, state);
        draw_ocr_processing_indicator(ui, state, constant_scan_active);
    });
    changed
}

fn draw_ocr_backend_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        ui.add_sized(
            [130.0, 18.0],
            egui::Label::new(
                egui::RichText::new("OCR Model:")
                    .monospace()
                    .size(11.0)
                    .color(egui::Color32::from_rgb(153, 153, 153)),
            ),
        )
        .on_hover_text(
            "Select whether on-demand OCR (Spacebar) uses the remote Google Lens API or the local Chrome Screen AI model.",
        );
        changed |= draw_ocr_backend_combo(ui, state);
    });
    changed
}

fn draw_ocr_backend_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut selected_backend = state.ocr.backend;
    egui::ComboBox::from_id_source("ocr_backend_selector")
        .width(220.0)
        .selected_text(
            egui::RichText::new(selected_backend.label())
                .monospace()
                .size(11.0),
        )
        .show_ui(ui, |ui| {
            for candidate in [
                crate::ocr::OcrBackend::GoogleLens,
                crate::ocr::OcrBackend::LocalScreenAi,
            ] {
                ui.selectable_value(
                    &mut selected_backend,
                    candidate,
                    egui::RichText::new(candidate.label())
                        .monospace()
                        .size(11.0),
                );
            }
        });
    if selected_backend != state.ocr.backend {
        apply_ocr_backend_change(state, selected_backend);
        return true;
    }
    false
}

fn apply_ocr_backend_change(state: &mut AppState, selected_backend: crate::ocr::OcrBackend) {
    state.ocr.set_backend(selected_backend);
    if selected_backend == crate::ocr::OcrBackend::LocalScreenAi {
        ensure_screen_ai_ready(state);
    }
    crate::config::save_config(state);
}

fn ensure_screen_ai_ready(state: &mut AppState) {
    if state.ocr.screen_ai_installed_metadata.is_none() {
        state.ocr.trigger_screen_ai_sync();
    } else {
        let dir = state.ocr.screen_ai_dir.clone();
        std::thread::spawn(move || {
            let _ = crate::ocr::screen_ai::warmup_screen_ai(&dir);
        });
    }
}

fn draw_local_screen_ai_section(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let is_syncing_sa = state.ocr.is_syncing_screen_ai.load(Ordering::Relaxed);
    let is_local = state.ocr.backend == crate::ocr::OcrBackend::LocalScreenAi;
    if !is_local && !is_syncing_sa {
        return false;
    }

    draw_screen_ai_status_labels(ui, state);
    ui.add_space(2.0);
    draw_screen_ai_sync_controls(ui, state, is_syncing_sa);

    if is_local {
        draw_constant_scanning_controls(ui, state)
    } else {
        false
    }
}

fn draw_screen_ai_status_labels(ui: &mut egui::Ui, state: &AppState) {
    if let Some(error) = state
        .ocr
        .screen_ai_sync_error
        .as_ref()
        .filter(|_| state.steam_deck.is_none())
    {
        ui.colored_label(
            egui::Color32::LIGHT_RED,
            format!("Model installation failed: {error}"),
        );
    }
    ui.add_space(4.0);
    if state.ocr.screen_ai_update_available && state.ocr.screen_ai_installed_metadata.is_some() {
        ui.label(
            egui::RichText::new("(!) An update is available for Chrome Screen AI!")
                .color(egui::Color32::from_rgb(251, 191, 36))
                .monospace()
                .size(11.0),
        );
    }
    let (status_text, status_color) = match &state.ocr.screen_ai_installed_metadata {
        Some(meta) => (
            format!("Local Model: Installed (version {})", meta.version),
            egui::Color32::from_rgb(136, 136, 136),
        ),
        None => (
            "Local Model: Not installed - click Download to install (~75 MB)".to_string(),
            egui::Color32::from_rgb(251, 191, 36),
        ),
    };
    ui.label(
        egui::RichText::new(status_text)
            .monospace()
            .size(11.0)
            .color(status_color),
    );
}

fn draw_screen_ai_sync_controls(ui: &mut egui::Ui, state: &mut AppState, is_syncing: bool) {
    if is_syncing {
        let (msg, prog) = read_progress(
            &state.ocr.screen_ai_sync_progress,
            "Downloading Chrome Screen AI model...",
        );
        ui.add(egui::ProgressBar::new(prog).text(msg).animate(true));
        return;
    }

    ui.horizontal_wrapped(|ui| {
        let button_text = if state.ocr.screen_ai_installed_metadata.is_none() {
            "Download Local OCR Model (!)"
        } else if state.ocr.screen_ai_update_available {
            "Update Local OCR Model (!)"
        } else {
            "Sync Local OCR Model"
        };
        let highlight = state.ocr.screen_ai_installed_metadata.is_none()
            || state.ocr.screen_ai_update_available;
        let text_color = if highlight {
            egui::Color32::from_rgb(251, 191, 36)
        } else {
            ui.visuals().text_color()
        };
        let sync_btn = egui::Button::new(egui::RichText::new(button_text).color(text_color));
        if ui
            .add(sync_btn)
            .on_hover_text(
                "Download and install the latest Chrome Screen AI OCR model package from Chromium CIPD",
            )
            .clicked()
        {
            state.ocr.trigger_screen_ai_sync();
        }
        draw_screen_ai_update_check_button(ui, state);
    });
}

fn draw_screen_ai_update_check_button(ui: &mut egui::Ui, state: &mut AppState) {
    if state
        .ocr
        .is_checking_screen_ai_update
        .load(Ordering::Relaxed)
    {
        ui.spinner();
        ui.label(egui::RichText::new("Checking...").weak().small());
    } else if ui.small_button("Check Updates").clicked() {
        state.ocr.trigger_check_screen_ai_version();
    }
}

fn draw_constant_scanning_controls(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.add_space(4.0);
    if ui
        .checkbox(
            &mut state.ocr.constant_scanning,
            "Enable persistent background scanning",
        )
        .on_hover_text(
            "Automatically scans the screen in the background at a regular interval using the local model.\nScanning pauses while hovering an OCR box, viewing the dictionary popup, or using the drawing whiteboard.",
        )
        .changed()
    {
        state.ocr.reset_constant_scan_backoff();
        crate::config::save_config(state);
        changed = true;
    }

    ui.add_enabled_ui(state.ocr.constant_scanning, |ui| {
        changed |= draw_constant_scan_timing_sliders(ui, state);
        changed |= draw_constant_scan_jitter_slider(ui, state);
    });
    changed
}

fn draw_constant_scan_timing_sliders(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    two_columns(ui, |col1, col2| {
        changed |= draw_scan_interval_slider(col1, state);
        changed |= draw_max_dropoff_slider(col2, state);
    });
    changed
}

fn draw_scan_interval_slider(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let slider = egui::Slider::new(
        &mut state.ocr.scan_interval_secs,
        crate::ocr::models::MIN_SCAN_INTERVAL_SECS..=crate::ocr::models::MAX_SCAN_INTERVAL_SECS,
    )
    .step_by(0.1)
    .custom_formatter(|n, _| format!("{:.1}s", n));
    if slider_item(
        ui,
        "Scan Interval:",
        slider,
        Some(
            "Base wait time after each background OCR scan finishes before starting the next scan.",
        ),
    )
    .changed()
    {
        state.ocr.scan_interval_secs = (state.ocr.scan_interval_secs * 10.0).round() / 10.0;
        if state.ocr.scan_interval_secs > state.ocr.max_dropoff_secs {
            state.ocr.max_dropoff_secs = state.ocr.scan_interval_secs;
        }
        crate::config::save_config(state);
        return true;
    }
    false
}

fn draw_max_dropoff_slider(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let slider = egui::Slider::new(
        &mut state.ocr.max_dropoff_secs,
        crate::ocr::models::MIN_MAX_DROPOFF_SECS..=crate::ocr::models::MAX_MAX_DROPOFF_SECS,
    )
    .step_by(0.1)
    .custom_formatter(|n, _| format!("{:.1}s", n));
    if slider_item(
        ui,
        "Max Drop-off Delay:",
        slider,
        Some(
            "Maximum cooldown delay when consecutive scans return identical text or no Japanese text.\nRepeated identical scans gradually step up (+0.2s per repeat) up to this ceiling.",
        ),
    )
    .changed()
    {
        state.ocr.max_dropoff_secs = (state.ocr.max_dropoff_secs * 10.0).round() / 10.0;
        if state.ocr.max_dropoff_secs < state.ocr.scan_interval_secs {
            state.ocr.max_dropoff_secs = state.ocr.scan_interval_secs;
        }
        crate::config::save_config(state);
        return true;
    }
    false
}

fn draw_constant_scan_jitter_slider(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    two_columns(ui, |col1, _col2| {
        let jitter_slider = egui::Slider::new(
            &mut state.ocr.jitter_tolerance,
            crate::ocr::models::MIN_JITTER_TOLERANCE..=crate::ocr::models::MAX_JITTER_TOLERANCE,
        )
        .step_by(0.01)
        .custom_formatter(|n, _| format!("{:.0}%", n * 100.0))
        .custom_parser(|s| {
            s.trim_end_matches('%')
                .trim()
                .parse::<f64>()
                .ok()
                .map(|v| v / 100.0)
        });
        if slider_item(
            col1,
            "Jitter Tolerance:",
            jitter_slider,
            Some(
                "Maximum text-box position/size difference (as % of screen dimensions) treated as the same content for scan cooldown.\nHigher values keep the cooldown active across noisy frames. Text positions and character selection always follow the latest scan.",
            ),
        )
        .changed()
        {
            state.ocr.jitter_tolerance = (state.ocr.jitter_tolerance * 100.0).round() / 100.0;
            crate::config::save_config(state);
            changed = true;
        }
    });
    changed
}

fn draw_ocr_box_and_timeout_row(
    ui: &mut egui::Ui,
    state: &mut AppState,
    constant_scan_active: bool,
) -> bool {
    let mut changed = false;
    two_columns(ui, |col1, col2| {
        changed |= draw_sticky_distance_slider(col1, state);
        col2.add_enabled_ui(!constant_scan_active, |col2| {
            changed |= draw_ocr_timeout_slider(col2, state);
        });
    });
    changed
}

fn draw_sticky_distance_slider(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let slider = egui::Slider::new(&mut state.ocr.sticky_distance, 0.0..=2.0)
        .step_by(0.05)
        .suffix("x");
    if slider_item(
        ui,
        "Sticky Box Distance:",
        slider,
        Some(
            "Maximum vertical distance between adjacent lines to merge into one block (as a multiple of line height).\n• 0.0: Keep all lines separate\n• 0.6: Default (tight, dialogue lines only)\n• 1.0+: Looser merging",
        ),
    )
    .changed()
    {
        state.ocr.recompute_boxes();
        crate::config::save_config(state);
        return true;
    }
    false
}

fn draw_ocr_timeout_slider(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let slider = egui::Slider::new(&mut state.ocr.timeout_seconds, 0..=300).suffix("s");
    if slider_item(
        ui,
        "Auto-clear Timeout:",
        slider,
        Some(
            "Time in seconds before OCR scan results automatically disappear.\n• 0s: Disabled (keep until Shift+Space or dismissed)\n• 45s: Default",
        ),
    )
    .changed()
    {
        crate::config::save_config(state);
        return true;
    }
    false
}

fn draw_ocr_overlay_toggles_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    two_columns(ui, |col1, col2| {
        if col1
            .checkbox(&mut state.ocr.hide_overlay, "Hide OCR boxes overlay")
            .on_hover_text(
                "Hides the blue bounding boxes and replacement text overlay on the video feed.\nDictionary lookup on hover and popup behavior will continue to work normally.",
            )
            .changed()
        {
            crate::config::save_config(state);
            changed = true;
        }

        if col2
            .checkbox(
                &mut state.dict.popup_under_crt,
                "Show dictionary popup under CRT filters",
            )
            .on_hover_text(
                "Renders the dictionary lookup window underneath CRT filters, glass reflections, and bezel borders instead of on top of them.\nClamps the popup within the visible CRT viewport so it never cuts into the borders.",
            )
            .changed()
        {
            crate::config::save_config(state);
            changed = true;
        }
    });
    changed
}

fn draw_twitch_mined_words_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    if state.steam_deck.is_some() {
        return false;
    }
    let mut changed = false;
    two_columns(ui, |col1, _col2| {
        if col1
            .checkbox(
                &mut state.twitch.config.share_mined_words_to_chat,
                "Share mined words to Twitch chat (when live)",
            )
            .on_hover_text(
                "When live streaming, automatically posts newly mined words with their sentence and Jitendex definition into Twitch chat.",
            )
            .changed()
        {
            crate::config::save_config(state);
            changed = true;
        }
    });
    changed
}

fn draw_ocr_processing_indicator(ui: &mut egui::Ui, state: &AppState, constant_scan_active: bool) {
    if !constant_scan_active && state.ocr.is_processing.load(Ordering::Relaxed) {
        ui.horizontal_wrapped(|ui| {
            ui.spinner();
            ui.label(format!(
                "Processing OCR with {}...",
                state.ocr.backend.short_name()
            ));
        });
    }
}

fn draw_dict_install_status(
    ui: &mut egui::Ui,
    installed: Option<(usize, &str)>,
    missing_msg: &str,
    missing_color: egui::Color32,
) {
    let (text, color) = match installed {
        Some((entries, rev)) => (
            format!("Installed: {entries} entries (rev {rev})"),
            egui::Color32::from_rgb(136, 136, 136),
        ),
        None => (missing_msg.to_string(), missing_color),
    };
    ui.label(
        egui::RichText::new(text)
            .monospace()
            .size(11.0)
            .color(color),
    );
}

fn draw_jitendex_dict_group(ui: &mut egui::Ui, state: &mut AppState) {
    technical_group(ui, "Japanese Dictionary (Jitendex):", |ui| {
        if state.dict.update_available {
            ui.label(
                egui::RichText::new("(!) An update is available for Jitendex!")
                    .color(egui::Color32::from_rgb(251, 191, 36))
                    .monospace()
                    .size(11.0),
            );
        }
        let installed = state
            .dict
            .installed_metadata
            .as_ref()
            .map(|m| (m.total_entries, m.revision.as_str()));
        draw_dict_install_status(
            ui,
            installed,
            "Status: Not installed - click Sync to download",
            egui::Color32::from_rgb(251, 191, 36),
        );
        ui.add_space(3.0);
        draw_jitendex_sync_controls(ui, state);
    });
}

fn draw_jitendex_sync_controls(ui: &mut egui::Ui, state: &mut AppState) {
    if state.dict.is_syncing.load(Ordering::Relaxed) {
        let (msg, prog) = read_progress(&state.dict.sync_progress, "Syncing dictionary...");
        ui.add(egui::ProgressBar::new(prog).text(msg).animate(true));
        return;
    }
    ui.horizontal_wrapped(|ui| {
        let (button_text, color) = if state.dict.update_available {
            (
                "Sync Jitendex Dictionary (!)",
                egui::Color32::from_rgb(251, 191, 36),
            )
        } else {
            ("Sync Jitendex Dictionary", ui.visuals().text_color())
        };
        if ui
            .add(egui::Button::new(
                egui::RichText::new(button_text).color(color),
            ))
            .on_hover_text(
                "Download and index the latest Jitendex dictionary release from jitendex.org",
            )
            .clicked()
        {
            state.dict.trigger_sync();
        }
        if state.dict.is_checking_update.load(Ordering::Relaxed) {
            ui.spinner();
            ui.label(egui::RichText::new("Checking...").weak().small());
        } else if ui.small_button("Check Updates").clicked() {
            state.dict.trigger_check_version();
        }
    });
}

fn draw_freq_dict_group(ui: &mut egui::Ui, state: &mut AppState) {
    technical_group(ui, "Frequency Dictionary (Jiten Global):", |ui| {
        if state.dict.freq_update_available {
            ui.label(
                egui::RichText::new("(!) An update is available for Jiten Frequency!")
                    .monospace()
                    .size(11.0)
                    .color(egui::Color32::from_rgb(208, 144, 48)),
            );
        }
        let installed = state
            .dict
            .installed_freq_metadata
            .as_ref()
            .map(|m| (m.total_entries, m.revision.as_str()));
        draw_dict_install_status(
            ui,
            installed,
            "Status: Not installed - click Sync to download",
            egui::Color32::from_rgb(251, 191, 36),
        );
        ui.add_space(3.0);
        draw_freq_sync_controls(ui, state);
    });
}

fn draw_freq_sync_controls(ui: &mut egui::Ui, state: &mut AppState) {
    if state.dict.is_freq_syncing.load(Ordering::Relaxed) {
        let (msg, prog) = read_progress(
            &state.dict.freq_sync_progress,
            "Syncing frequency dictionary...",
        );
        ui.add(egui::ProgressBar::new(prog).text(msg).animate(true));
        return;
    }
    ui.horizontal_wrapped(|ui| {
        let (button_text, color) = if state.dict.freq_update_available {
            (
                "Sync Jiten Frequency (!)",
                egui::Color32::from_rgb(251, 191, 36),
            )
        } else {
            ("Sync Jiten Frequency", ui.visuals().text_color())
        };
        if ui
            .add(egui::Button::new(
                egui::RichText::new(button_text).color(color),
            ))
            .on_hover_text(
                "Download and index the latest Jiten Global frequency dictionary from jiten.moe",
            )
            .clicked()
        {
            state.dict.trigger_freq_sync();
        }
        if state.dict.is_checking_freq_update.load(Ordering::Relaxed) {
            ui.spinner();
            ui.label(egui::RichText::new("Checking...").weak().small());
        } else if ui.small_button("Check Updates").clicked() {
            state.dict.trigger_check_freq_version();
        }
    });
}

fn draw_pitch_dict_group(ui: &mut egui::Ui, state: &mut AppState) {
    technical_group(ui, "Pitch Accent Dictionary:", |ui| {
        let status_text = match &state.dict.installed_pitch_metadata {
            Some(meta) => format!(
                "Installed: {} ({} entries, rev {})",
                meta.title, meta.total_entries, meta.revision
            ),
            None => "Status: Not installed - import a Yomitan pitch .zip file".to_string(),
        };
        ui.label(
            egui::RichText::new(status_text)
                .monospace()
                .size(11.0)
                .color(egui::Color32::from_rgb(136, 136, 136)),
        );
        ui.add_space(3.0);
        if let Some(error) = state
            .dict
            .pitch_import_error
            .as_ref()
            .filter(|_| state.steam_deck.is_none())
        {
            ui.colored_label(
                egui::Color32::LIGHT_RED,
                format!("Pitch import failed: {error}"),
            );
        }
        draw_pitch_dict_controls(ui, state);
    });
}

fn draw_pitch_dict_controls(ui: &mut egui::Ui, state: &mut AppState) {
    if state.dict.is_pitch_importing.load(Ordering::Relaxed) {
        let (msg, prog) = read_progress(
            &state.dict.pitch_import_progress,
            "Importing pitch dictionary...",
        );
        ui.add(egui::ProgressBar::new(prog).text(msg).animate(true));
        return;
    }
    ui.horizontal_wrapped(|ui| {
        draw_pitch_import_button(ui, state);
        draw_pitch_remove_button(ui, state);
    });
}

fn draw_pitch_import_button(ui: &mut egui::Ui, state: &mut AppState) {
    let btn_label = if state.dict.installed_pitch_metadata.is_some() {
        "Replace Pitch Dictionary…"
    } else {
        "Import Pitch Dictionary…"
    };
    let dialog_busy = state.steam_deck.is_none() && state.ui.is_file_dialog_open();
    if ui
        .add_enabled(!dialog_busy, egui::Button::new(btn_label))
        .on_hover_text("Import a local Yomitan-format pitch accent dictionary (.zip)")
        .clicked()
    {
        open_pitch_dict_picker(ui, state);
    }
}

fn open_pitch_dict_picker(ui: &egui::Ui, state: &mut AppState) {
    if let Some(deck) = &mut state.steam_deck {
        let (tx, rx) = crossbeam_channel::bounded(1);
        deck.pitch_picker = Some(rx);
        deck.file_picker = Some(crate::ui::file_picker::FilePicker::new(
            crate::ui::file_picker::FilePickerConfig {
                title: "Import pitch dictionary".to_string(),
                initial: std::path::PathBuf::new(),
                mode: crate::ui::file_picker::FilePickerMode::File {
                    extension: Some("zip"),
                },
            },
            move |path| {
                let _ = tx.send(path);
            },
        ));
    } else {
        state.open_pitch_dict_dialog(ui.ctx());
    }
}

fn draw_pitch_remove_button(ui: &mut egui::Ui, state: &mut AppState) {
    if state.dict.installed_pitch_metadata.is_none() {
        return;
    }
    if ui
        .small_button("Remove")
        .on_hover_text("Remove the installed pitch accent dictionary")
        .clicked()
    {
        match state.dict.remove_pitch_dict() {
            Ok(()) => {
                crate::dict::lookup::invalidate_scan_cache();
                state.bank.invalidate_dict_entries_cache();
                state.info("Removed pitch accent dictionary.");
            }
            Err(e) => {
                state.error(format!("Failed to remove pitch dictionary: {e}"));
            }
        }
    }
}

/// Desktop UI scale selector (Auto = based on the monitor resolution, 4K = 100%).
fn draw_interface_scale_group(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    technical_group(ui, "Interface Scale:", |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.add_sized(
                [130.0, 18.0],
                egui::Label::new(
                    egui::RichText::new("UI Scale:")
                        .monospace()
                        .size(11.0)
                        .color(egui::Color32::from_rgb(153, 153, 153)),
                ),
            )
            .on_hover_text(
                "Scales all Michadame windows. Auto picks a scale from the monitor resolution \
                 (4K = 100%, 1440p ≈ 83%, 1080p = 75%) on top of the OS display scaling.",
            );
            changed |= draw_interface_scale_combo(ui, state);
        });
    });
    changed
}

fn draw_interface_scale_combo(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    use crate::ui::scaling;

    let auto_pct = (state.ui.scale.auto.unwrap_or(1.0) * 100.0).round();
    let mut selected = state.ui.scale.manual;
    egui::ComboBox::from_id_source("ui_scale_selector")
        .width(220.0)
        .selected_text(
            egui::RichText::new(format_ui_scale_label(selected, auto_pct))
                .monospace()
                .size(11.0),
        )
        .show_ui(ui, |ui| {
            let options = std::iter::once(None)
                .chain(scaling::MANUAL_SCALE_PRESETS.iter().copied().map(Some));
            for option in options {
                ui.selectable_value(
                    &mut selected,
                    option,
                    egui::RichText::new(format_ui_scale_label(option, auto_pct))
                        .monospace()
                        .size(11.0),
                );
            }
        });
    if selected != state.ui.scale.manual {
        state.ui.scale.manual = selected;
        crate::config::save_config(state);
        ui.ctx().request_repaint_of(egui::ViewportId::ROOT);
        return true;
    }
    false
}

fn draw_hotkeys_tab(ui: &mut egui::Ui) {
    technical_group(ui, "Keyboard Shortcuts:", |ui| {
        let mid = KEYBOARD_SHORTCUTS.len().div_ceil(2);
        let (left_shortcuts, right_shortcuts) = KEYBOARD_SHORTCUTS.split_at(mid);
        two_columns(ui, |col1, col2| {
            draw_hotkey_grid(col1, "hotkeys_grid_left", left_shortcuts);
            draw_hotkey_grid(col2, "hotkeys_grid_right", right_shortcuts);
        });
    });
}

fn draw_hotkey_grid(col: &mut egui::Ui, id: &str, list: &[HotkeyEntry]) {
    let col_w = col.available_width();
    let header_color = egui::Color32::from_rgb(119, 119, 119);
    let action_w = (col_w - 115.0 - 16.0).max(80.0);
    egui::Grid::new(id)
        .striped(true)
        .num_columns(2)
        .min_col_width(115.0)
        .spacing([12.0, 5.0])
        .show(col, |ui| {
            ui.label(
                egui::RichText::new("Key")
                    .monospace()
                    .size(11.0)
                    .strong()
                    .color(header_color),
            );
            ui.label(
                egui::RichText::new("Action")
                    .monospace()
                    .size(11.0)
                    .strong()
                    .color(header_color),
            );
            ui.end_row();
            for entry in list {
                draw_hotkey_row(ui, *entry, action_w);
            }
        });
}

fn draw_hotkey_row(ui: &mut egui::Ui, entry: HotkeyEntry, action_w: f32) {
    ui.add_sized(
        [115.0, 18.0],
        egui::Label::new(
            egui::RichText::new(entry.key)
                .monospace()
                .size(11.0)
                .strong()
                .color(egui::Color32::WHITE),
        ),
    );
    ui.add_sized(
        [action_w, 18.0],
        egui::Label::new(
            egui::RichText::new(entry.action)
                .size(11.0)
                .color(egui::Color32::from_rgb(208, 208, 208)),
        ),
    );
    ui.end_row();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn measure_controls_content_width(state: &mut AppState, tab: SettingsTab) -> (f32, f32) {
        let ctx = egui::Context::default();
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            "roboto_slab".to_owned(),
            egui::FontData::from_static(include_bytes!("../../assets/RobotoSlab-Regular.ttf"))
                .tweak(egui::FontTweak {
                    scale: 1.05,
                    ..Default::default()
                }),
        );
        fonts
            .families
            .get_mut(&egui::FontFamily::Proportional)
            .unwrap()
            .push("roboto_slab".to_owned());
        fonts
            .families
            .get_mut(&egui::FontFamily::Monospace)
            .unwrap()
            .push("roboto_slab".to_owned());
        ctx.set_fonts(fonts);
        crate::ui::setup_style(&ctx);

        // Install a 160x160 logo texture matching the real desktop window header
        let logo_img = egui::ColorImage::new([160, 160], egui::Color32::WHITE);
        state.logo_texture = Some(ctx.load_texture("logo", logo_img, Default::default()));
        state.ui.active_settings_tab = tab;

        let mut measured_content_w = 0.0f32;
        let mut measured_inner_w = 0.0f32;

        // Run 3 passes so ScrollArea & Frame/Grid/ComboBox sizing fully settle
        for _ in 0..3 {
            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    crate::ui::CONTROLS_WINDOW_SIZE,
                )),
                ..Default::default()
            };
            let _ = ctx.run(raw_input, |ctx| {
                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::none()
                            .fill(egui::Color32::from_rgb(26, 26, 26))
                            .inner_margin(egui::Margin::same(8.0)),
                    )
                    .show(ctx, |ui| {
                        let max_panel_w = ui
                            .available_width()
                            .max(crate::ui::CONTROLS_MIN_CONTENT_WIDTH);
                        let scroll_out = egui::ScrollArea::both()
                            .id_source("desktop_settings_scroll_test")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.set_max_width(max_panel_w);
                                ui.set_width(max_panel_w);
                                layout_top_ui(ui, state);
                            });
                        measured_content_w = scroll_out.content_size.x;
                        measured_inner_w = scroll_out.inner_rect.width();
                    });
            });
        }
        (measured_content_w, measured_inner_w)
    }

    #[test]
    fn controls_window_fits_default_width_without_horizontal_scrollbar() {
        let mut state = AppState::default();
        // Prevent auto-discovery thread during layout test
        state.ps5.config.auto_discover_on_tab_open = false;
        state.ps5.controller_status = crate::ps5::Ps5DualSenseStatus {
            connected: true,
            is_edge: false,
            is_wireless: false,
            haptics_audio_connected: true,
            vendor_id: 0x054c,
            product_id: 0x0ce6,
            name: "DualSense Wireless Controller".to_string(),
        };
        state.ps5.test_controller_override = Some(true);

        let (shaders_w, inner_w) = measure_controls_content_width(&mut state, SettingsTab::Shaders);
        println!("Shaders tab: content_size.x={shaders_w:.1}, inner_rect.w={inner_w:.1}");
        assert!(
            shaders_w <= inner_w + 0.5,
            "Shaders tab content_size.x {shaders_w:.1}px exceeded ScrollArea inner_rect {inner_w:.1}px (triggers horizontal scrollbar)"
        );

        state.scaler_filter.store(
            crate::video::types::ScalerFilter::Fsr1 as u8,
            std::sync::atomic::Ordering::Relaxed,
        );
        let (fsr_w, fsr_inner_w) = measure_controls_content_width(&mut state, SettingsTab::Shaders);
        assert!(
            fsr_w <= fsr_inner_w + 0.5,
            "Shaders tab (FSR 1.0) content_size.x {fsr_w:.1}px exceeded ScrollArea inner_rect {fsr_inner_w:.1}px (triggers horizontal scrollbar)"
        );

        // Also check PS5 tab with active PSN login form + saved console
        state.ps5.psn_login_url =
            "https://auth.api.sonyentertainmentnetwork.com/2.0/oauth/authorize?duid=test"
                .to_string();
        state.ps5.config.consoles.push(crate::ps5::Ps5ConsoleEntry {
            id: "ps5:1".to_string(),
            nickname: "Living Room PS5 Pro".to_string(),
            host: "192.168.1.50".to_string(),
            mac: "aa:bb:cc:dd:ee:ff".to_string(),
            regist_key_hex: "31323334353637380000000000000000".to_string(),
            rp_key_hex: "00112233445566778899aabbccddeeff".to_string(),
            psn_duid_hex: "deadbeef".to_string(),
            ..Default::default()
        });
        state.ps5.config.selected_console_id = "ps5:1".to_string();

        let (ps5_w, inner_w_ps5) = measure_controls_content_width(&mut state, SettingsTab::Ps5);
        println!("PS5 tab: content_size.x={ps5_w:.1}, inner_rect.w={inner_w_ps5:.1}");
        assert!(
            ps5_w <= inner_w_ps5 + 0.5,
            "PS5 tab content_size.x {ps5_w:.1}px exceeded ScrollArea inner_rect {inner_w_ps5:.1}px (triggers horizontal scrollbar)"
        );
    }
}
