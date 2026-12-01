//! Twitch video alerts renderer: draws animated event notification cards
//! (followers, subscriptions, bits, and raids) directly onto the video surface
//! before CRT shaders and capture pipelines (like niconico comments).

use crate::app::AppState;
use crate::twitch::alerts::{ActiveAlert, AlertKind};
use eframe::egui::{self, epaint, Color32, FontId, Pos2, Rect, Rounding, Shape, Stroke, Vec2};
use std::sync::Arc;
use std::time::Instant;

const TRANSITION_DURATION: f32 = 0.45;
const HAD_PRIMITIVES_KEY: &str = "alerts_had_primitives";

struct AlertAnimation {
    slide: f32,
    alpha: f32,
    remaining_frac: f32,
}

struct AlertPalette {
    frame_color: Color32,
    hairline_color: Color32,
    bg_color: Color32,
    header_bg: Color32,
    rule_color: Color32,
    header_text_color: Color32,
    primary_text_color: Color32,
    detail_text_color: Color32,
    msg_text_color: Color32,
    gauge_bg: Color32,
    gauge_fill: Color32,
}

impl AlertPalette {
    /// Unified PC-98 system / office palette: mellowed brown, warm gray, beige, and dark CRT slate.
    fn from_alpha(alpha: f32) -> Self {
        Self {
            frame_color: Color32::from_rgb(186, 174, 158).linear_multiply(alpha),
            hairline_color: Color32::from_rgb(76, 70, 64).linear_multiply(alpha),
            bg_color: Color32::from_rgba_premultiplied(22, 20, 18, (alpha * 242.0) as u8),
            header_bg: Color32::from_rgba_premultiplied(36, 32, 28, (alpha * 220.0) as u8),
            rule_color: Color32::from_rgb(126, 116, 104).linear_multiply(alpha),
            header_text_color: Color32::from_rgb(216, 206, 192).linear_multiply(alpha),
            primary_text_color: Color32::from_rgb(246, 242, 236).linear_multiply(alpha),
            detail_text_color: Color32::from_rgb(164, 154, 142).linear_multiply(alpha),
            msg_text_color: Color32::from_rgb(136, 126, 114).linear_multiply(alpha),
            gauge_bg: Color32::from_rgba_premultiplied(30, 27, 24, (alpha * 180.0) as u8),
            gauge_fill: Color32::from_rgb(168, 156, 140).linear_multiply(alpha),
        }
    }
}

struct AlertCard {
    rect: Rect,
    palette: AlertPalette,
}

struct AlertCopy {
    header: String,
    primary: String,
    detail: Option<String>,
    user_msg: Option<String>,
}

#[inline]
fn had_primitives_id() -> egui::Id {
    egui::Id::new(HAD_PRIMITIVES_KEY)
}

fn clear_alert_gate_state(ctx: &egui::Context, gate_id: egui::Id) {
    let had_state = ctx.data(|d| d.get_temp::<(usize, bool)>(gate_id).is_some());
    if had_state {
        ctx.data_mut(|d| d.remove::<(usize, bool)>(gate_id));
    }
}

/// Synchronizes `primitives` into the renderer only when `primitives` is non-empty
/// or on the transition from non-empty -> empty, avoiding idle `crt_renderer.lock()` contention.
fn sync_alert_primitives_if_needed<F>(
    ctx: &egui::Context,
    renderer_token: Option<usize>,
    primitives: Vec<epaint::ClippedPrimitive>,
    write_fn: F,
) -> bool
where
    F: FnOnce(Vec<epaint::ClippedPrimitive>),
{
    let gate_id = had_primitives_id();
    let Some(token) = renderer_token else {
        clear_alert_gate_state(ctx, gate_id);
        return false;
    };

    let prev = ctx.data(|d| d.get_temp::<(usize, bool)>(gate_id));
    if !primitives.is_empty() {
        write_fn(primitives);
        if prev != Some((token, true)) {
            ctx.data_mut(|d| d.insert_temp(gate_id, (token, true)));
        }
        return true;
    }
    if prev == Some((token, true)) {
        write_fn(Vec::new());
        ctx.data_mut(|d| d.insert_temp(gate_id, (token, false)));
        return true;
    }
    if prev != Some((token, false)) {
        ctx.data_mut(|d| d.insert_temp(gate_id, (token, false)));
    }
    false
}

