//! Standalone "Mining Bank" window (toggled with B): lists mined words, most recent first.

use crate::app::AppState;
use crate::bank::{tags, AddNameDialogState, BankEntryMeta, BankState, TagEdit};
use crate::dict::models::TermEntry;
#[cfg(test)]
use crate::dict::render::build_headword_reading_job;
use crate::dict::render::{
    dict_font, render_entry_header, render_glossaries, render_headword_and_reading, with_dict_scale,
};
use crate::dict::theme;
use crate::ui::tag_input::{tag_input, TagInputConfig};
use eframe::egui::{self, text::LayoutJob, Color32, RichText, TextFormat};
use std::sync::Arc;

// "Faded Indigo" retro palette, shared with the dictionary popup (see `dict::theme`).
const COLOR_TERM: Color32 = theme::HEAD;
const COLOR_READING: Color32 = theme::GOLD;
const COLOR_SENTENCE: Color32 = theme::TEXT;
const COLOR_HIGHLIGHT: Color32 = theme::GOLD;
const COLOR_HIGHLIGHT_BG: Color32 = theme::MINED_BG;
const COLOR_MUTED: Color32 = theme::MUTED;
const COLOR_DEFINITION: Color32 = theme::TEXT;
const COLOR_TAG: Color32 = theme::TAG_TEXT;
const COLOR_TAG_BG: Color32 = theme::TAG_BG;
const COLOR_TAG_STROKE: Color32 = theme::TAG_BORDER;
const COLOR_TAG_HOVER_BG: Color32 = theme::DEINFLECT_BG;
const COLOR_TAG_HOVER_STROKE: Color32 = theme::DEINFLECT_BORDER;

/// Scale of the dictionary entry relative to the (large, over-video) popup rendering.
const DICT_SCALE: f32 = 0.55;
/// Display size of list thumbnails (images are fit inside, preserving aspect ratio).
const THUMB_SIZE: egui::Vec2 = egui::vec2(240.0, 135.0);
/// Maximum number of thumbnails decoded per frame, to keep scrolling smooth.
const THUMB_LOADS_PER_FRAME: usize = 6;
/// Designed size (points) of the mining bank window.
const BANK_WINDOW_SIZE: egui::Vec2 = egui::vec2(900.0, 900.0);
/// Extra vertical padding (points) rendered above and below the scroll viewport to prevent pop-in.
const VIRTUAL_OVERSCAN: f32 = 400.0;
/// Default unmeasured card height in compact mode (collapsed).
const DEFAULT_COMPACT_CARD_HEIGHT: f32 = 76.0;
/// Default unmeasured card height in full / expanded mode.
const DEFAULT_FULL_CARD_HEIGHT: f32 = 210.0;

#[derive(Clone, Debug, PartialEq, Eq)]
enum RowAction {
    None,
    Enlarge,
    Delete,
    CopyScreenshot,
    ToggleExpand(i64),
    SetFilterTag(String),
}

#[derive(Default)]
struct PendingBankActions {
    enlarge: Option<i64>,
    delete: Option<i64>,
    copy_screenshot: Option<i64>,
    toggle_expand: Option<i64>,
}

impl PendingBankActions {
    fn record(&mut self, state: &mut AppState, entry_id: i64, action: RowAction) {
        match action {
            RowAction::None => {}
            RowAction::Enlarge => self.enlarge = Some(entry_id),
            RowAction::Delete => self.delete = Some(entry_id),
            RowAction::CopyScreenshot => self.copy_screenshot = Some(entry_id),
            RowAction::ToggleExpand(id) => self.toggle_expand = Some(id),
            RowAction::SetFilterTag(tag) => state.bank.filter_tag = tag,
        }
    }
}

#[derive(Clone, Copy)]
struct VirtualViewport {
    view_min: f32,
    view_max: f32,
    default_spacing: egui::Vec2,
    today: Option<(i32, i32)>,
}

struct ViewportListRun {
    vp: VirtualViewport,
    y_cursor: f32,
    loads_left: usize,
    actions: PendingBankActions,
}

struct CompactRowLayout {
    date_str: Arc<str>,
    default_item_spacing: egui::Vec2,
    hovered: bool,
}

struct FullRowContext {
    idx: usize,
    date_str: Arc<str>,
    default_item_spacing: egui::Vec2,
}

struct EntryHeaderInput {
    idx: usize,
    dict_entry: Option<Arc<TermEntry>>,
    fallback_pitches: Vec<crate::dict::PitchAccent>,
}

struct TagRowTarget {
    entry_idx: Option<usize>,
    entry_id: i64,
    fallback_tag: Option<String>,
}

struct TagChipInput {
    entry_id: i64,
    tag: String,
}

#[derive(Clone, Copy)]
enum TagChipHover {
    None,
    Tag,
    Remove,
}

#[derive(Clone, Copy)]
struct TagChipGeometry {
    chip_rect: egui::Rect,
    remove_rect: egui::Rect,
    padding_left: f32,
    padding_right: f32,
    remove_size: f32,
}

#[derive(Clone, Copy)]
enum ThumbnailContent {
    Image {
        id: egui::TextureId,
        size: egui::Vec2,
    },
    Loading,
    Missing,
}

#[derive(Clone, Copy)]
struct CopyOverlaySpec {
    entry_id: i64,
    copying: bool,
}

#[derive(Clone, Copy)]
enum CopyButtonState {
    Idle,
    Hovered,
    Copying,
}

#[derive(Clone, Copy)]
struct CopyOverlayPalette {
    bg: Color32,
    stroke: Color32,
    icon: Color32,
}

pub fn draw_bank_window(state: &mut AppState, ctx: &egui::Context) {
    if !state.bank.window_open || !state.ui.scale.settled_once {
        return;
    }
    // Designed size, shrunk to fit smaller screens (the window stays freely resizable).
    let size = crate::ui::scaling::fit_window(
        BANK_WINDOW_SIZE,
        crate::ui::scaling::monitor_size(ctx, &state.ui.scale),
    )
    .size;
    ctx.show_viewport_immediate(
        crate::ui::scaling::viewport_id("bank_window", ctx, size),
        egui::ViewportBuilder::default()
            .with_title("Michadame Mining Bank")
            .with_inner_size(size)
            .with_min_inner_size(crate::ui::scaling::MIN_FALLBACK_WINDOW_SIZE.min(size)),
        |ctx, _class| {
            state.ui.any_pointer_down |= ctx.input(|i| i.pointer.any_down());
            draw_contents(state, ctx);
            if ctx.input(|i| i.viewport().close_requested()) {
                state.bank.window_open = false;
                state.bank.enlarged = None;
            }
        },
    );
}

pub(crate) fn draw_contents(state: &mut AppState, ctx: &egui::Context) {
    if handle_bank_hotkeys(state, ctx) {
        return;
    }
    draw_bank_header(state, ctx);
    let actions = draw_bank_central_panel(state, ctx);
    apply_pending_bank_actions(state, ctx, actions);
    draw_enlarged(state, ctx);
    draw_add_name_dialog(state, ctx);
}

fn handle_bank_hotkeys(state: &mut AppState, ctx: &egui::Context) -> bool {
    // Keyboard: Esc closes the enlarged screenshot or add-name dialog; B closes the window.
    if state.bank.enlarged.is_some() && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        state.bank.enlarged = None;
    } else if state.bank.add_name_dialog.open && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        state.bank.add_name_dialog.open = false;
    } else if state.steam_deck.is_none() && crate::ui::check_toggle_key(ctx, egui::Key::B) {
        state.bank.window_open = false;
        state.bank.enlarged = None;
        return true;
    }
    if state.steam_deck.is_none() && crate::ui::check_toggle_key(ctx, egui::Key::L) {
        state.ui.studio_window_open = !state.ui.studio_window_open;
    }
    false
}

