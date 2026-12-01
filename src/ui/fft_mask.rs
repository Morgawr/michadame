use crate::app::AppState;
use eframe::egui;
use eframe::egui_glow;

#[derive(Clone, Copy)]
struct MaskDimensions {
    width: u32,
    height: u32,
}

#[derive(Clone, Copy)]
struct BrushStroke {
    center_x: i32,
    center_y: i32,
    radius: i32,
    value: u8,
}

struct PercentSliderSpec {
    label: &'static str,
    tooltip: &'static str,
}

const THRESHOLD_SLIDER: PercentSliderSpec = PercentSliderSpec {
    label: "Threshold:",
    tooltip: "Only block frequencies brighter than this threshold.\n\
              0% = block all masked, 100% = block only the brightest peaks.",
};

const BLACK_SKIP_SLIDER: PercentSliderSpec = PercentSliderSpec {
    label: "Black skip:",
    tooltip: "Skip FFT filtering for dark areas.\n\
              Pixels whose 9×9 neighborhood average brightness\n\
              is below this level use the original unfiltered image.\n\
              0% = apply everywhere, higher = skip darker regions.",
};

fn compute_spectrum_display_size(available: egui::Vec2, dims: MaskDimensions) -> egui::Vec2 {
    let aspect = dims.width as f32 / dims.height as f32;
    let display_w = available.x.min(available.y * aspect);
    let display_h = display_w / aspect;
    egui::Vec2::new(display_w, display_h)
}

fn apply_circular_brush(mask: &mut [u8], dims: MaskDimensions, stroke: BrushStroke) {
    let (w, h) = (dims.width as i32, dims.height as i32);
    let r2 = stroke.radius * stroke.radius;
    let y_min = (stroke.center_y - stroke.radius).max(0);
    let y_max = (stroke.center_y + stroke.radius).min(h - 1);
    let x_min = (stroke.center_x - stroke.radius).max(0);
    let x_max = (stroke.center_x + stroke.radius).min(w - 1);
    for py in y_min..=y_max {
        let dy = py - stroke.center_y;
        for px in x_min..=x_max {
            let dx = px - stroke.center_x;
            if dx * dx + dy * dy <= r2 {
                mask[(py * w + px) as usize] = stroke.value;
            }
        }
    }
}

fn scroll_wheel_ticks(events: &[egui::Event]) -> i32 {
    events
        .iter()
        .filter_map(|e| match e {
            egui::Event::MouseWheel { delta, .. } if delta.y > 0.0 => Some(1),
            egui::Event::MouseWheel { delta, .. } if delta.y < 0.0 => Some(-1),
            _ => None,
        })
        .sum()
}

fn fill_mask(state: &mut AppState, value: u8) -> bool {
    let (w, h) = state.fft_mask_resolution;
    if w == 0 || h == 0 {
        return false;
    }
    state.fft_mask_data = vec![value; (w * h) as usize];
    true
}

fn draw_percentage_slider(ui: &mut egui::Ui, spec: &PercentSliderSpec, value: &mut f32) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(spec.label);
        let mut pct = *value * 100.0;
        if ui
            .add(egui::Slider::new(&mut pct, 0.0..=100.0).suffix("%"))
            .changed()
        {
            *value = pct / 100.0;
            changed = true;
        }
    })
    .response
    .on_hover_text(spec.tooltip);
    changed
}

fn draw_mask_controls(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut mask_changed = false;
    ui.horizontal(|ui| {
        ui.label("Brush size:");
        ui.add(egui::Slider::new(&mut state.fft_brush_radius, 1.0..=64.0).logarithmic(true));
    });

    ui.horizontal(|ui| {
        if ui.button("Clear Mask (Block All)").clicked() {
            mask_changed |= fill_mask(state, 0u8);
        }
        if ui.button("Fill Mask (Pass All)").clicked() {
            mask_changed |= fill_mask(state, 255u8);
        }
    });

    let mut threshold_changed = false;
    if draw_percentage_slider(ui, &THRESHOLD_SLIDER, &mut state.fft_mask_threshold) {
        threshold_changed = true;
    }
    if draw_percentage_slider(ui, &BLACK_SKIP_SLIDER, &mut state.fft_black_threshold) {
        threshold_changed = true;
    }
    if threshold_changed {
        mask_changed = true;
        crate::config::save_config(state);
    }

    ui.separator();
    ui.label("Left-drag: block frequencies | Right-drag: restore | Scroll: brush size");
    ui.separator();
    mask_changed
}

fn paint_spectrum_texture(painter: &egui::Painter, rect: egui::Rect, state: &AppState) {
    let Some(fft_arc) = &state.fft_filter else {
        return;
    };
    let fft_clone = fft_arc.clone();
    let callback = egui::PaintCallback {
        rect,
        callback: std::sync::Arc::new(egui_glow::CallbackFn::new(move |_info, painter| {
            let gl = painter.gl();
            let fft = fft_clone.lock().unwrap();
            let spectrum_tex = fft.spectrum_texture();
            fft.blit_texture(gl, spectrum_tex);
        })),
    };
    painter.add(callback);
}

