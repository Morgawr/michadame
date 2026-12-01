use crate::app::AppState;
use crate::config;
use crate::pc88::{Pc88Command, Pc88Config, Pc88MediaSlot, RetroPcSystem};
use crate::pc98::savestate::{self, SaveStateMeta, SAVE_SLOT_COUNT};
use crate::pc98::{Pc98Command, Pc98Config, Pc98MediaSlot};
use crate::ui::controls::{
    percent_slider_range, slider_item, sub_heading, technical_group, technical_separator,
    two_columns,
};
use eframe::egui;
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct SystemTabSpec {
    system: RetroPcSystem,
    label: &'static str,
    tooltip: &'static str,
}

#[derive(Clone, Copy)]
struct ActionButtonStyle {
    text: egui::Color32,
    fill: egui::Color32,
    stroke: egui::Color32,
    strong: bool,
}

#[derive(Clone, Copy)]
struct StringComboSpec {
    label: &'static str,
    id: &'static str,
    width: f32,
    options: &'static [(&'static str, &'static str)],
    show_raw_value: bool,
}

#[derive(Clone, Copy)]
struct U32ComboSpec {
    label: &'static str,
    id: &'static str,
    width: f32,
    options: &'static [(u32, &'static str)],
    fallback: &'static str,
}

#[derive(Clone, Copy)]
struct Pc98MediaRowSpec {
    label: &'static str,
    slot: Pc98MediaSlot,
    hint: &'static str,
    live_swappable: bool,
}

#[derive(Clone, Copy)]
struct Pc88MediaRowSpec {
    label: &'static str,
    slot: Pc88MediaSlot,
    hint: &'static str,
    live_swappable: bool,
}

struct GameCountSummary {
    total: usize,
    filtered: usize,
    has_filter: bool,
}

struct GamePickerOutcome {
    picked_idx: Option<usize>,
    changed: bool,
}

struct FuzzyMatchButton {
    short_title: String,
    full_label: String,
    is_selected: bool,
}

enum SlotCardAction {
    Select(u8),
    Save(u8),
    Load(u8),
    Delete(u8),
}

struct SaveStatesContext {
    system: RetroPcSystem,
    game_key: String,
    game_title: String,
    is_active: bool,
    active_slot: u8,
    slots_meta: [Option<SaveStateMeta>; SAVE_SLOT_COUNT],
    states_root: PathBuf,
    id_src: &'static str,
}

#[derive(Clone, Copy)]
struct SlotCardLayout {
    thumb_w: f32,
    thumb_h: f32,
    frame_margin: f32,
}

#[derive(Clone, Copy)]
struct SlotCardState {
    slot: u8,
    is_selected: bool,
    is_active: bool,
    tex_id: Option<egui::TextureId>,
    layout: SlotCardLayout,
}

const RETRO_SYSTEM_TABS: [SystemTabSpec; 2] = [
    SystemTabSpec {
        system: RetroPcSystem::Pc98,
        label: "NEC PC-9801 / PC-9821 (NP2kai)",
        tooltip: "Configure and launch 16-bit/32-bit NEC PC-98 games (Neko Project II Kai)",
    },
    SystemTabSpec {
        system: RetroPcSystem::Pc88,
        label: "NEC PC-8801 (Quasi88)",
        tooltip: "Configure and launch 8-bit NEC PC-8801 / PC-8801mkIISR games (Quasi88)",
    },
];

const STOP_BTN_STYLE: ActionButtonStyle = ActionButtonStyle {
    text: egui::Color32::from_rgb(255, 204, 204),
    fill: egui::Color32::from_rgb(90, 24, 24),
    stroke: egui::Color32::from_rgb(122, 40, 40),
    strong: false,
};

const RESET_BTN_STYLE: ActionButtonStyle = ActionButtonStyle {
    text: egui::Color32::from_rgb(255, 235, 180),
    fill: egui::Color32::from_rgb(70, 50, 18),
    stroke: egui::Color32::from_rgb(120, 88, 30),
    strong: false,
};

const MENU_BTN_STYLE: ActionButtonStyle = ActionButtonStyle {
    text: egui::Color32::from_rgb(200, 230, 255),
    fill: egui::Color32::from_rgb(24, 52, 82),
    stroke: egui::Color32::from_rgb(44, 88, 136),
    strong: false,
};

const BOOT_BTN_STYLE: ActionButtonStyle = ActionButtonStyle {
    text: egui::Color32::from_rgb(210, 255, 220),
    fill: egui::Color32::from_rgb(24, 72, 42),
    stroke: egui::Color32::from_rgb(42, 118, 68),
    strong: true,
};

const PC98_MODELS: &[(&str, &str)] = &[
    ("PC-9801VX", "PC-9801VX (80286 / Standard)"),
    ("PC-9801VM", "PC-9801VM (V30)"),
    ("PC-286", "EPSON PC-286"),
];

const PC98_BASE_CLOCKS: &[(&str, &str)] = &[
    ("2.4576 MHz", "2.4576 MHz (Standard)"),
    ("1.9968 MHz", "1.9968 MHz (5MHz/10MHz series)"),
];

const PC98_CLOCK_MULTS: &[(u32, &str)] = &[
    (2, "2x (~5 MHz)"),
    (4, "4x (~10 MHz)"),
    (5, "5x (~12 MHz)"),
    (8, "8x (~20 MHz - 386)"),
    (12, "12x (~30 MHz - 486)"),
    (16, "16x (~40 MHz - 486DX)"),
    (20, "20x (~50 MHz - Pentium)"),
    (32, "32x (~78 MHz)"),
    (42, "42x (~103 MHz)"),
];

const PC98_RAM_SIZES: &[(u32, &str)] = &[
    (1, "1 MB (640KB + EMS)"),
    (3, "3 MB"),
    (7, "7 MB"),
    (13, "13 MB"),
    (16, "16 MB (Standard Extended)"),
    (32, "32 MB"),
    (64, "64 MB"),
    (128, "128 MB"),
];

const PC98_SOUND_BOARDS: &[(&str, &str)] = &[
    ("PC9801-86", "PC-9801-86 (YM2608 OPNA + PCM)"),
    ("PC9801-26K + 86", "PC-9801-26K + 86"),
    ("PC9801-26K", "PC-9801-26K (YM2203 OPN)"),
    ("Speak board", "Speak Board (YM2608)"),
    ("Spark board", "Spark Board"),
    ("Sound Orchestra", "Sound Orchestra (YM2203 + OPL2)"),
    ("PC9801-118", "PC-9801-118 (CS4231 + OPL3)"),
    ("None", "None"),
];

const PC98_GDCS: &[(&str, &str)] = &[
    ("uPD7220", "uPD7220 (Standard)"),
    ("uPD72020", "uPD72020 (Enhanced)"),
];

const PC88_BASIC_MODES: &[(&str, &str)] = &[
    ("N88 V2", "N88-BASIC V2 (PC-8801mkIISR/FR/MR)"),
    ("N88 V1H", "N88-BASIC V1H (High-Speed V1)"),
    ("N88 V1S", "N88-BASIC V1S (Standard V1)"),
    ("N", "N-BASIC (PC-8001 Mode)"),
];

const PC88_CPU_CLOCKS: &[(&str, &str)] = &[
    ("4", "4 MHz (Standard Z80A)"),
    ("8", "8 MHz (FE / FH / MH / MA)"),
    ("16", "16 MHz (Overclock)"),
    ("32", "32 MHz (Turbo)"),
    ("64", "64 MHz (Max Turbo)"),
    ("2", "2 MHz (Underclock)"),
    ("1", "1 MHz (Slow)"),
];

const PC88_SUB_CPU_MODES: &[(u32, &str)] = &[
    (0, "0: Run During Disk Access"),
    (1, "1: Sync Both CPUs During Disk"),
    (2, "2: Always Run Both CPUs"),
];

const PC88_SCREEN_SIZES: &[(&str, &str)] = &[
    ("full", "Full (640x400 Standard)"),
    ("half", "Half (320x200 Low-Res)"),
];

const PC88_SOUND_BOARDS: &[(&str, &str)] = &[
    ("OPNA", "Sound Board II (YM2608 OPNA)"),
    ("OPN", "Sound Board (YM2203 OPN)"),
];

const PC98_MODEL_COMBO: StringComboSpec = StringComboSpec {
    label: "PC-98 Model:",
    id: "pc98_model_combo",
    width: 200.0,
    options: PC98_MODELS,
    show_raw_value: false,
};

const PC98_BASE_CLOCK_COMBO: StringComboSpec = StringComboSpec {
    label: "Base Clock:",
    id: "pc98_base_clock",
    width: 200.0,
    options: PC98_BASE_CLOCKS,
    show_raw_value: true,
};

const PC98_CLOCK_MULT_COMBO: U32ComboSpec = U32ComboSpec {
    label: "Clock Multiplier:",
    id: "pc98_clock_mult",
    width: 200.0,
    options: PC98_CLOCK_MULTS,
    fallback: "16x",
};

const PC98_RAM_SIZE_COMBO: U32ComboSpec = U32ComboSpec {
    label: "RAM Size:",
    id: "pc98_ram_size",
    width: 200.0,
    options: PC98_RAM_SIZES,
    fallback: "16 MB (Standard Extended)",
};

const PC88_BASIC_MODE_COMBO: StringComboSpec = StringComboSpec {
    label: "BASIC Mode:",
    id: "pc88_basic_mode_combo",
    width: 210.0,
    options: PC88_BASIC_MODES,
    show_raw_value: false,
};

const PC88_CPU_CLOCK_COMBO: StringComboSpec = StringComboSpec {
    label: "CPU Clock:",
    id: "pc88_cpu_clock",
    width: 210.0,
    options: PC88_CPU_CLOCKS,
    show_raw_value: false,
};

const PC88_SUB_CPU_COMBO: U32ComboSpec = U32ComboSpec {
    label: "Sub-CPU Mode:",
    id: "pc88_sub_cpu_mode",
    width: 210.0,
    options: PC88_SUB_CPU_MODES,
    fallback: "0: Run During Disk Access",
};

const PC88_SCREEN_SIZE_COMBO: StringComboSpec = StringComboSpec {
    label: "Screen Size:",
    id: "pc88_screen_size",
    width: 210.0,
    options: PC88_SCREEN_SIZES,
    show_raw_value: false,
};

const PC98_FDD_MEDIA_ROWS: [Pc98MediaRowSpec; 2] = [
    Pc98MediaRowSpec {
        label: "FDD 1 (Floppy A:):",
        slot: Pc98MediaSlot::Fdd1,
        hint: ".d88, .fdi, .hdm, .xdf, .2hd, .dup",
        live_swappable: true,
    },
    Pc98MediaRowSpec {
        label: "FDD 2 (Floppy B:):",
        slot: Pc98MediaSlot::Fdd2,
        hint: ".d88, .fdi, .hdm, .xdf, .2hd, .dup",
        live_swappable: true,
    },
];