fn draw_bank_header(state: &mut AppState, ctx: &egui::Context) {
    egui::TopBottomPanel::top("bank_header")
        .frame(
            egui::Frame::side_top_panel(&ctx.style())
                .fill(theme::BACKDROP)
                .stroke(egui::Stroke::new(2.0_f32, theme::RULE)),
        )
        .show(ctx, |ui| {
            ui.add_space(6.0);
            draw_header_title_row(state, ui);
            ui.add_space(4.0);
            draw_header_filter_row(state, ui);
            ui.add_space(6.0);
        });
}

fn draw_header_title_row(state: &mut AppState, ui: &mut egui::Ui) {
    ui.horizontal(|ui| {
        ui.label(RichText::new("◆ Mining Bank").heading().color(COLOR_TERM));
        let total = state.bank.entries.len();
        let plural = if total == 1 { "" } else { "s" };
        let text = if state.bank.filter_tag.trim().is_empty() {
            format!("{total} word{plural}")
        } else {
            let shown = state.bank.visible_indices_cached().len();
            format!("{shown} of {total} word{plural}")
        };
        ui.label(RichText::new(text).color(COLOR_MUTED));

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let add_btn = egui::Button::new(
                RichText::new("➕ Add Name")
                    .font(egui::FontId::proportional(13.0))
                    .color(COLOR_TERM),
            )
            .fill(theme::BUTTON_CLIP)
            .stroke(egui::Stroke::new(2.0_f32, theme::RULE))
            .rounding(0.0);
            if ui
                .add(add_btn)
                .on_hover_text("Add a custom name to the dictionary")
                .clicked()
            {
                state.bank.open_add_name_dialog();
            }
        });
    });
}

fn draw_header_filter_row(state: &mut AppState, ui: &mut egui::Ui) {
    let mut compact_changed = false;
    ui.horizontal(|ui| {
        ui.label(RichText::new("🏷 Filter by tag:").color(COLOR_TAG));
        let bank = &mut state.bank;
        let out = tag_input(
            ui,
            &mut bank.filter_tag,
            &bank.known_tags,
            TagInputConfig {
                id: egui::Id::new("bank_tag_filter"),
                hint: "Type a tag (partial matches included)…",
                width: 320.0,
                request_focus: false,
            },
        );
        if out.cancelled {
            bank.filter_tag.clear();
        }
        if !bank.filter_tag.is_empty() && render_close_button(ui, "Clear filter").clicked() {
            bank.filter_tag.clear();
        }
        ui.add_space(16.0);
        let prev_compact = bank.compact_mode;
        ui.checkbox(&mut bank.compact_mode, "Compact mode");
        if bank.compact_mode != prev_compact {
            bank.expanded_entries.clear();
            bank.card_heights.clear();
            compact_changed = true;
        }
    });
    if compact_changed {
        crate::config::save_config(state);
    }
}

fn draw_bank_central_panel(state: &mut AppState, ctx: &egui::Context) -> PendingBankActions {
    let mut actions = PendingBankActions::default();
    let panel_frame = egui::Frame::central_panel(&ctx.style()).fill(theme::BACKDROP);
    egui::CentralPanel::default()
        .frame(panel_frame)
        .show(ctx, |ui| {
            theme::apply_widget_visuals(ui);
            actions = draw_bank_panel_body(state, ctx, ui);
        });
    actions
}

fn draw_bank_panel_body(
    state: &mut AppState,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
) -> PendingBankActions {
    if let Some(err) = &state.bank.load_error {
        ui.colored_label(
            theme::BRICK,
            format!("⚠ Could not open the mining bank database: {err}"),
        );
        return PendingBankActions::default();
    }
    if state.bank.entries.is_empty() {
        draw_no_entries_notice(ui);
        return PendingBankActions::default();
    }
    let visible = state.bank.visible_indices_cached();
    if visible.is_empty() {
        draw_no_filter_matches_notice(ui, state.bank.filter_tag.trim());
        return PendingBankActions::default();
    }
    draw_virtualized_bank_list(state, ctx, ui, &visible)
}

fn draw_no_entries_notice(ui: &mut egui::Ui) {
    ui.add_space(40.0);
    ui.vertical_centered(|ui| {
        ui.label(RichText::new("No mined words yet.").size(20.0));
        ui.add_space(6.0);
        ui.label(
            RichText::new(
                "Hover a word in an OCR box and click + in the dictionary popup to add it here.",
            )
            .color(COLOR_MUTED),
        );
    });
}

fn draw_no_filter_matches_notice(ui: &mut egui::Ui, filter_tag: &str) {
    ui.add_space(40.0);
    ui.vertical_centered(|ui| {
        ui.label(RichText::new(format!("No words tagged “{filter_tag}”.")).size(20.0));
    });
}

fn estimate_entry_stride(bank: &BankState, idx: usize, base_spacing_y: f32) -> f32 {
    let entry = &bank.entries[idx];
    let is_expanded = !bank.compact_mode || bank.expanded_entries.contains(&entry.id);
    let gap = base_spacing_y + if is_expanded { 8.0 } else { 4.0 };
    let default_h = if is_expanded {
        DEFAULT_FULL_CARD_HEIGHT
    } else {
        DEFAULT_COMPACT_CARD_HEIGHT
    };
    let est_card_h = bank
        .card_heights
        .get(&entry.id)
        .copied()
        .unwrap_or(default_h);
    est_card_h + gap
}

fn find_first_visible_row(
    bank: &BankState,
    visible: &[usize],
    vp: VirtualViewport,
) -> (usize, f32) {
    let mut top_skip = 0.0f32;
    for (pos, &idx) in visible.iter().enumerate() {
        let stride = estimate_entry_stride(bank, idx, vp.default_spacing.y);
        if top_skip + stride < vp.view_min {
            top_skip += stride;
        } else {
            return (pos, top_skip);
        }
    }
    (visible.len(), top_skip)
}

fn draw_virtualized_bank_list(
    state: &mut AppState,
    ctx: &egui::Context,
    ui: &mut egui::Ui,
    visible: &[usize],
) -> PendingBankActions {
    let today = crate::bank::current_local_day();
    let mut run = ViewportListRun {
        vp: VirtualViewport {
            view_min: 0.0,
            view_max: 0.0,
            default_spacing: egui::Vec2::ZERO,
            today,
        },
        y_cursor: 0.0,
        loads_left: THUMB_LOADS_PER_FRAME,
        actions: PendingBankActions::default(),
    };

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show_viewport(ui, |ui, viewport| {
            run.vp.view_min = viewport.min.y - VIRTUAL_OVERSCAN;
            run.vp.view_max = viewport.max.y + VIRTUAL_OVERSCAN;
            run.vp.default_spacing = ui.spacing().item_spacing;
            draw_viewport_rows(state, ui, visible, &mut run);
        });
    if run.loads_left == 0 {
        // More thumbnails are waiting to be decoded.
        ctx.request_repaint();
    }
    run.actions
}

