//! Twitch chat overlay: a full-height strip on the right edge of the video window,
//! drawn above everything else (like the Debug window).

use crate::app::AppState;
use crate::twitch::{
    emotes::Fragment, ChatMessage, ConnectionStatus, MessageKind, StreamStatus, TwitchState,
};
use eframe::egui;
use eframe::epaint::{text::LayoutJob, TextShape};
use std::sync::Arc;
use std::time::Instant;

const HEADER_H: f32 = 24.0;
const FOOTER_H: f32 = 32.0;
const MIN_WIDTH: f32 = 160.0;
/// Invisible glyph used to reserve space for an emote inside a text galley.
const EMOTE_PLACEHOLDER: char = 'M';

struct MessageLayoutSpec {
    font_id: egui::FontId,
    line_height: f32,
    emote_size: f32,
    placeholder_width: f32,
    wrap_width: f32,
}

impl MessageLayoutSpec {
    fn from_ui(ui: &egui::Ui, font_size: f32, inner: egui::Rect) -> Self {
        let clamped_font = font_size.clamp(8.0, 40.0);
        let font_id = egui::FontId::proportional(clamped_font);
        let line_height = (clamped_font * 1.45).round();
        let placeholder_width = ui.fonts(|f| f.glyph_width(&font_id, EMOTE_PLACEHOLDER));
        Self {
            font_id,
            line_height,
            emote_size: line_height,
            placeholder_width,
            wrap_width: inner.width(),
        }
    }
}

struct MessageJobBuilder {
    job: LayoutJob,
    sections: Vec<Option<String>>,
    base: egui::TextFormat,
}

impl MessageJobBuilder {
    fn new(spec: &MessageLayoutSpec) -> Self {
        let mut job = LayoutJob::default();
        job.wrap.max_width = spec.wrap_width;
        let base = egui::TextFormat {
            font_id: spec.font_id.clone(),
            line_height: Some(spec.line_height),
            color: egui::Color32::from_gray(225),
            valign: egui::Align::Center,
            ..Default::default()
        };
        Self {
            job,
            sections: Vec::new(),
            base,
        }
    }

    fn push(&mut self, text: &str, format: egui::TextFormat, emote: Option<String>) {
        self.job.append(text, 0.0, format);
        self.sections.push(emote);
    }

    fn append_sender(&mut self, msg: &ChatMessage, name_color: egui::Color32) {
        let name_format = egui::TextFormat {
            color: name_color,
            ..self.base.clone()
        };
        match msg.kind {
            MessageKind::System => {}
            MessageKind::Action => {
                self.push(&format!("{} ", msg.display_name), name_format, None);
            }
            MessageKind::Chat => {
                self.push(&msg.display_name, name_format, None);
                self.push(": ", self.base.clone(), None);
            }
        }
    }

    fn append_fragments(
        &mut self,
        msg: &ChatMessage,
        text_format: &egui::TextFormat,
        spec: &MessageLayoutSpec,
    ) {
        let placeholder = EMOTE_PLACEHOLDER.to_string();
        let emote_spacing = (spec.emote_size - spec.placeholder_width).max(0.0);
        for fragment in &msg.fragments {
            match fragment {
                Fragment::Text(text) => self.push(text, text_format.clone(), None),
                Fragment::Emote { id, .. } => {
                    let format = egui::TextFormat {
                        color: egui::Color32::TRANSPARENT,
                        extra_letter_spacing: emote_spacing,
                        ..self.base.clone()
                    };
                    self.push(&placeholder, format, Some(id.clone()));
                }
            }
        }
    }

    fn finish(self, ui: &egui::Ui) -> (Arc<egui::Galley>, Vec<Option<String>>) {
        let galley = ui.fonts(|f| f.layout_job(self.job));
        (galley, self.sections)
    }
}

struct RenderedMessage {
    galley: Arc<egui::Galley>,
    emote_sections: Vec<Option<String>>,
    origin: egui::Pos2,
    alpha: f32,
    emote_size: f32,
}

fn update_overlay_visibility(tw: &mut TwitchState, ctx: &egui::Context) -> bool {
    if tw.is_roll_active() {
        tw.overlay_rect = None;
        return false;
    }
    if tw.config.chat_overlay_enabled && toggle_pressed(ctx) {
        tw.overlay_hidden = !tw.overlay_hidden;
        if !tw.overlay_hidden {
            tw.focus_input_requested = true;
        }
    }
    if !tw.config.chat_overlay_enabled || tw.overlay_hidden {
        tw.overlay_rect = None;
        return false;
    }
    true
}

