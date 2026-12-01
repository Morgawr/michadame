//! "Twitch" settings tab.

use super::controls::{percent_slider_range, slider_item, technical_group, two_columns};
use crate::app::AppState;
use crate::config::models::{StreamingAudioEncoder, StreamingVideoEncoder, TwitchConfig};
use crate::twitch::stream_info::{BoxArtCache, StreamCategory, StreamInfoState};
use crate::twitch::{
    normalize_channel, AlertTestKind, AuthFlow, BroadcastStatus, ConnectionStatus, StreamStatus,
};
use eframe::egui;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const MUTED: egui::Color32 = egui::Color32::from_rgb(119, 119, 119);
const LABEL: egui::Color32 = egui::Color32::from_rgb(153, 153, 153);
const DEFAULT_INGEST_SERVER: &str = "rtmps://live.twitch.tv:443/app/";

#[derive(Clone, Copy, Default)]
struct TabUpdate {
    changed: bool,
    save_now: bool,
}

impl TabUpdate {
    fn merge(&mut self, other: Self) {
        self.changed |= other.changed;
        self.save_now |= other.save_now;
    }

    fn saved() -> Self {
        Self {
            changed: true,
            save_now: true,
        }
    }
}

struct AwaitingAuth {
    user_code: String,
    verification_uri: String,
    expires_at: Instant,
}

#[derive(Clone, Copy)]
enum VideoRollKind {
    Preroll,
    Outro,
}

impl VideoRollKind {
    fn label(self) -> &'static str {
        match self {
            Self::Preroll => "Pre-roll Video:",
            Self::Outro => "Outro Video:",
        }
    }

    fn checkbox_label(self) -> &'static str {
        match self {
            Self::Preroll => "Enable pre-roll video",
            Self::Outro => "Enable outro video",
        }
    }

    fn checkbox_tooltip(self) -> &'static str {
        match self {
            Self::Preroll => "Play a preset video file with audio before going live, seamlessly fading to the real stream when it ends",
            Self::Outro => "Play a preset video file with audio when ending the stream, seamlessly fading from the live stream and stopping the broadcast when it ends",
        }
    }

    fn browse_tooltip(self) -> &'static str {
        match self {
            Self::Preroll => "Pick a video file from disk (e.g. .mp4, .webm, .mkv)",
            Self::Outro => "Pick an outro video file from disk (e.g. .mp4, .webm, .mkv)",
        }
    }

    fn clear_tooltip(self) -> &'static str {
        match self {
            Self::Preroll => "Remove pre-roll video file selection",
            Self::Outro => "Remove outro video file selection",
        }
    }
}

fn label(ui: &mut egui::Ui, text: &str) {
    ui.add_sized(
        [115.0, 18.0],
        egui::Label::new(
            egui::RichText::new(text)
                .monospace()
                .size(11.0)
                .color(LABEL),
        ),
    );
}

fn note(ui: &mut egui::Ui, text: impl Into<String>) {
    ui.label(egui::RichText::new(text.into()).size(10.5).color(MUTED));
}

pub fn draw_twitch_tab(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut update = draw_account_group(ui, state);
    ui.add_space(4.0);
    update.changed |= draw_stream_info_group(ui, state);
    ui.add_space(4.0);
    update.merge(draw_broadcast_group(ui, state));
    ui.add_space(4.0);
    update.merge(draw_overlays_row(ui, state));

    // Persist slider changes once the drag is released to avoid writing every frame.
    if state.twitch.config_dirty && !ui.input(|i| i.pointer.any_down()) {
        update.save_now = true;
    }
    if update.save_now {
        state.twitch.config_dirty = false;
        crate::config::save_config(state);
        update.changed = true;
    }
    update.changed
}

fn draw_account_group(ui: &mut egui::Ui, state: &mut AppState) -> TabUpdate {
    let mut update = TabUpdate::default();
    technical_group(ui, "Twitch Channel & Account:", |ui| {
        two_columns(ui, |col1, col2| {
            update.save_now |= draw_channel_column(col1, state);
            update.merge(draw_auth_column(col2, state));
        });
    });
    update
}

fn draw_channel_column(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let save_now = draw_channel_input_row(ui, state);
    let (color, text) = status_line(state);
    ui.label(
        egui::RichText::new(text)
            .monospace()
            .size(11.0)
            .color(color),
    );
    if state.twitch.config.chat_overlay_enabled && !state.twitch.config.channel.is_empty() {
        let (stream_color, stream_text) = stream_status_line(&state.twitch.stream_status);
        ui.label(
            egui::RichText::new(stream_text)
                .monospace()
                .size(11.0)
                .color(stream_color),
        );
    }
    save_now
}

fn draw_channel_input_row(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut save_now = false;
    ui.horizontal(|ui| {
        label(ui, "Channel:");
        let edit = ui.add(
            egui::TextEdit::singleline(&mut state.twitch.channel_input)
                .hint_text("your_channel_name")
                .desired_width(200.0),
        );
        let apply = ui.button("Apply").clicked() || edit.lost_focus();
        if apply {
            let normalized = normalize_channel(&state.twitch.channel_input);
            state.twitch.channel_input = normalized.clone();
            if normalized != state.twitch.config.channel {
                state.twitch.config.channel = normalized;
                save_now = true;
            }
        }
    });
    save_now
}

fn stream_status_line(status: &StreamStatus) -> (egui::Color32, String) {
    match status {
        StreamStatus::Live {
            viewer_count: Some(count),
            ..
        } => (
            egui::Color32::from_rgb(80, 200, 120),
            format!("Stream: LIVE ({count} viewers)"),
        ),
        StreamStatus::Live {
            viewer_count: None, ..
        } => (
            egui::Color32::from_rgb(80, 200, 120),
            "Stream: LIVE".to_string(),
        ),
        StreamStatus::Offline => (
            egui::Color32::from_rgb(220, 70, 70),
            "Stream: offline".to_string(),
        ),
        StreamStatus::Unknown(reason) if reason.is_empty() => {
            (MUTED, "Stream: unknown".to_string())
        }
        StreamStatus::Unknown(reason) => (MUTED, format!("Stream: unknown ({reason})")),
    }
}