fn draw_viewport_rows(
    state: &mut AppState,
    ui: &mut egui::Ui,
    visible: &[usize],
    run: &mut ViewportListRun,
) {
    let avail_w = ui.available_width().max(1.0);
    let width_bucket = (avail_w / 4.0).round() as u32;
    state.bank.prepare_card_heights(width_bucket);
    ui.spacing_mut().item_spacing.y = 0.0;

    let (first_pos, top_skip) = find_first_visible_row(&state.bank, visible, run.vp);
    if top_skip > 0.0 {
        ui.allocate_space(egui::vec2(avail_w, top_skip));
    }

    run.y_cursor = top_skip;
    let rendered = render_visible_slice(state, ui, &visible[first_pos..], run);
    let trailing_pos = first_pos + rendered;
    let bottom_skip: f32 = visible[trailing_pos..]
        .iter()
        .map(|&idx| estimate_entry_stride(&state.bank, idx, run.vp.default_spacing.y))
        .sum();
    if bottom_skip > 0.0 {
        ui.allocate_space(egui::vec2(avail_w, bottom_skip));
    }
}

fn render_visible_slice(
    state: &mut AppState,
    ui: &mut egui::Ui,
    slice: &[usize],
    run: &mut ViewportListRun,
) -> usize {
    for (offset, &idx) in slice.iter().enumerate() {
        if run.y_cursor > run.vp.view_max {
            return offset;
        }
        render_single_virtual_row(state, ui, idx, run);
    }
    slice.len()
}

fn render_single_virtual_row(
    state: &mut AppState,
    ui: &mut egui::Ui,
    idx: usize,
    run: &mut ViewportListRun,
) {
    let entry_id = state.bank.entries[idx].id;
    let is_expanded = !state.bank.compact_mode || state.bank.expanded_entries.contains(&entry_id);
    let gap = run.vp.default_spacing.y + if is_expanded { 8.0 } else { 4.0 };
    let date_str = format_entry_date(state, idx, run.vp.today);

    let (action, measured_h) = if is_expanded {
        let row_ctx = FullRowContext {
            idx,
            date_str,
            default_item_spacing: run.vp.default_spacing,
        };
        draw_row_at(ui, state, &row_ctx, &mut run.loads_left)
    } else {
        let pitches = state.bank.compact_pitches_at(idx, &state.dict.pitch_db);
        let layout = CompactRowLayout {
            date_str,
            default_item_spacing: run.vp.default_spacing,
            hovered: false,
        };
        draw_compact_row_with_date(ui, &state.bank.entries[idx], &pitches, layout)
    };

    state.bank.card_heights.insert(entry_id, measured_h);
    run.actions.record(state, entry_id, action);
    ui.add_space(gap);
    run.y_cursor += measured_h + gap;
}

fn format_entry_date(state: &mut AppState, idx: usize, today: Option<(i32, i32)>) -> Arc<str> {
    let entry = &state.bank.entries[idx];
    let key = crate::bank::EntryDateKey {
        entry_id: entry.id,
        created_at: entry.created_at,
    };
    state.bank.formatted_friendly_date(key, today)
}

fn apply_pending_bank_actions(
    state: &mut AppState,
    ctx: &egui::Context,
    actions: PendingBankActions,
) {
    if let Some(id) = actions.enlarge {
        state.bank.enlarge(ctx, id);
        if state.bank.enlarged.is_none() {
            state.error("Failed to load screenshot.");
        }
    }
    if let Some(id) = actions.delete {
        state.bank.pending_delete = None;
        if let Err(e) = state.bank.delete(id) {
            state.error(format!("Failed to delete entry: {e}"));
        }
    }
    if let Some(id) = actions.copy_screenshot {
        state.copy_bank_screenshot(id, ctx);
    }
    if let Some(id) = actions.toggle_expand {
        state.bank.toggle_entry_expanded(id);
    }
}

fn draw_compact_row_with_date(
    ui: &mut egui::Ui,
    entry: &BankEntryMeta,
    pitches: &[crate::dict::PitchAccent],
    mut layout: CompactRowLayout,
) -> (RowAction, f32) {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 36.0), egui::Sense::click());
    layout.hovered = response.hovered();
    if layout.hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let row_clicked = response.on_hover_text("Click to expand entry").clicked();

    ui.painter().extend(theme::panel_shapes(
        rect,
        1.0,
        layout.hovered.then_some(theme::GOLD),
    ));

    let inner_rect = rect.shrink2(egui::vec2(12.0, 5.0));
    let mut action = RowAction::None;
    let mut tag_clicked = false;
    ui.allocate_ui_at_rect(inner_rect, |ui| {
        if let Some(tag) = draw_compact_row_inner(ui, entry, pitches, &layout) {
            tag_clicked = true;
            action = RowAction::SetFilterTag(tag);
        }
    });

    if row_clicked && !tag_clicked {
        action = RowAction::ToggleExpand(entry.id);
    }
    (action, rect.height())
}

const COMPACT_HEADWORD_STYLE: crate::dict::render::HeadwordStyle =
    crate::dict::render::HeadwordStyle {
        term_size: 19.0,
        reading_size: 15.0,
        term_color: COLOR_TERM,
        reading_color: COLOR_READING,
    };

fn draw_compact_row_inner(
    ui: &mut egui::Ui,
    entry: &BankEntryMeta,
    pitches: &[crate::dict::PitchAccent],
    layout: &CompactRowLayout,
) -> Option<String> {
    let mut clicked_tag = None;
    ui.spacing_mut().item_spacing = layout.default_item_spacing;
    ui.horizontal(|ui| {
        let arrow_color = if layout.hovered {
            theme::GOLD
        } else {
            COLOR_MUTED
        };
        ui.label(RichText::new("▶").size(11.0).color(arrow_color));
        ui.add_space(4.0);
        let term_key = crate::dict::models::TermKey::new(&entry.term, &entry.reading);
        render_headword_and_reading(ui, &term_key, pitches, &COMPACT_HEADWORD_STYLE);
        if let Some(tag) = &entry.tag {
            ui.add_space(6.0);
            if render_subtle_tag_chip(ui, tag).clicked() {
                clicked_tag = Some(tag.clone());
            }
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                RichText::new(layout.date_str.as_ref())
                    .font(egui::FontId::proportional(11.5))
                    .color(COLOR_MUTED),
            );
        });
    });
    clicked_tag
}

fn draw_row_at(
    ui: &mut egui::Ui,
    state: &mut AppState,
    row_ctx: &FullRowContext,
    loads_left: &mut usize,
) -> (RowAction, f32) {
    let mut action = RowAction::None;
    let entry_id = state.bank.entries[row_ctx.idx].id;

    // Retro panel chrome is painted behind the row once its size is known.
    let chrome_idx = ui.painter().add(egui::Shape::Noop);
    let row = egui::Frame::none()
        .inner_margin(egui::Margin::same(12.0))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing = row_ctx.default_item_spacing;
            ui.set_width(ui.available_width());
            ui.horizontal_top(|ui| {
                if state.bank.compact_mode && draw_collapse_arrow(ui) {
                    action = RowAction::ToggleExpand(entry_id);
                }
                let thumb_action = draw_row_thumbnail(ui, state, row_ctx.idx, loads_left);
                if thumb_action != RowAction::None {
                    action = thumb_action;
                }
                ui.add_space(8.0);
                let details_action = draw_row_details(ui, state, row_ctx);
                if details_action != RowAction::None {
                    action = details_action;
                }
            });
        });
    ui.painter().set(
        chrome_idx,
        egui::Shape::Vec(theme::panel_shapes(row.response.rect, 1.0, None)),
    );
    (action, row.response.rect.height())
}