fn compute_overlay_rect(screen: egui::Rect, width_pct: f32) -> egui::Rect {
    let width = (screen.width() * width_pct.clamp(0.1, 0.5))
        .max(MIN_WIDTH)
        .min(screen.width());
    egui::Rect::from_min_max(egui::pos2(screen.max.x - width, screen.min.y), screen.max)
}

/// Called for the root video viewport after the video player.
pub fn draw(state: &mut AppState, ctx: &egui::Context) {
    if ctx.viewport_id() != egui::ViewportId::ROOT {
        return;
    }
    let tw = &mut state.twitch;
    if !update_overlay_visibility(tw, ctx) {
        return;
    }

    let rect = compute_overlay_rect(ctx.screen_rect(), tw.config.overlay_width_pct);
    tw.overlay_rect = Some(rect);
    let now = Instant::now();

    // `Order::Debug` is painted after the `Tooltip` layer where the replay buffer
    // captures overlays, so chat is never recorded in replays (even with
    // "capture overlays" enabled) while still sitting above everything on screen.
    egui::Area::new(egui::Id::new("twitch-chat-overlay"))
        .order(egui::Order::Debug)
        .fixed_pos(rect.min)
        .constrain(false)
        .movable(false)
        .show(ctx, |ui| {
            ui.set_min_size(rect.size());
            ui.set_max_size(rect.size());
            draw_contents(ui, tw, rect, now);
        });

    if let Some(after) = tw.next_fade_repaint(now) {
        ctx.request_repaint_after(after);
    }
}

/// `T` (no modifiers, window focused, not typing), same rules as the Debug `D` key.
fn toggle_pressed(ctx: &egui::Context) -> bool {
    !ctx.wants_keyboard_input()
        && ctx.input(|i| i.focused)
        && ctx.input_mut(|i| {
            let pressed = i.events.iter().any(|event| {
                matches!(
                    event,
                    egui::Event::Key {
                        key: egui::Key::T,
                        pressed: true,
                        repeat: false,
                        modifiers,
                        ..
                    } if modifiers.is_none()
                )
            });
            pressed && i.consume_key(egui::Modifiers::NONE, egui::Key::T)
        })
}

fn draw_contents(ui: &mut egui::Ui, tw: &mut TwitchState, rect: egui::Rect, now: Instant) {
    let painter = ui.painter_at(rect);
    let bg_alpha = (tw.config.overlay_opacity.clamp(0.0, 1.0) * 255.0) as u8;
    painter.rect_filled(rect, 0.0, egui::Color32::from_black_alpha(bg_alpha));
    painter.vline(
        rect.left() + 0.5,
        rect.y_range(),
        egui::Stroke::new(1.0_f32, egui::Color32::from_white_alpha(28)),
    );

    let header = egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), HEADER_H));
    let footer =
        egui::Rect::from_min_max(egui::pos2(rect.left(), rect.bottom() - FOOTER_H), rect.max);
    let body = egui::Rect::from_min_max(
        egui::pos2(rect.left(), header.bottom()),
        egui::pos2(rect.right(), footer.top()),
    );

    draw_header(ui, tw, header);
    draw_messages(ui, tw, body, now);
    draw_footer(ui, tw, footer);
}

fn draw_header_title(painter: &egui::Painter, tw: &TwitchState, header: egui::Rect) {
    let chat_state = match &tw.status {
        ConnectionStatus::Connected { .. } => None,
        ConnectionStatus::Connecting => Some("connecting…"),
        ConnectionStatus::Reconnecting { .. } => Some("reconnecting…"),
        ConnectionStatus::Disabled => Some("disconnected"),
    };
    let title = if tw.config.channel.is_empty() {
        "Twitch chat".to_string()
    } else {
        format!("#{}", tw.config.channel)
    };
    let title_rect = painter.text(
        egui::pos2(header.left() + 8.0, header.center().y),
        egui::Align2::LEFT_CENTER,
        title,
        egui::FontId::monospace(12.0),
        egui::Color32::from_gray(225),
    );
    if let Some(state) = chat_state {
        painter.text(
            egui::pos2(title_rect.right() + 6.0, header.center().y),
            egui::Align2::LEFT_CENTER,
            state,
            egui::FontId::monospace(10.0),
            egui::Color32::from_gray(130),
        );
    }
}

