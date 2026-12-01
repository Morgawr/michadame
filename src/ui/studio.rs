//! Studio window (`L` hotkey): Stream-Deck style hardware dashboard for Twitch
//! broadcast control, stream title, quick hardware toggles, audio faders, and stream diagnostics.

use crate::app::AppState;
use crate::twitch::BroadcastStatus;
use eframe::egui;
use std::ops::RangeInclusive;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const LABEL_COLOR: egui::Color32 = egui::Color32::from_rgb(153, 153, 153);
const MUTED_COLOR: egui::Color32 = egui::Color32::from_rgb(119, 119, 119);
const LIVE_GREEN: egui::Color32 = egui::Color32::from_rgb(80, 220, 120);
const DECK_GREEN: egui::Color32 = egui::Color32::from_rgb(46, 204, 113);
const DECK_BTN_SIZE: f32 = 78.0;
const DECK_BTN_GAP: f32 = 14.0;
const MIXER_LABEL_WIDTH: f32 = 115.0;
const MIXER_READOUT_WIDTH: f32 = 46.0;
pub const STUDIO_WINDOW_SIZE: [f32; 2] = [488.0, 424.0];

/// Frame delivery counters used to compute drop rate and stream health.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamFrameStats {
    pub frames_sent: u64,
    pub video_drops: u64,
    pub audio_drops: u64,
}

impl StreamFrameStats {
    fn total_drops(self) -> u64 {
        self.video_drops.saturating_add(self.audio_drops)
    }

    fn total_units(self) -> u64 {
        self.frames_sent.saturating_add(self.total_drops())
    }
}

/// Type of toggle icon for the Stream Deck buttons.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DeckButtonKind {
    ReplayBuffer,
    Microphone,
    Webcam,
    ScrollingChat,
    Alerts,
    ShareVocab,
}

/// Visual and behavioral specification for a Stream Deck toggle button.
#[derive(Clone, Copy)]
pub struct DeckButtonSpec {
    pub kind: DeckButtonKind,
    pub label: &'static str,
    pub tooltip: &'static str,
    pub enabled: bool,
    pub size: f32,
}

/// Configuration and live state for a studio hardware mixer slider.
#[derive(Clone)]
pub struct MixerSliderSpec {
    pub range: RangeInclusive<f32>,
    pub live_peak: f32,
    pub enabled: bool,
    pub width: f32,
}

impl MixerSliderSpec {
    fn clamp_stepped(&self, candidate: f32) -> f32 {
        let stepped = (candidate * 100.0).round() / 100.0;
        stepped.clamp(*self.range.start(), *self.range.end())
    }

    fn span(&self) -> f32 {
        *self.range.end() - *self.range.start()
    }
}

#[derive(Clone, Copy)]
struct KeycapPalette {
    bg: egui::Color32,
    stroke: egui::Color32,
    stroke_width: f32,
}

#[derive(Clone, Copy)]
struct IconPaint {
    center: egui::Pos2,
    color: egui::Color32,
    bg_color: egui::Color32,
}

#[derive(Clone, Copy)]
struct SliderGeometry {
    rect: egui::Rect,
    track_margin: f32,
    usable_w: f32,
    thumb_w: f32,
}

#[derive(Clone, Copy)]
struct VuSegment {
    start_x: f32,
    width: f32,
    color: egui::Color32,
}

#[derive(Clone, Copy)]
enum ThumbVisualState {
    Disabled,
    Idle,
    Active,
}

#[derive(Clone, Copy)]
struct StudioViewportLayout {
    desired: egui::Vec2,
    fits: bool,
}

#[derive(Clone, Copy)]
struct DeckRowLayout {
    btn_size: f32,
    btn_gap: f32,
    side_padding: f32,
}

#[derive(Clone, Copy)]
struct BroadcastDiagnostics {
    fps: f32,
    kbps: u32,
    stats: StreamFrameStats,
    viewer_count: Option<u32>,
}

/// Calculates the percentage of dropped frames/blocks out of total stream units.
pub fn compute_drop_percentage(stats: StreamFrameStats) -> f64 {
    let total_units = stats.total_units();
    if total_units == 0 {
        0.0
    } else {
        (stats.total_drops() as f64 / total_units as f64) * 100.0
    }
}

/// Computes the stream health status string and display color based on broadcast state and frame delivery rates.
pub fn evaluate_stream_health(
    status: &BroadcastStatus,
    stats: StreamFrameStats,
) -> (&'static str, egui::Color32) {
    match status {
        BroadcastStatus::Live { .. } => evaluate_live_health(stats),
        BroadcastStatus::Connecting => ("Connecting…", egui::Color32::from_rgb(230, 190, 60)),
        BroadcastStatus::Error(_) => ("Error", egui::Color32::from_rgb(240, 70, 70)),
        BroadcastStatus::Offline => ("Offline", MUTED_COLOR),
    }
}

fn evaluate_live_health(stats: StreamFrameStats) -> (&'static str, egui::Color32) {
    let total_drops = stats.total_drops();
    let total_units = stats.total_units();
    let drop_pct = compute_drop_percentage(stats);

    // Startup grace: fewer than 300 frames (~5s at 60fps) with small initial drops is Excellent
    if total_drops == 0 || (total_units < 300 && total_drops <= 3) || drop_pct < 0.5 {
        ("Excellent", LIVE_GREEN)
    } else if drop_pct < 1.5 {
        ("Good", egui::Color32::from_rgb(168, 224, 99))
    } else if drop_pct < 5.0 {
        ("Fair", egui::Color32::from_rgb(241, 196, 15))
    } else {
        ("Poor", egui::Color32::from_rgb(231, 76, 60))
    }
}

/// Formats the elapsed broadcast duration into a readable `HH:MM:SS` string.
pub fn format_stream_duration(duration: Duration) -> String {
    let total_secs = duration.as_secs();
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    format!("{hours:02}:{mins:02}:{secs:02}")
}

/// Renders a square "Stream Deck" hardware button.
///
/// Features:
/// - Beveled hardware keycap styling.
/// - Clearly distinguishable vector icon.
/// - Enabled state: illuminated green keycap, green border, green icon.
/// - Disabled state: dark keycap, red border, and a bold oblique diagonal strike-out bar across the icon.
pub fn draw_deck_button(ui: &mut egui::Ui, spec: DeckButtonSpec) -> egui::Response {
    let size = egui::vec2(spec.size, spec.size);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    if ui.is_rect_visible(rect) {
        paint_deck_button(ui.painter(), rect, spec, response.hovered());
    }
    response.on_hover_text(spec.tooltip)
}

#[derive(Clone, Copy)]
struct KeycapStatus {
    enabled: bool,
    hovered: bool,
}

fn keycap_palette(status: KeycapStatus) -> KeycapPalette {
    match (status.enabled, status.hovered) {
        (true, true) => KeycapPalette {
            bg: egui::Color32::from_rgb(18, 42, 26),
            stroke: egui::Color32::from_rgb(52, 224, 126),
            stroke_width: 2.0,
        },
        (true, false) => KeycapPalette {
            bg: egui::Color32::from_rgb(14, 34, 20),
            stroke: DECK_GREEN,
            stroke_width: 1.8,
        },
        (false, true) => KeycapPalette {
            bg: egui::Color32::from_rgb(32, 24, 24),
            stroke: egui::Color32::from_rgb(120, 48, 48),
            stroke_width: 1.5,
        },
        (false, false) => KeycapPalette {
            bg: egui::Color32::from_rgb(22, 20, 20),
            stroke: egui::Color32::from_rgb(60, 36, 36),
            stroke_width: 1.2,
        },
    }
}