fn draw_auth_column(ui: &mut egui::Ui, state: &mut AppState) -> TabUpdate {
    let ctx = ui.ctx().clone();
    let mut update = TabUpdate::default();
    if let Some(login) = state.twitch.token.as_ref().map(|t| t.login.clone()) {
        update.changed |= draw_logged_in_row(ui, state, &login);
    } else {
        update.changed |= draw_auth_flow(ui, state, &ctx);
    }
    update.save_now |= draw_advanced_client_id(ui, state);
    update
}

fn draw_logged_in_row(ui: &mut egui::Ui, state: &mut AppState, login: &str) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(format!("Account: Logged in as {login}"))
                .monospace()
                .size(11.0)
                .color(egui::Color32::from_rgb(120, 200, 140)),
        );
        if ui.button("Log out").clicked() {
            state.twitch.logout();
            changed = true;
        }
    });
    note(
        ui,
        "Authenticated for chat sending, stream key & stream info.",
    );
    changed
}

fn draw_auth_flow(ui: &mut egui::Ui, state: &mut AppState, ctx: &egui::Context) -> bool {
    match state.twitch.auth_flow.clone() {
        AuthFlow::Idle => draw_auth_idle_row(ui, state, ctx),
        AuthFlow::Requesting => {
            draw_auth_requesting_row(ui, state);
            false
        }
        AuthFlow::AwaitingUser {
            user_code,
            verification_uri,
            expires_at,
        } => {
            let pending = AwaitingAuth {
                user_code,
                verification_uri,
                expires_at,
            };
            draw_awaiting_user_auth(ui, state, ctx, pending);
            false
        }
    }
}

fn draw_auth_idle_row(ui: &mut egui::Ui, state: &mut AppState, ctx: &egui::Context) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        if ui.button("Log in with Twitch").clicked() {
            state.twitch.start_login(ctx);
            changed = true;
        }
        note(
            ui,
            "For chat sending & stream info (read-only chat works without login).",
        );
    });
    changed
}

fn draw_auth_requesting_row(ui: &mut egui::Ui, state: &mut AppState) {
    ui.horizontal(|ui| {
        ui.spinner();
        ui.label("Contacting Twitch…");
        if ui.small_button("Cancel").clicked() {
            state.twitch.cancel_login();
        }
    });
}

fn draw_awaiting_user_auth(
    ui: &mut egui::Ui,
    state: &mut AppState,
    ctx: &egui::Context,
    pending: AwaitingAuth,
) {
    ui.horizontal(|ui| {
        ui.label("Confirm code:");
        ui.label(
            egui::RichText::new(&pending.user_code)
                .monospace()
                .size(15.0)
                .strong()
                .color(egui::Color32::from_rgb(190, 150, 255)),
        );
        if ui.small_button("Copy").clicked() {
            ui.output_mut(|o| o.copied_text = pending.user_code.clone());
        }
        if ui.small_button("Open page").clicked() {
            crate::twitch::open_in_browser(ctx, &pending.verification_uri);
        }
        if ui.small_button("Cancel").clicked() {
            state.twitch.cancel_login();
        }
        ui.spinner();
    });
    let left = pending
        .expires_at
        .saturating_duration_since(Instant::now())
        .as_secs();
    let msg = format!(
        "Waiting for approval… expires in {}:{:02}",
        left / 60,
        left % 60
    );
    note(ui, msg);
    ctx.request_repaint_after(Duration::from_secs(1));
}

fn draw_advanced_client_id(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut save_now = false;
    egui::CollapsingHeader::new(
        egui::RichText::new("Advanced (Client ID)")
            .size(10.5)
            .color(LABEL),
    )
    .id_source("twitch-advanced")
    .show(ui, |ui| {
        ui.horizontal(|ui| {
            let edit = ui.add(
                egui::TextEdit::singleline(&mut state.twitch.client_id_input)
                    .hint_text(crate::twitch::auth::DEFAULT_CLIENT_ID)
                    .desired_width(240.0),
            );
            if edit.lost_focus() {
                let id = state.twitch.client_id_input.trim().to_string();
                if id != state.twitch.config.client_id {
                    state.twitch.config.client_id = id;
                    save_now = true;
                }
            }
        });
        note(ui, "Leave empty to use Michadame's built-in application.");
    });
    save_now
}

fn draw_overlays_row(ui: &mut egui::Ui, state: &mut AppState) -> TabUpdate {
    let mut update = TabUpdate::default();
    two_columns(ui, |col1, col2| {
        update.merge(draw_chat_overlay_group(col1, state));
        update.merge(draw_niconico_alerts_group(col2, state));
    });
    update
}

fn draw_chat_overlay_group(ui: &mut egui::Ui, state: &mut AppState) -> TabUpdate {
    let mut update = TabUpdate::default();
    technical_group(ui, "Chat Overlay:", |ui| {
        let checkbox = ui
            .checkbox(
                &mut state.twitch.config.chat_overlay_enabled,
                "Show Twitch chat overlay (T)",
            )
            .on_hover_text(
                "Shows live chat along the right edge of the video window, above the CRT frame and bezel.\nPress T in the video window to hide/show it.",
            );
        if checkbox.changed() {
            if state.twitch.config.chat_overlay_enabled {
                state.twitch.overlay_hidden = false;
            }
            update.save_now = true;
        }
        draw_hidden_overlay_banner(ui, state);
        ui.add_space(2.0);
        if draw_chat_overlay_sliders(ui, &mut state.twitch.config) {
            state.twitch.config_dirty = true;
            update.changed = true;
        }
    });
    update
}

fn draw_hidden_overlay_banner(ui: &mut egui::Ui, state: &mut AppState) {
    if !(state.twitch.config.chat_overlay_enabled && state.twitch.overlay_hidden) {
        return;
    }
    ui.horizontal(|ui| {
        note(ui, "Overlay hidden from live view.");
        if ui.small_button("Show overlay").clicked() {
            state.twitch.overlay_hidden = false;
        }
    });
}