fn tessellate_active_alert(
    state: &AppState,
    ctx: &egui::Context,
    video_rect: Rect,
) -> Vec<epaint::ClippedPrimitive> {
    if state.twitch.is_roll_active() || !state.twitch.config.alerts_enabled {
        return Vec::new();
    }
    let Some(active) = &state.twitch.alerts.active else {
        return Vec::new();
    };
    let shapes = build_alert_shapes(active, ctx, video_rect, Instant::now());
    if shapes.is_empty() {
        return Vec::new();
    }
    ctx.request_repaint();
    ctx.tessellate(shapes, ctx.pixels_per_point())
}

/// Updates and lays out the active video alert notice, tessellating it and handing
/// primitives to `CrtFilterRenderer` to be drawn on the video image.
pub fn update(state: &mut AppState, ctx: &egui::Context, video_rect: Rect) {
    let primitives = tessellate_active_alert(state, ctx, video_rect);
    let renderer_token = state.crt_renderer.as_ref().map(|r| Arc::as_ptr(r) as usize);
    let crt_renderer = &state.crt_renderer;
    sync_alert_primitives_if_needed(ctx, renderer_token, primitives, |prims| {
        if let Some(r) = crt_renderer {
            r.lock().unwrap().alert_primitives = prims;
        }
    });
}

fn ease_out_cubic(x: f32) -> f32 {
    1.0 - (1.0 - x.clamp(0.0, 1.0)).powi(3)
}

fn ease_in_cubic(x: f32) -> f32 {
    x.clamp(0.0, 1.0).powi(3)
}

fn compute_alert_animation(active: &ActiveAlert, now: Instant) -> Option<AlertAnimation> {
    let elapsed = now.saturating_duration_since(active.started).as_secs_f32();
    let total = active.duration.as_secs_f32().max(0.1);
    if elapsed >= total {
        return None;
    }

    let (slide, alpha) = if elapsed < TRANSITION_DURATION {
        let f = (elapsed / TRANSITION_DURATION).clamp(0.0, 1.0);
        (ease_out_cubic(f), f)
    } else if elapsed > total - TRANSITION_DURATION {
        let f = ((total - elapsed) / TRANSITION_DURATION).clamp(0.0, 1.0);
        (ease_in_cubic(f), f)
    } else {
        (1.0, 1.0)
    };

    Some(AlertAnimation {
        slide,
        alpha,
        remaining_frac: 1.0 - (elapsed / total).clamp(0.0, 1.0),
    })
}

fn compute_card_rect(video_rect: Rect, copy: &AlertCopy, slide: f32) -> Rect {
    // 3x Scale: Width 600-840pt, Height 136-184pt
    let card_w = (video_rect.width() * 0.75).clamp(600.0, 840.0);
    let card_h = if copy.user_msg.is_some() {
        184.0
    } else if copy.detail.is_some() {
        152.0
    } else {
        136.0
    };

    let center_x = video_rect.center().x;
    let target_top = video_rect.min.y + (video_rect.height() * 0.04).clamp(16.0, 48.0);
    let offscreen_top = video_rect.min.y - (card_h + 20.0);
    let current_top = offscreen_top + (target_top - offscreen_top) * slide;

    Rect::from_min_size(
        Pos2::new(center_x - card_w / 2.0, current_top),
        Vec2::new(card_w, card_h),
    )
}

fn push_card_header_shapes(shapes: &mut Vec<Shape>, card: &AlertCard) {
    let card_rect = card.rect;
    let p = &card.palette;
    let header_h = 42.0;
    let header_rect = Rect::from_min_max(
        card_rect.min,
        Pos2::new(card_rect.max.x, card_rect.min.y + header_h),
    );
    shapes.push(Shape::rect_filled(
        header_rect,
        Rounding {
            nw: 2.0,
            ne: 2.0,
            sw: 0.0,
            se: 0.0,
        },
        p.header_bg,
    ));
    let rule_y = card_rect.min.y + header_h;
    shapes.push(Shape::line_segment(
        [
            Pos2::new(card_rect.min.x, rule_y),
            Pos2::new(card_rect.max.x, rule_y),
        ],
        Stroke::new(1.5_f32, p.rule_color),
    ));
}

fn push_card_chrome_shapes(shapes: &mut Vec<Shape>, card: &AlertCard) {
    let card_rect = card.rect;
    let p = &card.palette;

    // 1. Deep Slate CRT Bezel Background & Outer PC-98 Bezel Border Stroke (2.5px)
    shapes.push(Shape::rect_filled(
        card_rect,
        Rounding::same(2.0),
        p.bg_color,
    ));
    shapes.push(Shape::rect_stroke(
        card_rect,
        Rounding::same(2.0),
        Stroke::new(2.5_f32, p.frame_color),
    ));

    // 2. Inner Hairline Stroke (1.0px) inset by 3.5px
    shapes.push(Shape::rect_stroke(
        card_rect.shrink(3.5),
        Rounding::same(1.0),
        Stroke::new(1.0_f32, p.hairline_color),
    ));

    // 3. Header Bar (Dark Sepia Banner + Muted Separator Rule)
    push_card_header_shapes(shapes, card);
}