fn draw_collapse_arrow(ui: &mut egui::Ui) -> bool {
    let (arrow_rect, arrow_resp) =
        ui.allocate_exact_size(egui::vec2(22.0, 22.0), egui::Sense::click());
    let hovered = arrow_resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let arrow_bg = if hovered {
        COLOR_TAG_HOVER_BG
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(arrow_rect, 0.0, arrow_bg);
    let arrow_color = if hovered { theme::GOLD } else { COLOR_MUTED };
    ui.painter().text(
        arrow_rect.center(),
        egui::Align2::CENTER_CENTER,
        "▼",
        egui::FontId::proportional(11.0),
        arrow_color,
    );
    let clicked = arrow_resp
        .on_hover_text("Click to collapse entry")
        .clicked();
    ui.add_space(4.0);
    clicked
}

fn resolve_thumbnail_content(
    state: &mut AppState,
    ctx: &egui::Context,
    idx: usize,
    loads_left: &mut usize,
) -> ThumbnailContent {
    let entry_id = state.bank.entries[idx].id;
    let has_screenshot = state.bank.entries[idx].has_screenshot;
    let cached = state.bank.thumbnails.contains_key(&entry_id);
    let texture = if cached || *loads_left > 0 {
        if !cached {
            *loads_left -= 1;
        }
        state.bank.thumbnail_by_id(ctx, entry_id, has_screenshot)
    } else {
        None
    };
    match texture {
        Some(tex) => ThumbnailContent::Image {
            id: tex.id(),
            size: tex.size_vec2(),
        },
        None if has_screenshot && !cached => ThumbnailContent::Loading,
        None => ThumbnailContent::Missing,
    }
}

fn draw_row_thumbnail(
    ui: &mut egui::Ui,
    state: &mut AppState,
    idx: usize,
    loads_left: &mut usize,
) -> RowAction {
    let entry_id = state.bank.entries[idx].id;
    let has_screenshot = state.bank.entries[idx].has_screenshot;
    let sense = if has_screenshot {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(THUMB_SIZE, sense);
    if ui.is_rect_visible(rect) {
        let ctx = ui.ctx().clone();
        let content = resolve_thumbnail_content(state, &ctx, idx, loads_left);
        paint_thumbnail(ui.painter(), rect, content);
    }
    if !has_screenshot {
        return RowAction::None;
    }
    let spec = CopyOverlaySpec {
        entry_id,
        copying: state.bank.copying_screenshot == Some(entry_id),
    };
    draw_thumbnail_interactions(ui, rect, response, spec)
}

fn draw_thumbnail_interactions(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    thumb_resp: egui::Response,
    spec: CopyOverlaySpec,
) -> RowAction {
    let copy_id = ui.id().with(("copy_btn", spec.entry_id));
    let btn_rect =
        egui::Rect::from_min_size(rect.min + egui::vec2(6.0, 6.0), egui::vec2(28.0, 28.0));
    let sense = if spec.copying {
        egui::Sense::hover()
    } else {
        egui::Sense::click()
    };
    let copy_resp = ui.interact(btn_rect, copy_id, sense);
    let btn_state = if spec.copying {
        CopyButtonState::Copying
    } else if copy_resp.hovered() {
        CopyButtonState::Hovered
    } else {
        CopyButtonState::Idle
    };
    paint_copy_overlay(ui.painter(), btn_rect, btn_state);

    let action = if copy_resp.clicked() {
        RowAction::CopyScreenshot
    } else if thumb_resp.clicked() {
        RowAction::Enlarge
    } else {
        RowAction::None
    };
    apply_thumbnail_hover_cursors(ui, copy_resp, thumb_resp, spec.copying);
    action
}

fn apply_thumbnail_hover_cursors(
    ui: &egui::Ui,
    copy_resp: egui::Response,
    thumb_resp: egui::Response,
    copying: bool,
) {
    if copy_resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        let tip = if copying {
            "Copying screenshot to clipboard…"
        } else {
            "Copy screenshot to clipboard"
        };
        copy_resp.on_hover_text(tip);
    } else if thumb_resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::ZoomIn);
        thumb_resp.on_hover_text("Click to enlarge");
    }
}

fn draw_row_details(
    ui: &mut egui::Ui,
    state: &mut AppState,
    row_ctx: &FullRowContext,
) -> RowAction {
    let (dict_entry, fallback_pitches) = state
        .bank
        .dict_entry_and_pitches_at(row_ctx.idx, &state.dict.pitch_db);
    let header_input = EntryHeaderInput {
        idx: row_ctx.idx,
        dict_entry: dict_entry.clone(),
        fallback_pitches,
    };
    let mut action = RowAction::None;
    ui.vertical(|ui| {
        action = draw_row_header_bar(ui, state, row_ctx, &header_input);
        ui.add_space(2.0);
        let entry_id = state.bank.entries[row_ctx.idx].id;
        draw_tag_row_at(
            ui,
            state,
            &TagRowTarget {
                entry_idx: Some(row_ctx.idx),
                entry_id,
                fallback_tag: None,
            },
        );
        ui.add_space(4.0);
        let job = sentence_job(&state.bank.entries[row_ctx.idx], ui.available_width());
        ui.label(job);
        ui.add_space(6.0);
        draw_row_glossaries(
            ui,
            &state.bank.entries[row_ctx.idx].definition_text,
            dict_entry.as_deref(),
        );
    });
    action
}

fn draw_row_header_bar(
    ui: &mut egui::Ui,
    state: &mut AppState,
    row_ctx: &FullRowContext,
    header: &EntryHeaderInput,
) -> RowAction {
    let mut action = RowAction::None;
    ui.horizontal(|ui| {
        let header_width = (ui.available_width() - 220.0).max(120.0);
        ui.allocate_ui_with_layout(
            egui::vec2(header_width, 0.0),
            egui::Layout::top_down(egui::Align::LEFT),
            |ui| draw_entry_headword(ui, &state.bank.entries[header.idx], header),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
            action = draw_row_right_controls(ui, state, row_ctx);
        });
    });
    action
}

fn draw_entry_headword(ui: &mut egui::Ui, entry: &BankEntryMeta, header: &EntryHeaderInput) {
    match &header.dict_entry {
        Some(de) => with_dict_scale(DICT_SCALE, || {
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
            render_entry_header(ui, de, false);
        }),
        None => {
            render_headword_and_reading(
                ui,
                &crate::dict::models::TermKey::new(&entry.term, &entry.reading),
                &header.fallback_pitches,
                &crate::dict::render::HeadwordStyle {
                    term_size: 28.0,
                    reading_size: 21.0,
                    term_color: COLOR_TERM,
                    reading_color: COLOR_READING,
                },
            );
        }
    }
}

fn draw_row_right_controls(
    ui: &mut egui::Ui,
    state: &mut AppState,
    row_ctx: &FullRowContext,
) -> RowAction {
    let entry_id = state.bank.entries[row_ctx.idx].id;
    if state.bank.pending_delete == Some(entry_id) {
        return draw_pending_delete_buttons(ui, state);
    }
    draw_row_action_strip(ui, state, row_ctx);
    RowAction::None
}

fn draw_pending_delete_buttons(ui: &mut egui::Ui, state: &mut AppState) -> RowAction {
    let cancel_btn = egui::Button::new(RichText::new("Cancel").color(COLOR_TERM))
        .fill(COLOR_TAG_BG)
        .stroke(egui::Stroke::new(1.5_f32, COLOR_TAG_STROKE));
    if ui.add(cancel_btn).clicked() {
        state.bank.pending_delete = None;
    }
    let delete_btn = egui::Button::new(RichText::new("Delete").color(theme::DANGER_TEXT))
        .fill(theme::BUTTON_DANGER_HOVER)
        .stroke(egui::Stroke::new(1.5_f32, theme::BRICK));
    if ui.add(delete_btn).clicked() {
        RowAction::Delete
    } else {
        RowAction::None
    }
}