fn format_lifetime(n: f64, _: std::ops::RangeInclusive<usize>) -> String {
    if n < 1.0 {
        "Never".to_string()
    } else {
        format!("{n:.0}s")
    }
}

fn draw_chat_overlay_sliders(ui: &mut egui::Ui, cfg: &mut TwitchConfig) -> bool {
    let mut dirty = draw_chat_appearance_sliders(ui, cfg);
    dirty |= slider_item(
        ui,
        "Lifetime:",
        egui::Slider::new(&mut cfg.message_lifetime_secs, 0..=600)
            .custom_formatter(format_lifetime),
        Some("Messages fade out and disappear after this long.\n• 0: keep messages until pushed out by newer ones"),
    )
    .changed();
    dirty |= slider_item(
        ui,
        "Max Messages:",
        egui::Slider::new(&mut cfg.max_messages, 20..=500),
        Some("Oldest messages are dropped beyond this count."),
    )
    .changed();
    dirty
}

fn draw_chat_appearance_sliders(ui: &mut egui::Ui, cfg: &mut TwitchConfig) -> bool {
    let mut dirty = slider_item(
        ui,
        "Width:",
        percent_slider_range(&mut cfg.overlay_width_pct, 0.10..=0.50, 1.0),
        Some("Overlay width as a share of the video window width."),
    )
    .changed();
    dirty |= slider_item(
        ui,
        "Background:",
        percent_slider_range(&mut cfg.overlay_opacity, 0.0..=1.0, 1.0),
        Some("Opacity of the dark overlay background."),
    )
    .changed();
    dirty |= slider_item(
        ui,
        "Font Size:",
        egui::Slider::new(&mut cfg.font_size, 10.0..=28.0)
            .step_by(1.0)
            .suffix(" pt"),
        None,
    )
    .changed();
    dirty
}

fn draw_niconico_alerts_group(ui: &mut egui::Ui, state: &mut AppState) -> TabUpdate {
    let mut update = TabUpdate::default();
    technical_group(ui, "Niconico Comments & Video Alerts:", |ui| {
        let nico_cb = ui
            .checkbox(
                &mut state.twitch.config.niconico_enabled,
                "Fly chat messages across video (Niconico style)",
            )
            .on_hover_text(
                "Every new chat message scrolls across the picture from right to left.\nComments are drawn under the CRT effects and are included in replays and mining screenshots.",
            );
        if nico_cb.changed() {
            update.save_now = true;
        }
        let mut dirty = draw_niconico_sliders(ui, &mut state.twitch.config);
        super::controls::technical_separator(ui);
        let alerts = draw_alerts_controls(ui, &mut state.twitch.config);
        update.save_now |= alerts.save_now;
        dirty |= alerts.changed;
        if dirty {
            state.twitch.config_dirty = true;
            update.changed = true;
        }
        update.changed |= draw_alert_test_buttons(ui, state);
    });
    update
}

fn format_max_comments(n: f64, _: std::ops::RangeInclusive<usize>) -> String {
    if n < 1.0 {
        "Unlimited".to_string()
    } else {
        format!("{n:.0}")
    }
}

fn draw_niconico_sliders(ui: &mut egui::Ui, cfg: &mut TwitchConfig) -> bool {
    let mut dirty = false;
    dirty |= slider_item(
        ui,
        "Text Size:",
        percent_slider_range(&mut cfg.niconico_size_pct, 0.03..=0.15, 1.0),
        Some("Comment height as a share of the picture height."),
    )
    .changed();
    dirty |= slider_item(
        ui,
        "Crossing Time:",
        egui::Slider::new(&mut cfg.niconico_duration_secs, 3.0..=15.0)
            .step_by(0.5)
            .suffix(" s"),
        Some("Average time for a comment to cross the screen. Each comment gets a random speed around this."),
    )
    .changed();
    dirty |= slider_item(
        ui,
        "Max On Screen:",
        egui::Slider::new(&mut cfg.niconico_max_comments, 0..=500)
            .custom_formatter(format_max_comments),
        Some("Most comments flying at once; the oldest are dropped beyond this.\n• 0: unlimited"),
    )
    .changed();
    dirty
}

fn draw_alerts_controls(ui: &mut egui::Ui, cfg: &mut TwitchConfig) -> TabUpdate {
    let mut update = TabUpdate::default();
    let cb = ui
        .checkbox(
            &mut cfg.alerts_enabled,
            "Inject alert notices into video feed",
        )
        .on_hover_text(
            "Draws animated on-screen cards for followers, subs, bits, and raids directly into the video.\nAlerts are drawn under CRT effects and are included in replays and broadcasts.",
        );
    if cb.changed() {
        update.save_now = true;
    }
    update.changed |= slider_item(
        ui,
        "Alert Duration:",
        egui::Slider::new(&mut cfg.alerts_duration_secs, 2.0..=15.0)
            .step_by(0.5)
            .suffix(" s"),
        Some("How long each alert notice remains on screen before sliding out."),
    )
    .changed();
    update.changed |= draw_alert_event_checkboxes(ui, cfg);
    if cfg.alert_bits {
        update.changed |= slider_item(
            ui,
            "Min Bits:",
            egui::Slider::new(&mut cfg.alert_min_bits, 1..=5000),
            Some("Ignore cheers below this amount."),
        )
        .changed();
    }
    update
}

fn draw_alert_event_checkboxes(ui: &mut egui::Ui, cfg: &mut TwitchConfig) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("Events:")
                .monospace()
                .size(11.0)
                .color(LABEL),
        );
        changed |= ui.checkbox(&mut cfg.alert_follows, "Follows").changed();
        changed |= ui.checkbox(&mut cfg.alert_subs, "Subs").changed();
        changed |= ui.checkbox(&mut cfg.alert_bits, "Bits").changed();
        changed |= ui.checkbox(&mut cfg.alert_raids, "Raids").changed();
    });
    changed
}