const PC98_STORAGE_MEDIA_ROWS: [Pc98MediaRowSpec; 3] = [
    Pc98MediaRowSpec {
        label: "HDD 1 (SASI/IDE #0):",
        slot: Pc98MediaSlot::Hdd1,
        hint: ".hdi, .nhd, .thd, .vhd, .slh",
        live_swappable: false,
    },
    Pc98MediaRowSpec {
        label: "HDD 2 (SASI/IDE #1):",
        slot: Pc98MediaSlot::Hdd2,
        hint: ".hdi, .nhd, .thd, .vhd, .slh",
        live_swappable: false,
    },
    Pc98MediaRowSpec {
        label: "CD-ROM (ISO/CUE):",
        slot: Pc98MediaSlot::CdRom,
        hint: ".cue, .ccd, .iso, .mds",
        live_swappable: false,
    },
];

const SLOT_GRID_SPACING: f32 = 6.0;
const SLOT_GRID_COLS: usize = 4;

fn retro_button(label: &str, style: ActionButtonStyle) -> egui::Button<'_> {
    let mut text = egui::RichText::new(label).size(11.0).color(style.text);
    if style.strong {
        text = text.strong();
    }
    egui::Button::new(text)
        .fill(style.fill)
        .stroke(egui::Stroke::new(1.0_f32, style.stroke))
        .rounding(egui::Rounding::ZERO)
}

fn fixed_row_label(ui: &mut egui::Ui, label: &str, width: f32) {
    ui.add_sized(
        [width, 20.0],
        egui::Label::new(
            egui::RichText::new(label)
                .monospace()
                .size(11.0)
                .color(egui::Color32::from_rgb(170, 170, 170)),
        ),
    );
}

fn draw_passthrough_status_label(ui: &mut egui::Ui, enabled: bool) {
    let (icon, label, color) = if enabled {
        (
            "⌨",
            "Passthrough Active (Shift+Tab to pause)",
            egui::Color32::from_rgb(140, 240, 140),
        )
    } else {
        (
            "🚫",
            "Input Paused (Shift+Tab to resume)",
            egui::Color32::from_rgb(255, 130, 130),
        )
    };
    ui.label(
        egui::RichText::new(format!("{icon} {label}"))
            .monospace()
            .size(10.5)
            .color(color),
    );
}

fn draw_status_spinner_row(ui: &mut egui::Ui, status: Option<&str>) {
    let Some(msg) = status else {
        return;
    };
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.spinner();
        ui.label(
            egui::RichText::new(msg)
                .monospace()
                .size(11.0)
                .color(egui::Color32::from_rgb(251, 191, 36)),
        );
    });
}

fn draw_string_combo_row(ui: &mut egui::Ui, current: &mut String, spec: StringComboSpec) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.add_sized(
            [130.0, 18.0],
            egui::Label::new(
                egui::RichText::new(spec.label)
                    .monospace()
                    .size(11.0)
                    .color(egui::Color32::from_rgb(153, 153, 153)),
            ),
        );
        let selected_text = if spec.show_raw_value {
            current.as_str()
        } else {
            spec.options
                .iter()
                .find(|(v, _)| *v == current.as_str())
                .map(|(_, l)| *l)
                .unwrap_or(current.as_str())
        };
        egui::ComboBox::from_id_source(spec.id)
            .selected_text(selected_text)
            .width(spec.width)
            .show_ui(ui, |ui| {
                for (val, label) in spec.options {
                    changed |= ui
                        .selectable_value(current, (*val).to_string(), *label)
                        .changed();
                }
            });
    });
    changed
}

fn draw_u32_combo_row(ui: &mut egui::Ui, current: &mut u32, spec: U32ComboSpec) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.add_sized(
            [130.0, 18.0],
            egui::Label::new(
                egui::RichText::new(spec.label)
                    .monospace()
                    .size(11.0)
                    .color(egui::Color32::from_rgb(153, 153, 153)),
            ),
        );
        let selected_text = spec
            .options
            .iter()
            .find(|(v, _)| *v == *current)
            .map(|(_, l)| *l)
            .unwrap_or(spec.fallback);
        egui::ComboBox::from_id_source(spec.id)
            .selected_text(selected_text)
            .width(spec.width)
            .show_ui(ui, |ui| {
                for (val, label) in spec.options {
                    changed |= ui.selectable_value(current, *val, *label).changed();
                }
            });
    });
    changed
}

fn format_select_game_label(summary: GameCountSummary) -> String {
    if summary.total == 0 {
        "Select Game:".to_string()
    } else if summary.has_filter {
        format!("Select Game ({}/{}):", summary.filtered, summary.total)
    } else {
        format!("Select Game ({}):", summary.total)
    }
}

fn draw_fuzzy_match_button(ui: &mut egui::Ui, chip: FuzzyMatchButton) -> bool {
    let (text, fill, stroke) = if chip.is_selected {
        (
            egui::Color32::from_rgb(220, 255, 220),
            egui::Color32::from_rgb(28, 74, 44),
            egui::Color32::from_rgb(56, 138, 84),
        )
    } else {
        (
            egui::Color32::from_rgb(200, 220, 245),
            egui::Color32::from_rgb(30, 38, 52),
            egui::Color32::from_rgb(58, 76, 104),
        )
    };
    let btn = egui::Button::new(
        egui::RichText::new(chip.short_title)
            .monospace()
            .size(10.5)
            .color(text),
    )
    .fill(fill)
    .stroke(egui::Stroke::new(1.0_f32, stroke))
    .rounding(egui::Rounding::ZERO);
    ui.add(btn).on_hover_text(chip.full_label).clicked()
}

fn draw_mounted_media_summary(ui: &mut egui::Ui, mounted_parts: &[String]) {
    if mounted_parts.is_empty() {
        return;
    }
    ui.add_space(2.0);
    ui.label(
        egui::RichText::new(format!(
            "Mounted Media  ->  {}",
            mounted_parts.join("   |   ")
        ))
        .monospace()
        .size(10.5)
        .color(egui::Color32::from_rgb(130, 200, 150)),
    );
}

fn path_or_none(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

fn text_edit_height(state: &AppState) -> f32 {
    if state.steam_deck.is_some() {
        40.0
    } else {
        20.0
    }
}

pub fn draw_pc98_tab(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = draw_retro_system_selector(ui, state);
    ui.add_space(4.0);
    changed |= match state.retro_pc_system {
        RetroPcSystem::Pc98 => draw_pc98_system_section(ui, state),
        RetroPcSystem::Pc88 => draw_pc88_system_section(ui, state),
    };
    changed
}

fn draw_retro_system_selector(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    egui::Frame::none()
        .fill(egui::Color32::from_rgb(22, 22, 22))
        .stroke(egui::Stroke::new(
            1.0_f32,
            egui::Color32::from_rgb(53, 53, 53),
        ))
        .inner_margin(egui::Margin::symmetric(10.0, 6.0))
        .rounding(egui::Rounding::ZERO)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("Retro PC System:")
                        .monospace()
                        .size(11.0)
                        .strong()
                        .color(egui::Color32::from_rgb(224, 224, 224)),
                );
                ui.add_space(6.0);
                for spec in RETRO_SYSTEM_TABS {
                    changed |= draw_retro_system_tab_button(ui, state, spec);
                }
            });
        });
    changed
}

fn system_tab_style(is_selected: bool) -> ActionButtonStyle {
    if is_selected {
        BOOT_BTN_STYLE
    } else {
        ActionButtonStyle {
            text: egui::Color32::from_rgb(165, 165, 165),
            fill: egui::Color32::from_rgb(34, 34, 34),
            stroke: egui::Color32::from_rgb(60, 60, 60),
            strong: true,
        }
    }
}

fn draw_retro_system_tab_button(
    ui: &mut egui::Ui,
    state: &mut AppState,
    spec: SystemTabSpec,
) -> bool {
    let style = system_tab_style(state.retro_pc_system == spec.system);
    let btn = egui::Button::new(
        egui::RichText::new(spec.label)
            .monospace()
            .size(11.0)
            .strong()
            .color(style.text),
    )
    .fill(style.fill)
    .stroke(egui::Stroke::new(1.0_f32, style.stroke))
    .rounding(egui::Rounding::ZERO);

    if ui
        .add_sized([240.0, 22.0], btn)
        .on_hover_text(spec.tooltip)
        .clicked()
        && state.retro_pc_system != spec.system
    {
        select_retro_system(state, spec.system);
        return true;
    }
    false
}

fn select_retro_system(state: &mut AppState, sys: RetroPcSystem) {
    state.retro_pc_system = sys;
    if state.steam_deck.is_some() && !state.ui.video_window_open {
        let source = match sys {
            RetroPcSystem::Pc88 => crate::steam_deck::Source::Pc88,
            RetroPcSystem::Pc98 => crate::steam_deck::Source::Pc98,
        };
        crate::steam_deck::change_source(state, source);
    }
    config::save_config(state);
}

fn draw_pc98_system_section(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = draw_pc98_power_group(ui, state);
    ui.add_space(4.0);
    changed |= draw_pc98_library_and_drives_group(ui, state);
    ui.add_space(4.0);
    technical_group(ui, "", |ui| {
        draw_save_states_section(ui, state, RetroPcSystem::Pc98, &mut changed);
    });
    ui.add_space(4.0);
    changed |= draw_pc98_hardware_group(ui, state);
    changed
}

fn draw_pc98_power_group(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    technical_group(
        ui,
        "NEC PC-9801 / PC-9821 Emulator (Neko Project II Kai):",
        |ui| {
            ui.horizontal_wrapped(|ui| {
                if state.pc98.is_active {
                    changed |= draw_pc98_active_power_controls(ui, state);
                } else {
                    changed |= draw_pc98_boot_button(ui, state);
                }
            });
            draw_status_spinner_row(ui, state.pc98.status_message.as_deref());
        },
    );
    changed
}

fn draw_pc98_active_power_controls(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    if ui
        .add(retro_button("⏹ Power Off PC-98", STOP_BTN_STYLE))
        .clicked()
    {
        state.stop_stream(ui.ctx());
        state.info("PC-98 emulator powered off.");
        changed = true;
    }
    if ui
        .add(retro_button("🔄 Reset PC-98", RESET_BTN_STYLE))
        .on_hover_text("Warm-reset the emulated PC-98 (use after swapping boot floppies)")
        .clicked()
    {
        state.pc98.send_command(Pc98Command::Reset);
    }
    if ui
        .add(retro_button("⚙ NP2 OSD Menu (F12)", MENU_BTN_STYLE))
        .on_hover_text(
            "Toggle the internal Neko Project II Kai on-screen menu (rendered inside the CRT)",
        )
        .clicked()
    {
        state.pc98.send_command(Pc98Command::TriggerMenu);
    }
    draw_passthrough_status_label(ui, state.pc98.passthrough_enabled);
    changed
}

fn draw_pc98_boot_button(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    if ui
        .add(retro_button("🖥 Boot PC-98 Monitor", BOOT_BTN_STYLE))
        .on_hover_text(
            "Boot the embedded NEC PC-98 computer directly inside Michadame's CRT monitor",
        )
        .clicked()
    {
        state.start_pc98_mode(ui.ctx());
        return true;
    }
    false
}