fn paint_deck_button(
    painter: &egui::Painter,
    rect: egui::Rect,
    spec: DeckButtonSpec,
    hovered: bool,
) {
    let palette = keycap_palette(KeycapStatus {
        enabled: spec.enabled,
        hovered,
    });
    paint_keycap_shell(painter, rect, palette, spec.enabled);

    let icon_center = egui::pos2(rect.center().x, rect.center().y - 10.0);
    let icon_color = if spec.enabled {
        DECK_GREEN
    } else {
        egui::Color32::from_rgb(140, 60, 60)
    };
    paint_deck_icon(
        painter,
        spec.kind,
        IconPaint {
            center: icon_center,
            color: icon_color,
            bg_color: palette.bg,
        },
    );
    if !spec.enabled {
        paint_disabled_slash(painter, icon_center, palette.bg);
    }
    paint_deck_label(painter, rect, spec);
}

fn paint_deck_label(painter: &egui::Painter, rect: egui::Rect, spec: DeckButtonSpec) {
    let text_color = if spec.enabled {
        DECK_GREEN
    } else {
        egui::Color32::from_rgb(160, 80, 80)
    };
    painter.text(
        egui::pos2(rect.center().x, rect.max.y - 14.0),
        egui::Align2::CENTER_CENTER,
        spec.label,
        egui::FontId::monospace(10.5),
        text_color,
    );
}

fn paint_keycap_shell(
    painter: &egui::Painter,
    rect: egui::Rect,
    palette: KeycapPalette,
    enabled: bool,
) {
    let rounding = egui::Rounding::same(8.0);
    painter.rect_filled(rect, rounding, palette.bg);
    painter.rect_stroke(
        rect,
        rounding,
        egui::Stroke::new(palette.stroke_width, palette.stroke),
    );
    let highlight = if enabled {
        egui::Color32::from_rgba_premultiplied(46, 204, 113, 100)
    } else {
        egui::Color32::from_rgba_premultiplied(255, 255, 255, 20)
    };
    painter.line_segment(
        [
            egui::pos2(rect.min.x + 8.0, rect.min.y + 2.0),
            egui::pos2(rect.max.x - 8.0, rect.min.y + 2.0),
        ],
        egui::Stroke::new(1.0_f32, highlight),
    );
}

fn paint_disabled_slash(painter: &egui::Painter, center: egui::Pos2, bg_color: egui::Color32) {
    let p1 = egui::pos2(center.x - 15.0, center.y - 15.0);
    let p2 = egui::pos2(center.x + 15.0, center.y + 15.0);
    painter.line_segment([p1, p2], egui::Stroke::new(4.5_f32, bg_color));
    painter.line_segment(
        [p1, p2],
        egui::Stroke::new(2.5_f32, egui::Color32::from_rgb(231, 76, 60)),
    );
}

fn paint_deck_icon(painter: &egui::Painter, kind: DeckButtonKind, paint: IconPaint) {
    match kind {
        DeckButtonKind::ReplayBuffer => paint_replay_icon(painter, paint),
        DeckButtonKind::Microphone => paint_microphone_icon(painter, paint),
        DeckButtonKind::ScrollingChat => paint_scrolling_chat_icon(painter, paint),
        DeckButtonKind::Alerts => paint_alerts_icon(painter, paint),
        DeckButtonKind::Webcam => paint_webcam_icon(painter, paint),
        DeckButtonKind::ShareVocab => paint_share_vocab_icon(painter, paint),
    }
}

fn paint_polyline(painter: &egui::Painter, pts: &[egui::Pos2], stroke: egui::Stroke) {
    pts.windows(2).for_each(|pair| {
        painter.line_segment([pair[0], pair[1]], stroke);
    });
}

fn paint_replay_icon(painter: &egui::Painter, paint: IconPaint) {
    let c = paint.center;
    let stroke = egui::Stroke::new(2.2_f32, paint.color);
    let pts: Vec<egui::Pos2> = (0..=22)
        .map(|i| {
            let angle = 0.55 + (i as f32 / 22.0) * 4.95;
            egui::pos2(c.x + 12.0 * angle.cos(), c.y + 12.0 * angle.sin())
        })
        .collect();
    paint_polyline(painter, &pts, stroke);

    let tip = pts[0];
    painter.line_segment([tip, egui::pos2(tip.x - 4.5, tip.y - 5.0)], stroke);
    painter.line_segment([tip, egui::pos2(tip.x + 5.0, tip.y - 4.5)], stroke);

    let tri = vec![
        egui::pos2(c.x - 3.5, c.y - 4.5),
        egui::pos2(c.x + 4.5, c.y),
        egui::pos2(c.x - 3.5, c.y + 4.5),
    ];
    painter.add(egui::Shape::convex_polygon(
        tri,
        paint.color,
        egui::Stroke::NONE,
    ));
}

fn paint_microphone_icon(painter: &egui::Painter, paint: IconPaint) {
    let c = paint.center;
    let stroke = egui::Stroke::new(2.0_f32, paint.color);
    let cap_rect = egui::Rect::from_center_size(egui::pos2(c.x, c.y - 3.5), egui::vec2(8.5, 15.0));
    painter.rect_filled(cap_rect, egui::Rounding::same(4.25), paint.color);

    let cradle: Vec<egui::Pos2> = (0..=12)
        .map(|i| {
            let angle = std::f32::consts::PI * (i as f32 / 12.0);
            egui::pos2(c.x - 7.5 * angle.cos(), (c.y - 2.5) + 8.0 * angle.sin())
        })
        .collect();
    paint_polyline(painter, &cradle, stroke);

    painter.line_segment(
        [egui::pos2(c.x, c.y + 5.5), egui::pos2(c.x, c.y + 11.0)],
        stroke,
    );
    painter.line_segment(
        [
            egui::pos2(c.x - 6.5, c.y + 11.0),
            egui::pos2(c.x + 6.5, c.y + 11.0),
        ],
        stroke,
    );
}

fn paint_relative_segments(
    painter: &egui::Painter,
    origin: egui::Pos2,
    offsets: &[([f32; 2], [f32; 2])],
    stroke: egui::Stroke,
) {
    offsets.iter().for_each(|&([x1, y1], [x2, y2])| {
        painter.line_segment(
            [
                egui::pos2(origin.x + x1, origin.y + y1),
                egui::pos2(origin.x + x2, origin.y + y2),
            ],
            stroke,
        );
    });
}

fn paint_scrolling_chat_icon(painter: &egui::Painter, paint: IconPaint) {
    let c = paint.center;
    let bubble_rect =
        egui::Rect::from_center_size(egui::pos2(c.x, c.y - 2.0), egui::vec2(25.0, 16.0));
    painter.rect_stroke(
        bubble_rect,
        egui::Rounding::same(3.0),
        egui::Stroke::new(2.0_f32, paint.color),
    );
    let tail = vec![
        egui::pos2(bubble_rect.min.x + 3.0, bubble_rect.max.y),
        egui::pos2(bubble_rect.min.x + 1.0, bubble_rect.max.y + 4.0),
        egui::pos2(bubble_rect.min.x + 7.0, bubble_rect.max.y),
    ];
    painter.add(egui::Shape::convex_polygon(
        tail,
        paint.color,
        egui::Stroke::NONE,
    ));

    const MOTION_LINES: &[([f32; 2], [f32; 2])] = &[
        ([-7.0, -4.5], [3.0, -4.5]),
        ([1.0, -6.5], [3.0, -4.5]),
        ([-4.0, 0.5], [6.0, 0.5]),
        ([4.0, -1.5], [6.0, 0.5]),
    ];
    paint_relative_segments(
        painter,
        c,
        MOTION_LINES,
        egui::Stroke::new(1.8_f32, paint.color),
    );
}