const ALERT_TESTS: [(&str, &str, AlertTestKind); 5] = [
    (
        "Follow",
        "Trigger a simulated follower alert",
        AlertTestKind::Follow,
    ),
    (
        "Sub",
        "Trigger a simulated subscriber alert",
        AlertTestKind::Sub,
    ),
    (
        "Gift Sub",
        "Trigger a simulated gift sub alert",
        AlertTestKind::GiftSub,
    ),
    (
        "Bits",
        "Trigger a simulated 500 bits cheer alert",
        AlertTestKind::Bits,
    ),
    (
        "Raid",
        "Trigger a simulated raid alert",
        AlertTestKind::Raid,
    ),
];

fn draw_alert_test_buttons(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("Test:")
                .monospace()
                .size(11.0)
                .color(LABEL),
        );
        for (btn_label, tip, kind) in ALERT_TESTS {
            if ui.small_button(btn_label).on_hover_text(tip).clicked() {
                state.twitch.alerts.trigger_test(kind);
                changed = true;
            }
        }
    });
    changed
}

fn status_line(state: &AppState) -> (egui::Color32, String) {
    let tw = &state.twitch;
    if tw.config.channel.is_empty() {
        return (MUTED, "Status: no channel set".into());
    }
    match &tw.status {
        ConnectionStatus::Disabled
            if !tw.config.chat_overlay_enabled && !tw.config.niconico_enabled =>
        {
            (
                MUTED,
                "Status: idle (enable the chat overlay or niconico comments to connect)".into(),
            )
        }
        ConnectionStatus::Disabled => (MUTED, "Status: disconnected".into()),
        ConnectionStatus::Connecting => (
            egui::Color32::from_rgb(230, 190, 60),
            format!("Status: connecting to #{}…", tw.config.channel),
        ),
        ConnectionStatus::Connected { authenticated } => (
            egui::Color32::from_rgb(120, 200, 140),
            format!(
                "Status: connected to #{} ({})",
                tw.config.channel,
                if *authenticated {
                    "can chat"
                } else {
                    "read-only"
                }
            ),
        ),
        ConnectionStatus::Reconnecting { secs, reason } => (
            egui::Color32::from_rgb(230, 120, 60),
            format!("Status: {reason}; retrying in {secs}s"),
        ),
    }
}

fn draw_broadcast_group(ui: &mut egui::Ui, state: &mut AppState) -> TabUpdate {
    let mut update = TabUpdate::default();
    technical_group(ui, "Live Broadcast:", |ui| {
        let status = state.twitch.broadcast_status();
        let is_broadcasting = matches!(
            status,
            BroadcastStatus::Live { .. } | BroadcastStatus::Connecting
        );
        update.changed |= draw_broadcast_header_row(ui, state, &status, is_broadcasting);
        ui.add_space(4.0);
        ui.add_enabled_ui(!is_broadcasting, |ui| {
            two_columns(ui, |col1, col2| {
                update.merge(draw_broadcast_left_col(col1, state));
                update.merge(draw_broadcast_right_col(col2, state));
            });
        });
    });
    update
}

fn draw_broadcast_header_row(
    ui: &mut egui::Ui,
    state: &mut AppState,
    status: &BroadcastStatus,
    is_broadcasting: bool,
) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        if is_broadcasting {
            changed |= draw_broadcast_stop_buttons(ui, state);
        } else {
            changed |= draw_broadcast_go_live_button(ui, state);
        }
        let studio_btn =
            egui::Button::new(egui::RichText::new("Studio (L)").monospace().size(11.0));
        if ui
            .add(studio_btn)
            .on_hover_text("Open Twitch Studio dashboard window (hotkey: L)")
            .clicked()
        {
            state.ui.studio_window_open = !state.ui.studio_window_open;
            changed = true;
        }
        draw_broadcast_status_readout(ui, state, status);
    });
    changed
}

fn draw_broadcast_stop_buttons(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = draw_end_with_outro_button(ui, state);
    let abrupt_btn = egui::Button::new(
        egui::RichText::new("■ End Abruptly")
            .monospace()
            .strong()
            .size(11.5)
            .color(egui::Color32::WHITE),
    )
    .fill(egui::Color32::from_rgb(204, 51, 51));
    if ui
        .add_sized([140.0, 26.0], abrupt_btn)
        .on_hover_text("Stop the Twitch broadcast immediately without playing the outro")
        .clicked()
    {
        state.twitch.stop_broadcast();
        changed = true;
    }
    changed
}

fn draw_end_with_outro_button(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let can_end_outro = state.twitch.can_end_with_outro();
    let (txt_col, fill_col) = if can_end_outro {
        (egui::Color32::WHITE, egui::Color32::from_rgb(180, 95, 30))
    } else {
        (MUTED, egui::Color32::from_rgb(45, 45, 48))
    };
    let outro_btn = egui::Button::new(
        egui::RichText::new("■ End with Outro")
            .monospace()
            .strong()
            .size(11.5)
            .color(txt_col),
    )
    .fill(fill_col);
    if !ui
        .add_enabled(can_end_outro, outro_btn)
        .on_hover_text("Play the outro video (if configured) and then end the stream")
        .clicked()
    {
        return false;
    }
    state.replay.set_game_volume(state.hardware.master_volume);
    state.twitch.set_master_volume(state.hardware.master_volume);
    state.twitch.stop_broadcast_with_outro(ui.ctx());
    true
}