fn draw_pc98_library_and_drives_group(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    technical_group(ui, "PC-98 Game Library & Disk Media:", |ui| {
        draw_game_library_section(ui, state, &mut changed);
        ui.add_space(4.0);
        egui::CollapsingHeader::new(
            egui::RichText::new("Advanced: Manual Disk Drives & Media (FDD / HDD / CD-ROM)")
                .monospace()
                .size(11.0)
                .color(egui::Color32::from_rgb(170, 170, 170)),
        )
        .id_source("pc98_advanced_manual_drives")
        .default_open(false)
        .show(ui, |ui| {
            changed |= draw_pc98_manual_drives(ui, state);
        });
    });
    changed
}

fn draw_pc98_manual_drives(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    for spec in PC98_FDD_MEDIA_ROWS {
        changed |= draw_media_row(ui, state, spec);
    }
    technical_separator(ui);
    for spec in PC98_STORAGE_MEDIA_ROWS {
        changed |= draw_media_row(ui, state, spec);
    }
    changed
}

fn draw_pc98_hardware_group(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    technical_group(
        ui,
        "PC-98 Hardware Configuration (Applies on Next Boot):",
        |ui| {
            two_columns(ui, |col1, col2| {
                changed |= draw_pc98_architecture_column(col1, state);
                changed |= draw_pc98_audio_peripherals_column(col2, state);
            });
        },
    );
    changed
}

fn draw_pc98_architecture_column(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    sub_heading(ui, "System Architecture:");
    let mut changed = draw_string_combo_row(ui, &mut state.pc98.config.model, PC98_MODEL_COMBO);
    changed |= draw_string_combo_row(ui, &mut state.pc98.config.base_clock, PC98_BASE_CLOCK_COMBO);
    changed |= draw_u32_combo_row(ui, &mut state.pc98.config.clock_mult, PC98_CLOCK_MULT_COMBO);
    changed |= draw_u32_combo_row(ui, &mut state.pc98.config.ram_mb, PC98_RAM_SIZE_COMBO);
    if changed {
        config::save_config(state);
    }
    changed
}

fn draw_pc98_audio_peripherals_column(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    sub_heading(ui, "Audio & Peripherals:");
    let mut changed = draw_string_combo_row(
        ui,
        &mut state.pc98.config.sound_board,
        StringComboSpec {
            label: "Sound Board:",
            id: "pc98_sound_board",
            width: 220.0,
            options: PC98_SOUND_BOARDS,
            show_raw_value: false,
        },
    );
    changed |= draw_string_combo_row(
        ui,
        &mut state.pc98.config.gdc_type,
        StringComboSpec {
            label: "GDC Renderer:",
            id: "pc98_gdc",
            width: 220.0,
            options: PC98_GDCS,
            show_raw_value: true,
        },
    );
    changed |= draw_pc98_peripheral_toggles(ui, state);
    if changed {
        config::save_config(state);
    }
    changed
}

fn draw_pc98_peripheral_toggles(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    if ui
        .checkbox(
            &mut state.pc98.config.floppy_seek_sound,
            "Mechanical Floppy Drive Seek Sound",
        )
        .on_hover_text("Emulates the authentic mechanical stepper motor sounds of the PC-98 5.25\" / 3.5\" floppy drives (applies immediately)")
        .changed()
    {
        if state.pc98.is_active {
            state
                .pc98
                .send_command(Pc98Command::UpdateOptions(Box::new(
                    state.pc98.config.clone(),
                )));
        }
        changed = true;
    }
    changed |= ui
        .checkbox(
            &mut state.pc98.config.fast_memcheck,
            "Fast BIOS Memory Check on Boot",
        )
        .on_hover_text("Skips the slow RAM count-up during the PC-98 power-on self-test")
        .changed();
    changed |= draw_pc98_input_toggles(ui, state);
    changed
}

fn draw_pc98_input_toggles(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    if ui
        .checkbox(
            &mut state.pc98.config.numpad_arrow_keys,
            "Arrow Keys Send PC-98 Numpad (2/4/6/8)",
        )
        .on_hover_text("Sends PC-98 Tenkey 8/2/4/6 scan codes when pressing Arrow keys, required for directional movement in most PC-98 games (applies immediately)")
        .changed()
    {
        state.pc98.release_all_inputs();
        changed = true;
    }
    changed |= slider_item(
        ui,
        "Mouse Sensitivity:",
        percent_slider_range(&mut state.pc98.config.mouse_sensitivity, 0.05..=2.0, 2.0),
        Some("Scales PC-98 bus mouse speed (applies immediately while running)"),
    )
    .changed();
    changed
}

fn draw_game_library_section(ui: &mut egui::Ui, state: &mut AppState, changed: &mut bool) {
    *changed |= draw_pc98_games_dir_row(ui, state);
    *changed |= draw_pc98_dos_hdd_row(ui, state);
    technical_separator(ui);

    let total_games = state.pc98.games_list.len();
    let has_active_filter = !state.pc98.game_filter.trim().is_empty();
    let filtered_indices: Arc<[usize]> = if total_games > 0 {
        state.pc98.filtered_game_indices()
    } else {
        Arc::from([])
    };
    let selected_idx = state
        .pc98
        .games_list
        .iter()
        .position(|g| g.id == state.pc98.config.selected_game);

    let mut outcome = draw_pc98_game_selector_row(ui, state, &filtered_indices, selected_idx);
    if total_games > 0 && has_active_filter {
        if let Some(idx) = draw_pc98_fuzzy_matches_bar(ui, state, &filtered_indices, selected_idx) {
            outcome.picked_idx = Some(idx);
        }
    }
    if let Some(idx) = outcome.picked_idx {
        apply_pc98_game_pick(ui, state, idx);
        outcome.changed = true;
    }
    if let Some(idx) = selected_idx {
        outcome.changed |= draw_pc98_active_game_media(ui, state, idx);
    }
    *changed |= outcome.changed;
}

fn draw_pc98_games_dir_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        fixed_row_label(ui, "Games Root Folder:", 140.0);
        let avail = (ui.available_width() - 165.0).max(120.0);
        let height = text_edit_height(state);
        if ui
            .add_sized(
                [avail, height],
                egui::TextEdit::singleline(&mut state.pc98.config.games_dir)
                    .hint_text("/path/to/PC98/GameList"),
            )
            .changed()
        {
            config::save_config(state);
            changed = true;
        }
        let dialog_busy = state.steam_deck.is_none() && state.ui.is_file_dialog_open();
        if ui
            .add_enabled(!dialog_busy, egui::Button::new("Browse..."))
            .clicked()
        {
            state.open_pc98_media_dialog(Pc98MediaSlot::GamesDir, ui.ctx());
        }
        changed |= draw_pc98_refresh_library_button(ui, state);
    });
    changed
}

fn draw_pc98_refresh_library_button(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let is_scanning = state.pc98.is_scanning_library;
    let can_refresh = !state.pc98.config.games_dir.trim().is_empty() && !is_scanning;
    let refresh_label = if is_scanning {
        "⏳ Scanning..."
    } else {
        "🔄 Refresh"
    };
    let mut changed = false;
    if ui
        .add_enabled(can_refresh, egui::Button::new(refresh_label))
        .on_hover_text("Scan the root games directory and all subdirectories for PC-98 games")
        .clicked()
    {
        if let Err(e) = state
            .pc98
            .start_background_library_scan(Some(ui.ctx().clone()))
        {
            state.error(format!("Failed to scan PC-98 games folder: {e}"));
        }
        config::save_config(state);
        changed = true;
    }
    if is_scanning {
        ui.spinner();
    }
    changed
}

fn draw_pc98_dos_hdd_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        fixed_row_label(ui, "Base DOS HDD (A:):", 140.0);
        let avail = (ui.available_width() - 135.0).max(120.0);
        let height = text_edit_height(state);
        if ui
            .add_sized(
                [avail, height],
                egui::TextEdit::singleline(&mut state.pc98.config.dos_hdd_path)
                    .hint_text("Master_MSDOS62.hdi (used for non-bootable DOS games)"),
            )
            .changed()
        {
            sync_pc98_dos_hdd_to_selected_game(state);
            config::save_config(state);
            changed = true;
        }
        if ui.button("Browse...").clicked() {
            state.open_pc98_media_dialog(Pc98MediaSlot::DosHdd, ui.ctx());
        }
        let has_dos = !state.pc98.config.dos_hdd_path.is_empty();
        if ui
            .add_enabled(has_dos, egui::Button::new("Clear"))
            .clicked()
        {
            state.pc98.config.dos_hdd_path.clear();
            config::save_config(state);
            changed = true;
        }
    });
    changed
}

fn sync_pc98_dos_hdd_to_selected_game(state: &mut AppState) {
    let requires_dos = state
        .pc98
        .games_list
        .iter()
        .find(|g| g.id == state.pc98.config.selected_game)
        .is_some_and(|g| g.boot_mode.requires_dos_hdd());
    if requires_dos {
        state.pc98.config.hdd1_path = state.pc98.config.dos_hdd_path.trim().to_string();
    }
}

fn draw_pc98_game_selector_row(
    ui: &mut egui::Ui,
    state: &mut AppState,
    filtered_indices: &[usize],
    selected_idx: Option<usize>,
) -> GamePickerOutcome {
    let total_games = state.pc98.games_list.len();
    let label_text = format_select_game_label(GameCountSummary {
        total: total_games,
        filtered: filtered_indices.len(),
        has_filter: !state.pc98.game_filter.trim().is_empty(),
    });
    let mut outcome = GamePickerOutcome {
        picked_idx: None,
        changed: false,
    };
    ui.horizontal_wrapped(|ui| {
        fixed_row_label(ui, &label_text, 140.0);
        if total_games == 0 {
            draw_empty_library_notice(ui, state.pc98.is_scanning_library, "PC-98");
            return;
        }
        outcome.picked_idx = draw_pc98_filter_input(ui, state, filtered_indices);
        if let Some(idx) = draw_pc98_game_combo(ui, state, filtered_indices, selected_idx) {
            outcome.picked_idx = Some(idx);
        }
        outcome.changed |= draw_pc98_launch_game_button(ui, state, selected_idx);
    });
    outcome
}

fn draw_empty_library_notice(ui: &mut egui::Ui, is_scanning: bool, system_name: &str) {
    let empty_msg = if is_scanning {
        format!("⏳ Scanning {system_name} games directory in background...")
    } else {
        "No games scanned yet — set Games Root Folder above and click 🔄 Refresh.".to_string()
    };
    ui.label(
        egui::RichText::new(empty_msg)
            .monospace()
            .size(11.0)
            .color(egui::Color32::from_rgb(136, 136, 136)),
    );
}

fn draw_pc98_filter_input(
    ui: &mut egui::Ui,
    state: &mut AppState,
    filtered_indices: &[usize],
) -> Option<usize> {
    let filter_resp = ui
        .add_sized(
            [155.0, 20.0],
            egui::TextEdit::singleline(&mut state.pc98.game_filter)
                .hint_text("🔎 Fuzzy / Romaji / JP..."),
        )
        .on_hover_text(
            "Search by Japanese (Kanji/Kana), Romaji (e.g. 'ukiuki', 'dokyusei', 'touhou'), English ('island', 'wizardry 6'), or fuzzy abbreviation ('wiz6'). Press Enter to select top match.",
        );
    let picked = if filter_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
        filtered_indices.first().copied()
    } else {
        None
    };
    if !state.pc98.game_filter.is_empty() && ui.small_button("✕").clicked() {
        state.pc98.game_filter.clear();
    }
    picked
}