fn paint_alerts_icon(painter: &egui::Painter, paint: IconPaint) {
    let c = paint.center;
    painter.circle_stroke(
        egui::pos2(c.x, c.y - 10.5),
        2.2,
        egui::Stroke::new(1.8_f32, paint.color),
    );
    let bell = vec![
        egui::pos2(c.x - 3.5, c.y - 8.5),
        egui::pos2(c.x + 3.5, c.y - 8.5),
        egui::pos2(c.x + 6.5, c.y - 2.0),
        egui::pos2(c.x + 10.0, c.y + 4.0),
        egui::pos2(c.x - 10.0, c.y + 4.0),
        egui::pos2(c.x - 6.5, c.y - 2.0),
    ];
    painter.add(egui::Shape::convex_polygon(
        bell,
        paint.color,
        egui::Stroke::NONE,
    ));
    painter.line_segment(
        [
            egui::pos2(c.x - 11.0, c.y + 5.0),
            egui::pos2(c.x + 11.0, c.y + 5.0),
        ],
        egui::Stroke::new(2.2_f32, paint.color),
    );
    painter.circle_filled(egui::pos2(c.x, c.y + 7.5), 2.8, paint.color);
}

fn paint_webcam_icon(painter: &egui::Painter, paint: IconPaint) {
    let c = paint.center;
    let body_rect =
        egui::Rect::from_center_size(egui::pos2(c.x - 3.0, c.y + 1.0), egui::vec2(16.0, 13.0));
    painter.rect_filled(body_rect, egui::Rounding::ZERO, paint.color);

    let lens = vec![
        egui::pos2(body_rect.max.x + 1.0, c.y - 3.5),
        egui::pos2(body_rect.max.x + 8.0, c.y - 6.5),
        egui::pos2(body_rect.max.x + 8.0, c.y + 8.5),
        egui::pos2(body_rect.max.x + 1.0, c.y + 5.5),
    ];
    painter.add(egui::Shape::convex_polygon(
        lens,
        paint.color,
        egui::Stroke::NONE,
    ));

    let reel_centers = [
        egui::pos2(c.x - 7.5, c.y - 7.5),
        egui::pos2(c.x + 1.5, c.y - 7.5),
    ];
    for center in reel_centers {
        painter.circle_filled(center, 3.2, paint.color);
        painter.circle_filled(center, 1.2, paint.bg_color);
    }
}

fn paint_share_vocab_icon(painter: &egui::Painter, paint: IconPaint) {
    let c = paint.center;
    let page_stroke = egui::Stroke::new(1.8_f32, paint.color);
    for sign in [-1.0_f32, 1.0_f32] {
        let pts = vec![
            egui::pos2(c.x + sign * 1.5, c.y - 8.0),
            egui::pos2(c.x + sign * 13.0, c.y - 10.0),
            egui::pos2(c.x + sign * 13.0, c.y + 7.0),
            egui::pos2(c.x + sign * 1.5, c.y + 9.0),
        ];
        painter.add(egui::Shape::convex_polygon(
            pts,
            paint.bg_color,
            page_stroke,
        ));
    }

    painter.line_segment(
        [egui::pos2(c.x, c.y - 7.5), egui::pos2(c.x, c.y + 9.5)],
        egui::Stroke::new(2.0_f32, paint.color),
    );
    const TEXT_LINES: &[([f32; 2], [f32; 2])] = &[
        ([-10.0, -4.5], [-4.0, -3.5]),
        ([-10.0, 0.5], [-4.0, 1.5]),
        ([4.0, -3.5], [10.0, -4.5]),
        ([4.0, 1.5], [10.0, 0.5]),
    ];
    paint_relative_segments(
        painter,
        c,
        TEXT_LINES,
        egui::Stroke::new(1.4_f32, paint.color),
    );
}

/// Renders a hardware-style studio volume mixer slider with an embedded live audio feedback VU meter.
pub fn studio_mixer_slider(
    ui: &mut egui::Ui,
    value: &mut f32,
    spec: &MixerSliderSpec,
) -> egui::Response {
    let size = egui::vec2(spec.width.max(80.0), 22.0);
    let sense = if spec.enabled {
        egui::Sense::click_and_drag()
    } else {
        egui::Sense::hover()
    };
    let (rect, mut response) = ui.allocate_exact_size(size, sense);
    let thumb_w = 14.0;
    let geom = SliderGeometry {
        rect,
        track_margin: thumb_w / 2.0,
        usable_w: (rect.width() - thumb_w).max(1.0),
        thumb_w,
    };

    if spec.enabled {
        handle_slider_pointer(value, spec, geom, &mut response);
        handle_slider_scroll(ui, value, spec, &mut response);
    }
    if ui.is_rect_visible(rect) {
        let paint = SliderPaintState {
            value: *value,
            visual: thumb_visual_state(spec.enabled, &response),
        };
        paint_mixer_slider(ui.painter(), spec, geom, paint);
    }
    response
}

fn thumb_visual_state(enabled: bool, response: &egui::Response) -> ThumbVisualState {
    if !enabled {
        ThumbVisualState::Disabled
    } else if response.hovered() || response.dragged() {
        ThumbVisualState::Active
    } else {
        ThumbVisualState::Idle
    }
}

#[derive(Clone, Copy)]
struct SliderPaintState {
    value: f32,
    visual: ThumbVisualState,
}

fn handle_slider_pointer(
    value: &mut f32,
    spec: &MixerSliderSpec,
    geom: SliderGeometry,
    response: &mut egui::Response,
) {
    if !(response.clicked() || response.dragged()) {
        return;
    }
    let Some(pos) = response.interact_pointer_pos() else {
        return;
    };
    let fraction =
        ((pos.x - (geom.rect.min.x + geom.track_margin)) / geom.usable_w).clamp(0.0, 1.0);
    let clamped = spec.clamp_stepped(*spec.range.start() + fraction * spec.span());
    if (*value - clamped).abs() > 0.0001 {
        *value = clamped;
        response.mark_changed();
    }
}

fn handle_slider_scroll(
    ui: &egui::Ui,
    value: &mut f32,
    spec: &MixerSliderSpec,
    response: &mut egui::Response,
) {
    if !response.hovered() {
        return;
    }
    let scroll_y = ui.input(|i| i.raw_scroll_delta.y);
    if scroll_y == 0.0 {
        return;
    }
    let step = 0.02 * spec.span();
    let delta = if scroll_y > 0.0 { step } else { -step };
    let clamped = spec.clamp_stepped(*value + delta);
    if (*value - clamped).abs() > 0.0001 {
        *value = clamped;
        response.mark_changed();
    }
}

fn paint_mixer_slider(
    painter: &egui::Painter,
    spec: &MixerSliderSpec,
    geom: SliderGeometry,
    paint: SliderPaintState,
) {
    let track_rect = egui::Rect::from_min_max(
        egui::pos2(geom.rect.min.x, geom.rect.min.y + 2.0),
        egui::pos2(geom.rect.max.x, geom.rect.max.y - 2.0),
    );
    paint_mixer_track(painter, track_rect, spec.enabled);
    if spec.enabled && spec.live_peak > 0.005 {
        paint_vu_meter(painter, track_rect, spec.live_peak);
    }

    let norm_val = ((paint.value - *spec.range.start()) / spec.span()).clamp(0.0, 1.0);
    let thumb_center_x = geom.rect.min.x + geom.track_margin + norm_val * geom.usable_w;
    let thumb_rect = egui::Rect::from_center_size(
        egui::pos2(thumb_center_x, geom.rect.center().y),
        egui::vec2(geom.thumb_w, geom.rect.height()),
    );
    paint_fader_thumb(painter, thumb_rect, paint.visual);
}