fn draw_broadcast_go_live_button(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let btn = egui::Button::new(
        egui::RichText::new("● Go Live on Twitch")
            .monospace()
            .strong()
            .size(12.0)
            .color(egui::Color32::WHITE),
    )
    .fill(egui::Color32::from_rgb(145, 70, 255));
    if !ui.add_sized([160.0, 26.0], btn).clicked() {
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

fn mono_status_label(ui: &mut egui::Ui, text: impl Into<String>, color: egui::Color32) {
    ui.label(
        egui::RichText::new(text.into())
            .monospace()
            .size(11.0)
            .color(color),
    );
}

fn draw_broadcast_status_readout(ui: &mut egui::Ui, state: &AppState, status: &BroadcastStatus) {
    match status {
        BroadcastStatus::Live { started_at } => {
            let live_label = format_live_broadcast_label(state, *started_at);
            let color = if state.twitch.is_roll_active() {
                egui::Color32::from_rgb(230, 190, 60)
            } else {
                egui::Color32::from_rgb(80, 220, 120)
            };
            mono_status_label(ui, live_label, color);
            ui.ctx().request_repaint_after(Duration::from_millis(500));
        }
        BroadcastStatus::Connecting => {
            ui.spinner();
            mono_status_label(
                ui,
                "Connecting to Twitch ingest…",
                egui::Color32::from_rgb(230, 190, 60),
            );
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }
        BroadcastStatus::Error(err) => {
            mono_status_label(
                ui,
                format!("Error: {err}"),
                egui::Color32::from_rgb(240, 70, 70),
            );
        }
        BroadcastStatus::Offline => mono_status_label(ui, "Status: Offline", MUTED),
    }
}

fn format_live_broadcast_label(state: &AppState, started_at: Instant) -> String {
    let (fps, kbps, vdrop, adrop) = state
        .twitch
        .broadcast_metrics()
        .map_or((0.0, 0, 0, 0), |m| {
            (
                m.current_fps.load(Ordering::Relaxed) as f32 / 10.0,
                m.current_bitrate_kbps.load(Ordering::Relaxed),
                m.video_dropped.load(Ordering::Relaxed),
                m.audio_dropped.load(Ordering::Relaxed),
            )
        });
    if let Some(rem) = state.twitch.preroll_remaining_secs() {
        let (m, s) = ((rem / 60.0).floor() as u32, (rem % 60.0).floor() as u32);
        return format!("● PRE-ROLL {m:02}:{s:02}  |  {fps:.1} FPS  |  {kbps} kbps");
    }
    if let Some(rem) = state.twitch.outro_remaining_secs() {
        let (m, s) = ((rem / 60.0).floor() as u32, (rem % 60.0).floor() as u32);
        return format!("● OUTRO {m:02}:{s:02}  |  {fps:.1} FPS  |  {kbps} kbps");
    }
    let elapsed = started_at.elapsed().as_secs();
    let (h, m, s) = (elapsed / 3600, (elapsed % 3600) / 60, elapsed % 60);
    format!("● LIVE {h:02}:{m:02}:{s:02}  |  {fps:.1} FPS  |  {kbps} kbps  |  Drops: V {vdrop} / A {adrop}")
}

fn draw_broadcast_left_col(ui: &mut egui::Ui, state: &mut AppState) -> TabUpdate {
    let mut update = draw_bitrate_row(ui, state);
    update.merge(draw_video_encoder_row(ui, state));
    update.merge(draw_video_roll_section(ui, state, VideoRollKind::Preroll));
    update.merge(draw_video_roll_section(ui, state, VideoRollKind::Outro));
    update
}

fn draw_bitrate_row(ui: &mut egui::Ui, state: &mut AppState) -> TabUpdate {
    let mut update = TabUpdate::default();
    ui.horizontal(|ui| {
        label(ui, "Video Bitrate:");
        let mut v_kbps = state.twitch.config.video_bitrate_kbps;
        let drag = ui
            .add(
                egui::DragValue::new(&mut v_kbps)
                    .clamp_range(500..=12000)
                    .speed(50)
                    .suffix(" kbps"),
            )
            .on_hover_text(
                "Target video bitrate for Twitch streaming (6000 kbps recommended for 1080p60)",
            );
        if drag.changed() {
            state.twitch.config.video_bitrate_kbps = v_kbps;
            update = TabUpdate::saved();
        }
        ui.add_space(6.0);
        update.merge(draw_audio_bitrate_combo(ui, &mut state.twitch.config));
    });
    update
}

fn draw_audio_bitrate_combo(ui: &mut egui::Ui, cfg: &mut TwitchConfig) -> TabUpdate {
    let mut update = TabUpdate::default();
    ui.label(
        egui::RichText::new("Audio:")
            .monospace()
            .size(11.0)
            .color(LABEL),
    );
    let bitrates = [64, 96, 128, 160, 192, 256, 320];
    egui::ComboBox::from_id_source("twitch_audio_bitrate")
        .width(80.0)
        .selected_text(format!("{} kbps", cfg.audio_bitrate_kbps))
        .show_ui(ui, |ui| {
            for br in bitrates {
                if ui
                    .selectable_value(&mut cfg.audio_bitrate_kbps, br, format!("{br} kbps"))
                    .clicked()
                {
                    update = TabUpdate::saved();
                }
            }
        });
    update
}

fn draw_video_encoder_row(ui: &mut egui::Ui, state: &mut AppState) -> TabUpdate {
    let mut update = TabUpdate::default();
    ui.horizontal(|ui| {
        label(ui, "Video Encoder:");
        let enc_text = match state.twitch.config.video_encoder {
            StreamingVideoEncoder::SoftwareX264 => "Software (x264)",
            StreamingVideoEncoder::HardwareVaapi => "Hardware (VAAPI H.264)",
        };
        let choices = [
            (StreamingVideoEncoder::SoftwareX264, "Software (x264)"),
            (
                StreamingVideoEncoder::HardwareVaapi,
                "Hardware (VAAPI H.264)",
            ),
        ];
        egui::ComboBox::from_id_source("twitch_video_encoder")
            .width(135.0)
            .selected_text(enc_text)
            .show_ui(ui, |ui| {
                for (val, text) in choices {
                    if ui
                        .selectable_value(&mut state.twitch.config.video_encoder, val, text)
                        .clicked()
                    {
                        update = TabUpdate::saved();
                    }
                }
            });

        if state.twitch.config.video_encoder == StreamingVideoEncoder::SoftwareX264 {
            update.merge(draw_encoder_preset_combo(ui, &mut state.twitch.config));
        }
    });
    update
}

fn draw_encoder_preset_combo(ui: &mut egui::Ui, cfg: &mut TwitchConfig) -> TabUpdate {
    let mut update = TabUpdate::default();
    ui.label(
        egui::RichText::new("Preset:")
            .monospace()
            .size(11.0)
            .color(LABEL),
    );
    let presets = [
        "ultrafast",
        "superfast",
        "veryfast",
        "faster",
        "fast",
        "medium",
        "slow",
    ];
    egui::ComboBox::from_id_source("twitch_encoder_preset")
        .width(80.0)
        .selected_text(&cfg.encoder_preset)
        .show_ui(ui, |ui| {
            for p in presets {
                if ui
                    .selectable_value(&mut cfg.encoder_preset, p.to_string(), p)
                    .clicked()
                {
                    update = TabUpdate::saved();
                }
            }
        });
    update
}

fn draw_video_roll_section(
    ui: &mut egui::Ui,
    state: &mut AppState,
    kind: VideoRollKind,
) -> TabUpdate {
    let mut update = TabUpdate::default();
    let enabled = match kind {
        VideoRollKind::Preroll => &mut state.twitch.config.preroll_enabled,
        VideoRollKind::Outro => &mut state.twitch.config.outro_enabled,
    };
    ui.horizontal(|ui| {
        label(ui, kind.label());
        if ui
            .checkbox(enabled, kind.checkbox_label())
            .on_hover_text(kind.checkbox_tooltip())
            .changed()
        {
            update = TabUpdate::saved();
        }
    });
    let is_enabled = match kind {
        VideoRollKind::Preroll => state.twitch.config.preroll_enabled,
        VideoRollKind::Outro => state.twitch.config.outro_enabled,
    };
    if is_enabled {
        update.merge(draw_video_roll_file_row(ui, state, kind));
    }
    update
}

fn format_video_file_display(path: &str) -> String {
    if path.is_empty() {
        return "(No video file selected)".to_string();
    }
    std::path::Path::new(path)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| path.to_string())
}

fn draw_video_roll_file_row(
    ui: &mut egui::Ui,
    state: &mut AppState,
    kind: VideoRollKind,
) -> TabUpdate {
    let mut update = TabUpdate::default();
    let path_str = video_roll_path(state, kind);
    ui.horizontal(|ui| {
        label(ui, "Video File:");
        draw_video_file_label(ui, &path_str);
        if ui
            .small_button("Browse…")
            .on_hover_text(kind.browse_tooltip())
            .clicked()
        {
            open_video_roll_dialog(state, kind, ui.ctx());
        }
        if !path_str.is_empty()
            && ui
                .small_button("Clear")
                .on_hover_text(kind.clear_tooltip())
                .clicked()
        {
            clear_video_roll_path(state, kind);
            update = TabUpdate::saved();
        }
    });
    update
}

fn video_roll_path(state: &AppState, kind: VideoRollKind) -> String {
    match kind {
        VideoRollKind::Preroll => state.twitch.config.preroll_video_path.clone(),
        VideoRollKind::Outro => state.twitch.config.outro_video_path.clone(),
    }
}

fn draw_video_file_label(ui: &mut egui::Ui, path: &str) {
    let display = format_video_file_display(path);
    let color = if path.is_empty() {
        MUTED
    } else {
        egui::Color32::WHITE
    };
    let lbl = ui.add(
        egui::Label::new(
            egui::RichText::new(&display)
                .monospace()
                .size(11.0)
                .color(color),
        )
        .truncate(true),
    );
    if !path.is_empty() {
        lbl.on_hover_text(path);
    }
}

fn open_video_roll_dialog(state: &mut AppState, kind: VideoRollKind, ctx: &egui::Context) {
    match kind {
        VideoRollKind::Preroll => state.twitch.open_preroll_file_dialog(ctx),
        VideoRollKind::Outro => state.twitch.open_outro_file_dialog(ctx),
    }
}

fn clear_video_roll_path(state: &mut AppState, kind: VideoRollKind) {
    match kind {
        VideoRollKind::Preroll => state.twitch.config.preroll_video_path.clear(),
        VideoRollKind::Outro => state.twitch.config.outro_video_path.clear(),
    }
}

fn draw_broadcast_right_col(ui: &mut egui::Ui, state: &mut AppState) -> TabUpdate {
    let mut update = draw_ingest_server_row(ui, state);
    update.merge(draw_stream_key_row(ui, state));
    draw_audio_encoder_row(ui, state);
    update
}

fn draw_ingest_server_row(ui: &mut egui::Ui, state: &mut AppState) -> TabUpdate {
    let mut update = TabUpdate::default();
    ui.horizontal(|ui| {
        label(ui, "Ingest Server:");
        let edit = ui.add(
            egui::TextEdit::singleline(&mut state.twitch.config.ingest_server)
                .hint_text(DEFAULT_INGEST_SERVER)
                .desired_width(220.0),
        );
        if edit.lost_focus() {
            if state.twitch.config.ingest_server.trim().is_empty() {
                state.twitch.config.ingest_server = DEFAULT_INGEST_SERVER.to_string();
            }
            update = TabUpdate::saved();
        }
        if ui
            .small_button("Reset")
            .on_hover_text("Reset to default secure RTMPS server")
            .clicked()
        {
            state.twitch.config.ingest_server = DEFAULT_INGEST_SERVER.to_string();
            update = TabUpdate::saved();
        }
    });
    update
}

fn draw_stream_key_row(ui: &mut egui::Ui, state: &mut AppState) -> TabUpdate {
    let mut update = TabUpdate::default();
    ui.horizontal(|ui| {
        label(ui, "Stream Key:");
        let show = state.twitch.show_stream_key;
        let edit = ui.add(
            egui::TextEdit::singleline(&mut state.twitch.stream_key_input)
                .password(!show)
                .hint_text("live_...")
                .desired_width(150.0),
        );
        if edit.lost_focus() || edit.changed() {
            update.merge(sync_stream_key_input(state));
        }
        if ui
            .small_button(if show { "Hide" } else { "Show" })
            .clicked()
        {
            state.twitch.show_stream_key = !show;
        }
        update.merge(draw_fetch_stream_key_button(ui, state));
    });
    update
}

fn sync_stream_key_input(state: &mut AppState) -> TabUpdate {
    let trimmed = state.twitch.stream_key_input.trim().to_string();
    if trimmed != state.twitch.config.stream_key {
        state.twitch.config.stream_key = trimmed;
        TabUpdate::saved()
    } else {
        TabUpdate::default()
    }
}

fn draw_fetch_stream_key_button(ui: &mut egui::Ui, state: &mut AppState) -> TabUpdate {
    let has_token = state.twitch.token.is_some();
    let fetch_btn = ui.add_enabled(
        has_token,
        egui::Button::new(egui::RichText::new("Fetch").size(11.0)),
    );
    if fetch_btn.clicked() {
        state.twitch.try_fetch_stream_key();
        return TabUpdate::saved();
    }
    if !has_token {
        fetch_btn.on_hover_text("Log in to Twitch above to auto-fetch your stream key");
    }
    TabUpdate::default()
}

fn draw_audio_encoder_row(ui: &mut egui::Ui, state: &mut AppState) {
    ui.horizontal(|ui| {
        label(ui, "Audio Encoder:");
        egui::ComboBox::from_id_source("twitch_audio_encoder")
            .selected_text("AAC (Default)")
            .show_ui(ui, |ui| {
                ui.selectable_value(
                    &mut state.twitch.config.audio_encoder,
                    StreamingAudioEncoder::Aac,
                    "AAC (Default)",
                );
            });
    });
}

fn draw_stream_info_group(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut changed = false;
    technical_group(ui, "Edit Stream Info:", |ui| {
        if state.twitch.token.is_none() {
            note(
                ui,
                "Log in with Twitch below under 'Twitch Account' to view and edit your stream info.",
            );
            return;
        }
        let ctx = ui.ctx().clone();
        changed |= draw_stream_title_editor(ui, &mut state.twitch.stream_info);
        ui.add_space(4.0);
        changed |= draw_stream_category_section(ui, &mut state.twitch.stream_info, &ctx);
        ui.add_space(6.0);
        changed |= draw_stream_info_actions(ui, state, &ctx);
    });
    changed
}

fn draw_stream_title_editor(ui: &mut egui::Ui, info: &mut StreamInfoState) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("Title")
                .size(11.5)
                .strong()
                .color(egui::Color32::WHITE),
        );
    });
    let char_count = info.title_input.chars().count();
    let title_edit = ui.add(
        egui::TextEdit::singleline(&mut info.title_input)
            .hint_text("Enter stream title…")
            .desired_width(ui.available_width() - 8.0),
    );
    if title_edit.changed() {
        clamp_stream_title(&mut info.title_input);
        changed = true;
    }
    ui.add_space(2.0);
    draw_title_char_counter(ui, char_count);
    changed
}

