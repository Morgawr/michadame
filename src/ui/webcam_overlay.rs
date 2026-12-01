use crate::app::{models::WebcamResizeCorner, AppState};
use crate::dict::theme;
use eframe::egui::{self, Color32, Pos2, Rect, Stroke, Vec2};
use std::sync::{atomic::Ordering, Arc};

// "Faded Indigo" retro chrome, shared with the dictionary popup and mining bank
// (see `dict::theme`). Everything is drawn inside the `FRAME_PADDING` band:
//   [0.0, 1.5) dark outline · [1.5, 3.5) parchment frame · [3.5, 5.5) window fill ·
//   [5.5, 7.0) violet rule · [7.0, 8.0) recessed edge around the picture.
const EDGE_W: f32 = 1.5;
const FRAME_W: f32 = 2.0;
const RULE_W: f32 = 1.5;
const RULE_INSET: f32 = 5.5;
const GEM_RADIUS: f32 = 5.0;
const GEM_RADIUS_ACTIVE: f32 = 6.5;

pub const FRAME_PADDING: f32 = 8.0;
pub const MIN_CONTENT_WIDTH: f32 = 64.0;
pub const CORNER_HIT_SIZE: f32 = 18.0;
/// Label shown in the frame while no webcam picture has arrived yet.
const STANDBY_LABEL: &str = "WEBCAM STANDBY";
/// Label shown while a VTuber `.vrm` model is loading.
const AVATAR_STANDBY_LABEL: &str = "AVATAR STANDBY";
/// Label shown when VTuber mode is enabled before a `.vrm` file is chosen.
const AVATAR_NO_MODEL_LABEL: &str = "SELECT VRM AVATAR";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawFrameSize {
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EffectiveDimensions {
    pub width: u32,
    pub height: u32,
    pub aspect_ratio: f32,
    pub uv: Rect,
}

#[derive(Clone, Copy, Debug)]
pub struct ResizeDragInput {
    pub corner: WebcamResizeCorner,
    pub current_pointer: Pos2,
    pub outer_rect: Rect,
    pub viewport_rect: Rect,
    pub aspect_ratio: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResizedGeometry {
    pub width_pct: f32,
    pub pos_x_pct: Option<f32>,
    pub pos_y_pct: Option<f32>,
}

#[derive(Clone, Copy)]
struct FrameBounds {
    outer: Rect,
    inner: Rect,
}

#[derive(Clone, Copy)]
struct CornerGemState {
    time: f64,
    hovered_corner: Option<WebcamResizeCorner>,
    resizing_corner: Option<WebcamResizeCorner>,
}

struct ActiveOverlayLayout {
    raw_size: RawFrameSize,
    pos_x_pct: f32,
    pos_y_pct: f32,
    width_pct: f32,
    cutout: crate::config::models::WebcamCutout,
    is_vtuber: bool,
    is_cutout: bool,
    effective_padding: f32,
}

struct OverlayGeometry {
    viewport_rect: Rect,
    outer_rect: Rect,
    inner_rect: Rect,
    uv: Rect,
    aspect_ratio: f32,
    desired_tex_size: RawFrameSize,
}

struct OverlayFrame {
    layout: ActiveOverlayLayout,
    geom: OverlayGeometry,
}

struct PointerSnapshot {
    pos: Option<Pos2>,
    primary_down: bool,
    primary_pressed: bool,
    hovered_corner: Option<WebcamResizeCorner>,
    body_hovered: bool,
}

/// Computes effective image dimensions, aspect ratio, and texture UV mapping
/// after applying cutout margin coordinates. Clamps cutout values to maintain
/// at least 16 pixels of image area.
pub fn calculate_effective_dimensions(
    raw: RawFrameSize,
    cut: &crate::config::models::WebcamCutout,
) -> EffectiveDimensions {
    let max_cut_x = raw.width.saturating_sub(16);
    let max_cut_y = raw.height.saturating_sub(16);

    let cut_l = cut.left.min(max_cut_x);
    let cut_r = cut.right.min(max_cut_x.saturating_sub(cut_l));
    let cut_t = cut.top.min(max_cut_y);
    let cut_b = cut.bottom.min(max_cut_y.saturating_sub(cut_t));

    let width = raw.width.saturating_sub(cut_l + cut_r).max(1);
    let height = raw.height.saturating_sub(cut_t + cut_b).max(1);
    let aspect_ratio = width as f32 / height as f32;

    let uv_min = Pos2::new(
        cut_l as f32 / raw.width as f32,
        cut_t as f32 / raw.height as f32,
    );
    let uv_max = Pos2::new(
        1.0 - (cut_r as f32 / raw.width as f32),
        1.0 - (cut_b as f32 / raw.height as f32),
    );
    EffectiveDimensions {
        width,
        height,
        aspect_ratio,
        uv: Rect::from_min_max(uv_min, uv_max),
    }
}

/// Calculates new normalized width and position when dragging one of the 4 corner handles
/// for a framed overlay (`FRAME_PADDING`).
/// Preserves the exact aspect ratio with zero stretching, anchoring the opposite corner.
pub fn calculate_resized_geometry(input: &ResizeDragInput) -> Option<ResizedGeometry> {
    calculate_resized_geometry_with_padding(input, FRAME_PADDING)
}

fn compute_resized_horizontal_span(input: &ResizeDragInput, pad2: f32) -> (f32, Option<f32>) {
    let viewport = input.viewport_rect;
    let outer = input.outer_rect;
    let min_w = MIN_CONTENT_WIDTH + pad2;
    match input.corner {
        WebcamResizeCorner::BottomRight => {
            let max_w = viewport.width() - (outer.left() - viewport.min.x);
            let total_w = (input.current_pointer.x - outer.left()).clamp(min_w, max_w);
            (total_w, None)
        }
        WebcamResizeCorner::TopRight => {
            let max_w = viewport.max.x - outer.left();
            let total_w = (input.current_pointer.x - outer.left()).clamp(min_w, max_w);
            (total_w, None)
        }
        WebcamResizeCorner::TopLeft | WebcamResizeCorner::BottomLeft => {
            let max_w = outer.right() - viewport.min.x;
            let total_w = (outer.right() - input.current_pointer.x).clamp(min_w, max_w);
            let new_left = outer.right() - total_w;
            (
                total_w,
                Some((new_left - viewport.min.x) / viewport.width()),
            )
        }
    }
}

fn check_resized_vertical_fit(input: &ResizeDragInput, new_total_h: f32) -> Option<Option<f32>> {
    let viewport = input.viewport_rect;
    let outer = input.outer_rect;
    match input.corner {
        WebcamResizeCorner::BottomRight | WebcamResizeCorner::BottomLeft => {
            (outer.top() + new_total_h <= viewport.max.y).then_some(None)
        }
        WebcamResizeCorner::TopLeft | WebcamResizeCorner::TopRight => {
            let new_top = outer.bottom() - new_total_h;
            (new_top >= viewport.min.y)
                .then_some(Some((new_top - viewport.min.y) / viewport.height()))
        }
    }
}

/// Calculates new normalized width and position when dragging one of the 4 corner handles
/// with an explicit frame padding (`FRAME_PADDING` for framed webcam, `0.0` for borderless cutout).
pub fn calculate_resized_geometry_with_padding(
    input: &ResizeDragInput,
    padding: f32,
) -> Option<ResizedGeometry> {
    let pad2 = padding * 2.0;
    let (new_total_w, pos_x_pct) = compute_resized_horizontal_span(input, pad2);
    let new_content_w = new_total_w - pad2;
    let new_total_h = new_content_w / input.aspect_ratio + pad2;
    let pos_y_pct = check_resized_vertical_fit(input, new_total_h)?;

    Some(ResizedGeometry {
        width_pct: new_content_w / input.viewport_rect.width(),
        pos_x_pct,
        pos_y_pct,
    })
}

fn paint_frame_ring_bands(painter: &egui::Painter, bounds: FrameBounds) {
    // Fill only the 8px frame ring around `inner` so `VtuberBackgroundKind::Transparent`
    // inside `FramedWebcam` preserves genuine alpha transparency over the underlying video!
    let outer = bounds.outer;
    let inner = bounds.inner;
    let bands = [
        Rect::from_min_max(outer.min, Pos2::new(outer.max.x, inner.min.y)),
        Rect::from_min_max(Pos2::new(outer.min.x, inner.max.y), outer.max),
        Rect::from_min_max(
            Pos2::new(outer.min.x, inner.min.y),
            Pos2::new(inner.min.x, inner.max.y),
        ),
        Rect::from_min_max(
            Pos2::new(inner.max.x, inner.min.y),
            Pos2::new(outer.max.x, inner.max.y),
        ),
    ];
    for band in bands {
        painter.rect_filled(band, egui::Rounding::ZERO, theme::WINDOW);
    }
}

fn paint_retro_window_frame(painter: &egui::Painter, bounds: FrameBounds, gems: CornerGemState) {
    paint_frame_ring_bands(painter, bounds);

    painter.rect_stroke(
        bounds.outer.shrink(EDGE_W * 0.5),
        egui::Rounding::ZERO,
        Stroke::new(EDGE_W, theme::EDGE),
    );
    let frame_rect = bounds.outer.shrink(EDGE_W + FRAME_W * 0.5);
    painter.rect_stroke(
        frame_rect,
        egui::Rounding::ZERO,
        Stroke::new(FRAME_W, theme::FRAME),
    );

    // Inner violet rule, then a recessed dark edge framing the picture
    painter.rect_stroke(
        bounds.outer.shrink(RULE_INSET + RULE_W * 0.5),
        egui::Rounding::ZERO,
        Stroke::new(RULE_W, theme::RULE),
    );
    painter.rect_stroke(
        bounds.inner.expand(0.5),
        egui::Rounding::ZERO,
        Stroke::new(1.0_f32, theme::EDGE),
    );

    paint_corner_gems(painter, frame_rect, gems);
}

fn paint_corner_gems(painter: &egui::Painter, gem_rect: Rect, gems: CornerGemState) {
    let corners = [
        (WebcamResizeCorner::TopLeft, gem_rect.left_top()),
        (WebcamResizeCorner::TopRight, gem_rect.right_top()),
        (WebcamResizeCorner::BottomRight, gem_rect.right_bottom()),
        (WebcamResizeCorner::BottomLeft, gem_rect.left_bottom()),
    ];
    for (i, (corner, center)) in corners.into_iter().enumerate() {
        let active = gems.hovered_corner == Some(corner) || gems.resizing_corner == Some(corner);
        let (radius, fill, outline) = if active {
            (GEM_RADIUS_ACTIVE, theme::GOLD, theme::HEAD)
        } else {
            (GEM_RADIUS, theme::gem_color(gems.time, i), theme::EDGE)
        };
        painter.add(egui::Shape::convex_polygon(
            vec![
                center + Vec2::new(0.0, -radius),
                center + Vec2::new(radius, 0.0),
                center + Vec2::new(0.0, radius),
                center + Vec2::new(-radius, 0.0),
            ],
            fill,
            Stroke::new(1.0_f32, outline),
        ));
    }
}

fn paint_standby_screen(painter: &egui::Painter, rect: Rect, label: &str, time: f64) {
    painter.rect_filled(rect, egui::Rounding::ZERO, theme::BACKDROP);
    let step = 4.0;
    let mut y = rect.top() + step;
    while y < rect.bottom() {
        painter.line_segment(
            [Pos2::new(rect.left(), y), Pos2::new(rect.right(), y)],
            Stroke::new(1.0_f32, theme::WINDOW),
        );
        y += step;
    }

    let font = egui::FontId::monospace(12.0);
    theme::paint_shadow_text(
        painter,
        rect.center(),
        label,
        &theme::ShadowTextStyle {
            anchor: egui::Align2::CENTER_CENTER,
            font,
            color: theme::MUTED,
            shadow: 1.0,
        },
    );
    if theme::blink_on(time) {
        theme::paint_shadow_text(
            painter,
            rect.center() + Vec2::new(0.0, 16.0),
            "▼",
            &theme::ShadowTextStyle {
                anchor: egui::Align2::CENTER_CENTER,
                font: crate::dict::render::dict_font(12.0),
                color: theme::GOLD,
                shadow: 1.0,
            },
        );
    }
}

fn sync_local_camera_texture(state: &mut AppState, ctx: &egui::Context) {
    let new_frame = state.webcam.poll_frame();
    if !new_frame && state.webcam.texture.is_some() {
        return;
    }
    let Some(frame) = &state.webcam.latest_frame else {
        return;
    };
    let color_image = egui::ColorImage::from_rgba_unmultiplied(
        [frame.width as usize, frame.height as usize],
        &frame.rgba,
    );
    if let Some(tex) = &mut state.webcam.texture {
        tex.set(color_image, egui::TextureOptions::LINEAR);
    } else {
        state.webcam.texture =
            Some(ctx.load_texture("webcam_texture", color_image, egui::TextureOptions::LINEAR));
    }
}

fn local_camera_raw_size(state: &AppState) -> RawFrameSize {
    let (width, height) = state
        .webcam
        .config
        .resolution
        .or_else(|| {
            state
                .webcam
                .latest_frame
                .as_ref()
                .map(|f| (f.width, f.height))
        })
        .unwrap_or((640, 480));
    RawFrameSize { width, height }
}

fn resolve_active_overlay_layout(state: &AppState) -> ActiveOverlayLayout {
    let is_vtuber =
        state.webcam.config.source_mode == crate::config::WebcamSourceMode::VtuberAvatar;
    let is_cutout = is_vtuber
        && state.webcam.config.vtuber.display_style
            == crate::config::VtuberDisplayStyle::BorderlessCutout;
    let effective_padding = if is_cutout { 0.0 } else { FRAME_PADDING };

    if is_vtuber {
        let layout = state.webcam.config.vtuber.active_layout();
        let (width, height) = layout.aspect_preset.virtual_dimensions();
        return ActiveOverlayLayout {
            raw_size: RawFrameSize { width, height },
            pos_x_pct: layout.pos_x_pct,
            pos_y_pct: layout.pos_y_pct,
            width_pct: layout.width_pct,
            cutout: layout.cutout.clone(),
            is_vtuber,
            is_cutout,
            effective_padding,
        };
    }

    ActiveOverlayLayout {
        raw_size: local_camera_raw_size(state),
        pos_x_pct: state.webcam.config.pos_x_pct,
        pos_y_pct: state.webcam.config.pos_y_pct,
        width_pct: state.webcam.config.width_pct,
        cutout: state.webcam.config.cutout.clone(),
        is_vtuber,
        is_cutout,
        effective_padding,
    }
}

fn clamp_overlay_origin(viewport: Rect, layout: &ActiveOverlayLayout, total: Vec2) -> Pos2 {
    let min_x = (viewport.min.x + viewport.width() * layout.pos_x_pct).clamp(
        viewport.min.x,
        (viewport.max.x - total.x).max(viewport.min.x),
    );
    let min_y = (viewport.min.y + viewport.height() * layout.pos_y_pct).clamp(
        viewport.min.y,
        (viewport.max.y - total.y).max(viewport.min.y),
    );
    egui::pos2(min_x, min_y)
}

fn compute_overlay_geometry(
    layout: &ActiveOverlayLayout,
    viewport_rect: Rect,
    ppp: f32,
) -> OverlayGeometry {
    let eff = calculate_effective_dimensions(layout.raw_size, &layout.cutout);
    let pad2 = layout.effective_padding * 2.0;
    let target_content_w = (viewport_rect.width() * layout.width_pct).clamp(
        MIN_CONTENT_WIDTH,
        (viewport_rect.width() - pad2).max(MIN_CONTENT_WIDTH),
    );
    let target_content_h = target_content_w / eff.aspect_ratio;

    let desired_tex_size = RawFrameSize {
        width: ((target_content_w * ppp) / eff.uv.width().clamp(0.1, 1.0)).ceil() as u32,
        height: ((target_content_h * ppp) / eff.uv.height().clamp(0.1, 1.0)).ceil() as u32,
    };

    let total = Vec2::new(target_content_w + pad2, target_content_h + pad2);
    let origin = clamp_overlay_origin(viewport_rect, layout, total);
    let outer_rect = Rect::from_min_size(origin, total);
    OverlayGeometry {
        viewport_rect,
        outer_rect,
        inner_rect: outer_rect.shrink(layout.effective_padding),
        uv: eff.uv,
        aspect_ratio: eff.aspect_ratio,
        desired_tex_size,
    }
}

fn sync_webcam_target_dimensions(is_vtuber: bool, desired: RawFrameSize) {
    let dims = if is_vtuber {
        crate::devices::webcam::WebcamDimensions {
            width: 640,
            height: 480,
        }
    } else {
        crate::devices::webcam::WebcamDimensions {
            width: desired.width,
            height: desired.height,
        }
    };
    crate::devices::webcam::set_webcam_target_dimensions(dims);
}

fn is_pointer_occluded(state: &AppState, ctx: &egui::Context, pos: Pos2) -> bool {
    state.twitch.overlay_contains(pos)
        || ctx.layer_id_at(pos).is_some_and(|l| {
            l.id != egui::Id::new("vtuber_cutout_handles")
                && (l.order > egui::Order::Middle
                    || (l.order == egui::Order::Middle && l.id != egui::Id::new("webcam_overlay")))
        })
}

fn detect_hovered_corner(outer_rect: Rect, pos: Pos2) -> Option<WebcamResizeCorner> {
    let hit = Vec2::splat(CORNER_HIT_SIZE);
    let corners = [
        (
            WebcamResizeCorner::TopLeft,
            Rect::from_min_size(outer_rect.left_top(), hit),
        ),
        (
            WebcamResizeCorner::TopRight,
            Rect::from_min_size(
                egui::pos2(outer_rect.right() - CORNER_HIT_SIZE, outer_rect.top()),
                hit,
            ),
        ),
        (
            WebcamResizeCorner::BottomLeft,
            Rect::from_min_size(
                egui::pos2(outer_rect.left(), outer_rect.bottom() - CORNER_HIT_SIZE),
                hit,
            ),
        ),
        (
            WebcamResizeCorner::BottomRight,
            Rect::from_min_size(
                egui::pos2(
                    outer_rect.right() - CORNER_HIT_SIZE,
                    outer_rect.bottom() - CORNER_HIT_SIZE,
                ),
                hit,
            ),
        ),
    ];
    corners
        .into_iter()
        .find_map(|(corner, rect)| rect.contains(pos).then_some(corner))
}

fn sample_pointer_snapshot(
    state: &AppState,
    ui: &egui::Ui,
    ctx: &egui::Context,
    outer_rect: Rect,
) -> PointerSnapshot {
    let pos = ui.input(|i| i.pointer.hover_pos());
    let primary_down = ui.input(|i| i.pointer.primary_down());
    let primary_pressed = ui.input(|i| i.pointer.primary_pressed());
    let occluded = pos.is_some_and(|p| is_pointer_occluded(state, ctx, p));
    let hovered_corner = if occluded {
        None
    } else {
        pos.and_then(|p| detect_hovered_corner(outer_rect, p))
    };
    let body_hovered = !occluded
        && pos.is_some_and(|p| outer_rect.contains(p))
        && hovered_corner.is_none()
        && state.webcam.resizing_corner.is_none();

    PointerSnapshot {
        pos,
        primary_down,
        primary_pressed,
        hovered_corner,
        body_hovered,
    }
}

fn corner_cursor_icon(corner: WebcamResizeCorner) -> egui::CursorIcon {
    match corner {
        WebcamResizeCorner::TopLeft | WebcamResizeCorner::BottomRight => {
            egui::CursorIcon::ResizeNwSe
        }
        WebcamResizeCorner::TopRight | WebcamResizeCorner::BottomLeft => {
            egui::CursorIcon::ResizeNeSw
        }
    }
}

fn begin_overlay_interaction(
    state: &mut AppState,
    layout: &ActiveOverlayLayout,
    pointer: &PointerSnapshot,
) {
    if !pointer.primary_pressed {
        return;
    }
    if let Some(corner) = pointer.hovered_corner {
        state.webcam.resizing_corner = Some(corner);
        state.webcam.resize_start_pointer = pointer.pos;
        state.webcam.resize_start_width_pct = Some(layout.width_pct);
        state.webcam.resize_start_pos = Some([layout.pos_x_pct, layout.pos_y_pct]);
        state.webcam.is_dragging = false;
    } else if pointer.body_hovered {
        state.webcam.is_dragging = true;
        state.webcam.drag_start_pointer = pointer.pos;
        state.webcam.drag_start_pos = Some([layout.pos_x_pct, layout.pos_y_pct]);
        state.webcam.resizing_corner = None;
    }
}

fn apply_resized_geometry(state: &mut AppState, is_vtuber: bool, resized: ResizedGeometry) {
    if is_vtuber {
        let layout = state.webcam.config.vtuber.active_layout_mut();
        layout.width_pct = resized.width_pct;
        if let Some(pos_x) = resized.pos_x_pct {
            layout.pos_x_pct = pos_x;
        }
        if let Some(pos_y) = resized.pos_y_pct {
            layout.pos_y_pct = pos_y;
        }
        return;
    }
    state.webcam.config.width_pct = resized.width_pct;
    if let Some(pos_x) = resized.pos_x_pct {
        state.webcam.config.pos_x_pct = pos_x;
    }
    if let Some(pos_y) = resized.pos_y_pct {
        state.webcam.config.pos_y_pct = pos_y;
    }
}

fn handle_overlay_resize(
    state: &mut AppState,
    ctx: &egui::Context,
    frame: &OverlayFrame,
    current_p: Pos2,
) -> bool {
    let Some(corner) = state.webcam.resizing_corner else {
        return false;
    };
    ctx.set_cursor_icon(corner_cursor_icon(corner));
    let input = ResizeDragInput {
        corner,
        current_pointer: current_p,
        outer_rect: frame.geom.outer_rect,
        viewport_rect: frame.geom.viewport_rect,
        aspect_ratio: frame.geom.aspect_ratio,
    };
    let resized = if frame.layout.is_cutout {
        calculate_resized_geometry_with_padding(&input, 0.0)
    } else {
        calculate_resized_geometry(&input)
    };
    let Some(resized) = resized else {
        return false;
    };
    apply_resized_geometry(state, frame.layout.is_vtuber, resized);
    true
}

fn handle_overlay_drag(
    state: &mut AppState,
    ctx: &egui::Context,
    frame: &OverlayFrame,
    current_p: Pos2,
) -> bool {
    ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
    let (Some(start_p), Some(start_pos)) =
        (state.webcam.drag_start_pointer, state.webcam.drag_start_pos)
    else {
        return false;
    };

    let viewport = frame.geom.viewport_rect;
    let total = frame.geom.outer_rect.size();
    let delta = current_p - start_p;
    let new_min_x = (viewport.min.x + viewport.width() * start_pos[0] + delta.x).clamp(
        viewport.min.x,
        (viewport.max.x - total.x).max(viewport.min.x),
    );
    let new_min_y = (viewport.min.y + viewport.height() * start_pos[1] + delta.y).clamp(
        viewport.min.y,
        (viewport.max.y - total.y).max(viewport.min.y),
    );
    let next_x = (new_min_x - viewport.min.x) / viewport.width();
    let next_y = (new_min_y - viewport.min.y) / viewport.height();
    if frame.layout.is_vtuber {
        let layout = state.webcam.config.vtuber.active_layout_mut();
        layout.pos_x_pct = next_x;
        layout.pos_y_pct = next_y;
    } else {
        state.webcam.config.pos_x_pct = next_x;
        state.webcam.config.pos_y_pct = next_y;
    }
    true
}

fn finish_overlay_interaction(state: &mut AppState, is_vtuber: bool) {
    if !state.webcam.is_dragging && state.webcam.resizing_corner.is_none() {
        return;
    }
    state.webcam.is_dragging = false;
    state.webcam.resizing_corner = None;
    state.webcam.drag_start_pointer = None;
    state.webcam.drag_start_pos = None;
    state.webcam.resize_start_pointer = None;
    state.webcam.resize_start_width_pct = None;
    state.webcam.resize_start_pos = None;
    if is_vtuber {
        state.webcam.config.vtuber.sync_active_profile();
    } else {
        state.webcam.config.sync_active_local_profile();
    }
    crate::config::save_config(state);
    crate::config::save_global_hardware_config(state);
}

fn update_hover_cursor(ctx: &egui::Context, pointer: &PointerSnapshot) {
    if let Some(corner) = pointer.hovered_corner {
        ctx.set_cursor_icon(corner_cursor_icon(corner));
    } else if pointer.body_hovered {
        ctx.set_cursor_icon(egui::CursorIcon::Grab);
    }
}

fn update_active_pointer_action(
    state: &mut AppState,
    ctx: &egui::Context,
    frame: &OverlayFrame,
    current_p: Pos2,
) -> bool {
    if state.webcam.resizing_corner.is_some() {
        handle_overlay_resize(state, ctx, frame, current_p)
    } else if state.webcam.is_dragging {
        handle_overlay_drag(state, ctx, frame, current_p)
    } else {
        false
    }
}

fn handle_overlay_interaction(
    state: &mut AppState,
    ctx: &egui::Context,
    frame: &OverlayFrame,
    pointer: &PointerSnapshot,
) {
    begin_overlay_interaction(state, &frame.layout, pointer);

    let config_changed = if pointer.primary_down {
        pointer
            .pos
            .is_some_and(|p| update_active_pointer_action(state, ctx, frame, p))
    } else {
        finish_overlay_interaction(state, frame.layout.is_vtuber);
        update_hover_cursor(ctx, pointer);
        false
    };

    if config_changed {
        ctx.request_repaint();
    }
}

fn build_vtuber_render_frame(
    geom: &OverlayGeometry,
    dt: f32,
) -> crate::vtuber::gpu::VtuberRenderFrame {
    let uv = geom.uv;
    crate::vtuber::gpu::VtuberRenderFrame {
        target_size: crate::vtuber::gpu::PixelDims {
            width: geom.desired_tex_size.width.max(64),
            height: geom.desired_tex_size.height.max(64),
        },
        dt,
        uv_crop_top_down: [uv.min.x, uv.min.y, uv.max.x, uv.max.y],
    }
}

fn add_vtuber_paint_callback(
    state: &mut AppState,
    painter: &egui::Painter,
    geom: &OverlayGeometry,
    time: f64,
) {
    let raw_track = state
        .webcam
        .vtuber
        .shared_tracking
        .lock()
        .ok()
        .and_then(|g| g.latest_frame.clone());
    let mic_db = (state.mic.config.enabled && state.mic.active_stream.is_some())
        .then(|| f32::from_bits(state.mic.current_level_db.load(Ordering::Relaxed)));
    let pose = state.webcam.vtuber.rig_animator.evaluate(
        time,
        raw_track.as_ref(),
        &state.webcam.config.vtuber,
        mic_db,
    );
    let render_frame = build_vtuber_render_frame(geom, state.webcam.vtuber.next_render_dt(time));
    let gpu = Arc::clone(&state.webcam.vtuber.gpu);
    let vtuber_cfg = state.webcam.config.vtuber.clone();

    painter.add(egui::PaintCallback {
        rect: geom.inner_rect,
        callback: Arc::new(eframe::egui_glow::CallbackFn::new(move |_info, glow_p| {
            if let Ok(mut g) = gpu.lock() {
                g.render_and_composite(glow_p.gl(), render_frame, &pose, &vtuber_cfg);
            }
        })),
    });
}

fn paint_cutout_debug_handles(ctx: &egui::Context, geom: &OverlayGeometry, gems: CornerGemState) {
    let debug_painter = ctx
        .layer_painter(egui::LayerId::new(
            egui::Order::Debug,
            egui::Id::new("vtuber_cutout_handles"),
        ))
        .with_clip_rect(geom.viewport_rect);
    debug_painter.rect_stroke(
        geom.outer_rect.shrink(0.5),
        egui::Rounding::ZERO,
        Stroke::new(1.0_f32, theme::RULE),
    );
    paint_corner_gems(
        &debug_painter,
        geom.outer_rect.shrink(GEM_RADIUS_ACTIVE),
        gems,
    );
}

fn paint_cutout_standby(
    ctx: &egui::Context,
    geom: &OverlayGeometry,
    standby_label: &str,
    gems: CornerGemState,
) {
    let debug_painter = ctx
        .layer_painter(egui::LayerId::new(
            egui::Order::Debug,
            egui::Id::new("vtuber_cutout_handles"),
        ))
        .with_clip_rect(geom.viewport_rect);
    debug_painter.rect_filled(
        geom.outer_rect,
        egui::Rounding::ZERO,
        Color32::from_rgba_unmultiplied(18, 16, 30, 175),
    );
    debug_painter.rect_stroke(
        geom.outer_rect.shrink(0.5),
        egui::Rounding::ZERO,
        Stroke::new(1.0_f32, theme::RULE),
    );
    theme::paint_shadow_text(
        &debug_painter,
        geom.outer_rect.center(),
        standby_label,
        &theme::ShadowTextStyle {
            anchor: egui::Align2::CENTER_CENTER,
            font: egui::FontId::monospace(12.0),
            color: theme::MUTED,
            shadow: 1.0,
        },
    );
    paint_corner_gems(
        &debug_painter,
        geom.outer_rect.shrink(GEM_RADIUS_ACTIVE),
        gems,
    );
}

fn paint_local_webcam(
    state: &AppState,
    ctx: &egui::Context,
    geom: &OverlayGeometry,
    gems: CornerGemState,
) {
    let painter = ctx
        .layer_painter(egui::LayerId::new(
            egui::Order::Middle,
            egui::Id::new("webcam_overlay"),
        ))
        .with_clip_rect(geom.viewport_rect);
    let bounds = FrameBounds {
        outer: geom.outer_rect,
        inner: geom.inner_rect,
    };
    paint_retro_window_frame(&painter, bounds, gems);
    if let Some(texture) = &state.webcam.texture {
        painter.image(texture.id(), geom.inner_rect, geom.uv, Color32::WHITE);
    } else {
        paint_standby_screen(&painter, geom.inner_rect, STANDBY_LABEL, gems.time);
    }
    theme::request_animation_repaint(ctx, gems.time);
}

struct VtuberPaintContext {
    has_avatar: bool,
    standby_label: &'static str,
    gems: CornerGemState,
    show_local_handles: bool,
}

fn paint_vtuber_framed(
    state: &mut AppState,
    ctx: &egui::Context,
    geom: &OverlayGeometry,
    vtuber_ctx: &VtuberPaintContext,
) {
    let painter = ctx
        .layer_painter(egui::LayerId::new(
            egui::Order::Middle,
            egui::Id::new("webcam_overlay"),
        ))
        .with_clip_rect(geom.viewport_rect);
    let bounds = FrameBounds {
        outer: geom.outer_rect,
        inner: geom.inner_rect,
    };
    paint_retro_window_frame(&painter, bounds, vtuber_ctx.gems);
    if vtuber_ctx.has_avatar {
        add_vtuber_paint_callback(state, &painter, geom, vtuber_ctx.gems.time);
        ctx.request_repaint();
    } else {
        paint_standby_screen(
            &painter,
            geom.inner_rect,
            vtuber_ctx.standby_label,
            vtuber_ctx.gems.time,
        );
        theme::request_animation_repaint(ctx, vtuber_ctx.gems.time);
    }
}

fn paint_vtuber_cutout(
    state: &mut AppState,
    ctx: &egui::Context,
    geom: &OverlayGeometry,
    vtuber_ctx: &VtuberPaintContext,
) {
    // Borderless Cutout VTuber:
    // - Order::Middle gets ONLY the clean premultiplied character cutout (zero borders/chrome)
    // - Order::Debug (executed after Twitch/Replay PBO capture on Order::Tooltip) gets local-only
    //   streamer hover/resize guides!
    if !vtuber_ctx.has_avatar {
        paint_cutout_standby(ctx, geom, vtuber_ctx.standby_label, vtuber_ctx.gems);
        theme::request_animation_repaint(ctx, vtuber_ctx.gems.time);
        return;
    }
    let painter = ctx
        .layer_painter(egui::LayerId::new(
            egui::Order::Middle,
            egui::Id::new("webcam_overlay"),
        ))
        .with_clip_rect(geom.viewport_rect);
    add_vtuber_paint_callback(state, &painter, geom, vtuber_ctx.gems.time);
    if vtuber_ctx.show_local_handles {
        paint_cutout_debug_handles(ctx, geom, vtuber_ctx.gems);
    }
    ctx.request_repaint();
}

fn paint_vtuber_overlay(
    state: &mut AppState,
    ctx: &egui::Context,
    frame: &OverlayFrame,
    pointer: &PointerSnapshot,
) {
    let time = ctx.input(|i| i.time);
    let vtuber_ctx = VtuberPaintContext {
        has_avatar: state.webcam.vtuber.gpu.lock().is_ok_and(|g| g.has_avatar()),
        standby_label: if state.webcam.vtuber.loading_model_path.is_some() {
            AVATAR_STANDBY_LABEL
        } else {
            AVATAR_NO_MODEL_LABEL
        },
        gems: CornerGemState {
            time,
            hovered_corner: pointer.hovered_corner,
            resizing_corner: state.webcam.resizing_corner,
        },
        show_local_handles: pointer.body_hovered
            || pointer.hovered_corner.is_some()
            || state.webcam.is_dragging
            || state.webcam.resizing_corner.is_some(),
    };

    if frame.layout.is_cutout {
        paint_vtuber_cutout(state, ctx, &frame.geom, &vtuber_ctx);
    } else {
        paint_vtuber_framed(state, ctx, &frame.geom, &vtuber_ctx);
    }
}

pub fn draw_webcam_overlay(
    state: &mut AppState,
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    viewport_rect: Rect,
) {
    if !state.webcam.config.enabled {
        state.webcam.last_outer_rect = None;
        return;
    }

    let is_vtuber =
        state.webcam.config.source_mode == crate::config::WebcamSourceMode::VtuberAvatar;
    if !is_vtuber {
        sync_local_camera_texture(state, ctx);
    }

    let layout = resolve_active_overlay_layout(state);
    let geom = compute_overlay_geometry(&layout, viewport_rect, ctx.pixels_per_point().max(1.0));
    sync_webcam_target_dimensions(layout.is_vtuber, geom.desired_tex_size);
    state.webcam.last_outer_rect = Some(geom.outer_rect);

    let pointer = sample_pointer_snapshot(state, ui, ctx, geom.outer_rect);
    let frame = OverlayFrame { layout, geom };
    handle_overlay_interaction(state, ctx, &frame, &pointer);

    if frame.layout.is_vtuber {
        paint_vtuber_overlay(state, ctx, &frame, &pointer);
    } else {
        let gems = CornerGemState {
            time: ui.input(|i| i.time),
            hovered_corner: pointer.hovered_corner,
            resizing_corner: state.webcam.resizing_corner,
        };
        paint_local_webcam(state, ctx, &frame.geom, gems);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::models::WebcamCutout;

    #[test]
    fn test_calculate_effective_dimensions_default() {
        let cut = WebcamCutout::default();
        let eff = calculate_effective_dimensions(
            RawFrameSize {
                width: 640,
                height: 480,
            },
            &cut,
        );
        assert_eq!(eff.width, 640);
        assert_eq!(eff.height, 480);
        assert!((eff.aspect_ratio - (640.0 / 480.0)).abs() < 1e-5);
        assert_eq!(eff.uv.min, Pos2::new(0.0, 0.0));
        assert_eq!(eff.uv.max, Pos2::new(1.0, 1.0));
    }

    #[test]
    fn test_calculate_effective_dimensions_with_shaved_margins() {
        let cut = WebcamCutout {
            left: 40,
            right: 60,
            top: 20,
            bottom: 30,
        };
        let eff = calculate_effective_dimensions(
            RawFrameSize {
                width: 640,
                height: 480,
            },
            &cut,
        );
        assert_eq!(eff.width, 540);
        assert_eq!(eff.height, 430);
        assert!((eff.aspect_ratio - (540.0 / 430.0)).abs() < 1e-5);
        assert!((eff.uv.min.x - 40.0 / 640.0).abs() < 1e-5);
        assert!((eff.uv.min.y - 20.0 / 480.0).abs() < 1e-5);
        assert!((eff.uv.max.x - (1.0 - 60.0 / 640.0)).abs() < 1e-5);
        assert!((eff.uv.max.y - (1.0 - 30.0 / 480.0)).abs() < 1e-5);
    }

    #[test]
    fn test_calculate_effective_dimensions_extreme_cutout_clamping() {
        let cut = WebcamCutout {
            left: 1000,
            right: 1000,
            top: 1000,
            bottom: 1000,
        };
        let eff = calculate_effective_dimensions(
            RawFrameSize {
                width: 640,
                height: 480,
            },
            &cut,
        );
        assert!(eff.width >= 16);
        assert!(eff.height >= 16);
        assert!(eff.aspect_ratio > 0.0);
    }

    #[test]
    fn test_aspect_ratio_preserving_corner_resize_bottom_right() {
        let aspect_ratio = 16.0 / 9.0;
        let viewport = Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(1920.0, 1080.0));
        let outer = Rect::from_min_size(Pos2::new(100.0, 100.0), Vec2::new(320.0, 180.0));

        let res = calculate_resized_geometry(&ResizeDragInput {
            corner: WebcamResizeCorner::BottomRight,
            current_pointer: Pos2::new(500.0, 400.0),
            outer_rect: outer,
            viewport_rect: viewport,
            aspect_ratio,
        });
        assert!(res.is_some());
        let resized = res.unwrap();
        assert!(resized.pos_x_pct.is_none());
        assert!(resized.pos_y_pct.is_none());

        let new_content_w = resized.width_pct * viewport.width();
        let new_content_h = new_content_w / aspect_ratio;
        assert!((new_content_w / new_content_h - aspect_ratio).abs() < 1e-4);
    }

    #[test]
    fn test_aspect_ratio_preserving_corner_resize_top_left() {
        let aspect_ratio = 4.0 / 3.0;
        let viewport = Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(1920.0, 1080.0));
        let outer = Rect::from_min_size(Pos2::new(400.0, 300.0), Vec2::new(320.0, 240.0));

        let res = calculate_resized_geometry(&ResizeDragInput {
            corner: WebcamResizeCorner::TopLeft,
            current_pointer: Pos2::new(200.0, 150.0),
            outer_rect: outer,
            viewport_rect: viewport,
            aspect_ratio,
        });
        assert!(res.is_some());
        let resized = res.unwrap();
        assert!(resized.pos_x_pct.is_some());
        assert!(resized.pos_y_pct.is_some());

        let new_content_w = resized.width_pct * viewport.width();
        let new_content_h = new_content_w / aspect_ratio;
        assert!((new_content_w / new_content_h - aspect_ratio).abs() < 1e-4);

        // Anchored bottom-right: outer.right() and outer.bottom() must match new bounds
        let new_total_w = new_content_w + FRAME_PADDING * 2.0;
        let new_total_h = new_content_h + FRAME_PADDING * 2.0;
        let new_left = resized.pos_x_pct.unwrap() * viewport.width();
        let new_top = resized.pos_y_pct.unwrap() * viewport.height();
        assert!((new_left + new_total_w - outer.right()).abs() < 1e-4);
        assert!((new_top + new_total_h - outer.bottom()).abs() < 1e-4);
    }

    #[test]
    fn test_aspect_ratio_preserving_corner_resize_top_right() {
        let aspect_ratio = 16.0 / 9.0;
        let viewport = Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(1920.0, 1080.0));
        let outer = Rect::from_min_size(Pos2::new(200.0, 300.0), Vec2::new(320.0, 180.0));

        let res = calculate_resized_geometry(&ResizeDragInput {
            corner: WebcamResizeCorner::TopRight,
            current_pointer: Pos2::new(600.0, 200.0),
            outer_rect: outer,
            viewport_rect: viewport,
            aspect_ratio,
        });
        assert!(res.is_some());
        let resized = res.unwrap();
        assert!(resized.pos_x_pct.is_none()); // left is anchored
        assert!(resized.pos_y_pct.is_some()); // top moves up

        let new_content_w = resized.width_pct * viewport.width();
        let new_content_h = new_content_w / aspect_ratio;
        assert!((new_content_w / new_content_h - aspect_ratio).abs() < 1e-4);

        // Anchored bottom-left
        let new_total_h = new_content_h + FRAME_PADDING * 2.0;
        let new_top = resized.pos_y_pct.unwrap() * viewport.height();
        assert!((new_top + new_total_h - outer.bottom()).abs() < 1e-4);
    }

    #[test]
    fn test_aspect_ratio_preserving_corner_resize_bottom_left() {
        let aspect_ratio = 4.0 / 3.0;
        let viewport = Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(1920.0, 1080.0));
        let outer = Rect::from_min_size(Pos2::new(500.0, 200.0), Vec2::new(320.0, 240.0));

        let res = calculate_resized_geometry(&ResizeDragInput {
            corner: WebcamResizeCorner::BottomLeft,
            current_pointer: Pos2::new(300.0, 450.0),
            outer_rect: outer,
            viewport_rect: viewport,
            aspect_ratio,
        });
        assert!(res.is_some());
        let resized = res.unwrap();
        assert!(resized.pos_x_pct.is_some()); // left moves left
        assert!(resized.pos_y_pct.is_none()); // top is anchored

        let new_content_w = resized.width_pct * viewport.width();
        let new_content_h = new_content_w / aspect_ratio;
        assert!((new_content_w / new_content_h - aspect_ratio).abs() < 1e-4);

        // Anchored top-right
        let new_total_w = new_content_w + FRAME_PADDING * 2.0;
        let new_left = resized.pos_x_pct.unwrap() * viewport.width();
        assert!((new_left + new_total_w - outer.right()).abs() < 1e-4);
    }

    #[test]
    fn test_borderless_cutout_zero_padding_corner_resize_anchors_exact_corners() {
        let aspect_ratio = 3.0 / 4.0;
        let viewport = Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(1920.0, 1080.0));
        let outer = Rect::from_min_size(Pos2::new(600.0, 300.0), Vec2::new(300.0, 400.0));

        // Top-left drag with zero padding: bottom-right corner must remain exact with 0px border
        let resized = calculate_resized_geometry_with_padding(
            &ResizeDragInput {
                corner: WebcamResizeCorner::TopLeft,
                current_pointer: Pos2::new(450.0, 100.0),
                outer_rect: outer,
                viewport_rect: viewport,
                aspect_ratio,
            },
            0.0,
        )
        .expect("resize within viewport should succeed");

        let new_w = resized.width_pct * viewport.width();
        let new_h = new_w / aspect_ratio;
        let new_left = resized.pos_x_pct.unwrap() * viewport.width();
        let new_top = resized.pos_y_pct.unwrap() * viewport.height();
        assert!((new_w - 450.0).abs() < 1e-4);
        assert!((new_left + new_w - outer.right()).abs() < 1e-4);
        assert!((new_top + new_h - outer.bottom()).abs() < 1e-4);
    }

    #[test]
    fn test_no_emojis_in_webcam_labels_and_strings() {
        assert!(STANDBY_LABEL.is_ascii());
        assert!(AVATAR_STANDBY_LABEL.is_ascii());
        assert!(AVATAR_NO_MODEL_LABEL.is_ascii());
    }
}
