use crate::app::AppState;
use eframe::egui;

pub mod alerts;
pub mod bank;
pub mod controls;
pub mod debug;
pub mod devices;
pub mod dialogs;
pub mod fft_mask;
pub mod file_picker;
pub mod filters;
pub mod mic;
pub mod networking;
pub mod niconico;
pub mod pc98;
pub mod profiles;
pub mod ps5;
pub mod replay_scrub;
pub mod scaling;
pub mod steam_deck;
pub mod studio;
pub mod tag_input;
pub mod twitch;
pub mod twitch_overlay;
pub mod video_player;
pub mod webcam_overlay;
pub mod whiteboard;

pub use networking::send_ws_command;
pub use video_player::draw_video_player;

/// Designed size (points) of the desktop controls/settings window.
pub const CONTROLS_WINDOW_SIZE: egui::Vec2 = egui::vec2(960.0, 770.0);
/// Narrowest width (points) the settings content is laid out at. When the controls window
/// has to be shrunk to fit a small screen, the content keeps this designed width and a
/// horizontal scrollbar appears instead of the layout getting squeezed and cut off.
const CONTROLS_MIN_CONTENT_WIDTH: f32 = 930.0;

struct WidgetPalette {
    bg: egui::Color32,
    weak_bg: egui::Color32,
    border: egui::Color32,
    fg: egui::Color32,
}

fn apply_widget_palette(visual: &mut egui::style::WidgetVisuals, palette: WidgetPalette) {
    visual.rounding = egui::Rounding::ZERO;
    visual.bg_fill = palette.bg;
    visual.weak_bg_fill = palette.weak_bg;
    visual.bg_stroke = egui::Stroke::new(1.0_f32, palette.border);
    visual.fg_stroke = egui::Stroke::new(1.0_f32, palette.fg);
}

// Group / Noninteractive frame style: #161616 background, #353535 border
const PALETTE_NONINTERACTIVE: WidgetPalette = WidgetPalette {
    bg: egui::Color32::from_rgb(22, 22, 22),
    weak_bg: egui::Color32::from_rgb(22, 22, 22),
    border: egui::Color32::from_rgb(53, 53, 53),
    fg: egui::Color32::from_rgb(208, 208, 208),
};
// Inactive button & slider track style: rail #111111, buttons #2c2c2c, text #d0d0d0
const PALETTE_INACTIVE: WidgetPalette = WidgetPalette {
    bg: egui::Color32::from_rgb(17, 17, 17),
    weak_bg: egui::Color32::from_rgb(44, 44, 44),
    border: egui::Color32::from_rgb(72, 72, 72),
    fg: egui::Color32::from_rgb(208, 208, 208),
};
// Hovered button style: #383838 background, #5c5c5c border, white text
const PALETTE_HOVERED: WidgetPalette = WidgetPalette {
    bg: egui::Color32::from_rgb(24, 24, 24),
    weak_bg: egui::Color32::from_rgb(56, 56, 56),
    border: egui::Color32::from_rgb(92, 92, 92),
    fg: egui::Color32::WHITE,
};
// Active button style: #153c66 background, #21619f border, white text
const PALETTE_ACTIVE: WidgetPalette = WidgetPalette {
    bg: egui::Color32::from_rgb(18, 75, 128),
    weak_bg: egui::Color32::from_rgb(21, 60, 102),
    border: egui::Color32::from_rgb(33, 97, 159),
    fg: egui::Color32::WHITE,
};
// Open/Combobox style
const PALETTE_OPEN: WidgetPalette = WidgetPalette {
    bg: egui::Color32::from_rgb(24, 24, 24),
    weak_bg: egui::Color32::from_rgb(30, 30, 30),
    border: egui::Color32::from_rgb(60, 60, 60),
    fg: egui::Color32::WHITE,
};

fn apply_widget_palettes(widgets: &mut egui::style::Widgets) {
    apply_widget_palette(&mut widgets.noninteractive, PALETTE_NONINTERACTIVE);
    apply_widget_palette(&mut widgets.inactive, PALETTE_INACTIVE);
    apply_widget_palette(&mut widgets.hovered, PALETTE_HOVERED);
    apply_widget_palette(&mut widgets.active, PALETTE_ACTIVE);
    apply_widget_palette(&mut widgets.open, PALETTE_OPEN);
}

pub fn setup_style(ctx: &eframe::egui::Context) {
    let mut style = (*ctx.style()).clone();

    // 100% sharp rectangular corners across the entire application (no rounded pills)
    style.visuals.window_rounding = egui::Rounding::ZERO;
    style.visuals.menu_rounding = egui::Rounding::ZERO;

    // Technical Linux old-school desktop UI (egui/GTK2/X11 style)
    style.visuals.dark_mode = true;
    style.visuals.panel_fill = egui::Color32::from_rgb(26, 26, 26); // #1a1a1a
    style.visuals.window_fill = egui::Color32::from_rgb(26, 26, 26);
    style.visuals.extreme_bg_color = egui::Color32::from_rgb(17, 17, 17); // #111111

    // Slider styling: blocky rectangular handle, 8px rail height, 220px track, no trailing fill
    style.visuals.handle_shape = egui::style::HandleShape::Rect { aspect_ratio: 0.55 };
    style.visuals.slider_trailing_fill = false;
    style.spacing.slider_rail_height = 8.0;
    style.spacing.slider_width = 220.0;
    style.spacing.item_spacing = egui::vec2(6.0, 4.0);
    style.spacing.button_padding = egui::vec2(7.0, 2.0);

    apply_widget_palettes(&mut style.visuals.widgets);
    ctx.set_style(style);
}