fn draw_title_char_counter(ui: &mut egui::Ui, char_count: usize) {
    let count_color = if char_count >= 135 {
        egui::Color32::from_rgb(230, 100, 60)
    } else {
        MUTED
    };
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                egui::RichText::new(format!("{char_count}/140"))
                    .monospace()
                    .size(10.5)
                    .color(count_color),
            );
        });
    });
}

fn clamp_stream_title(title: &mut String) {
    if title.chars().count() > 140 {
        *title = title.chars().take(140).collect();
    }
}

fn draw_stream_category_section(
    ui: &mut egui::Ui,
    info: &mut StreamInfoState,
    ctx: &egui::Context,
) -> bool {
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("Category")
                .size(11.5)
                .strong()
                .color(egui::Color32::WHITE),
        );
    });

    if info.category.is_some() {
        draw_selected_category_card(ui, info, ctx)
    } else {
        draw_category_search_box(ui, info, ctx)
    }
}

fn draw_selected_category_card(
    ui: &mut egui::Ui,
    info: &mut StreamInfoState,
    ctx: &egui::Context,
) -> bool {
    let Some(cat) = info.category.clone() else {
        return false;
    };
    let mut clear_clicked = false;
    egui::Frame::none()
        .fill(egui::Color32::from_rgb(34, 34, 37))
        .stroke(egui::Stroke::new(
            1.0_f32,
            egui::Color32::from_rgb(55, 55, 60),
        ))
        .inner_margin(egui::Margin::symmetric(10.0, 8.0))
        .rounding(egui::Rounding::same(6.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                draw_category_box_art(ui, &mut info.box_art_cache, ctx, &cat.box_art_url);
                ui.add_space(8.0);
                draw_category_details(ui, &cat);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    clear_clicked = draw_category_clear_button(ui);
                });
            });
        });

    if clear_clicked {
        info.category = None;
        info.search_input.clear();
        info.search_results.clear();
        return true;
    }
    false
}