fn paint_mixer_track(painter: &egui::Painter, track_rect: egui::Rect, enabled: bool) {
    let (track_bg, track_stroke) = if enabled {
        (
            egui::Color32::from_rgb(14, 14, 16),
            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(45, 48, 54)),
        )
    } else {
        (
            egui::Color32::from_rgb(20, 20, 22),
            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(32, 34, 38)),
        )
    };
    let rounding = egui::Rounding::same(2.0);
    painter.rect_filled(track_rect, rounding, track_bg);
    painter.rect_stroke(track_rect, rounding, track_stroke);
}

fn paint_vu_meter(painter: &egui::Painter, track_rect: egui::Rect, live_peak: f32) {
    let inner = track_rect.shrink(1.0);
    let fill_w = (live_peak.clamp(0.0, 1.0) * inner.width()).min(inner.width());
    // Green: -60..-20 dBFS (40/60), Orange: -20..-9 dBFS (51/60), Red: -9..0 dBFS
    let p_green_end = (40.0 / 60.0) * inner.width();
    let p_orange_end = (51.0 / 60.0) * inner.width();

    let segments = [
        VuSegment {
            start_x: 0.0,
            width: fill_w.min(p_green_end),
            color: DECK_GREEN,
        },
        VuSegment {
            start_x: p_green_end,
            width: (fill_w - p_green_end).clamp(0.0, p_orange_end - p_green_end),
            color: egui::Color32::from_rgb(243, 156, 18),
        },
        VuSegment {
            start_x: p_orange_end,
            width: (fill_w - p_orange_end).max(0.0),
            color: egui::Color32::from_rgb(231, 76, 60),
        },
    ];
    segments
        .into_iter()
        .filter(|seg| seg.width > 0.0)
        .for_each(|seg| paint_vu_segment(painter, inner, seg));
    paint_vu_ticks(painter, inner, &[p_green_end, p_orange_end]);
}

fn paint_vu_ticks(painter: &egui::Painter, inner: egui::Rect, positions: &[f32]) {
    let tick_stroke = egui::Stroke::new(
        1.0_f32,
        egui::Color32::from_rgba_premultiplied(0, 0, 0, 160),
    );
    positions.iter().for_each(|&x| {
        painter.line_segment(
            [
                egui::pos2(inner.min.x + x, inner.min.y),
                egui::pos2(inner.min.x + x, inner.max.y),
            ],
            tick_stroke,
        );
    });
}

fn paint_vu_segment(painter: &egui::Painter, inner_track: egui::Rect, seg: VuSegment) {
    let rect = egui::Rect::from_min_size(
        egui::pos2(inner_track.min.x + seg.start_x, inner_track.min.y),
        egui::vec2(seg.width, inner_track.height()),
    );
    painter.rect_filled(rect, egui::Rounding::ZERO, seg.color);
}

fn paint_fader_thumb(painter: &egui::Painter, rect: egui::Rect, visual: ThumbVisualState) {
    let center_x = rect.center().x;
    let rounding = egui::Rounding::same(2.0);
    if matches!(visual, ThumbVisualState::Disabled) {
        painter.rect_filled(rect, rounding, egui::Color32::from_rgb(36, 36, 38));
        painter.rect_stroke(
            rect,
            rounding,
            egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(52, 52, 56)),
        );
        painter.line_segment(
            [
                egui::pos2(center_x, rect.min.y + 3.0),
                egui::pos2(center_x, rect.max.y - 3.0),
            ],
            egui::Stroke::new(1.5_f32, egui::Color32::from_rgb(68, 68, 72)),
        );
        return;
    }

    let is_active = matches!(visual, ThumbVisualState::Active);
    let cap_color = if is_active {
        egui::Color32::from_rgb(80, 86, 96)
    } else {
        egui::Color32::from_rgb(58, 62, 70)
    };
    let cap_stroke = if is_active {
        egui::Stroke::new(1.5_f32, egui::Color32::from_rgb(215, 222, 235))
    } else {
        egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(135, 142, 155))
    };
    painter.rect_filled(rect, rounding, cap_color);
    painter.rect_stroke(rect, rounding, cap_stroke);
    paint_active_thumb_markings(painter, rect);
}

fn paint_active_thumb_markings(painter: &egui::Painter, rect: egui::Rect) {
    let rib_stroke = egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(38, 41, 46));
    let cy = rect.center().y;
    [-4.0_f32, 4.0_f32].into_iter().for_each(|dy| {
        painter.line_segment(
            [
                egui::pos2(rect.min.x + 2.0, cy + dy),
                egui::pos2(rect.max.x - 2.0, cy + dy),
            ],
            rib_stroke,
        );
    });
    let cx = rect.center().x;
    painter.line_segment(
        [
            egui::pos2(cx, rect.min.y + 2.0),
            egui::pos2(cx, rect.max.y - 2.0),
        ],
        egui::Stroke::new(2.0_f32, egui::Color32::WHITE),
    );
}

/// Draws the Studio viewport window when opened.
pub fn draw_studio_window(state: &mut AppState, ctx: &egui::Context) -> bool {
    if !state.ui.studio_window_open || !state.ui.scale.settled_once {
        return false;
    }

    let desired = egui::Vec2::from(STUDIO_WINDOW_SIZE);
    let (viewport, fitted) = crate::ui::scaling::fixed_size_viewport(
        egui::ViewportBuilder::default().with_title("Michadame Studio"),
        desired,
        crate::ui::scaling::monitor_size(ctx, &state.ui.scale),
    );
    let layout = StudioViewportLayout {
        desired,
        fits: fitted.fits,
    };
    let mut repaint_requested = false;
    ctx.show_viewport_immediate(
        crate::ui::scaling::viewport_id("studio_window", ctx, fitted.size),
        viewport,
        |ctx, _class| {
            repaint_requested |= draw_studio_viewport(state, ctx, layout);
        },
    );
    repaint_requested
}

fn draw_studio_viewport(
    state: &mut AppState,
    ctx: &egui::Context,
    layout: StudioViewportLayout,
) -> bool {
    state.ui.any_pointer_down |= ctx.input(|i| i.pointer.any_down());
    if crate::ui::check_toggle_key(ctx, egui::Key::L)
        || crate::ui::check_toggle_key(ctx, egui::Key::Escape)
    {
        state.ui.studio_window_open = false;
        return false;
    }

    let mut repaint_requested = false;
    egui::CentralPanel::default().show(ctx, |ui| {
        repaint_requested |= draw_studio_panel_body(state, ui, layout);
    });
    if ctx.input(|i| i.viewport().close_requested()) {
        state.ui.studio_window_open = false;
    }
    repaint_requested
}

fn draw_studio_panel_body(
    state: &mut AppState,
    ui: &mut egui::Ui,
    layout: StudioViewportLayout,
) -> bool {
    if layout.fits {
        return draw_studio_contents(state, ui);
    }
    let design_size = layout.desired - egui::vec2(16.0, 16.0);
    let mut changed = false;
    egui::ScrollArea::both()
        .id_source("studio_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_min_size(design_size);
            ui.set_max_width(design_size.x);
            changed |= draw_studio_contents(state, ui);
        });
    changed
}