fn draw_row_action_strip(ui: &mut egui::Ui, state: &mut AppState, row_ctx: &FullRowContext) {
    let entry_id = state.bank.entries[row_ctx.idx].id;
    let (del_rect, del_resp) = ui.allocate_exact_size(egui::vec2(28.0, 28.0), egui::Sense::click());
    let del_hovered = del_resp.hovered();
    if del_hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    paint_delete_button(ui.painter(), del_rect, del_hovered);
    if del_resp.on_hover_text("Delete this entry").clicked() {
        state.bank.pending_delete = Some(entry_id);
    }
    ui.add_space(8.0);
    if let Some(clip_url) = state.bank.entries[row_ctx.idx]
        .twitch_clip_url
        .as_deref()
        .filter(|_| state.steam_deck.is_none())
    {
        draw_twitch_clip_link(ui, clip_url);
    }
    ui.label(
        RichText::new(row_ctx.date_str.as_ref())
            .font(egui::FontId::proportional(12.5))
            .color(COLOR_MUTED),
    );
}

fn draw_twitch_clip_link(ui: &mut egui::Ui, clip_url: &str) {
    let clip_btn = ui.link(
        RichText::new("🎬 Clip")
            .color(theme::DEINFLECT_TEXT)
            .font(egui::FontId::proportional(12.5)),
    );
    if clip_btn
        .on_hover_text(format!("Open Twitch clip:\n{clip_url}"))
        .clicked()
    {
        ui.ctx().output_mut(|o| {
            o.open_url = Some(egui::output::OpenUrl::same_tab(clip_url));
        });
    }
    ui.add_space(8.0);
}

fn draw_row_glossaries(ui: &mut egui::Ui, def_text: &str, dict_entry: Option<&TermEntry>) {
    match dict_entry {
        Some(de) => with_dict_scale(DICT_SCALE, || {
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 3.0);
            render_glossaries(ui, de);
        }),
        None if !def_text.is_empty() => {
            ui.label(
                RichText::new(def_text)
                    .font(dict_font(17.0))
                    .color(COLOR_DEFINITION),
            );
        }
        None => {}
    }
}

/// Draws the entry's tag chip with an integrated sleek remove button, or the inline tag editor if this entry is being edited.
#[cfg(test)]
fn draw_tag_row(ui: &mut egui::Ui, state: &mut AppState, entry: &BankEntryMeta) {
    let target = TagRowTarget {
        entry_idx: None,
        entry_id: entry.id,
        fallback_tag: entry.tag.clone(),
    };
    draw_tag_row_at(ui, state, &target);
}

fn draw_tag_row_at(ui: &mut egui::Ui, state: &mut AppState, target: &TagRowTarget) {
    let editing = state
        .bank
        .editing_tag
        .as_ref()
        .is_some_and(|e| e.id == target.entry_id);
    ui.horizontal(|ui| {
        if editing {
            draw_inline_tag_editor(ui, state, target.entry_id);
            return;
        }
        let current_tag = target
            .entry_idx
            .and_then(|i| state.bank.entries.get(i))
            .and_then(|e| e.tag.as_deref())
            .or(target.fallback_tag.as_deref())
            .map(ToOwned::to_owned);
        match current_tag {
            Some(tag) => {
                let chip = TagChipInput {
                    entry_id: target.entry_id,
                    tag,
                };
                draw_existing_tag_chip(ui, state, &chip);
            }
            None => draw_add_tag_button(ui, state, target.entry_id),
        }
    });
}

fn draw_inline_tag_editor(ui: &mut egui::Ui, state: &mut AppState, entry_id: i64) {
    let bank = &mut state.bank;
    let Some(edit) = bank.editing_tag.as_mut() else {
        return;
    };
    let request_focus = !edit.focused;
    edit.focused = true;
    ui.label(RichText::new("🏷").color(COLOR_TAG));
    let out = tag_input(
        ui,
        &mut edit.text,
        &bank.known_tags,
        TagInputConfig {
            id: egui::Id::new(("bank_tag_edit", entry_id)),
            hint: "Tag (leave empty for none)",
            width: 260.0,
            request_focus,
        },
    );
    ui.label(
        RichText::new("Enter to save · Esc to cancel")
            .small()
            .color(COLOR_MUTED),
    );
    if out.cancelled {
        state.bank.editing_tag = None;
    } else if out.committed {
        let text = edit.text.clone();
        state.bank.editing_tag = None;
        if let Err(e) = state.bank.set_tag(entry_id, &text) {
            state.error(format!("Failed to update tag: {e}"));
        }
    }
}

fn start_tag_edit(state: &mut AppState, entry_id: i64, text: String) {
    state.bank.editing_tag = Some(TagEdit {
        id: entry_id,
        text,
        focused: false,
    });
}