fn draw_category_box_art(
    ui: &mut egui::Ui,
    cache: &mut BoxArtCache,
    ctx: &egui::Context,
    url: &str,
) {
    if let Some(tex) = cache.texture(url) {
        ui.add(egui::Image::new(tex).fit_to_exact_size(egui::vec2(36.0, 48.0)));
        return;
    }
    cache.request(url, ctx);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(36.0, 48.0), egui::Sense::hover());
    ui.painter()
        .rect_filled(rect, 4.0, egui::Color32::from_rgb(45, 45, 50));
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        "🎮",
        egui::FontId::proportional(18.0),
        egui::Color32::from_rgb(140, 140, 150),
    );
}

fn draw_category_details(ui: &mut egui::Ui, cat: &StreamCategory) {
    ui.vertical(|ui| {
        ui.label(
            egui::RichText::new(&cat.name)
                .size(12.5)
                .strong()
                .color(egui::Color32::WHITE),
        );
        if let Some(followers) = cat.followers {
            ui.label(
                egui::RichText::new(format!("{followers} Followers"))
                    .size(10.5)
                    .color(MUTED),
            );
        }
        if !cat.tags.is_empty() {
            draw_category_tags(ui, &cat.tags);
        }
    });
}

fn draw_category_tags(ui: &mut egui::Ui, tags: &[String]) {
    ui.horizontal_wrapped(|ui| {
        for tag in tags.iter().take(4) {
            egui::Frame::none()
                .fill(egui::Color32::from_rgb(52, 52, 58))
                .rounding(egui::Rounding::same(10.0))
                .inner_margin(egui::Margin::symmetric(7.0, 2.0))
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new(tag)
                            .size(9.5)
                            .color(egui::Color32::from_rgb(220, 220, 225)),
                    );
                });
        }
    });
}