fn push_corner_bracket_shapes(shapes: &mut Vec<Shape>, card_rect: Rect, frame_color: Color32) {
    let len = 10.0;
    let stroke = Stroke::new(2.0_f32, frame_color);
    let inset = card_rect.shrink(6.0);
    let corners = [
        (inset.left_top(), 1.0_f32, 1.0_f32),
        (inset.right_top(), -1.0_f32, 1.0_f32),
        (inset.left_bottom(), 1.0_f32, -1.0_f32),
        (inset.right_bottom(), -1.0_f32, -1.0_f32),
    ];

    shapes.extend(corners.into_iter().flat_map(|(origin, dx, dy)| {
        [
            Shape::line_segment([origin, origin + Vec2::new(dx * len, 0.0)], stroke),
            Shape::line_segment([origin, origin + Vec2::new(0.0, dy * len)], stroke),
        ]
    }));
}

fn left_center_text(
    ctx: &egui::Context,
    pos: Pos2,
    text: String,
    style: (FontId, Color32),
) -> Shape {
    let (font, color) = style;
    ctx.fonts(|f| Shape::text(f, pos, egui::Align2::LEFT_CENTER, text, font, color))
}

fn push_card_text_shapes(
    shapes: &mut Vec<Shape>,
    ctx: &egui::Context,
    card: &AlertCard,
    copy: AlertCopy,
) {
    let min = card.rect.min;
    let p = &card.palette;

    shapes.push(left_center_text(
        ctx,
        Pos2::new(min.x + 24.0, min.y + 21.0),
        copy.header,
        (FontId::monospace(22.0), p.header_text_color),
    ));
    shapes.push(left_center_text(
        ctx,
        Pos2::new(min.x + 24.0, min.y + 75.0),
        copy.primary,
        (FontId::proportional(36.0), p.primary_text_color),
    ));
    if let Some(detail) = copy.detail {
        shapes.push(left_center_text(
            ctx,
            Pos2::new(min.x + 25.0, min.y + 114.0),
            detail,
            (FontId::monospace(18.0), p.detail_text_color),
        ));
    }
    if let Some(msg) = copy.user_msg {
        shapes.push(left_center_text(
            ctx,
            Pos2::new(min.x + 25.0, min.y + 144.0),
            format!("\"{msg}\""),
            (FontId::proportional(16.0), p.msg_text_color),
        ));
    }
}

fn push_duration_gauge_shapes(shapes: &mut Vec<Shape>, card: &AlertCard, remaining_frac: f32) {
    let gauge_h = 4.0;
    let gauge_pad = 8.0;
    let gauge_bg_rect = Rect::from_min_max(
        Pos2::new(card.rect.min.x + gauge_pad, card.rect.max.y - gauge_h - 4.0),
        Pos2::new(card.rect.max.x - gauge_pad, card.rect.max.y - 4.0),
    );
    shapes.push(Shape::rect_filled(
        gauge_bg_rect,
        Rounding::ZERO,
        card.palette.gauge_bg,
    ));

    let fill_w = gauge_bg_rect.width() * remaining_frac;
    if fill_w > 0.0 {
        let gauge_fill_rect = Rect::from_min_size(gauge_bg_rect.min, Vec2::new(fill_w, gauge_h));
        shapes.push(Shape::rect_filled(
            gauge_fill_rect,
            Rounding::ZERO,
            card.palette.gauge_fill,
        ));
    }
}

fn build_alert_shapes(
    active: &ActiveAlert,
    ctx: &egui::Context,
    video_rect: Rect,
    now: Instant,
) -> Vec<epaint::ClippedShape> {
    if video_rect.width() <= 10.0 || video_rect.height() <= 10.0 {
        return Vec::new();
    }
    let Some(anim) = compute_alert_animation(active, now) else {
        return Vec::new();
    };

    let copy = format_alert_text(&active.event.kind);
    let card = AlertCard {
        rect: compute_card_rect(video_rect, &copy, anim.slide),
        palette: AlertPalette::from_alpha(anim.alpha),
    };

    let mut shapes = Vec::new();
    push_card_chrome_shapes(&mut shapes, &card);
    push_corner_bracket_shapes(&mut shapes, card.rect, card.palette.frame_color);
    push_card_text_shapes(&mut shapes, ctx, &card, copy);
    push_duration_gauge_shapes(&mut shapes, &card, anim.remaining_frac);

    vec![epaint::ClippedShape {
        clip_rect: video_rect,
        shape: Shape::Vec(shapes),
    }]
}