fn draw_pc98_game_combo(
    ui: &mut egui::Ui,
    state: &AppState,
    filtered_indices: &[usize],
    selected_idx: Option<usize>,
) -> Option<usize> {
    let full_selected_text = selected_idx
        .map(|i| state.pc98.games_list[i].display_label())
        .unwrap_or_else(|| "Choose a PC-98 game to load...".to_string());
    let combo_width = (ui.available_width() - 140.0).clamp(120.0, 320.0);
    let max_cols = ((combo_width / 8.5) as usize).clamp(14, 36);
    let selected_text = truncate_combo_label(&full_selected_text, max_cols);

    let mut picked = None;
    egui::ComboBox::from_id_source("pc98_game_selector_combo")
        .selected_text(selected_text)
        .width(combo_width)
        .show_ui(ui, |ui| {
            picked = draw_pc98_game_combo_items(ui, state, filtered_indices, selected_idx);
        })
        .response
        .on_hover_text(&full_selected_text);
    picked
}

fn draw_pc98_game_combo_items(
    ui: &mut egui::Ui,
    state: &AppState,
    filtered_indices: &[usize],
    selected_idx: Option<usize>,
) -> Option<usize> {
    if filtered_indices.is_empty() {
        ui.label(
            egui::RichText::new("No matching games found.")
                .monospace()
                .size(10.5)
                .color(egui::Color32::from_rgb(180, 120, 120)),
        );
        return None;
    }
    let mut picked = None;
    for &idx in filtered_indices {
        let game = &state.pc98.games_list[idx];
        if ui
            .selectable_label(selected_idx == Some(idx), game.display_label())
            .clicked()
        {
            picked = Some(idx);
        }
    }
    picked
}

fn draw_pc98_launch_game_button(
    ui: &mut egui::Ui,
    state: &mut AppState,
    selected_idx: Option<usize>,
) -> bool {
    let launch_label = if state.pc98.is_active {
        "🔄 Reboot Game"
    } else {
        "▶ Launch Game"
    };
    if ui
        .add_enabled(
            selected_idx.is_some(),
            retro_button(launch_label, BOOT_BTN_STYLE),
        )
        .on_hover_text("Boot (or restart) the PC-98 emulator with the selected game")
        .clicked()
    {
        if let Some(idx) = selected_idx {
            let _ = state.pc98.select_game_by_index(idx);
            config::save_config(state);
        }
        state.start_pc98_mode(ui.ctx());
        return true;
    }
    false
}

fn draw_fuzzy_matches_header(ui: &mut egui::Ui) {
    ui.add_sized(
        [140.0, 18.0],
        egui::Label::new(
            egui::RichText::new("Top Fuzzy Matches:")
                .monospace()
                .size(10.5)
                .color(egui::Color32::from_rgb(153, 153, 153)),
        ),
    );
}

fn draw_no_fuzzy_matches_label(ui: &mut egui::Ui, filter_text: &str) {
    ui.label(
        egui::RichText::new(format!("No games match '{}'", filter_text.trim()))
            .monospace()
            .size(10.5)
            .color(egui::Color32::from_rgb(220, 130, 130)),
    );
}

fn draw_pc98_fuzzy_matches_bar(
    ui: &mut egui::Ui,
    state: &AppState,
    filtered_indices: &[usize],
    selected_idx: Option<usize>,
) -> Option<usize> {
    let mut picked = None;
    ui.add_space(2.0);
    ui.horizontal_wrapped(|ui| {
        draw_fuzzy_matches_header(ui);
        if filtered_indices.is_empty() {
            draw_no_fuzzy_matches_label(ui, &state.pc98.game_filter);
            return;
        }
        for &idx in filtered_indices.iter().take(5) {
            let game = &state.pc98.games_list[idx];
            let chip = FuzzyMatchButton {
                short_title: truncate_combo_label(&game.title, 22),
                full_label: game.display_label(),
                is_selected: selected_idx == Some(idx),
            };
            if draw_fuzzy_match_button(ui, chip) {
                picked = Some(idx);
            }
        }
        draw_extra_matches_suffix(ui, filtered_indices.len());
    });
    picked
}

fn draw_extra_matches_suffix(ui: &mut egui::Ui, total_matches: usize) {
    if total_matches <= 5 {
        return;
    }
    ui.label(
        egui::RichText::new(format!("(+{} more in dropdown)", total_matches - 5))
            .monospace()
            .size(10.0)
            .color(egui::Color32::from_rgb(136, 136, 136)),
    );
}

fn apply_pc98_game_pick(ui: &egui::Ui, state: &mut AppState, idx: usize) {
    match state.pc98.select_game_by_index(idx) {
        Ok(title) => state.info(format!("Loaded PC-98 game media for '{title}'.")),
        Err(e) => state.error(format!("Failed to configure game media: {e}")),
    }
    config::save_config(state);
    if state.pc98.is_active {
        state.start_pc98_mode(ui.ctx());
    }
}

fn collect_pc98_mounted_parts(cfg: &Pc98Config) -> Vec<String> {
    [
        ("HDD1", cfg.hdd1_path.trim()),
        ("HDD2", cfg.hdd2_path.trim()),
        ("FDD1", cfg.fdd1_path.trim()),
        ("FDD2", cfg.fdd2_path.trim()),
        ("CD", cfg.cdrom_path.trim()),
    ]
    .into_iter()
    .filter(|(_, p)| !p.is_empty())
    .map(|(slot_name, p)| {
        let short = Path::new(p)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(p);
        format!("{slot_name}: {short}")
    })
    .collect()
}

fn draw_pc98_active_game_media(
    ui: &mut egui::Ui,
    state: &mut AppState,
    selected_idx: usize,
) -> bool {
    let game = state.pc98.games_list[selected_idx].clone();
    if state.steam_deck.is_none()
        && game.boot_mode.requires_dos_hdd()
        && state.pc98.config.dos_hdd_path.trim().is_empty()
    {
        ui.add_space(2.0);
        ui.label(
            egui::RichText::new(
                "⚠ This game requires a Base Bootable DOS Drive (e.g. Master_MSDOS62.hdi). Please set Base DOS HDD above.",
            )
            .monospace()
            .size(10.5)
            .color(egui::Color32::from_rgb(251, 191, 36)),
        );
    }

    let mounted_parts = collect_pc98_mounted_parts(&state.pc98.config);
    draw_mounted_media_summary(ui, &mounted_parts);
    if game.floppies.len() > 1 {
        draw_pc98_quick_disk_swap(ui, state, &game.floppies)
    } else {
        false
    }
}

fn draw_pc98_quick_disk_swap(
    ui: &mut egui::Ui,
    state: &mut AppState,
    floppies: &[PathBuf],
) -> bool {
    let mut changed = false;
    ui.add_space(2.0);
    ui.horizontal_wrapped(|ui| {
        fixed_row_label(ui, "Quick Disk Swap:", 140.0);
        for (drive_idx, slot_label) in [(0u8, "FDD 1:"), (1u8, "FDD 2:")] {
            ui.label(
                egui::RichText::new(slot_label)
                    .monospace()
                    .size(10.5)
                    .color(egui::Color32::from_rgb(153, 153, 153)),
            );
            changed |= draw_pc98_quick_fdd_combo(ui, state, drive_idx, floppies);
            ui.add_space(8.0);
        }
    });
    changed
}

fn path_file_name_or<'a>(path: &'a Path, fallback: &'a str) -> &'a str {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(fallback)
}

fn draw_pc98_quick_fdd_combo(
    ui: &mut egui::Ui,
    state: &mut AppState,
    drive_idx: u8,
    floppies: &[PathBuf],
) -> bool {
    let cur_path = if drive_idx == 0 {
        state.pc98.config.fdd1_path.clone()
    } else {
        state.pc98.config.fdd2_path.clone()
    };
    let cur_name = path_file_name_or(Path::new(&cur_path), "(Empty)");
    let mut picked: Option<(String, PathBuf)> = None;
    egui::ComboBox::from_id_source(format!("pc98_quick_fdd_swap_{drive_idx}"))
        .selected_text(truncate_combo_label(cur_name, 20))
        .width(175.0)
        .show_ui(ui, |ui| {
            for disk_path in floppies {
                let disk_str = disk_path.to_string_lossy().to_string();
                let disk_name = path_file_name_or(disk_path, &disk_str);
                if ui
                    .selectable_label(cur_path == disk_str, disk_name)
                    .clicked()
                {
                    picked = Some((disk_str, disk_path.clone()));
                }
            }
        });
    let Some((disk_str, disk_path)) = picked else {
        return false;
    };
    apply_pc98_fdd_swap(state, drive_idx, disk_str, disk_path);
    true
}

fn apply_pc98_fdd_swap(state: &mut AppState, drive_idx: u8, disk_str: String, disk_path: PathBuf) {
    if drive_idx == 0 {
        state.pc98.config.fdd1_path = disk_str;
    } else {
        state.pc98.config.fdd2_path = disk_str;
    }
    if state.pc98.is_active {
        state.pc98.send_command(Pc98Command::MountFdd {
            drive: drive_idx,
            path: Some(disk_path),
        });
    }
    config::save_config(state);
}

fn pc98_media_path_mut(cfg: &mut Pc98Config, slot: Pc98MediaSlot) -> &mut String {
    match slot {
        Pc98MediaSlot::Fdd1 => &mut cfg.fdd1_path,
        Pc98MediaSlot::Fdd2 => &mut cfg.fdd2_path,
        Pc98MediaSlot::Hdd1 => &mut cfg.hdd1_path,
        Pc98MediaSlot::Hdd2 => &mut cfg.hdd2_path,
        Pc98MediaSlot::CdRom => &mut cfg.cdrom_path,
        Pc98MediaSlot::GamesDir => &mut cfg.games_dir,
        Pc98MediaSlot::DosHdd => &mut cfg.dos_hdd_path,
    }
}

fn draw_media_row(ui: &mut egui::Ui, state: &mut AppState, spec: Pc98MediaRowSpec) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        fixed_row_label(ui, spec.label, 140.0);
        let avail = (ui.available_width() - 135.0).max(120.0);
        let height = text_edit_height(state);
        let text_resp = ui.add_sized(
            [avail, height],
            egui::TextEdit::singleline(pc98_media_path_mut(&mut state.pc98.config, spec.slot))
                .hint_text(spec.hint),
        );
        let dirty_id = text_resp.id.with("pending_mount");
        changed |= handle_pc98_media_text_commit(ui, state, spec, &text_resp);
        if ui.button("Browse...").clicked() {
            ui.data_mut(|d| d.insert_temp(dirty_id, false));
            state.open_pc98_media_dialog(spec.slot, ui.ctx());
        }
        changed |= draw_pc98_media_eject_button(ui, state, spec.slot, dirty_id);
    });
    changed
}