fn draw_category_clear_button(ui: &mut egui::Ui) -> bool {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(22.0, 22.0), egui::Sense::click());
    let hovered = resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        let bg = if resp.is_pointer_button_down_on() {
            egui::Color32::from_rgb(72, 72, 80)
        } else {
            egui::Color32::from_rgb(56, 56, 62)
        };
        ui.painter().circle_filled(rect.center(), 11.0, bg);
    }
    let stroke_color = if hovered {
        egui::Color32::WHITE
    } else {
        egui::Color32::from_rgb(180, 180, 185)
    };
    let center = rect.center();
    let arm = 4.5;
    let stroke = egui::Stroke::new(2.0_f32, stroke_color);
    ui.painter().line_segment(
        [
            center + egui::vec2(-arm, -arm),
            center + egui::vec2(arm, arm),
        ],
        stroke,
    );
    ui.painter().line_segment(
        [
            center + egui::vec2(-arm, arm),
            center + egui::vec2(arm, -arm),
        ],
        stroke,
    );
    resp.on_hover_text("Remove category to search for another")
        .clicked()
}

fn draw_category_search_box(
    ui: &mut egui::Ui,
    info: &mut StreamInfoState,
    ctx: &egui::Context,
) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        let search_edit = ui.add(
            egui::TextEdit::singleline(&mut info.search_input)
                .hint_text("Search for a game or category…")
                .desired_width(260.0),
        );
        if search_edit.changed() {
            info.search_debounce = Some(Instant::now());
            changed = true;
        }
        if info.is_searching {
            ui.spinner();
        }
    });
    if !info.search_results.is_empty() && !info.search_input.trim().is_empty() {
        changed |= draw_category_search_results(ui, info, ctx);
    }
    changed
}

fn draw_category_search_results(
    ui: &mut egui::Ui,
    info: &mut StreamInfoState,
    ctx: &egui::Context,
) -> bool {
    let mut selected_result = None;
    ui.add_space(2.0);
    egui::Frame::none()
        .fill(egui::Color32::from_rgb(26, 26, 28))
        .stroke(egui::Stroke::new(
            1.0_f32,
            egui::Color32::from_rgb(50, 50, 54),
        ))
        .inner_margin(egui::Margin::symmetric(6.0, 4.0))
        .rounding(egui::Rounding::same(4.0))
        .show(ui, |ui| {
            let results = info.search_results.clone();
            egui::ScrollArea::vertical()
                .max_height(160.0)
                .show(ui, |ui| {
                    for cat in results.iter().take(8) {
                        if draw_search_result_row(ui, &mut info.box_art_cache, ctx, cat) {
                            selected_result = Some(cat.clone());
                        }
                        ui.add_space(2.0);
                    }
                });
        });

    if let Some(chosen) = selected_result {
        info.category = Some(chosen);
        info.search_results.clear();
        info.search_input.clear();
        return true;
    }
    false
}

fn draw_search_result_row(
    ui: &mut egui::Ui,
    cache: &mut BoxArtCache,
    ctx: &egui::Context,
    cat: &StreamCategory,
) -> bool {
    let mut clicked = false;
    ui.horizontal(|ui| {
        if let Some(tex) = cache.texture(&cat.box_art_url) {
            ui.add(egui::Image::new(tex).fit_to_exact_size(egui::vec2(24.0, 32.0)));
        } else {
            cache.request(&cat.box_art_url, ctx);
            let (rect, _) = ui.allocate_exact_size(egui::vec2(24.0, 32.0), egui::Sense::hover());
            ui.painter()
                .rect_filled(rect, 2.0, egui::Color32::from_rgb(40, 40, 44));
        }
        let text_label = egui::RichText::new(&cat.name).size(11.5);
        let btn = ui.add(
            egui::Button::new(text_label)
                .frame(false)
                .min_size(egui::vec2(ui.available_width() - 30.0, 24.0)),
        );
        clicked = btn.clicked();
    });
    clicked
}

fn draw_stream_info_actions(ui: &mut egui::Ui, state: &mut AppState, ctx: &egui::Context) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        let can_save =
            state.twitch.stream_info.has_changes() && !state.twitch.stream_info.is_saving;
        let (txt_col, fill_col) = if can_save {
            (egui::Color32::WHITE, egui::Color32::from_rgb(145, 70, 255))
        } else {
            (MUTED, egui::Color32::from_rgb(50, 50, 55))
        };
        let save_btn = egui::Button::new(
            egui::RichText::new("Save Changes")
                .monospace()
                .size(11.0)
                .strong()
                .color(txt_col),
        )
        .fill(fill_col);

        if ui.add_enabled(can_save, save_btn).clicked() {
            if let Some(token) = &state.twitch.token {
                state.twitch.stream_info.save_channel(token, ctx);
                changed = true;
            }
        }
        if ui
            .button("Refresh")
            .on_hover_text("Reload stream info from Twitch")
            .clicked()
        {
            if let Some(token) = &state.twitch.token {
                state.twitch.stream_info.fetch_channel(token, ctx);
                changed = true;
            }
        }
        draw_stream_info_status(ui, &state.twitch.stream_info);
    });
    changed
}

fn draw_stream_info_status(ui: &mut egui::Ui, info: &StreamInfoState) {
    if info.is_saving {
        ui.spinner();
        ui.label(
            egui::RichText::new("Saving…")
                .monospace()
                .size(11.0)
                .color(egui::Color32::from_rgb(230, 190, 60)),
        );
    } else if info.is_loading {
        ui.spinner();
        ui.label(
            egui::RichText::new("Loading…")
                .monospace()
                .size(11.0)
                .color(MUTED),
        );
    } else if let Some((is_err, msg)) = &info.status_message {
        let color = if *is_err {
            egui::Color32::from_rgb(240, 70, 70)
        } else {
            egui::Color32::from_rgb(80, 220, 120)
        };
        ui.label(egui::RichText::new(msg).monospace().size(11.0).color(color));
    }
}