/// Checks whether a shortcut key was pressed (ignoring active text input)
/// and consumes the key event so other views in the same frame do not see it.
pub fn check_toggle_key(ctx: &egui::Context, key: egui::Key) -> bool {
    !ctx.wants_keyboard_input() && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, key))
}

fn is_input_passthrough_active(state: &AppState) -> bool {
    let gamescope_passthrough = state
        .gamescope_hook
        .as_ref()
        .is_some_and(|h| h.is_active && h.passthrough_enabled);
    let pc98_passthrough = (state.pc98.is_active && state.pc98.passthrough_enabled)
        || (state.pc88.is_active && state.pc88.passthrough_enabled);
    gamescope_passthrough || pc98_passthrough
}

fn trigger_manual_ocr(state: &mut AppState, ctx: &egui::Context) {
    tracing::debug!("Spacebar pressed, sending command...");
    if !state
        .ocr
        .is_processing
        .load(std::sync::atomic::Ordering::Relaxed)
    {
        state.ocr.backend_shared.store(
            state.ocr.backend.as_u8(),
            std::sync::atomic::Ordering::Release,
        );
        state
            .ocr
            .capture_requested
            .store(true, std::sync::atomic::Ordering::Release);
        state.info(format!(
            "Capturing screen for {} OCR...",
            state.ocr.backend.short_name()
        ));
        ctx.request_repaint();
    }
    send_ws_command(serde_json::json!({"command": "manual_ocr"}));
}

fn handle_ocr_space_hotkey(state: &mut AppState, ctx: &egui::Context) {
    // Ignore Space while typing in a text field (e.g. the mining tag) or when constant scanning is active.
    if state.ocr.is_constant_scanning_active()
        || ctx.wants_keyboard_input()
        || !ctx.input(|i| i.key_pressed(egui::Key::Space))
    {
        return;
    }
    if ctx.input(|i| i.modifiers.shift) {
        state.clear_ocr();
    } else {
        trigger_manual_ocr(state, ctx);
    }
}

fn handle_main_hotkeys(state: &mut AppState, ctx: &egui::Context) -> bool {
    if state.steam_deck.is_some() || is_input_passthrough_active(state) {
        return false;
    }
    let mut repaint = false;
    state.replay.shortcuts(ctx);
    if check_toggle_key(ctx, egui::Key::L) {
        state.ui.studio_window_open = !state.ui.studio_window_open;
        repaint = true;
    }
    if check_toggle_key(ctx, egui::Key::B) {
        state.bank.window_open = !state.bank.window_open;
        if !state.bank.window_open {
            state.bank.enlarged = None;
        }
        repaint = true;
    }
    if check_toggle_key(ctx, egui::Key::H) {
        state.whiteboard.toggle();
        repaint = true;
    }
    if check_toggle_key(ctx, egui::Key::J) {
        state.toggle_audio_reactive();
        repaint = true;
    }
    if state.ui.video_window_open {
        if let Some(mode) = crate::screenshot::check_screenshot_hotkeys(ctx) {
            state.request_screenshot(mode, ctx);
            repaint = true;
        }
    }
    handle_ocr_space_hotkey(state, ctx);
    repaint
}

fn draw_config_error_banner(state: &AppState, ui: &mut egui::Ui) {
    let Some(err) = &state.config_load_error else {
        return;
    };
    ui.group(|ui| {
        ui.colored_label(
            egui::Color32::from_rgb(255, 100, 100),
            format!(
                "⚠ CONFIG LOAD ERROR: {}. Saving is disabled to prevent overwriting settings.",
                err
            ),
        );
        if let Some(q) = &state.config_quarantine_path {
            ui.colored_label(
                egui::Color32::from_rgb(208, 208, 208),
                format!("Quarantined backup: {}", q.display()),
            );
        }
    });
    ui.add_space(6.0);
}

pub fn draw_main_ui(state: &mut AppState, ctx: &egui::Context) -> bool {
    let hotkey_repaint = handle_main_hotkeys(state, ctx);

    egui::CentralPanel::default()
        .frame(
            egui::Frame::none()
                .fill(egui::Color32::from_rgb(26, 26, 26))
                .inner_margin(egui::Margin::same(8.0)),
        )
        .show(ctx, |ui| {
            let mut repaint_requested = hotkey_repaint;
            if state.config_load_error.is_some() && !state.ui.dismissed_config_error {
                repaint_requested |= dialogs::show_config_error_dialog(state, ctx, ui);
            }
            if state.ui.show_first_run_dialog {
                repaint_requested |= dialogs::show_first_run_dialog(state, ctx, ui);
            }
            draw_config_error_banner(state, ui);

            let max_panel_w = ui.available_width().max(CONTROLS_MIN_CONTENT_WIDTH);
            egui::ScrollArea::both()
                .id_source("desktop_settings_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_max_width(max_panel_w);
                    ui.set_width(max_panel_w);
                    repaint_requested |= controls::layout_top_ui(ui, state);
                });

            repaint_requested
        })
        .inner
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_check_toggle_key_consumes_event() {
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Key {
            key: egui::Key::L,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(input, |ctx| {
            assert!(check_toggle_key(ctx, egui::Key::L));
            // Second call in the same frame returns false because it was consumed
            assert!(!check_toggle_key(ctx, egui::Key::L));
        });
    }

    #[test]
    fn test_check_toggle_key_ignores_modifiers() {
        let ctx = egui::Context::default();
        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Key {
            key: egui::Key::L,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::CTRL, // ctrl+L should be ignored
        });
        let _ = ctx.run(input, |ctx| {
            assert!(!check_toggle_key(ctx, egui::Key::L));
        });
    }
}