fn handle_mask_painting(
    response: &egui::Response,
    state: &mut AppState,
    dims: MaskDimensions,
) -> bool {
    let is_painting = response.dragged_by(egui::PointerButton::Primary)
        || response.clicked_by(egui::PointerButton::Primary);
    let is_erasing = response.dragged_by(egui::PointerButton::Secondary)
        || response.clicked_by(egui::PointerButton::Secondary);
    if !is_painting && !is_erasing {
        return false;
    }
    let Some(pos) = response.interact_pointer_pos() else {
        return false;
    };

    let rect = response.rect;
    let rel_x = (pos.x - rect.min.x) / rect.width();
    let rel_y = (pos.y - rect.min.y) / rect.height();
    let stroke = BrushStroke {
        center_x: (rel_x * dims.width as f32) as i32,
        center_y: ((1.0 - rel_y) * dims.height as f32) as i32,
        radius: state.fft_brush_radius as i32,
        value: if is_painting { 0u8 } else { 255u8 },
    };
    apply_circular_brush(&mut state.fft_mask_data, dims, stroke);
    true
}

fn handle_brush_scroll(response: &egui::Response, state: &mut AppState, ctx: &egui::Context) {
    if !response.hovered() {
        return;
    }
    let scroll_ticks = ctx.input(|i| scroll_wheel_ticks(&i.events));
    if scroll_ticks != 0 {
        state.fft_brush_radius = (state.fft_brush_radius + scroll_ticks as f32).clamp(1.0, 64.0);
    }
}

fn draw_spectrum_canvas(ui: &mut egui::Ui, state: &mut AppState, ctx: &egui::Context) -> bool {
    let (fft_w, fft_h) = state.fft_mask_resolution;
    if fft_w == 0 || fft_h == 0 {
        ui.label("No video frame available. Start a stream to see the FFT spectrum.");
        return false;
    }

    let dims = MaskDimensions {
        width: fft_w,
        height: fft_h,
    };
    let display_size = compute_spectrum_display_size(ui.available_size(), dims);
    let (response, painter) = ui.allocate_painter(display_size, egui::Sense::click_and_drag());
    paint_spectrum_texture(&painter, response.rect, state);

    if let Some(hover_pos) = response.hover_pos() {
        let brush_screen_radius = state.fft_brush_radius * display_size.x / dims.width as f32;
        painter.circle_stroke(
            hover_pos,
            brush_screen_radius,
            egui::Stroke::new(2.0_f32, egui::Color32::RED),
        );
    }

    let mask_changed = handle_mask_painting(&response, state, dims);
    handle_brush_scroll(&response, state, ctx);
    mask_changed
}

/// Draw the FFT mask editor window.
/// Returns true if the mask was modified this frame.
pub fn draw_fft_mask_editor(state: &mut AppState, ctx: &egui::Context) -> bool {
    if !state.video.fft_filter_enabled || !state.video.fft_mask_window_open {
        return false;
    }

    let mut mask_changed = false;
    let mut window_open = state.video.fft_mask_window_open;
    let margin = egui::vec2(32.0, 48.0);
    let max_size = (ctx.screen_rect().size() - margin).max(egui::vec2(240.0, 200.0));
    let default_size = egui::vec2(512.0, 600.0).min(ctx.screen_rect().size() - margin);

    egui::Window::new("FFT Mask Editor")
        .open(&mut window_open)
        .resizable(true)
        .default_size(default_size)
        .max_size(max_size)
        .show(ctx, |ui| {
            mask_changed |= draw_mask_controls(ui, state);
            mask_changed |= draw_spectrum_canvas(ui, state, ctx);
        });

    state.video.fft_mask_window_open = window_open;
    mask_changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn circular_brush_paints_in_bounds_only() {
        let dims = MaskDimensions {
            width: 5,
            height: 5,
        };
        let mut mask = vec![255u8; 25];
        apply_circular_brush(
            &mut mask,
            dims,
            BrushStroke {
                center_x: 0,
                center_y: 0,
                radius: 1,
                value: 0,
            },
        );
        assert_eq!(mask[0], 0);
        assert_eq!(mask[1], 0);
        assert_eq!(mask[5], 0);
        assert_eq!(mask[6], 255);
    }

    #[test]
    fn scroll_ticks_count_discrete_events() {
        let events = vec![
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: egui::vec2(0.0, 1.5),
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: egui::vec2(0.0, 0.0),
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: egui::vec2(0.0, -2.0),
                modifiers: egui::Modifiers::NONE,
            },
        ];
        assert_eq!(scroll_wheel_ticks(&events), 0);
    }
}