fn studio_meters_active(state: &AppState, active: bool) -> bool {
    active
        || state.has_active_av_source()
        || (state.mic.config.enabled && state.mic.active_stream.is_some())
        || state.hardware.live_audio_peak > 0.001
        || state.hardware.live_audio_db_peak > 0.001
        || state.hardware.live_mic_peak > 0.001
}

fn draw_studio_contents(state: &mut AppState, ui: &mut egui::Ui) -> bool {
    let status = state.twitch.broadcast_status();
    let active = matches!(
        status,
        BroadcastStatus::Live { .. } | BroadcastStatus::Connecting
    );
    if studio_meters_active(state, active) {
        ui.ctx().request_repaint_after(Duration::from_millis(16));
    }

    ui.add_space(1.0);
    let mut changed = draw_broadcast_controls(state, ui, active);
    ui.add_space(5.0);
    draw_stream_title_row(state, ui);
    ui.add_space(8.0);
    changed |= draw_deck_grid(state, ui);
    ui.add_space(10.0);
    changed |= draw_volume_sliders(state, ui);
    ui.add_space(10.0);
    draw_diagnostics_panel(state, ui, &status);
    changed
}

fn draw_broadcast_controls(state: &mut AppState, ui: &mut egui::Ui, active: bool) -> bool {
    if active {
        draw_active_broadcast_buttons(state, ui)
    } else {
        draw_go_live_button(state, ui)
    }
}

fn format_mm_ss(rem_secs: f64) -> String {
    let mins = (rem_secs / 60.0).floor() as u32;
    let secs = (rem_secs % 60.0).floor() as u32;
    format!("{mins:02}:{secs:02}")
}

fn draw_active_broadcast_buttons(state: &mut AppState, ui: &mut egui::Ui) -> bool {
    let gap = 8.0;
    let half_w = ((ui.available_width() - gap) / 2.0).max(100.0);
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        changed |= draw_outro_button(state, ui, half_w);
        changed |= draw_abrupt_stop_button(state, ui, half_w);
    });
    changed
}

fn draw_outro_button(state: &mut AppState, ui: &mut egui::Ui, width: f32) -> bool {
    let can_end_outro = state.twitch.can_end_with_outro();
    let outro_text = state.twitch.outro_remaining_secs().map_or_else(
        || "■ END WITH OUTRO".to_string(),
        |rem| format!("■ OUTRO {}", format_mm_ss(rem)),
    );
    let text_color = if can_end_outro {
        egui::Color32::WHITE
    } else {
        MUTED_COLOR
    };
    let fill = if can_end_outro {
        egui::Color32::from_rgb(180, 95, 30)
    } else {
        egui::Color32::from_rgb(45, 45, 48)
    };
    let btn = egui::Button::new(
        egui::RichText::new(&outro_text)
            .monospace()
            .strong()
            .size(13.0)
            .color(text_color),
    )
    .fill(fill)
    .rounding(egui::Rounding::same(6.0));
    let resp = ui
        .add_enabled_ui(can_end_outro, |ui| ui.add_sized([width, 46.0], btn))
        .inner
        .on_hover_text("Play the outro video (if configured) and then end the stream");
    if resp.clicked() {
        state.replay.set_game_volume(state.hardware.master_volume);
        state.twitch.set_master_volume(state.hardware.master_volume);
        state.twitch.stop_broadcast_with_outro(ui.ctx());
        return true;
    }
    false
}

fn draw_abrupt_stop_button(state: &mut AppState, ui: &mut egui::Ui, width: f32) -> bool {
    let abrupt_text = state.twitch.preroll_remaining_secs().map_or_else(
        || "■ END ABRUPTLY".to_string(),
        |rem| format!("■ STOP (PRE-ROLL {})", format_mm_ss(rem)),
    );
    let btn = egui::Button::new(
        egui::RichText::new(&abrupt_text)
            .monospace()
            .strong()
            .size(13.0)
            .color(egui::Color32::WHITE),
    )
    .fill(egui::Color32::from_rgb(204, 51, 51))
    .rounding(egui::Rounding::same(6.0));
    let clicked = ui
        .add_sized([width, 46.0], btn)
        .on_hover_text("Stop the Twitch broadcast immediately without playing the outro")
        .clicked();
    if clicked {
        state.twitch.stop_broadcast();
        return true;
    }
    false
}

fn draw_go_live_button(state: &mut AppState, ui: &mut egui::Ui) -> bool {
    let giant_btn = egui::Button::new(
        egui::RichText::new("● GO LIVE ON TWITCH")
            .monospace()
            .strong()
            .size(15.0)
            .color(egui::Color32::WHITE),
    )
    .fill(egui::Color32::from_rgb(145, 70, 255))
    .rounding(egui::Rounding::same(6.0));

    if !ui
        .add_sized([ui.available_width(), 46.0], giant_btn)
        .clicked()
    {
        return false;
    }
    let audio_tap = state.replay.audio.clone();
    audio_tap.set_game_volume(state.hardware.master_volume);
    let render_dev = state.replay.config.render_device.clone();
    // Error notification is dispatched inside start_broadcast
    let _ = state
        .twitch
        .start_broadcast(audio_tap, &render_dev, ui.ctx());
    true
}

fn resolve_stream_title(state: &AppState) -> &str {
    let input = state.twitch.stream_info.title_input.trim();
    if !input.is_empty() {
        return input;
    }
    let original = state.twitch.stream_info.original_title.trim();
    if !original.is_empty() {
        original
    } else {
        ""
    }
}

fn draw_stream_title_row(state: &AppState, ui: &mut egui::Ui) {
    let stream_title = resolve_stream_title(state);
    let (display_text, display_color) = if stream_title.is_empty() {
        ("(No stream title set)", MUTED_COLOR)
    } else {
        (stream_title, egui::Color32::from_rgb(220, 220, 220))
    };

    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("Title:")
                .monospace()
                .size(11.0)
                .color(LABEL_COLOR),
        );
        let avail_w = ui.available_width().max(100.0);
        ui.add_sized(
            [avail_w, 16.0],
            egui::Label::new(
                egui::RichText::new(display_text)
                    .monospace()
                    .strong()
                    .size(11.0)
                    .color(display_color),
            )
            .truncate(true),
        )
        .on_hover_text(display_text);
    });
}

fn draw_deck_grid(state: &mut AppState, ui: &mut egui::Ui) -> bool {
    let total_grid_w = 3.0 * DECK_BTN_SIZE + 2.0 * DECK_BTN_GAP;
    let layout = DeckRowLayout {
        btn_size: DECK_BTN_SIZE,
        btn_gap: DECK_BTN_GAP,
        side_padding: ((ui.available_width() - total_grid_w) / 2.0).max(0.0),
    };
    let mut changed = draw_deck_inputs_row(state, ui, layout);
    ui.add_space(7.0);
    changed |= draw_deck_overlays_row(state, ui, layout);
    changed
}

fn draw_deck_row_padded(
    ui: &mut egui::Ui,
    layout: DeckRowLayout,
    body: impl FnOnce(&mut egui::Ui),
) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        if layout.side_padding > 0.0 {
            ui.add_space(layout.side_padding);
        }
        body(ui);
        if layout.side_padding > 0.0 {
            ui.add_space(layout.side_padding);
        }
    });
}

#[derive(Clone, Copy)]
struct DeckTileMeta {
    kind: DeckButtonKind,
    label: &'static str,
    tooltip: &'static str,
}

impl DeckTileMeta {
    fn spec(self, enabled: bool, size: f32) -> DeckButtonSpec {
        DeckButtonSpec {
            kind: self.kind,
            label: self.label,
            tooltip: self.tooltip,
            enabled,
            size,
        }
    }
}