fn draw_header_live_badge(
    painter: &egui::Painter,
    status: &StreamStatus,
    header: egui::Rect,
    close_left: f32,
) {
    let (dot, live_text) = match status {
        StreamStatus::Live { .. } => (egui::Color32::from_rgb(80, 200, 120), "LIVE"),
        StreamStatus::Offline => (egui::Color32::from_rgb(220, 70, 70), "offline"),
        StreamStatus::Unknown(_) => (egui::Color32::from_gray(110), "unknown"),
    };
    let text_color = if matches!(status, StreamStatus::Unknown(_)) {
        egui::Color32::from_gray(140)
    } else {
        dot
    };
    let live_rect = painter.text(
        egui::pos2(close_left - 6.0, header.center().y),
        egui::Align2::RIGHT_CENTER,
        live_text,
        egui::FontId::monospace(10.0),
        text_color,
    );
    painter.circle_filled(
        egui::pos2(live_rect.left() - 7.0, header.center().y),
        4.0,
        dot,
    );
}

fn draw_header_close_button(
    ui: &mut egui::Ui,
    painter: &egui::Painter,
    tw: &mut TwitchState,
    close_rect: egui::Rect,
) {
    // No hover tooltip: tooltips render beneath the chat's Debug layer.
    let close = ui.interact(
        close_rect,
        ui.id().with("twitch-chat-hide"),
        egui::Sense::click(),
    );
    let color = if close.hovered() {
        egui::Color32::WHITE
    } else {
        egui::Color32::from_gray(160)
    };
    painter.text(
        close_rect.center(),
        egui::Align2::CENTER_CENTER,
        "×",
        egui::FontId::proportional(16.0),
        color,
    );
    if close.clicked() {
        tw.overlay_hidden = true;
    }
}

fn draw_header(ui: &mut egui::Ui, tw: &mut TwitchState, header: egui::Rect) {
    let painter = ui.painter_at(header);
    painter.rect_filled(header, 0.0, egui::Color32::from_black_alpha(90));
    painter.hline(
        header.x_range(),
        header.bottom() - 0.5,
        egui::Stroke::new(1.0_f32, egui::Color32::from_white_alpha(20)),
    );

    draw_header_title(&painter, tw, header);
    let close_rect = egui::Rect::from_center_size(
        egui::pos2(header.right() - 13.0, header.center().y),
        egui::vec2(18.0, 18.0),
    );
    draw_header_live_badge(&painter, &tw.stream_status, header, close_rect.left());
    draw_header_close_button(ui, &painter, tw, close_rect);
}

fn draw_empty_chat_hint(painter: &egui::Painter, inner: egui::Rect, channel: &str) {
    let hint = if channel.is_empty() {
        "Set your channel in\nControls → Twitch".to_string()
    } else {
        format!("Waiting for messages in #{channel}…")
    };
    painter.text(
        inner.center_bottom() - egui::vec2(0.0, 4.0),
        egui::Align2::CENTER_BOTTOM,
        hint,
        egui::FontId::proportional(12.0),
        egui::Color32::from_gray(120),
    );
}

fn paint_emote_glyph(
    painter: &egui::Painter,
    tw: &TwitchState,
    rendered: &RenderedMessage,
    slot: (egui::Rect, &str),
) -> Option<String> {
    let (emote_rect, id) = slot;
    let Some(tex) = tw.emotes.texture(id) else {
        return Some(id.to_string());
    };
    let size = tex.size_vec2();
    let emote_size = rendered.emote_size;
    // Keep aspect ratio inside the square slot.
    let scale = (emote_size / size.x.max(1.0)).min(emote_size / size.y.max(1.0));
    let draw = egui::Rect::from_center_size(emote_rect.center(), size * scale);
    painter.image(
        tex.id(),
        draw,
        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
        egui::Color32::WHITE.gamma_multiply(rendered.alpha),
    );
    None
}