fn draw_existing_tag_chip(ui: &mut egui::Ui, state: &mut AppState, chip: &TagChipInput) {
    let galley = ui.painter().layout_no_wrap(
        format!("🏷 {}", chip.tag),
        egui::FontId::proportional(12.0),
        COLOR_TAG,
    );
    let (geom, mut response) = allocate_tag_chip_rect(ui, galley.size().x);
    let hover = compute_tag_chip_hover(ui, &response, geom.remove_rect);
    if !matches!(hover, TagChipHover::None) {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    paint_tag_chip(ui.painter(), geom, galley, hover);

    response = match hover {
        TagChipHover::Remove => response.on_hover_text("Remove tag"),
        TagChipHover::Tag => response.on_hover_text("Click to edit tag"),
        TagChipHover::None => response,
    };
    if response.clicked() {
        handle_tag_chip_click(ui, state, chip, geom.remove_rect);
    }
}

fn allocate_tag_chip_rect(ui: &mut egui::Ui, text_width: f32) -> (TagChipGeometry, egui::Response) {
    let padding_left = 8.0;
    let remove_size = 18.0;
    let padding_right = 5.0;
    let width = padding_left + text_width + 6.0 + remove_size + padding_right;
    let (chip_rect, response) =
        ui.allocate_exact_size(egui::vec2(width, 24.0), egui::Sense::click());
    let remove_rect = egui::Rect::from_min_max(
        egui::pos2(
            chip_rect.max.x - (remove_size + padding_right + 3.0),
            chip_rect.min.y,
        ),
        chip_rect.max,
    );
    let geom = TagChipGeometry {
        chip_rect,
        remove_rect,
        padding_left,
        padding_right,
        remove_size,
    };
    (geom, response)
}

fn compute_tag_chip_hover(
    ui: &egui::Ui,
    response: &egui::Response,
    remove_rect: egui::Rect,
) -> TagChipHover {
    if !response.hovered() {
        return TagChipHover::None;
    }
    let pointer_pos = ui.ctx().pointer_latest_pos();
    if pointer_pos.is_some_and(|p| remove_rect.contains(p)) {
        TagChipHover::Remove
    } else {
        TagChipHover::Tag
    }
}

fn paint_tag_chip(
    painter: &egui::Painter,
    geom: TagChipGeometry,
    galley: Arc<egui::Galley>,
    hover: TagChipHover,
) {
    let tag_hovered = matches!(hover, TagChipHover::Tag);
    let (bg, border) = if tag_hovered {
        (COLOR_TAG_HOVER_BG, COLOR_TAG_HOVER_STROKE)
    } else {
        (COLOR_TAG_BG, COLOR_TAG_STROKE)
    };
    painter.rect(geom.chip_rect, 0.0, bg, egui::Stroke::new(2.0_f32, border));

    let text_pos = egui::pos2(
        geom.chip_rect.min.x + geom.padding_left,
        geom.chip_rect.center().y - galley.size().y / 2.0,
    );
    painter.galley(
        text_pos,
        galley,
        if tag_hovered { COLOR_TERM } else { COLOR_TAG },
    );

    let remove_center = egui::pos2(
        geom.chip_rect.max.x - geom.padding_right - geom.remove_size / 2.0,
        geom.chip_rect.center().y,
    );
    paint_chip_remove_x(
        painter,
        remove_center,
        matches!(hover, TagChipHover::Remove),
    );
}

fn paint_chip_remove_x(painter: &egui::Painter, center: egui::Pos2, hovered: bool) {
    let (x_stroke_color, x_bg) = if hovered {
        (theme::DANGER_TEXT, theme::BUTTON_DANGER_HOVER)
    } else {
        (COLOR_TAG, Color32::TRANSPARENT)
    };
    if x_bg != Color32::TRANSPARENT {
        painter.rect_filled(
            egui::Rect::from_center_size(center, egui::vec2(16.0, 16.0)),
            0.0,
            x_bg,
        );
    }
    let arm = 3.5;
    let stroke = egui::Stroke::new(1.4_f32, x_stroke_color);
    painter.line_segment(
        [
            center + egui::vec2(-arm, -arm),
            center + egui::vec2(arm, arm),
        ],
        stroke,
    );
    painter.line_segment(
        [
            center + egui::vec2(-arm, arm),
            center + egui::vec2(arm, -arm),
        ],
        stroke,
    );
}

fn handle_tag_chip_click(
    ui: &egui::Ui,
    state: &mut AppState,
    chip: &TagChipInput,
    remove_rect: egui::Rect,
) {
    let click_pos = ui.ctx().input(|i| i.pointer.interact_pos());
    if click_pos.is_some_and(|p| remove_rect.contains(p)) {
        if let Err(e) = state.bank.set_tag(chip.entry_id, "") {
            state.error(format!("Failed to remove tag: {e}"));
        }
    } else {
        start_tag_edit(state, chip.entry_id, chip.tag.clone());
    }
}

fn draw_add_tag_button(ui: &mut egui::Ui, state: &mut AppState, entry_id: i64) {
    let add_btn = egui::Button::new(
        RichText::new("🏷 Add tag")
            .font(egui::FontId::proportional(12.0))
            .color(COLOR_MUTED),
    )
    .fill(COLOR_TAG_BG)
    .stroke(egui::Stroke::new(2.0_f32, COLOR_TAG_STROKE))
    .rounding(0.0);
    if ui
        .add(add_btn)
        .on_hover_text("Add a tag to this word")
        .clicked()
    {
        start_tag_edit(state, entry_id, String::new());
    }
}

/// Settings-panel row for the tag applied to newly mined words (shown above "Appearance").
/// Returns true if the setting changed.
pub fn draw_tag_setting(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let mut committed = false;
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("Mining Tag:")
                .monospace()
                .size(11.0)
                .color(egui::Color32::from_rgb(150, 150, 150)),
        );
        let bank = &mut state.bank;
        let out = tag_input(
            ui,
            &mut bank.current_tag,
            &bank.known_tags,
            TagInputConfig {
                id: egui::Id::new("settings_mining_tag"),
                hint: "e.g. Final Fantasy 7",
                width: 140.0,
                request_focus: false,
            },
        );
        if out.cancelled {
            bank.current_tag = bank.saved_current_tag.clone();
        }
        committed = out.committed;
        if !bank.current_tag.is_empty() && render_close_button(ui, "Clear the tag").clicked() {
            bank.current_tag.clear();
            committed = true;
        }
    });

    if !committed {
        return false;
    }
    commit_tag_setting(state)
}

/// Commit edits when a settings page is hidden or its explicit save button is used.
pub(crate) fn commit_tag_setting(state: &mut AppState) -> bool {
    let bank = &mut state.bank;
    bank.current_tag =
        tags::canonicalize_tag(&bank.current_tag, &bank.known_tags).unwrap_or_default();
    if bank.current_tag == bank.saved_current_tag {
        return false;
    }
    bank.saved_current_tag = bank.current_tag.clone();
    crate::config::save_config(state);
    true
}

fn paint_thumbnail(painter: &egui::Painter, rect: egui::Rect, content: ThumbnailContent) {
    painter.rect_filled(rect, 0.0, theme::EDGE);
    painter.rect_stroke(
        rect.expand(1.0),
        0.0,
        egui::Stroke::new(2.0_f32, theme::TAG_BORDER),
    );
    match content {
        ThumbnailContent::Image { id, size } => {
            let image_rect = fit_rect(size, rect);
            painter.image(
                id,
                image_rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        }
        ThumbnailContent::Loading | ThumbnailContent::Missing => {
            let text = if matches!(content, ThumbnailContent::Loading) {
                "Loading…"
            } else {
                "No screenshot"
            };
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                text,
                egui::FontId::proportional(14.0),
                COLOR_MUTED,
            );
        }
    }
}

fn copy_overlay_palette(state: CopyButtonState) -> CopyOverlayPalette {
    match state {
        CopyButtonState::Copying => CopyOverlayPalette {
            bg: theme::TAG_BG,
            stroke: theme::TAG_BORDER,
            icon: theme::TAG_TEXT,
        },
        CopyButtonState::Hovered => CopyOverlayPalette {
            bg: theme::BUTTON_CLIP_HOVER,
            stroke: theme::FRAME,
            icon: COLOR_TERM,
        },
        CopyButtonState::Idle => CopyOverlayPalette {
            bg: theme::WINDOW,
            stroke: theme::RULE,
            icon: theme::TEXT,
        },
    }
}

fn paint_copy_overlay(painter: &egui::Painter, rect: egui::Rect, state: CopyButtonState) {
    let palette = copy_overlay_palette(state);
    painter.rect_filled(rect, 0.0, palette.bg);
    painter.rect_stroke(rect, 0.0, egui::Stroke::new(2.0_f32, palette.stroke));

    let center = rect.center();
    if matches!(state, CopyButtonState::Copying) {
        painter.text(
            center,
            egui::Align2::CENTER_CENTER,
            "…",
            egui::FontId::proportional(16.0),
            palette.icon,
        );
    } else {
        paint_copy_document_icon(painter, center, palette);
    }
}

fn paint_copy_document_icon(
    painter: &egui::Painter,
    center: egui::Pos2,
    palette: CopyOverlayPalette,
) {
    let stroke = egui::Stroke::new(1.5_f32, palette.icon);
    let back = egui::Rect::from_min_size(center + egui::vec2(-2.0, -7.0), egui::vec2(10.0, 12.0));
    painter.rect_stroke(back, 1.5, stroke);

    let front = egui::Rect::from_min_size(center + egui::vec2(-7.0, -3.0), egui::vec2(10.0, 12.0));
    painter.rect_filled(front, 1.5, palette.bg);
    painter.rect_stroke(front, 1.5, stroke);

    let line_stroke = egui::Stroke::new(1.0_f32, palette.icon);
    [0.5_f32, 3.5_f32].into_iter().for_each(|y| {
        painter.line_segment(
            [center + egui::vec2(-4.5, y), center + egui::vec2(0.5, y)],
            line_stroke,
        );
    });
}

/// Largest rect with the aspect ratio of `size`, centered inside `bounds`.
fn fit_rect(size: egui::Vec2, bounds: egui::Rect) -> egui::Rect {
    if size.x <= 0.0 || size.y <= 0.0 {
        return bounds;
    }
    let scale = (bounds.width() / size.x).min(bounds.height() / size.y);
    egui::Rect::from_center_size(bounds.center(), size * scale)
}

fn char_index_to_byte_offset(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map_or(s.len(), |(byte_pos, _)| byte_pos)
}