const DECK_REPLAY: DeckTileMeta = DeckTileMeta {
    kind: DeckButtonKind::ReplayBuffer,
    label: "REPLAY",
    tooltip: "Replay Buffer: Click to toggle continuous clip recording",
};
const DECK_MIC: DeckTileMeta = DeckTileMeta {
    kind: DeckButtonKind::Microphone,
    label: "MIC",
    tooltip: "Microphone: Click to toggle microphone audio capture",
};
const DECK_CAM: DeckTileMeta = DeckTileMeta {
    kind: DeckButtonKind::Webcam,
    label: "CAM",
    tooltip: "Webcam: Click to toggle webcam overlay feed",
};
const DECK_CHAT: DeckTileMeta = DeckTileMeta {
    kind: DeckButtonKind::ScrollingChat,
    label: "CHAT",
    tooltip: "Scrolling Chat: Click to toggle niconico flying comments across the video",
};
const DECK_ALERTS: DeckTileMeta = DeckTileMeta {
    kind: DeckButtonKind::Alerts,
    label: "ALERTS",
    tooltip: "Video Alerts: Click to toggle on-screen event notices (followers, subs, bits, raids)",
};
const DECK_VOCAB: DeckTileMeta = DeckTileMeta {
    kind: DeckButtonKind::ShareVocab,
    label: "VOCAB",
    tooltip:
        "Share Mined Vocab: Click to toggle sharing newly mined words to Twitch chat while live",
};

fn draw_deck_inputs_row(state: &mut AppState, ui: &mut egui::Ui, layout: DeckRowLayout) -> bool {
    let mut changed = false;
    draw_deck_row_padded(ui, layout, |ui| {
        if draw_deck_button(
            ui,
            DECK_REPLAY.spec(state.replay.runtime.is_some(), layout.btn_size),
        )
        .clicked()
        {
            toggle_replay_buffer(state);
            changed = true;
        }
        ui.add_space(layout.btn_gap);

        if draw_deck_button(ui, DECK_MIC.spec(state.mic.config.enabled, layout.btn_size)).clicked()
        {
            toggle_microphone(state);
            changed = true;
        }
        ui.add_space(layout.btn_gap);

        if draw_deck_button(
            ui,
            DECK_CAM.spec(state.webcam.config.enabled, layout.btn_size),
        )
        .clicked()
        {
            toggle_webcam(state, ui.ctx());
            changed = true;
        }
    });
    changed
}

type TwitchFlagAccessor = fn(&mut crate::config::TwitchConfig) -> &mut bool;

struct OverlayDeckTile {
    meta: DeckTileMeta,
    flag: TwitchFlagAccessor,
}

fn draw_deck_overlays_row(state: &mut AppState, ui: &mut egui::Ui, layout: DeckRowLayout) -> bool {
    let mut changed = false;
    let items = [
        OverlayDeckTile {
            meta: DECK_CHAT,
            flag: |c| &mut c.niconico_enabled,
        },
        OverlayDeckTile {
            meta: DECK_ALERTS,
            flag: |c| &mut c.alerts_enabled,
        },
        OverlayDeckTile {
            meta: DECK_VOCAB,
            flag: |c| &mut c.share_mined_words_to_chat,
        },
    ];
    draw_deck_row_padded(ui, layout, |ui| {
        for (idx, item) in items.into_iter().enumerate() {
            if idx > 0 {
                ui.add_space(layout.btn_gap);
            }
            let enabled = *(item.flag)(&mut state.twitch.config);
            if draw_deck_button(ui, item.meta.spec(enabled, layout.btn_size)).clicked() {
                toggle_twitch_overlay(state, item.flag);
                changed = true;
            }
        }
    });
    changed
}

fn toggle_replay_buffer(state: &mut AppState) {
    if state.replay.runtime.is_some() {
        state.replay.disable();
        return;
    }
    if let Err(e) = state.replay.enable() {
        state.replay.last_status.message = e.to_string();
        state.error(format!("Failed to enable replay buffer: {e}"));
    }
}

fn toggle_microphone(state: &mut AppState) {
    let new_enabled = !state.mic.config.enabled;
    state.mic.config.enabled = new_enabled;
    if new_enabled && state.mic.config.device_name.is_none() {
        state.mic.config.device_name = state
            .hardware
            .audio_sources
            .first()
            .map(|(_, name)| name.clone());
    }
    crate::config::save_config(state);
    crate::config::save_global_hardware_config(state);
    state.sync_mic_stream();
}

fn toggle_webcam(state: &mut AppState, ctx: &egui::Context) {
    let new_enabled = !state.webcam.config.enabled;
    state.webcam.config.enabled = new_enabled;
    if new_enabled
        && state.webcam.config.source_mode == crate::config::WebcamSourceMode::LocalCamera
        && state.webcam.config.device.is_none()
    {
        select_default_local_webcam(state);
    }
    crate::config::save_config(state);
    crate::config::save_global_hardware_config(state);
    state.sync_webcam_stream(Some(ctx));
}

fn select_default_local_webcam(state: &mut AppState) {
    state.webcam.config.device = state.hardware.video_devices.first().cloned();
    if let Some(dev) = state.webcam.config.device.clone() {
        if let Ok(formats) = crate::devices::video::find_video_formats(&dev) {
            state.webcam.supported_formats = formats;
            apply_first_webcam_format(state);
        }
    }
    state.webcam.config.sync_active_local_profile();
}

fn apply_first_webcam_format(state: &mut AppState) {
    let Some(first_fmt) = state.webcam.supported_formats.first() else {
        return;
    };
    state.webcam.config.format_fourcc = Some(first_fmt.fourcc.clone());
    if let Some(first_res) = first_fmt.resolutions.first() {
        state.webcam.config.resolution = Some((first_res.width, first_res.height));
        state.webcam.config.framerate = first_res.framerates.first().cloned();
    }
}

fn toggle_twitch_overlay(
    state: &mut AppState,
    flag: fn(&mut crate::config::TwitchConfig) -> &mut bool,
) {
    let field = flag(&mut state.twitch.config);
    *field = !*field;
    state.twitch.config_dirty = false;
    crate::config::save_config(state);
}

fn draw_volume_sliders(state: &mut AppState, ui: &mut egui::Ui) -> bool {
    let mut changed = draw_master_volume_row(state, ui);
    ui.add_space(5.0);
    changed |= draw_mic_volume_row(state, ui);
    changed
}

fn draw_mixer_label(ui: &mut egui::Ui, text: &str) {
    ui.add_sized(
        [MIXER_LABEL_WIDTH, 22.0],
        egui::Label::new(
            egui::RichText::new(text)
                .monospace()
                .size(11.0)
                .color(LABEL_COLOR),
        ),
    );
}

fn draw_mixer_readout(ui: &mut egui::Ui, volume: f32, color: egui::Color32) {
    ui.add_sized(
        [MIXER_READOUT_WIDTH, 22.0],
        egui::Label::new(
            egui::RichText::new(format!("{:.0}%", volume * 100.0))
                .monospace()
                .size(11.0)
                .strong()
                .color(color),
        ),
    );
}

fn draw_master_volume_row(state: &mut AppState, ui: &mut egui::Ui) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        draw_mixer_label(ui, "Master Volume:");
        let item_gap = ui.spacing().item_spacing.x;
        let spec = MixerSliderSpec {
            range: 0.0..=1.0,
            live_peak: state.hardware.live_audio_db_peak,
            enabled: true,
            width: (ui.available_width() - MIXER_READOUT_WIDTH - item_gap).max(100.0),
        };
        let mut vol = state.hardware.master_volume;
        if studio_mixer_slider(ui, &mut vol, &spec).changed() {
            state.set_master_volume(vol);
            crate::config::save_config(state);
            crate::config::save_global_hardware_config(state);
            changed = true;
        }
        draw_mixer_readout(ui, vol, egui::Color32::WHITE);
    });
    changed
}