fn paint_message_emotes(
    painter: &egui::Painter,
    tw: &TwitchState,
    rendered: &RenderedMessage,
) -> Vec<String> {
    rendered
        .galley
        .rows
        .iter()
        .flat_map(|row| {
            let row_center_y = rendered.origin.y + row.rect.center().y - rendered.emote_size / 2.0;
            row.glyphs.iter().filter_map(move |glyph| {
                let id = rendered
                    .emote_sections
                    .get(glyph.section_index as usize)?
                    .as_deref()?;
                let emote_rect = egui::Rect::from_min_size(
                    egui::pos2(rendered.origin.x + glyph.pos.x, row_center_y),
                    egui::vec2(rendered.emote_size, rendered.emote_size),
                );
                paint_emote_glyph(painter, tw, rendered, (emote_rect, id))
            })
        })
        .collect()
}

struct MessageListState {
    inner: egui::Rect,
    now: Instant,
    spec: MessageLayoutSpec,
    cursor_y: f32,
}

impl MessageListState {
    fn paint_next(
        &mut self,
        ui: &egui::Ui,
        painter: &egui::Painter,
        tw: &TwitchState,
        msg: &ChatMessage,
    ) -> Vec<String> {
        let alpha = tw.message_alpha(msg, self.now);
        let (galley, emote_sections) = layout_message(ui, msg, &self.spec);
        self.cursor_y -= galley.size().y;
        let origin = egui::pos2(self.inner.left(), self.cursor_y);
        painter.add(TextShape {
            opacity_factor: alpha,
            ..TextShape::new(origin, galley.clone(), egui::Color32::from_gray(220))
        });
        let rendered = RenderedMessage {
            galley,
            emote_sections,
            origin,
            alpha,
            emote_size: self.spec.emote_size,
        };
        self.cursor_y -= 4.0;
        paint_message_emotes(painter, tw, &rendered)
    }
}

fn draw_messages(ui: &mut egui::Ui, tw: &mut TwitchState, body: egui::Rect, now: Instant) {
    let inner = body.shrink2(egui::vec2(8.0, 6.0));
    if inner.width() <= 10.0 || inner.height() <= 10.0 {
        return;
    }
    let painter = ui.painter_at(body);
    if tw.messages.is_empty() {
        draw_empty_chat_hint(&painter, inner, &tw.config.channel);
        return;
    }

    let mut list = MessageListState {
        inner,
        now,
        spec: MessageLayoutSpec::from_ui(ui, tw.config.font_size, inner),
        cursor_y: inner.bottom(),
    };
    let mut wanted_emotes: Vec<String> = Vec::new();
    for msg in tw.messages.iter().rev() {
        if list.cursor_y <= inner.top() {
            break;
        }
        wanted_emotes.extend(list.paint_next(ui, &painter, tw, msg));
    }

    let ctx = ui.ctx().clone();
    for id in wanted_emotes {
        tw.emotes.request(&id, &ctx);
    }
}

/// Lay out a message as a single wrapped galley. Emotes are reserved as transparent
/// placeholder glyphs widened to the emote size; returns, per section, the emote id.
fn layout_message(
    ui: &egui::Ui,
    msg: &ChatMessage,
    spec: &MessageLayoutSpec,
) -> (Arc<egui::Galley>, Vec<Option<String>>) {
    let mut builder = MessageJobBuilder::new(spec);
    let name_color = readable_name_color(msg.color, &msg.login);
    let text_format = match msg.kind {
        MessageKind::System => egui::TextFormat {
            color: egui::Color32::from_gray(150),
            italics: true,
            ..builder.base.clone()
        },
        MessageKind::Action => egui::TextFormat {
            color: name_color,
            italics: true,
            ..builder.base.clone()
        },
        MessageKind::Chat => builder.base.clone(),
    };
    builder.append_sender(msg, name_color);
    builder.append_fragments(msg, &text_format, spec);
    builder.finish(ui)
}