fn handle_pc98_media_text_commit(
    ui: &mut egui::Ui,
    state: &mut AppState,
    spec: Pc98MediaRowSpec,
    text_resp: &egui::Response,
) -> bool {
    let dirty_id = text_resp.id.with("pending_mount");
    let mut mount_dirty = ui.data_mut(|d| d.get_temp::<bool>(dirty_id).unwrap_or(false));
    let mut changed = false;
    if text_resp.changed() {
        mount_dirty = true;
        ui.data_mut(|d| d.insert_temp(dirty_id, true));
        config::save_config(state);
        changed = true;
    }
    let commit_mount = mount_dirty
        && (text_resp.lost_focus()
            || (text_resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))));
    if commit_mount {
        ui.data_mut(|d| d.insert_temp(dirty_id, false));
        if spec.live_swappable && state.pc98.is_active {
            commit_pc98_live_fdd_mount(state, spec.slot);
        }
    }
    changed
}

fn commit_pc98_live_fdd_mount(state: &AppState, slot: Pc98MediaSlot) {
    let (drive, path) = if slot == Pc98MediaSlot::Fdd1 {
        (0, path_or_none(&state.pc98.config.fdd1_path))
    } else {
        (1, path_or_none(&state.pc98.config.fdd2_path))
    };
    state
        .pc98
        .send_command(Pc98Command::MountFdd { drive, path });
}

fn draw_pc98_media_eject_button(
    ui: &mut egui::Ui,
    state: &mut AppState,
    slot: Pc98MediaSlot,
    dirty_id: egui::Id,
) -> bool {
    let has_media = !pc98_media_path_mut(&mut state.pc98.config, slot).is_empty();
    if !ui
        .add_enabled(has_media, egui::Button::new("Eject"))
        .clicked()
    {
        return false;
    }
    ui.data_mut(|d| d.insert_temp(dirty_id, false));
    pc98_media_path_mut(&mut state.pc98.config, slot).clear();
    if slot == Pc98MediaSlot::Fdd1 {
        state.pc98.send_command(Pc98Command::MountFdd {
            drive: 0,
            path: None,
        });
    } else if slot == Pc98MediaSlot::Fdd2 {
        state.pc98.send_command(Pc98Command::MountFdd {
            drive: 1,
            path: None,
        });
    }
    config::save_config(state);
    true
}

fn truncate_combo_label(s: &str, max_cols: usize) -> String {
    let mut cols = 0usize;
    let mut out = String::new();
    for ch in s.chars() {
        let w = if ch.is_ascii() { 1 } else { 2 };
        if cols + w > max_cols {
            out.push('…');
            return out;
        }
        cols += w;
        out.push(ch);
    }
    out
}

fn draw_pc88_system_section(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = draw_pc88_power_group(ui, state);
    ui.add_space(4.0);
    changed |= draw_pc88_library_and_drives_group(ui, state);
    ui.add_space(4.0);
    technical_group(ui, "", |ui| {
        draw_save_states_section(ui, state, RetroPcSystem::Pc88, &mut changed);
    });
    ui.add_space(4.0);
    changed |= draw_pc88_hardware_group(ui, state);
    changed
}

fn draw_pc88_power_group(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    technical_group(ui, "NEC PC-8801 Emulator (Quasi88):", |ui| {
        ui.horizontal_wrapped(|ui| {
            if state.pc88.is_active {
                changed |= draw_pc88_active_power_controls(ui, state);
            } else {
                changed |= draw_pc88_boot_button(ui, state);
            }
        });
        draw_status_spinner_row(ui, state.pc88.status_message.as_deref());
    });
    changed
}

fn draw_pc88_active_power_controls(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    if ui
        .add(retro_button("⏹ Power Off PC-88", STOP_BTN_STYLE))
        .clicked()
    {
        state.stop_stream(ui.ctx());
        state.info("PC-88 emulator powered off.");
        changed = true;
    }
    if ui
        .add(retro_button("🔄 Reset PC-88", RESET_BTN_STYLE))
        .on_hover_text("Warm-reset the emulated PC-88 (use after swapping boot floppies)")
        .clicked()
    {
        state.pc88.send_command(Pc88Command::Reset);
    }
    draw_passthrough_status_label(ui, state.pc88.passthrough_enabled);
    changed
}

fn draw_pc88_boot_button(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    if ui
        .add(retro_button("🖥 Boot PC-88 Monitor", BOOT_BTN_STYLE))
        .on_hover_text(
            "Boot the embedded NEC PC-88 computer directly inside Michadame's CRT monitor",
        )
        .clicked()
    {
        state.start_pc88_mode(ui.ctx());
        return true;
    }
    false
}

fn draw_pc88_library_and_drives_group(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    technical_group(ui, "PC-88 Game Library & Disk Media:", |ui| {
        draw_pc88_game_library_section(ui, state, &mut changed);
        ui.add_space(4.0);
        egui::CollapsingHeader::new(
            egui::RichText::new("Advanced: Manual Disk & Tape Drives (FDD / CMT)")
                .monospace()
                .size(11.0)
                .color(egui::Color32::from_rgb(170, 170, 170)),
        )
        .id_source("pc88_advanced_manual_drives")
        .default_open(false)
        .show(ui, |ui| {
            changed |= draw_pc88_manual_drives(ui, state);
        });
    });
    changed
}

fn draw_pc88_manual_drives(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = draw_pc88_media_row(
        ui,
        state,
        Pc88MediaRowSpec {
            label: "FDD 1 (Drive 1:):",
            slot: Pc88MediaSlot::Fdd1,
            hint: ".d88, .88d, .2d",
            live_swappable: true,
        },
    );
    changed |= draw_pc88_media_row(
        ui,
        state,
        Pc88MediaRowSpec {
            label: "FDD 2 (Drive 2:):",
            slot: Pc88MediaSlot::Fdd2,
            hint: ".d88, .88d, .2d",
            live_swappable: true,
        },
    );
    technical_separator(ui);
    changed |= draw_pc88_media_row(
        ui,
        state,
        Pc88MediaRowSpec {
            label: "Cassette Tape (CMT):",
            slot: Pc88MediaSlot::Tape,
            hint: ".t88, .cmt",
            live_swappable: false,
        },
    );
    changed
}

fn draw_pc88_hardware_group(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    technical_group(
        ui,
        "PC-88 Hardware Configuration (Applies on Next Boot):",
        |ui| {
            two_columns(ui, |col1, col2| {
                changed |= draw_pc88_architecture_column(col1, state);
                changed |= draw_pc88_audio_peripherals_column(col2, state);
            });
        },
    );
    changed
}

fn draw_pc88_architecture_column(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    sub_heading(ui, "System Architecture:");
    let mut changed =
        draw_string_combo_row(ui, &mut state.pc88.config.basic_mode, PC88_BASIC_MODE_COMBO);
    changed |= draw_string_combo_row(ui, &mut state.pc88.config.cpu_clock, PC88_CPU_CLOCK_COMBO);
    changed |= draw_u32_combo_row(ui, &mut state.pc88.config.sub_cpu_mode, PC88_SUB_CPU_COMBO);
    changed |= draw_string_combo_row(
        ui,
        &mut state.pc88.config.screen_size,
        PC88_SCREEN_SIZE_COMBO,
    );
    if changed {
        config::save_config(state);
    }
    changed
}

fn draw_pc88_audio_peripherals_column(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    sub_heading(ui, "Audio & Peripherals:");
    let mut changed = draw_string_combo_row(
        ui,
        &mut state.pc88.config.sound_board,
        StringComboSpec {
            label: "Sound Board:",
            id: "pc88_sound_board",
            width: 220.0,
            options: PC88_SOUND_BOARDS,
            show_raw_value: false,
        },
    );
    changed |= draw_pc88_peripheral_toggles(ui, state);
    if changed {
        config::save_config(state);
    }
    changed
}

fn draw_pc88_peripheral_toggles(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = ui
        .checkbox(
            &mut state.pc88.config.fdc_wait,
            "Accurate Floppy Drive Timing (FDC Wait)",
        )
        .on_hover_text("Emulates realistic floppy disk controller timing required by timing-sensitive PC-88 games")
        .changed();
    if ui
        .checkbox(
            &mut state.pc88.config.floppy_seek_sound,
            "Mechanical Floppy Drive Seek Sound",
        )
        .on_hover_text("Emulates the authentic mechanical stepper motor sounds of the PC-88 5.25\" floppy drives (applies immediately)")
        .changed()
    {
        if state.pc88.is_active {
            state
                .pc88
                .send_command(Pc88Command::UpdateOptions(Box::new(
                    state.pc88.config.clone(),
                )));
        }
        changed = true;
    }
    changed |= ui
        .checkbox(
            &mut state.pc88.config.pcg_8100,
            "PCG-8100 Programmable Character Generator",
        )
        .on_hover_text("Enables HAL Laboratory PCG-8100 sound/character hardware for early PC-8001/PC-8801 titles")
        .changed();
    changed |= draw_pc88_input_and_save_toggles(ui, state);
    changed
}

fn draw_pc88_input_and_save_toggles(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = ui
        .checkbox(
            &mut state.pc88.config.save_to_disk_image,
            "Persist Floppy Disk Writes to Disk Image",
        )
        .on_hover_text("Writes in-game floppy saves back to the .d88 disk image file")
        .changed();
    if ui
        .checkbox(
            &mut state.pc88.config.numpad_arrow_keys,
            "Arrow Keys Send PC-88 Numpad (2/4/6/8)",
        )
        .on_hover_text("Sends PC-88 Tenkey 8/2/4/6 scan codes when pressing Arrow keys, required for directional movement in many PC-88 games (applies immediately)")
        .changed()
    {
        state.pc88.release_all_inputs();
        changed = true;
    }
    changed |= slider_item(
        ui,
        "Mouse Sensitivity:",
        percent_slider_range(&mut state.pc88.config.mouse_sensitivity, 0.05..=2.0, 2.0),
        Some("Scales PC-88 mouse speed (applies immediately while running)"),
    )
    .changed();
    changed
}

fn draw_pc88_game_library_section(ui: &mut egui::Ui, state: &mut AppState, changed: &mut bool) {
    *changed |= draw_pc88_games_dir_row(ui, state);
    technical_separator(ui);

    let total_games = state.pc88.games_list.len();
    let has_active_filter = !state.pc88.game_filter.trim().is_empty();
    let filtered_indices: Arc<[usize]> = if total_games > 0 {
        state.pc88.filtered_game_indices()
    } else {
        Arc::from([])
    };
    let selected_idx = state
        .pc88
        .games_list
        .iter()
        .position(|g| g.id == state.pc88.config.selected_game);

    let mut outcome = draw_pc88_game_selector_row(ui, state, &filtered_indices, selected_idx);
    if total_games > 0 && has_active_filter {
        if let Some(idx) = draw_pc88_fuzzy_matches_bar(ui, state, &filtered_indices, selected_idx) {
            outcome.picked_idx = Some(idx);
        }
    }
    if let Some(idx) = outcome.picked_idx {
        apply_pc88_game_pick(ui, state, idx);
        outcome.changed = true;
    }
    if selected_idx.is_some() {
        outcome.changed |= draw_pc88_active_game_media(ui, state);
    }
    *changed |= outcome.changed;
}