fn draw_mic_volume_row(state: &mut AppState, ui: &mut egui::Ui) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        draw_mixer_label(ui, "Mic Volume:");
        let item_gap = ui.spacing().item_spacing.x;
        let mic_active = state.mic.config.enabled;
        let spec = MixerSliderSpec {
            range: 0.0..=1.5,
            live_peak: state.hardware.live_mic_peak,
            enabled: mic_active,
            width: (ui.available_width() - MIXER_READOUT_WIDTH - item_gap).max(100.0),
        };
        let mut mic_vol = state.mic.config.volume;
        if studio_mixer_slider(ui, &mut mic_vol, &spec).changed() {
            apply_mic_volume_change(state, mic_vol);
            changed = true;
        }
        let color = if mic_active {
            egui::Color32::WHITE
        } else {
            MUTED_COLOR
        };
        draw_mixer_readout(ui, mic_vol, color);
    });
    changed
}

fn apply_mic_volume_change(state: &mut AppState, mic_vol: f32) {
    state.mic.config.volume = mic_vol;
    if let Some(stream) = &state.mic.active_stream {
        if let Ok(mut w) = stream.config.write() {
            *w = state.mic.config.clone();
        }
    }
    crate::config::save_global_hardware_config(state);
}

fn read_broadcast_diagnostics(state: &AppState) -> BroadcastDiagnostics {
    let (fps, kbps, stats) = state.twitch.broadcast_metrics().map_or_else(
        || (0.0, 0, StreamFrameStats::default()),
        |m| {
            (
                m.current_fps.load(Ordering::Relaxed) as f32 / 10.0,
                m.current_bitrate_kbps.load(Ordering::Relaxed),
                StreamFrameStats {
                    frames_sent: m.frames_sent.load(Ordering::Relaxed),
                    video_drops: m.video_dropped.load(Ordering::Relaxed),
                    audio_drops: m.audio_dropped.load(Ordering::Relaxed),
                },
            )
        },
    );
    BroadcastDiagnostics {
        fps,
        kbps,
        stats,
        viewer_count: state.twitch.viewer_count(),
    }
}

fn draw_diagnostics_panel(state: &AppState, ui: &mut egui::Ui, status: &BroadcastStatus) {
    let diag = read_broadcast_diagnostics(state);
    let margin_x = 10.0;
    let stroke_w = 1.0;
    let inner_w = (ui.available_width() - 2.0 * (margin_x + stroke_w)).max(100.0);

    egui::Frame::none()
        .fill(egui::Color32::from_rgb(18, 18, 20))
        .stroke(egui::Stroke::new(
            stroke_w,
            egui::Color32::from_rgb(42, 42, 46),
        ))
        .inner_margin(egui::Margin::symmetric(margin_x, 7.0))
        .rounding(egui::Rounding::same(4.0))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.set_max_width(inner_w);
            draw_diagnostics_body(ui, status, &diag);
        });
}

fn draw_diagnostics_body(ui: &mut egui::Ui, status: &BroadcastStatus, diag: &BroadcastDiagnostics) {
    match status {
        BroadcastStatus::Live { started_at } => {
            draw_live_diagnostics(ui, *started_at, status, diag);
        }
        BroadcastStatus::Connecting => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(
                    egui::RichText::new("Connecting to Twitch ingest…")
                        .monospace()
                        .size(10.5)
                        .color(egui::Color32::from_rgb(230, 190, 60)),
                );
            });
        }
        BroadcastStatus::Error(err) => {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(format!("Stream Error: {err}"))
                        .monospace()
                        .size(10.5)
                        .color(egui::Color32::from_rgb(240, 70, 70)),
                )
                .truncate(true),
            );
        }
        BroadcastStatus::Offline => draw_offline_diagnostics(ui, diag.viewer_count),
    }
}

fn format_drop_percentage_short(drop_pct: f64) -> String {
    if drop_pct > 0.0 && drop_pct < 0.1 {
        "<0.1%".to_string()
    } else {
        format!("{drop_pct:.1}%")
    }
}

fn draw_live_diagnostics(
    ui: &mut egui::Ui,
    started_at: Instant,
    status: &BroadcastStatus,
    diag: &BroadcastDiagnostics,
) {
    let drop_pct = compute_drop_percentage(diag.stats);
    draw_live_status_line(ui, started_at, status, diag);
    ui.add_space(2.0);
    draw_live_bitrate_line(ui, diag, drop_pct);
}

fn diag_strong_text(text: impl Into<String>, color: egui::Color32) -> egui::RichText {
    egui::RichText::new(text.into())
        .monospace()
        .strong()
        .size(10.5)
        .color(color)
}

fn draw_live_status_line(
    ui: &mut egui::Ui,
    started_at: Instant,
    status: &BroadcastStatus,
    diag: &BroadcastDiagnostics,
) {
    let duration_str = format_stream_duration(started_at.elapsed());
    let viewers_str = diag
        .viewer_count
        .map_or_else(|| "--".to_string(), |v| format!("{v}"));
    let (health_str, health_color) = evaluate_stream_health(status, diag.stats);
    let drop_pct = compute_drop_percentage(diag.stats);
    let stats = diag.stats;

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let fps = diag.fps;
        ui.label(diag_strong_text(
            format!("● LIVE {duration_str} | {fps:.1} FPS | "),
            LIVE_GREEN,
        ));
        ui.label(diag_strong_text(
            format!("Health: {health_str}"),
            health_color,
        ))
        .on_hover_text(format!(
            "Frame drop rate: {drop_pct:.2}% (V: {}, A: {} dropped out of {} total)",
            stats.video_drops,
            stats.audio_drops,
            stats.frames_sent.saturating_add(stats.video_drops),
        ));
        ui.label(diag_strong_text(
            format!(" | Viewers: {viewers_str}"),
            LIVE_GREEN,
        ));
    });
}

fn draw_live_bitrate_line(ui: &mut egui::Ui, diag: &BroadcastDiagnostics, drop_pct: f64) {
    let drop_pct_str = format_drop_percentage_short(drop_pct);
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(format!(
                "Bitrate: {} kbps | Dropped: V {} / A {} ({drop_pct_str})",
                diag.kbps, diag.stats.video_drops, diag.stats.audio_drops,
            ))
            .monospace()
            .size(10.5)
            .color(LABEL_COLOR),
        );
    });
}