/// Twitch user color, or a stable fallback, brightened enough to read on a dark background.
fn readable_name_color(color: Option<egui::Color32>, login: &str) -> egui::Color32 {
    const FALLBACK: [egui::Color32; 8] = [
        egui::Color32::from_rgb(255, 99, 99),
        egui::Color32::from_rgb(99, 160, 255),
        egui::Color32::from_rgb(90, 210, 120),
        egui::Color32::from_rgb(255, 170, 70),
        egui::Color32::from_rgb(200, 120, 255),
        egui::Color32::from_rgb(70, 210, 210),
        egui::Color32::from_rgb(255, 120, 200),
        egui::Color32::from_rgb(220, 210, 90),
    ];
    let c = color.unwrap_or_else(|| {
        let hash = login
            .bytes()
            .fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
        FALLBACK[hash as usize % FALLBACK.len()]
    });
    let luma = 0.2126 * c.r() as f32 + 0.7152 * c.g() as f32 + 0.0722 * c.b() as f32;
    if luma >= 110.0 {
        return c;
    }
    // Blend toward white until readable.
    let t = ((110.0 - luma) / 255.0 * 1.6).clamp(0.0, 0.75);
    let mix = |v: u8| (v as f32 + (255.0 - v as f32) * t).round() as u8;
    egui::Color32::from_rgb(mix(c.r()), mix(c.g()), mix(c.b()))
}

fn draw_footer(ui: &mut egui::Ui, tw: &mut TwitchState, footer: egui::Rect) {
    ui.painter_at(footer).hline(
        footer.x_range(),
        footer.top() + 0.5,
        egui::Stroke::new(1.0_f32, egui::Color32::from_white_alpha(20)),
    );
    let can_send = tw.can_send();
    let hint = if can_send {
        "Send a message…"
    } else if tw.token.is_none() {
        "Log in via Controls → Twitch to chat"
    } else {
        "Connecting…"
    };
    let input_rect = footer.shrink2(egui::vec2(6.0, 5.0));
    ui.allocate_ui_at_rect(input_rect, |ui| {
        let response = ui.add_enabled(
            can_send,
            egui::TextEdit::singleline(&mut tw.input)
                .id(egui::Id::new("twitch-chat-input"))
                .hint_text(hint)
                .char_limit(500)
                .desired_width(input_rect.width()),
        );
        if can_send && tw.focus_input_requested {
            response.request_focus();
        }
        tw.focus_input_requested = false;
        if response.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            response.surrender_focus();
            tw.overlay_hidden = true;
        }
        if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            tw.send_input();
            response.request_focus();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dark_name_colors_are_brightened() {
        let dark = readable_name_color(Some(egui::Color32::from_rgb(0, 0, 255)), "x");
        let luma = 0.2126 * dark.r() as f32 + 0.7152 * dark.g() as f32 + 0.0722 * dark.b() as f32;
        assert!(luma > 60.0);
        let bright = egui::Color32::from_rgb(255, 200, 0);
        assert_eq!(readable_name_color(Some(bright), "x"), bright);
        // Fallback is stable per login.
        assert_eq!(
            readable_name_color(None, "alice"),
            readable_name_color(None, "alice")
        );
    }

    #[test]
    fn toggle_key_hides_and_shows_overlay() {
        let ctx = egui::Context::default();
        let mut state = AppState::default();
        state.twitch.config.chat_overlay_enabled = true;
        let press = || {
            let mut input = egui::RawInput {
                focused: true,
                ..Default::default()
            };
            for pressed in [true, false] {
                input.events.push(egui::Event::Key {
                    key: egui::Key::T,
                    physical_key: None,
                    pressed,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            input
        };
        // Hidden at startup even when enabled; T opens it.
        let _ = ctx.run(egui::RawInput::default(), |ctx| draw(&mut state, ctx));
        assert!(state.twitch.overlay_hidden);
        assert!(state.twitch.overlay_rect.is_none());
        let _ = ctx.run(press(), |ctx| draw(&mut state, ctx));
        assert!(!state.twitch.overlay_hidden);
        let rect = state.twitch.overlay_rect.expect("overlay visible");
        // Must be above the Tooltip layer where replay capture of overlays happens.
        let layer = ctx.layer_id_at(rect.center()).expect("overlay layer");
        assert_eq!(layer.order, egui::Order::Debug);
        assert!(layer.order > egui::Order::Tooltip);
        let _ = ctx.run(press(), |ctx| draw(&mut state, ctx));
        assert!(state.twitch.overlay_hidden);
        assert!(state.twitch.overlay_rect.is_none());
        let _ = ctx.run(press(), |ctx| draw(&mut state, ctx));
        assert!(!state.twitch.overlay_hidden);

        // Disabled overlay ignores the key entirely.
        state.twitch.config.chat_overlay_enabled = false;
        let _ = ctx.run(press(), |ctx| draw(&mut state, ctx));
        assert!(!state.twitch.overlay_hidden);
        assert!(state.twitch.overlay_rect.is_none());
    }
}