fn draw_pc88_games_dir_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        fixed_row_label(ui, "Games Root Folder:", 140.0);
        let avail = (ui.available_width() - 165.0).max(120.0);
        let height = text_edit_height(state);
        if ui
            .add_sized(
                [avail, height],
                egui::TextEdit::singleline(&mut state.pc88.config.games_dir)
                    .hint_text("/path/to/PC88/GameList"),
            )
            .changed()
        {
            config::save_config(state);
            changed = true;
        }
        let dialog_busy = state.steam_deck.is_none() && state.ui.is_file_dialog_open();
        if ui
            .add_enabled(!dialog_busy, egui::Button::new("Browse..."))
            .clicked()
        {
            state.open_pc88_media_dialog(Pc88MediaSlot::GamesDir, ui.ctx());
        }
        changed |= draw_pc88_refresh_library_button(ui, state);
    });
    changed
}

fn draw_pc88_refresh_library_button(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let is_scanning = state.pc88.is_scanning_library;
    let can_refresh = !state.pc88.config.games_dir.trim().is_empty() && !is_scanning;
    let refresh_label = if is_scanning {
        "⏳ Scanning..."
    } else {
        "🔄 Refresh"
    };
    let mut changed = false;
    if ui
        .add_enabled(can_refresh, egui::Button::new(refresh_label))
        .on_hover_text("Scan the root games directory and all subdirectories for PC-88 games")
        .clicked()
    {
        if let Err(e) = state
            .pc88
            .start_background_library_scan(Some(ui.ctx().clone()))
        {
            state.error(format!("Failed to scan PC-88 games folder: {e}"));
        }
        config::save_config(state);
        changed = true;
    }
    if is_scanning {
        ui.spinner();
    }
    changed
}

fn draw_pc88_game_selector_row(
    ui: &mut egui::Ui,
    state: &mut AppState,
    filtered_indices: &[usize],
    selected_idx: Option<usize>,
) -> GamePickerOutcome {
    let total_games = state.pc88.games_list.len();
    let label_text = format_select_game_label(GameCountSummary {
        total: total_games,
        filtered: filtered_indices.len(),
        has_filter: !state.pc88.game_filter.trim().is_empty(),
    });
    let mut outcome = GamePickerOutcome {
        picked_idx: None,
        changed: false,
    };
    ui.horizontal_wrapped(|ui| {
        fixed_row_label(ui, &label_text, 140.0);
        if total_games == 0 {
            draw_empty_library_notice(ui, state.pc88.is_scanning_library, "PC-88");
            return;
        }
        outcome.picked_idx = draw_pc88_filter_input(ui, state, filtered_indices);
        if let Some(idx) = draw_pc88_game_combo(ui, state, filtered_indices, selected_idx) {
            outcome.picked_idx = Some(idx);
        }
        outcome.changed |= draw_pc88_launch_game_button(ui, state, selected_idx);
    });
    outcome
}

fn draw_pc88_filter_input(
    ui: &mut egui::Ui,
    state: &mut AppState,
    filtered_indices: &[usize],
) -> Option<usize> {
    let filter_resp = ui
        .add_sized(
            [155.0, 20.0],
            egui::TextEdit::singleline(&mut state.pc88.game_filter)
                .hint_text("🔎 Fuzzy / Romaji / JP..."),
        )
        .on_hover_text(
            "Search by Japanese (Kanji/Kana), Romaji (e.g. 'ys', 'snatcher', 'xanadu'), English, or fuzzy abbreviation. Press Enter to select top match.",
        );
    let picked = if filter_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
        filtered_indices.first().copied()
    } else {
        None
    };
    if !state.pc88.game_filter.is_empty() && ui.small_button("✕").clicked() {
        state.pc88.game_filter.clear();
    }
    picked
}

fn draw_pc88_game_combo(
    ui: &mut egui::Ui,
    state: &AppState,
    filtered_indices: &[usize],
    selected_idx: Option<usize>,
) -> Option<usize> {
    let full_selected_text = selected_idx
        .map(|i| state.pc88.games_list[i].display_label())
        .unwrap_or_else(|| "Choose a PC-88 game to load...".to_string());
    let combo_width = (ui.available_width() - 140.0).clamp(120.0, 320.0);
    let max_cols = ((combo_width / 8.5) as usize).clamp(14, 36);
    let selected_text = truncate_combo_label(&full_selected_text, max_cols);

    let mut picked = None;
    egui::ComboBox::from_id_source("pc88_game_selector_combo")
        .selected_text(selected_text)
        .width(combo_width)
        .show_ui(ui, |ui| {
            picked = draw_pc88_game_combo_items(ui, state, filtered_indices, selected_idx);
        })
        .response
        .on_hover_text(&full_selected_text);
    picked
}

fn draw_pc88_game_combo_items(
    ui: &mut egui::Ui,
    state: &AppState,
    filtered_indices: &[usize],
    selected_idx: Option<usize>,
) -> Option<usize> {
    if filtered_indices.is_empty() {
        ui.label(
            egui::RichText::new("No matching games found.")
                .monospace()
                .size(10.5)
                .color(egui::Color32::from_rgb(180, 120, 120)),
        );
        return None;
    }
    let mut picked = None;
    for &idx in filtered_indices {
        let game = &state.pc88.games_list[idx];
        if ui
            .selectable_label(selected_idx == Some(idx), game.display_label())
            .clicked()
        {
            picked = Some(idx);
        }
    }
    picked
}

fn draw_pc88_launch_game_button(
    ui: &mut egui::Ui,
    state: &mut AppState,
    selected_idx: Option<usize>,
) -> bool {
    let launch_label = if state.pc88.is_active {
        "🔄 Reboot Game"
    } else {
        "▶ Launch Game"
    };
    if ui
        .add_enabled(
            selected_idx.is_some(),
            retro_button(launch_label, BOOT_BTN_STYLE),
        )
        .on_hover_text("Boot (or restart) the PC-88 emulator with the selected game")
        .clicked()
    {
        if let Some(idx) = selected_idx {
            let _ = state.pc88.select_game_by_index(idx);
            config::save_config(state);
        }
        state.start_pc88_mode(ui.ctx());
        return true;
    }
    false
}

fn draw_pc88_fuzzy_matches_bar(
    ui: &mut egui::Ui,
    state: &AppState,
    filtered_indices: &[usize],
    selected_idx: Option<usize>,
) -> Option<usize> {
    let mut picked = None;
    ui.add_space(2.0);
    ui.horizontal_wrapped(|ui| {
        draw_fuzzy_matches_header(ui);
        if filtered_indices.is_empty() {
            draw_no_fuzzy_matches_label(ui, &state.pc88.game_filter);
            return;
        }
        for &idx in filtered_indices.iter().take(5) {
            let game = &state.pc88.games_list[idx];
            let chip = FuzzyMatchButton {
                short_title: truncate_combo_label(&game.title, 22),
                full_label: game.display_label(),
                is_selected: selected_idx == Some(idx),
            };
            if draw_fuzzy_match_button(ui, chip) {
                picked = Some(idx);
            }
        }
        draw_extra_matches_suffix(ui, filtered_indices.len());
    });
    picked
}

fn apply_pc88_game_pick(ui: &egui::Ui, state: &mut AppState, idx: usize) {
    match state.pc88.select_game_by_index(idx) {
        Ok(title) => state.info(format!("Loaded PC-88 game media for '{title}'.")),
        Err(e) => state.error(format!("Failed to configure PC-88 game media: {e}")),
    }
    config::save_config(state);
    if state.pc88.is_active {
        state.start_pc88_mode(ui.ctx());
    }
}

fn collect_pc88_mounted_parts(state: &AppState) -> Vec<String> {
    [
        ("FDD1", state.pc88.config.fdd1_path.trim()),
        ("FDD2", state.pc88.config.fdd2_path.trim()),
        ("Tape", state.pc88.config.tape_path.trim()),
    ]
    .into_iter()
    .filter(|(_, p)| !p.is_empty())
    .map(|(slot_name, p_str)| {
        let label = state
            .pc88
            .active_game_floppies
            .iter()
            .position(|p| p.to_string_lossy() == p_str)
            .and_then(|i| state.pc88.active_game_disk_labels.get(i))
            .cloned()
            .unwrap_or_else(|| {
                Path::new(p_str)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(p_str)
                    .to_string()
            });
        format!("{slot_name}: {label}")
    })
    .collect()
}

fn collect_pc88_labeled_disks(state: &AppState) -> Vec<(PathBuf, String)> {
    state
        .pc88
        .active_game_floppies
        .iter()
        .cloned()
        .enumerate()
        .map(|(i, p)| {
            let lbl = state
                .pc88
                .active_game_disk_labels
                .get(i)
                .cloned()
                .unwrap_or_else(|| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("Disk")
                        .to_string()
                });
            (p, lbl)
        })
        .collect()
}

fn draw_pc88_active_game_media(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mounted_parts = collect_pc88_mounted_parts(state);
    draw_mounted_media_summary(ui, &mounted_parts);
    if state.pc88.active_game_floppies.len() > 1 {
        draw_pc88_quick_disk_swap(ui, state)
    } else {
        false
    }
}

fn draw_pc88_quick_disk_swap(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let disks = collect_pc88_labeled_disks(state);
    let mut changed = false;
    ui.add_space(2.0);
    ui.horizontal_wrapped(|ui| {
        fixed_row_label(ui, "Quick Disk Swap:", 140.0);
        for (drive_idx, slot_label) in [(0u8, "FDD 1:"), (1u8, "FDD 2:")] {
            ui.label(
                egui::RichText::new(slot_label)
                    .monospace()
                    .size(10.5)
                    .color(egui::Color32::from_rgb(153, 153, 153)),
            );
            changed |= draw_pc88_quick_fdd_combo(ui, state, drive_idx, &disks);
            ui.add_space(8.0);
        }
    });
    changed
}

fn draw_pc88_quick_fdd_combo(
    ui: &mut egui::Ui,
    state: &mut AppState,
    drive_idx: u8,
    disks: &[(PathBuf, String)],
) -> bool {
    let cur_path = if drive_idx == 0 {
        state.pc88.config.fdd1_path.clone()
    } else {
        state.pc88.config.fdd2_path.clone()
    };
    let cur_name = disks
        .iter()
        .find(|(p, _)| p.to_string_lossy() == cur_path)
        .map(|(_, l)| l.as_str())
        .or_else(|| Path::new(&cur_path).file_name().and_then(|n| n.to_str()))
        .unwrap_or("(Empty)");
    let mut picked: Option<(String, PathBuf)> = None;
    egui::ComboBox::from_id_source(format!("pc88_quick_fdd_swap_{drive_idx}"))
        .selected_text(truncate_combo_label(cur_name, 20))
        .width(175.0)
        .show_ui(ui, |ui| {
            for (disk_path, disk_label) in disks {
                let disk_str = disk_path.to_string_lossy().to_string();
                if ui
                    .selectable_label(cur_path == disk_str, disk_label)
                    .clicked()
                {
                    picked = Some((disk_str, disk_path.clone()));
                }
            }
        });
    let Some((disk_str, disk_path)) = picked else {
        return false;
    };
    apply_pc88_fdd_swap(state, drive_idx, disk_str, disk_path);
    true
}