fn format_subscription_alert(kind: &AlertKind) -> Option<AlertCopy> {
    let AlertKind::Subscription {
        user,
        tier,
        months,
        is_gift,
        gifter,
        message,
    } = kind
    else {
        return None;
    };
    if *is_gift {
        let gifter_name = gifter.as_deref().unwrap_or("ANONYMOUS");
        return Some(AlertCopy {
            header: "[ SYSTEM NOTICE // GIFT SUBSCRIPTION ]".to_string(),
            primary: format!("{gifter_name} -> {user}"),
            detail: Some(format!("GIFTED A {} SUBSCRIPTION", tier.to_uppercase())),
            user_msg: message.clone(),
        });
    }
    let tier_upper = tier.to_uppercase();
    let detail = if *months > 1 {
        format!("{tier_upper} // {months} MONTHS")
    } else {
        format!("{tier_upper} SUBSCRIPTION")
    };
    Some(AlertCopy {
        header: "[ SYSTEM NOTICE // NEW SUBSCRIBER ]".to_string(),
        primary: user.clone(),
        detail: Some(detail),
        user_msg: message.clone(),
    })
}

fn format_alert_text(kind: &AlertKind) -> AlertCopy {
    if let Some(sub) = format_subscription_alert(kind) {
        return sub;
    }
    match kind {
        AlertKind::Follow { user } => AlertCopy {
            header: "[ SYSTEM NOTICE // NEW FOLLOWER ]".to_string(),
            primary: user.clone(),
            detail: Some("NOW FOLLOWING THE BROADCAST".to_string()),
            user_msg: None,
        },
        AlertKind::Bits {
            user,
            amount,
            message,
        } => AlertCopy {
            header: format!("[ SYSTEM NOTICE // CHEER // {amount} BITS ]"),
            primary: user.clone(),
            detail: Some(format!("CHEERED {amount} BITS")),
            user_msg: message.clone(),
        },
        AlertKind::Raid { user, viewers } => AlertCopy {
            header: "[ SYSTEM NOTICE // INCOMING RAID ]".to_string(),
            primary: user.clone(),
            detail: Some(format!("RAIDING WITH {viewers} VIEWERS")),
            user_msg: None,
        },
        AlertKind::Subscription { .. } => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::twitch::alerts::AlertEvent;
    use std::time::Duration;

    #[test]
    fn skips_idle_renderer_lock_and_clears_once_after_alert_expires() {
        let ctx = egui::Context::default();
        let token = Some(0xCAFE_BABEusize);
        let video_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 720.0));
        let mut lock_count = 0usize;
        let mut stored_len = 0usize;

        // Idle frames never lock crt_renderer.
        for _ in 0..4 {
            assert!(!sync_alert_primitives_if_needed(
                &ctx,
                token,
                Vec::new(),
                |_| {
                    lock_count += 1;
                }
            ));
        }
        assert_eq!(lock_count, 0);

        // Active alert frame tessellates shapes and locks crt_renderer.
        let started = Instant::now();
        let active = ActiveAlert {
            event: AlertEvent {
                id: "alert-1".to_string(),
                kind: AlertKind::Follow {
                    user: "morg".to_string(),
                },
            },
            started,
            duration: Duration::from_secs(5),
        };
        let mut prims = Vec::new();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            let shapes =
                build_alert_shapes(&active, ctx, video_rect, started + Duration::from_secs(1));
            prims = ctx.tessellate(shapes, 1.0);
        });
        assert!(!prims.is_empty());
        assert!(sync_alert_primitives_if_needed(&ctx, token, prims, |p| {
            lock_count += 1;
            stored_len = p.len();
        }));
        assert_eq!(lock_count, 1);
        assert!(stored_len > 0);

        // Transition back to empty locks ONCE to clear `alert_primitives`.
        assert!(sync_alert_primitives_if_needed(
            &ctx,
            token,
            Vec::new(),
            |p| {
                lock_count += 1;
                stored_len = p.len();
            }
        ));
        assert_eq!(lock_count, 2);
        assert_eq!(stored_len, 0);

        // Subsequent empty frames skip locking again.
        for _ in 0..4 {
            assert!(!sync_alert_primitives_if_needed(
                &ctx,
                token,
                Vec::new(),
                |_| {
                    lock_count += 1;
                }
            ));
        }
        assert_eq!(lock_count, 2);
    }
}