fn sentence_job(entry: &BankEntryMeta, wrap_width: f32) -> LayoutJob {
    let s = entry.sentence.as_str();
    let start_byte = char_index_to_byte_offset(s, entry.word_range.0);
    let end_char = entry.word_range.1.max(entry.word_range.0);
    let end_byte = char_index_to_byte_offset(s, end_char).max(start_byte);
    let normal = TextFormat {
        font_id: dict_font(22.0),
        color: COLOR_SENTENCE,
        ..Default::default()
    };
    let highlight = TextFormat {
        font_id: dict_font(22.0),
        color: COLOR_HIGHLIGHT,
        background: COLOR_HIGHLIGHT_BG,
        ..Default::default()
    };
    let mut job = LayoutJob::default();
    job.wrap.max_width = wrap_width;
    for (slice, format) in [
        (&s[..start_byte], &normal),
        (&s[start_byte..end_byte], &highlight),
        (&s[end_byte..], &normal),
    ] {
        if !slice.is_empty() {
            job.append(slice, 0.0, format.clone());
        }
    }
    job
}

fn draw_enlarged(state: &mut AppState, ctx: &egui::Context) {
    let Some((_, texture)) = state.bank.enlarged.as_ref() else {
        return;
    };
    let screen = ctx.screen_rect();
    let mut close = false;
    egui::Area::new(egui::Id::new("bank_enlarged_screenshot"))
        .fixed_pos(screen.min)
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            let (rect, response) = ui.allocate_exact_size(screen.size(), egui::Sense::click());
            let painter = ui.painter();
            painter.rect_filled(rect, 0.0, Color32::from_black_alpha(225));
            let image_bounds = egui::Rect::from_min_max(
                rect.min + egui::vec2(24.0, 24.0),
                rect.max - egui::vec2(24.0, 48.0),
            );
            let image_rect = fit_rect(texture.size_vec2(), image_bounds);
            painter.image(
                texture.id(),
                image_rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                Color32::WHITE,
            );
            painter.text(
                egui::pos2(rect.center().x, rect.max.y - 24.0),
                egui::Align2::CENTER_CENTER,
                "Click anywhere or press Esc to close",
                egui::FontId::proportional(14.0),
                COLOR_MUTED,
            );
            if response.clicked() {
                close = true;
            }
        });
    if close {
        state.bank.enlarged = None;
    }
}

enum AddNameOutcome {
    None,
    Save,
    Close,
}

fn draw_add_name_dialog(state: &mut AppState, ctx: &egui::Context) {
    if !state.bank.add_name_dialog.open {
        return;
    }
    draw_modal_backdrop(ctx);

    let mut outcome = AddNameOutcome::None;
    egui::Window::new("Add Custom Name")
        .id(egui::Id::new("bank_add_name_dialog"))
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
        .collapsible(false)
        .resizable(false)
        .max_height(crate::ui::scaling::max_dialog_size(ctx).y)
        .vscroll(true)
        .default_width(380.0)
        .show(ctx, |ui| {
            outcome = draw_add_name_dialog_body(ui, &mut state.bank.add_name_dialog);
        });

    match outcome {
        AddNameOutcome::Save => submit_add_name_dialog(state),
        AddNameOutcome::Close => state.bank.add_name_dialog.open = false,
        AddNameOutcome::None => {}
    }
}

fn draw_modal_backdrop(ctx: &egui::Context) {
    let screen_rect = ctx.screen_rect();
    egui::Area::new(egui::Id::new("bank_add_name_modal_backdrop"))
        .fixed_pos(screen_rect.min)
        .order(egui::Order::Middle)
        .show(ctx, |ui| {
            let (rect, _) = ui.allocate_exact_size(screen_rect.size(), egui::Sense::hover());
            ui.painter()
                .rect_filled(rect, 0.0, Color32::from_black_alpha(160));
        });
}

fn draw_add_name_dialog_body(ui: &mut egui::Ui, dialog: &mut AddNameDialogState) -> AddNameOutcome {
    ui.set_width(380.0);
    ui.add_space(4.0);
    if let Some(err) = &dialog.error_msg {
        ui.colored_label(Color32::from_rgb(248, 113, 113), format!("⚠ {err}"));
        ui.add_space(4.0);
    }
    draw_add_name_required_fields(ui, dialog);
    draw_add_name_optional_fields(ui, dialog);
    ui.add_space(14.0);
    let mut outcome = AddNameOutcome::None;
    ui.horizontal(|ui| {
        if ui.button("Save Name").clicked() {
            outcome = AddNameOutcome::Save;
        }
        if ui.button("Cancel").clicked() {
            outcome = AddNameOutcome::Close;
        }
    });
    outcome
}

fn draw_add_name_required_fields(ui: &mut egui::Ui, dialog: &mut AddNameDialogState) {
    ui.label(RichText::new("Kanji / Word:").strong());
    let kanji_edit = ui.add(
        egui::TextEdit::singleline(&mut dialog.kanji)
            .hint_text("e.g. 田中")
            .desired_width(f32::INFINITY),
    );
    if dialog.focus {
        kanji_edit.request_focus();
        dialog.focus = false;
    }
    ui.add_space(6.0);
    ui.label(RichText::new("Furigana / Reading:").strong());
    ui.add(
        egui::TextEdit::singleline(&mut dialog.furigana)
            .hint_text("e.g. たなか")
            .desired_width(f32::INFINITY),
    );
}

fn draw_add_name_optional_fields(ui: &mut egui::Ui, dialog: &mut AddNameDialogState) {
    ui.add_space(6.0);
    ui.label(RichText::new("Source Tag (optional):").color(COLOR_TAG));
    ui.add(
        egui::TextEdit::singleline(&mut dialog.source_tag)
            .hint_text("Defaults to current mining tag; leave empty for none")
            .desired_width(f32::INFINITY),
    );
    ui.add_space(6.0);
    ui.label(RichText::new("Notes (optional):").color(COLOR_MUTED));
    ui.add(
        egui::TextEdit::multiline(&mut dialog.notes)
            .desired_rows(3)
            .desired_width(f32::INFINITY)
            .hint_text("Any extra context, character notes, etc."),
    );
}