fn apply_pc88_fdd_swap(state: &mut AppState, drive_idx: u8, disk_str: String, disk_path: PathBuf) {
    if drive_idx == 0 {
        state.pc88.config.fdd1_path = disk_str;
    } else {
        state.pc88.config.fdd2_path = disk_str;
    }
    if state.pc88.is_active {
        state.pc88.send_command(Pc88Command::MountFdd {
            drive: drive_idx,
            path: Some(disk_path),
        });
    }
    config::save_config(state);
}

fn pc88_media_path_mut(cfg: &mut Pc88Config, slot: Pc88MediaSlot) -> &mut String {
    match slot {
        Pc88MediaSlot::Fdd1 => &mut cfg.fdd1_path,
        Pc88MediaSlot::Fdd2 => &mut cfg.fdd2_path,
        Pc88MediaSlot::Tape => &mut cfg.tape_path,
        Pc88MediaSlot::GamesDir => &mut cfg.games_dir,
    }
}

fn draw_pc88_media_row(ui: &mut egui::Ui, state: &mut AppState, spec: Pc88MediaRowSpec) -> bool {
    let mut changed = false;
    ui.horizontal_wrapped(|ui| {
        fixed_row_label(ui, spec.label, 140.0);
        let avail = (ui.available_width() - 135.0).max(120.0);
        let height = text_edit_height(state);
        let text_resp = ui.add_sized(
            [avail, height],
            egui::TextEdit::singleline(pc88_media_path_mut(&mut state.pc88.config, spec.slot))
                .hint_text(spec.hint),
        );
        let dirty_id = text_resp.id.with("pending_mount");
        changed |= handle_pc88_media_text_commit(ui, state, spec, &text_resp);
        if ui.button("Browse...").clicked() {
            ui.data_mut(|d| d.insert_temp(dirty_id, false));
            state.open_pc88_media_dialog(spec.slot, ui.ctx());
        }
        changed |= draw_pc88_media_eject_button(ui, state, spec.slot, dirty_id);
    });
    changed
}

fn handle_pc88_media_text_commit(
    ui: &mut egui::Ui,
    state: &mut AppState,
    spec: Pc88MediaRowSpec,
    text_resp: &egui::Response,
) -> bool {
    let dirty_id = text_resp.id.with("pending_mount");
    let mut mount_dirty = ui.data_mut(|d| d.get_temp::<bool>(dirty_id).unwrap_or(false));
    let mut changed = false;
    if text_resp.changed() {
        mount_dirty = true;
        ui.data_mut(|d| d.insert_temp(dirty_id, true));
        config::save_config(state);
        changed = true;
    }
    let commit_mount = mount_dirty
        && (text_resp.lost_focus()
            || (text_resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))));
    if commit_mount {
        ui.data_mut(|d| d.insert_temp(dirty_id, false));
        if spec.live_swappable && state.pc88.is_active {
            commit_pc88_live_fdd_mount(state, spec.slot);
        }
    }
    changed
}

fn commit_pc88_live_fdd_mount(state: &AppState, slot: Pc88MediaSlot) {
    let (drive, path) = if slot == Pc88MediaSlot::Fdd1 {
        (0, path_or_none(&state.pc88.config.fdd1_path))
    } else {
        (1, path_or_none(&state.pc88.config.fdd2_path))
    };
    state
        .pc88
        .send_command(Pc88Command::MountFdd { drive, path });
}

fn draw_pc88_media_eject_button(
    ui: &mut egui::Ui,
    state: &mut AppState,
    slot: Pc88MediaSlot,
    dirty_id: egui::Id,
) -> bool {
    let has_media = !pc88_media_path_mut(&mut state.pc88.config, slot).is_empty();
    if !ui
        .add_enabled(has_media, egui::Button::new("Eject"))
        .clicked()
    {
        return false;
    }
    ui.data_mut(|d| d.insert_temp(dirty_id, false));
    pc88_media_path_mut(&mut state.pc88.config, slot).clear();
    if slot == Pc88MediaSlot::Fdd1 {
        state.pc88.send_command(Pc88Command::MountFdd {
            drive: 0,
            path: None,
        });
    } else if slot == Pc88MediaSlot::Fdd2 {
        state.pc88.send_command(Pc88Command::MountFdd {
            drive: 1,
            path: None,
        });
    }
    config::save_config(state);
    true
}

fn build_save_states_context(state: &mut AppState, system: RetroPcSystem) -> SaveStatesContext {
    match system {
        RetroPcSystem::Pc98 => {
            let (game_key, game_title) = state.pc98.ensure_slots_cache();
            SaveStatesContext {
                system,
                game_key,
                game_title,
                is_active: state.pc98.is_active,
                active_slot: state.pc98.active_slot,
                slots_meta: state.pc98.slots_cache.clone(),
                states_root: savestate::pc98_states_root(),
                id_src: "pc98_save_states_collapsible",
            }
        }
        RetroPcSystem::Pc88 => {
            let (game_key, game_title) = state.pc88.ensure_slots_cache();
            SaveStatesContext {
                system,
                game_key,
                game_title,
                is_active: state.pc88.is_active,
                active_slot: state.pc88.active_slot,
                slots_meta: state.pc88.slots_cache.clone(),
                states_root: savestate::pc88_states_root(),
                id_src: "pc88_save_states_collapsible",
            }
        }
    }
}

fn draw_save_states_section(
    ui: &mut egui::Ui,
    state: &mut AppState,
    system: RetroPcSystem,
    changed: &mut bool,
) {
    let ctx = build_save_states_context(state, system);
    let saved_count = ctx.slots_meta.iter().filter(|s| s.is_some()).count();
    let header_title = format!(
        "Save States — {} ({saved_count}/{SAVE_SLOT_COUNT} saved)",
        truncate_combo_label(&ctx.game_title, 36),
    );
    let mut pending_action: Option<SlotCardAction> = None;

    egui::CollapsingHeader::new(
        egui::RichText::new(header_title)
            .monospace()
            .size(11.0)
            .strong()
            .color(egui::Color32::from_rgb(210, 224, 214)),
    )
    .id_source(ctx.id_src)
    .default_open(false)
    .show(ui, |ui| {
        ui.add_space(4.0);
        ensure_slot_thumbnails_loaded(ui, state, &ctx);
        pending_action = draw_save_state_grid(ui, state, &ctx);
    });

    if let Some(action) = pending_action {
        *changed |= apply_save_slot_action(ui, state, &ctx, action);
    }
}

fn ensure_slot_thumbnails_loaded(ui: &egui::Ui, state: &mut AppState, ctx: &SaveStatesContext) {
    for (idx, meta) in ctx.slots_meta.iter().enumerate() {
        if meta.is_some() {
            load_single_slot_thumbnail(ui, state, ctx, (idx + 1) as u8);
        }
    }
}

fn load_single_slot_thumbnail(
    ui: &egui::Ui,
    state: &mut AppState,
    ctx: &SaveStatesContext,
    slot: u8,
) {
    let cache_key = (ctx.game_key.clone(), slot);
    let already_loaded = match ctx.system {
        RetroPcSystem::Pc98 => state.pc98.slot_textures.contains_key(&cache_key),
        RetroPcSystem::Pc88 => state.pc88.slot_textures.contains_key(&cache_key),
    };
    if already_loaded {
        return;
    }
    let loaded_tex = savestate::load_slot_thumbnail_rgba(&ctx.states_root, &ctx.game_key, slot)
        .map(|(w, h, rgba)| {
            let color_img =
                egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &rgba);
            ui.ctx().load_texture(
                format!("savestate_thumb_{:?}_{}_{}", ctx.system, ctx.game_key, slot),
                color_img,
                egui::TextureOptions::LINEAR,
            )
        });
    match ctx.system {
        RetroPcSystem::Pc98 => {
            state.pc98.slot_textures.insert(cache_key, loaded_tex);
        }
        RetroPcSystem::Pc88 => {
            state.pc88.slot_textures.insert(cache_key, loaded_tex);
        }
    }
}

fn lookup_slot_texture_id(
    state: &AppState,
    ctx: &SaveStatesContext,
    slot: u8,
) -> Option<egui::TextureId> {
    let key_pair = (ctx.game_key.clone(), slot);
    let textures = match ctx.system {
        RetroPcSystem::Pc98 => &state.pc98.slot_textures,
        RetroPcSystem::Pc88 => &state.pc88.slot_textures,
    };
    textures
        .get(&key_pair)
        .and_then(|t| t.as_ref())
        .map(|t| t.id())
}

fn compute_slot_card_layout(avail_w: f32) -> SlotCardLayout {
    let frame_margin = 4.0;
    let card_outer_w = ((avail_w - SLOT_GRID_SPACING * ((SLOT_GRID_COLS - 1) as f32))
        / (SLOT_GRID_COLS as f32))
        .floor()
        .max(90.0);
    let thumb_w = (card_outer_w - (frame_margin * 2.0 + 2.0)).max(76.0);
    let thumb_h = (thumb_w * (200.0 / 320.0)).round();
    SlotCardLayout {
        thumb_w,
        thumb_h,
        frame_margin,
    }
}

fn draw_save_state_grid(
    ui: &mut egui::Ui,
    state: &AppState,
    ctx: &SaveStatesContext,
) -> Option<SlotCardAction> {
    let layout = compute_slot_card_layout(ui.available_width());
    let mut pending_action = None;

    for row in 0..2 {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = SLOT_GRID_SPACING;
            for col in 0..SLOT_GRID_COLS {
                let idx = row * SLOT_GRID_COLS + col;
                let slot = (idx + 1) as u8;
                let card = SlotCardState {
                    slot,
                    is_selected: ctx.active_slot == slot,
                    is_active: ctx.is_active,
                    tex_id: lookup_slot_texture_id(state, ctx, slot),
                    layout,
                };
                draw_save_state_card(ui, card, ctx.slots_meta[idx].as_ref(), &mut pending_action);
            }
        });
        if row == 0 {
            ui.add_space(SLOT_GRID_SPACING);
        }
    }
    pending_action
}

fn slot_card_frame_colors(card: SlotCardState, has_meta: bool) -> (egui::Color32, egui::Color32) {
    let fill = if card.is_selected {
        egui::Color32::from_rgb(20, 30, 24)
    } else {
        egui::Color32::from_rgb(18, 18, 18)
    };
    let stroke = if card.is_selected {
        egui::Color32::from_rgb(56, 152, 88)
    } else if has_meta {
        egui::Color32::from_rgb(52, 66, 56)
    } else {
        egui::Color32::from_rgb(42, 42, 42)
    };
    (fill, stroke)
}

fn draw_save_state_card(
    ui: &mut egui::Ui,
    card: SlotCardState,
    meta_opt: Option<&SaveStateMeta>,
    pending_action: &mut Option<SlotCardAction>,
) {
    let (fill, stroke) = slot_card_frame_colors(card, meta_opt.is_some());
    egui::Frame::none()
        .fill(fill)
        .stroke(egui::Stroke::new(1.0_f32, stroke))
        .inner_margin(egui::Margin::same(card.layout.frame_margin))
        .rounding(egui::Rounding::ZERO)
        .show(ui, |ui| {
            ui.set_width(card.layout.thumb_w);
            ui.set_max_width(card.layout.thumb_w);
            ui.vertical(|ui| {
                draw_slot_card_header(ui, card, meta_opt, pending_action);
                ui.add_space(2.0);
                draw_slot_card_thumbnail(ui, card, meta_opt, pending_action);
                ui.add_space(2.0);
                draw_slot_card_subtitle(ui, card.layout.thumb_w, meta_opt);
                ui.add_space(2.0);
                draw_slot_card_buttons(ui, card, meta_opt.is_some(), pending_action);
            });
        });
}