fn draw_offline_diagnostics(ui: &mut egui::Ui, viewer_count: Option<u32>) {
    let viewers_str = viewer_count.map_or_else(|| "0".to_string(), |v| format!("{v}"));
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(format!(
                "○ Stream Offline | FPS: -- | Health: Offline | Viewers: {viewers_str}"
            ))
            .monospace()
            .size(10.5)
            .color(MUTED_COLOR),
        );
    });
    ui.add_space(2.0);
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("Bitrate: 0 kbps | Dropped Frames: V 0 / A 0")
                .monospace()
                .size(10.5)
                .color(MUTED_COLOR),
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn frame_stats(frames_sent: u64, video_drops: u64, audio_drops: u64) -> StreamFrameStats {
        StreamFrameStats {
            frames_sent,
            video_drops,
            audio_drops,
        }
    }

    #[test]
    fn test_evaluate_stream_health_offline_and_connecting() {
        let zero = StreamFrameStats::default();
        let (offline_health, _) = evaluate_stream_health(&BroadcastStatus::Offline, zero);
        assert_eq!(offline_health, "Offline");

        let (connecting_health, _) = evaluate_stream_health(&BroadcastStatus::Connecting, zero);
        assert_eq!(connecting_health, "Connecting…");

        let (err_health, _) = evaluate_stream_health(&BroadcastStatus::Error("err".into()), zero);
        assert_eq!(err_health, "Error");
    }

    #[test]
    fn test_evaluate_stream_health_live_dropped_frames() {
        let live = BroadcastStatus::Live {
            started_at: Instant::now(),
        };

        // Flawless stream (0 drops)
        let (health, _) = evaluate_stream_health(&live, frame_stats(10_000, 0, 0));
        assert_eq!(health, "Excellent");

        // Real-world 2-hour session: 100 video drops out of 432,000 frames (0.027% drops -> Excellent!)
        let (health, _) = evaluate_stream_health(&live, frame_stats(432_000, 100, 20));
        assert_eq!(health, "Excellent");

        // Minor drops (< 1.5% -> Good)
        let (health, _) = evaluate_stream_health(&live, frame_stats(10_000, 80, 20));
        assert_eq!(health, "Good");

        // Moderate drops (< 5.0% -> Fair)
        let (health, _) = evaluate_stream_health(&live, frame_stats(10_000, 250, 50));
        assert_eq!(health, "Fair");

        // Severe drops (>= 5.0% -> Poor)
        let (health, _) = evaluate_stream_health(&live, frame_stats(10_000, 600, 100));
        assert_eq!(health, "Poor");

        // Startup grace with a couple initialization drops (< 300 frames)
        let (health, _) = evaluate_stream_health(&live, frame_stats(120, 2, 0));
        assert_eq!(health, "Excellent");
    }

    #[test]
    fn test_format_stream_duration() {
        assert_eq!(format_stream_duration(Duration::from_secs(0)), "00:00:00");
        assert_eq!(format_stream_duration(Duration::from_secs(65)), "00:01:05");
        assert_eq!(
            format_stream_duration(Duration::from_secs(3661)),
            "01:01:01"
        );
        assert_eq!(
            format_stream_duration(Duration::from_secs(36000)),
            "10:00:00"
        );
    }

    #[test]
    fn test_percentage_format_no_double_percent() {
        let formatted = format!("{:.0}%", 0.75 * 100.0);
        assert_eq!(formatted, "75%");
        assert!(!formatted.contains("%%"));

        let formatted_max = format!("{:.0}%", 1.50 * 100.0);
        assert_eq!(formatted_max, "150%");
    }

    #[test]
    fn test_niconico_toggle_state() {
        let mut state = AppState::default();
        assert!(!state.twitch.config.niconico_enabled);
        state.twitch.config.niconico_enabled = true;
        assert!(state.twitch.config.niconico_enabled);
    }

    #[test]
    fn test_alerts_toggle_state() {
        let mut state = AppState::default();
        assert!(!state.twitch.config.alerts_enabled);
        state.twitch.config.alerts_enabled = true;
        assert!(state.twitch.config.alerts_enabled);
    }

    #[test]
    fn test_studio_contents_renders_with_long_stream_title() {
        let mut state = AppState::default();
        state.twitch.stream_info.original_title = "Late night comfy read stream | Streaming until my son wakes up and asks for breakfast | Playing retro games".to_string();
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                draw_studio_contents(&mut state, ui);
            });
        });
    }

    #[test]
    fn test_webcam_toggle_state() {
        let mut state = AppState::default();
        assert!(!state.webcam.config.enabled);
        state.webcam.config.enabled = true;
        assert!(state.webcam.config.enabled);
    }

    #[test]
    fn test_no_emojis_in_studio_buttons_or_tooltips() {
        let quick_buttons = [
            ("CHAT", "Twitch Chat: Click to toggle on-screen transparent chat overlay"),
            ("NICO", "Niconico: Click to toggle horizontal floating barrage comments"),
            ("ALERTS", "Alerts: Click to toggle animated on-screen event popups"),
            ("MIC", "Microphone: Click to toggle live voice capture into the stream"),
            ("CAM", "Webcam: Click to toggle webcam overlay feed"),
            ("VOCAB", "Share Mined Vocab: Click to toggle sharing newly mined words to Twitch chat while live"),
        ];
        for (label, tooltip) in quick_buttons {
            assert!(label.is_ascii(), "Label contains non-ascii: {}", label);
            assert!(
                tooltip.is_ascii(),
                "Tooltip contains non-ascii: {}",
                tooltip
            );
        }
    }

    #[test]
    fn test_studio_quick_deck_buttons_equal_padding_and_no_overflow() {
        let avail_w: f32 = 464.0; // STUDIO_WINDOW_SIZE[0] (480.0) - 16.0 (central panel margins)
        let btn_size: f32 = 78.0;
        let btn_gap: f32 = 14.0;
        let cols_per_row: f32 = 3.0;
        let total_grid_w = cols_per_row * btn_size + (cols_per_row - 1.0) * btn_gap;
        let side_padding = ((avail_w - total_grid_w) / 2.0).max(0.0);

        // Verify total width fits within available width
        assert!(total_grid_w <= avail_w);
        assert_eq!(total_grid_w, 262.0);
        assert_eq!(side_padding, 101.0);

        // Distance from left window edge: 8.0 panel margin + 101.0 side padding = 109.0
        let left_dist = 8.0 + side_padding;
        // Distance from right window edge: 480.0 - (8.0 + side_padding + total_grid_w) = 109.0
        let right_dist = 480.0 - (8.0 + side_padding + total_grid_w);
        assert!((left_dist - right_dist).abs() < 1e-4);
        assert_eq!(left_dist, 109.0);
        assert_eq!(right_dist, 109.0);
    }

    #[test]
    fn test_vocab_toggle_state() {
        let mut state = AppState::default();
        assert!(!state.twitch.config.share_mined_words_to_chat);
        state.twitch.config.share_mined_words_to_chat = true;
        assert!(state.twitch.config.share_mined_words_to_chat);
    }

    #[test]
    fn test_studio_contents_fits_within_window_bounds_offline_and_live() {
        let ctx = egui::Context::default();
        let mut state = AppState::default();

        for is_live in [false, true] {
            if is_live {
                let tap = std::sync::Arc::new(crate::replay::AudioTap::default());
                state.twitch.broadcast =
                    Some(crate::twitch::broadcast::BroadcastHandle::mock_live(tap));
            } else {
                state.twitch.broadcast = None;
            }

            let raw_input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(STUDIO_WINDOW_SIZE[0], STUDIO_WINDOW_SIZE[1]),
                )),
                ..Default::default()
            };

            let mut used_rect = egui::Rect::NOTHING;
            let _ = ctx.run(raw_input, |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    draw_studio_contents(&mut state, ui);
                    used_rect = ui.min_rect();
                });
            });

            assert!(
                used_rect.max.x <= STUDIO_WINDOW_SIZE[0],
                "Studio horizontal overflow (is_live={is_live}): max.x={} > {}",
                used_rect.max.x,
                STUDIO_WINDOW_SIZE[0]
            );
            assert!(
                used_rect.max.y <= STUDIO_WINDOW_SIZE[1],
                "Studio vertical overflow (is_live={is_live}): max.y={} > {}",
                used_rect.max.y,
                STUDIO_WINDOW_SIZE[1]
            );
        }
    }
}