fn trimmed_non_empty(s: &str) -> Option<String> {
    let trimmed = s.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn submit_add_name_dialog(state: &mut AppState) {
    let kanji = state.bank.add_name_dialog.kanji.trim().to_string();
    let furigana = state.bank.add_name_dialog.furigana.trim().to_string();
    let source_tag = trimmed_non_empty(&state.bank.add_name_dialog.source_tag);
    let notes = trimmed_non_empty(&state.bank.add_name_dialog.notes);

    if kanji.is_empty() || furigana.is_empty() {
        state.bank.add_name_dialog.error_msg =
            Some("Kanji and Furigana / Reading are required.".to_string());
        return;
    }
    let input = crate::bank::CustomNameInput {
        kanji: kanji.clone(),
        furigana: furigana.clone(),
        source_tag,
        notes,
    };
    match state.bank.add_custom_name(&input) {
        Ok(_) => {
            crate::dict::lookup::invalidate_scan_cache();
            state.info(format!("Added custom name: {kanji} ({furigana})"));
            state.bank.add_name_dialog.open = false;
        }
        Err(e) => {
            state.bank.add_name_dialog.error_msg = Some(format!("Failed to save custom name: {e}"));
        }
    }
}

fn render_subtle_tag_chip(ui: &mut egui::Ui, tag: &str) -> egui::Response {
    let font_id = egui::FontId::proportional(11.0);
    let text = format!("🏷 {tag}");
    let galley = ui.painter().layout_no_wrap(text, font_id, COLOR_TAG);
    let padding = egui::vec2(6.0, 2.0);
    let size = galley.size() + padding * 2.0;
    let (chip_rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let hovered = response.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let (bg, border) = if hovered {
        (COLOR_TAG_HOVER_BG, COLOR_TAG_HOVER_STROKE)
    } else {
        (COLOR_TAG_BG, COLOR_TAG_STROKE)
    };
    ui.painter()
        .rect(chip_rect, 0.0, bg, egui::Stroke::new(1.5_f32, border));
    ui.painter().galley(
        chip_rect.min + padding,
        galley,
        if hovered { COLOR_TERM } else { COLOR_TAG },
    );
    response.on_hover_text("Click to filter by this tag")
}

fn render_close_button(ui: &mut egui::Ui, hover_text: &str) -> egui::Response {
    let size = egui::vec2(20.0, 20.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let hovered = resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let (bg, stroke_color, border_color) = if hovered {
        (theme::BUTTON_DANGER_HOVER, theme::DANGER_TEXT, theme::BRICK)
    } else {
        (COLOR_TAG_BG, COLOR_TAG, COLOR_TAG_STROKE)
    };
    ui.painter().rect_filled(rect, 0.0, bg);
    ui.painter()
        .rect_stroke(rect, 0.0, egui::Stroke::new(1.5_f32, border_color));
    let center = rect.center();
    let arm = 3.5;
    let stroke = egui::Stroke::new(1.4_f32, stroke_color);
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
    resp.on_hover_text(hover_text)
}

#[cfg(test)]
fn format_friendly_timestamp(ms: i64) -> String {
    crate::bank::format_friendly_timestamp_with_day(ms, crate::bank::current_local_day())
}

fn paint_delete_button(painter: &egui::Painter, rect: egui::Rect, hovered: bool) {
    let (bg, icon_color) = if hovered {
        (theme::BUTTON_DANGER_HOVER, theme::DANGER_TEXT)
    } else {
        (COLOR_TAG_BG, COLOR_TAG)
    };
    theme::paint_bevel(
        painter,
        rect,
        theme::BevelStyle {
            fill: bg,
            pressed: false,
            unit: 1.0,
        },
    );
    paint_trash_icon(painter, rect.center(), icon_color);
}

fn paint_trash_icon(painter: &egui::Painter, center: egui::Pos2, icon_color: Color32) {
    let stroke = egui::Stroke::new(1.4_f32, icon_color);
    let handle = egui::Rect::from_min_max(
        center + egui::vec2(-2.5, -7.0),
        center + egui::vec2(2.5, -5.5),
    );
    painter.rect_stroke(handle, 0.5, stroke);

    const OUTER_SEGS: &[([f32; 2], [f32; 2])] = &[
        ([-6.5, -5.0], [6.5, -5.0]),
        ([-5.0, -3.5], [-4.0, 6.0]),
        ([-4.0, 6.0], [4.0, 6.0]),
        ([4.0, 6.0], [5.0, -3.5]),
    ];
    OUTER_SEGS.iter().for_each(|&([x1, y1], [x2, y2])| {
        painter.line_segment(
            [center + egui::vec2(x1, y1), center + egui::vec2(x2, y2)],
            stroke,
        );
    });

    let inner_stroke = egui::Stroke::new(1.0_f32, icon_color);
    [-1.5_f32, 1.5_f32].into_iter().for_each(|x| {
        painter.line_segment(
            [center + egui::vec2(x, -1.5), center + egui::vec2(x, 4.0)],
            inner_stroke,
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_friendly_timestamp_formats_valid_string() {
        let ts = 1_700_000_000_000_i64; // arbitrary valid unix timestamp
        let formatted = format_friendly_timestamp(ts);
        assert!(!formatted.is_empty());
        assert!(formatted.contains(':'));
    }

    #[test]
    fn test_bank_headword_reading_job_baseline_alignment() {
        let ctx = egui::Context::default();
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            "noto_sans_jp".to_owned(),
            egui::FontData::from_static(include_bytes!("../../assets/NotoSansJP-Regular.ttf")),
        );
        fonts.families.insert(
            egui::FontFamily::Name("GothicCJK".into()),
            vec!["noto_sans_jp".to_owned()],
        );
        ctx.set_fonts(fonts);
        ctx.begin_frame(egui::RawInput::default());

        let job = build_headword_reading_job(
            &crate::dict::models::TermKey::new("暗い", "くらい"),
            &crate::dict::render::HeadwordStyle {
                term_size: 19.0,
                reading_size: 15.0,
                term_color: COLOR_TERM,
                reading_color: COLOR_READING,
            },
        );
        let galley = ctx.fonts(|f| f.layout_job(job));
        assert_eq!(galley.rows.len(), 1);
        let baseline_y = galley.rows[0].glyphs[0].pos.y;
        for g in &galley.rows[0].glyphs {
            assert!(
                (g.pos.y - baseline_y).abs() < f32::EPSILON,
                "Compact row glyph '{}' pos.y ({}) did not match headword baseline ({})",
                g.chr,
                g.pos.y,
                baseline_y
            );
        }
    }

    #[test]
    fn test_draw_tag_row_renders_and_editing_initializes() {
        let ctx = egui::Context::default();
        ctx.begin_frame(egui::RawInput::default());
        let mut state = AppState::default();
        let entry = BankEntryMeta {
            id: 1,
            created_at: 1_700_000_000_000,
            term: "除外".into(),
            reading: "じょがい".into(),
            definition_text: "exception".into(),
            definition_json: "".into(),
            sentence: "".into(),
            word_range: (0, 0),
            has_screenshot: false,
            tag: Some("インタールード".into()),
            twitch_clip_url: None,
        };

        egui::CentralPanel::default().show(&ctx, |ui| {
            draw_tag_row(ui, &mut state, &entry);
        });
        assert!(state.bank.editing_tag.is_none());
    }

    #[test]
    fn test_bank_row_virtualization_renders_only_viewport_subset() {
        let ctx = egui::Context::default();
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            "noto_sans_jp".to_owned(),
            egui::FontData::from_static(include_bytes!("../../assets/NotoSansJP-Regular.ttf")),
        );
        fonts.families.insert(
            egui::FontFamily::Name("GothicCJK".into()),
            vec!["noto_sans_jp".to_owned()],
        );
        ctx.set_fonts(fonts);

        let mut state = AppState::default();
        state.bank.window_open = true;
        for i in 0..200i64 {
            state.bank.entries.push(BankEntryMeta {
                id: i + 1,
                created_at: 1_700_000_000_000 + i * 1_000,
                term: format!("単語{i}"),
                reading: "たんご".into(),
                definition_text: "word".into(),
                definition_json: r#"{"term":"単語","reading":"たんご","sequence":1,"pitches":[],"glossary":["word"]}"#.into(),
                sentence: format!("これは単語{i}の例文です。"),
                word_range: (3, 5),
                has_screenshot: false,
                tag: Some(if i % 2 == 0 {
                    "Xenogears".into()
                } else {
                    "Grandia".into()
                }),
                twitch_clip_url: None,
            });
        }

        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 700.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input.clone(), |ctx| {
            draw_contents(&mut state, ctx);
        });

        let measured_full = state.bank.card_heights.len();
        assert!(
            measured_full > 0 && measured_full < 30,
            "expected row virtualization to measure only viewport+overscan subset of 200 cards, got {measured_full}"
        );

        // Switching to compact mode clears old heights and virtualizes compact rows too.
        state.bank.compact_mode = true;
        let _ = ctx.run(input, |ctx| {
            draw_contents(&mut state, ctx);
        });
        let measured_compact = state.bank.card_heights.len();
        assert!(
            measured_compact > 0 && measured_compact < 60,
            "expected compact row virtualization to measure only viewport+overscan subset of 200 cards, got {measured_compact}"
        );
    }
}