fn draw_slot_card_header(
    ui: &mut egui::Ui,
    card: SlotCardState,
    meta_opt: Option<&SaveStateMeta>,
    pending_action: &mut Option<SlotCardAction>,
) {
    ui.horizontal_wrapped(|ui| {
        let badge_text = if card.is_selected {
            format!("▶ SLOT {}", card.slot)
        } else {
            format!("SLOT {}", card.slot)
        };
        let badge_color = if card.is_selected {
            egui::Color32::from_rgb(160, 255, 185)
        } else {
            egui::Color32::from_rgb(210, 210, 210)
        };
        if ui
            .selectable_label(
                card.is_selected,
                egui::RichText::new(badge_text)
                    .monospace()
                    .size(10.0)
                    .strong()
                    .color(badge_color),
            )
            .clicked()
        {
            *pending_action = Some(SlotCardAction::Select(card.slot));
        }
        draw_slot_size_badge(ui, meta_opt);
    });
}

fn draw_slot_size_badge(ui: &mut egui::Ui, meta_opt: Option<&SaveStateMeta>) {
    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let right_text = meta_opt
            .map(|m| m.formatted_size())
            .unwrap_or_else(|| "EMPTY".to_string());
        let size_color = if meta_opt.is_some() {
            egui::Color32::from_rgb(135, 195, 155)
        } else {
            egui::Color32::from_rgb(100, 100, 100)
        };
        ui.label(
            egui::RichText::new(right_text)
                .monospace()
                .size(9.0)
                .color(size_color),
        );
    });
}

fn format_slot_hover_text(slot: u8, meta_opt: Option<&SaveStateMeta>) -> String {
    let Some(m) = meta_opt else {
        return format!("Slot {slot} is empty. Click Save while playing to capture a snapshot.");
    };
    match m.media_label() {
        Some(disk) => format!(
            "Slot {slot} — {}\nSaved: {}\nMedia: {disk}\nDouble-click to load",
            m.game_title,
            m.formatted_timestamp(),
        ),
        None => format!(
            "Slot {slot} — {}\nSaved: {}\nDouble-click to load",
            m.game_title,
            m.formatted_timestamp(),
        ),
    }
}

fn draw_slot_card_thumbnail(
    ui: &mut egui::Ui,
    card: SlotCardState,
    meta_opt: Option<&SaveStateMeta>,
    pending_action: &mut Option<SlotCardAction>,
) {
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(card.layout.thumb_w, card.layout.thumb_h),
        egui::Sense::click(),
    );
    let painter = ui.painter_at(rect);
    paint_slot_thumbnail_preview(&painter, rect, card, meta_opt.is_some());

    if resp.double_clicked() && meta_opt.is_some() {
        *pending_action = Some(SlotCardAction::Load(card.slot));
    } else if resp.clicked() {
        *pending_action = Some(SlotCardAction::Select(card.slot));
    }
    resp.on_hover_text(format_slot_hover_text(card.slot, meta_opt));
}

fn paint_slot_thumbnail_preview(
    painter: &egui::Painter,
    rect: egui::Rect,
    card: SlotCardState,
    has_meta: bool,
) {
    painter.rect_filled(
        rect,
        egui::Rounding::same(2.0),
        egui::Color32::from_rgb(10, 12, 11),
    );
    if let Some(tid) = card.tex_id {
        paint_slot_thumbnail_image_with_scanlines(painter, rect, tid);
    } else {
        let label = if has_meta {
            "SAVED STATE"
        } else {
            "NO SNAPSHOT"
        };
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::monospace(9.5),
            egui::Color32::from_rgb(78, 86, 80),
        );
    }
    let border_color = if card.is_selected {
        egui::Color32::from_rgb(68, 168, 100)
    } else {
        egui::Color32::from_rgb(38, 44, 40)
    };
    painter.rect_stroke(
        rect,
        egui::Rounding::same(2.0),
        egui::Stroke::new(1.0_f32, border_color),
    );
}

fn paint_slot_thumbnail_image_with_scanlines(
    painter: &egui::Painter,
    rect: egui::Rect,
    tid: egui::TextureId,
) {
    painter.image(
        tid,
        rect.shrink(1.0),
        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
        egui::Color32::WHITE,
    );
    let stroke = egui::Stroke::new(1.0_f32, egui::Color32::from_rgba_unmultiplied(0, 0, 0, 42));
    let mut y = rect.top() + 2.0;
    while y < rect.bottom() {
        painter.line_segment(
            [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
            stroke,
        );
        y += 3.0;
    }
}

fn draw_slot_card_subtitle(ui: &mut egui::Ui, thumb_w: f32, meta_opt: Option<&SaveStateMeta>) {
    let ts_text = meta_opt
        .map(|m| m.formatted_timestamp())
        .unwrap_or_else(|| "Empty slot".to_string());
    let ts_color = if meta_opt.is_some() {
        egui::Color32::from_rgb(175, 175, 175)
    } else {
        egui::Color32::from_rgb(95, 95, 95)
    };
    ui.label(
        egui::RichText::new(ts_text)
            .monospace()
            .size(9.0)
            .color(ts_color),
    );

    let max_sub_cols = ((thumb_w / 6.2) as usize).clamp(12, 24);
    let media_sub = meta_opt
        .and_then(|m| m.media_label())
        .map(|d| truncate_combo_label(&d, max_sub_cols))
        .unwrap_or_else(|| "—".to_string());
    ui.label(
        egui::RichText::new(media_sub)
            .monospace()
            .size(8.5)
            .color(egui::Color32::from_rgb(120, 155, 130)),
    );
}

fn draw_slot_card_buttons(
    ui: &mut egui::Ui,
    card: SlotCardState,
    has_meta: bool,
    pending_action: &mut Option<SlotCardAction>,
) {
    let main_btn_w = slot_card_main_btn_width(card.layout.thumb_w);
    let slot = card.slot;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        if ui
            .add_enabled(
                card.is_active,
                egui::Button::new(egui::RichText::new("Save").size(10.0))
                    .min_size(egui::vec2(main_btn_w, 18.0)),
            )
            .on_hover_text(format!("Save state to Slot {slot}"))
            .clicked()
        {
            *pending_action = Some(SlotCardAction::Save(slot));
        }
        draw_slot_load_and_delete_buttons(ui, card, has_meta, pending_action);
    });
}

fn slot_card_main_btn_width(thumb_w: f32) -> f32 {
    ((thumb_w - 24.0 - 3.0 * 2.0) * 0.5).floor().max(24.0)
}

fn draw_slot_load_and_delete_buttons(
    ui: &mut egui::Ui,
    card: SlotCardState,
    has_meta: bool,
    pending_action: &mut Option<SlotCardAction>,
) {
    let main_btn_w = slot_card_main_btn_width(card.layout.thumb_w);
    let slot = card.slot;
    let (load_text, load_tip) = if card.is_active {
        ("Load", format!("Load state from Slot {slot}"))
    } else {
        (
            "Boot",
            format!("Boot emulator and automatically load Slot {slot}"),
        )
    };
    if ui
        .add_enabled(
            has_meta,
            egui::Button::new(egui::RichText::new(load_text).size(10.0))
                .min_size(egui::vec2(main_btn_w, 18.0)),
        )
        .on_hover_text(load_tip)
        .clicked()
    {
        *pending_action = Some(SlotCardAction::Load(slot));
    }
    if ui
        .add_enabled(
            has_meta,
            egui::Button::new(egui::RichText::new("🗑").size(10.0)).min_size(egui::vec2(24.0, 18.0)),
        )
        .on_hover_text(format!("Delete Slot {slot}"))
        .clicked()
    {
        *pending_action = Some(SlotCardAction::Delete(slot));
    }
}

fn apply_save_slot_action(
    ui: &egui::Ui,
    state: &mut AppState,
    ctx: &SaveStatesContext,
    action: SlotCardAction,
) -> bool {
    match action {
        SlotCardAction::Select(slot) => {
            set_active_save_slot(state, ctx.system, slot);
            false
        }
        SlotCardAction::Save(slot) => {
            trigger_save_slot(state, ctx.system, slot);
            false
        }
        SlotCardAction::Load(slot) => apply_save_slot_load(ui, state, ctx.system, slot),
        SlotCardAction::Delete(slot) => {
            apply_save_slot_delete(state, ctx, slot);
            false
        }
    }
}

fn set_active_save_slot(state: &mut AppState, system: RetroPcSystem, slot: u8) {
    match system {
        RetroPcSystem::Pc98 => state.pc98.active_slot = slot,
        RetroPcSystem::Pc88 => state.pc88.active_slot = slot,
    }
}

fn trigger_save_slot(state: &mut AppState, system: RetroPcSystem, slot: u8) {
    set_active_save_slot(state, system, slot);
    match system {
        RetroPcSystem::Pc98 => state.pc98.send_command(Pc98Command::SaveState { slot }),
        RetroPcSystem::Pc88 => state.pc88.send_command(Pc88Command::SaveState { slot }),
    }
}

fn apply_save_slot_load(
    ui: &egui::Ui,
    state: &mut AppState,
    system: RetroPcSystem,
    slot: u8,
) -> bool {
    set_active_save_slot(state, system, slot);
    match system {
        RetroPcSystem::Pc98 if state.pc98.is_active => {
            state.pc98.send_command(Pc98Command::LoadState { slot });
            false
        }
        RetroPcSystem::Pc98 => {
            state.pc98.pending_boot_load_slot = Some(slot);
            state.start_pc98_mode(ui.ctx());
            true
        }
        RetroPcSystem::Pc88 if state.pc88.is_active => {
            state.pc88.send_command(Pc88Command::LoadState { slot });
            false
        }
        RetroPcSystem::Pc88 => {
            state.pc88.pending_boot_load_slot = Some(slot);
            state.start_pc88_mode(ui.ctx());
            true
        }
    }
}

fn apply_save_slot_delete(state: &mut AppState, ctx: &SaveStatesContext, slot: u8) {
    if let Err(e) = savestate::delete_slot(&ctx.states_root, &ctx.game_key, slot) {
        state.error(format!("Failed to delete slot {slot}: {e}"));
        return;
    }
    match ctx.system {
        RetroPcSystem::Pc98 => {
            state
                .pc98
                .slot_textures
                .remove(&(ctx.game_key.clone(), slot));
            state.pc98.refresh_slots_cache();
        }
        RetroPcSystem::Pc88 => {
            state
                .pc88
                .slot_textures
                .remove(&(ctx.game_key.clone(), slot));
            state.pc88.refresh_slots_cache();
        }
    }
    state.info(format!(
        "Deleted Save Slot {slot} for '{}'.",
        ctx.game_title
    ));
}
