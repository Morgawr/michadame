use crate::app::AppState;
use crate::ocr::models::{CachedOcrGlyph, HoveredOcrCharKey, OcrBox, OcrBoxLayoutKey, ParsedLine};
use eframe::egui;
use std::collections::HashMap;
use std::time::{Duration, Instant};

const MAX_CACHED_OCR_BOX_LAYOUTS: usize = 128;
const POPUP_GRACE_PERIOD: Duration = Duration::from_millis(450);

struct MineEntryData {
    request: crate::bank::MineRequest,
    term: String,
    reading: String,
    tag: Option<String>,
}

struct OverlayFrameContext {
    video_rect: egui::Rect,
    quantized_rect: [i32; 4],
    ppp_bits: u32,
    pointer_pos: Option<egui::Pos2>,
    deck_mode: bool,
    overlay_blocked: bool,
    pointer_in_popup: bool,
    hide_for_mining_capture: bool,
    hide_boxes_for_screenshot: bool,
}

#[derive(Default)]
struct BoxPassResult {
    hovered_any_box: bool,
    tapped_word: bool,
    copied: Option<(usize, String)>,
    dismissed_box_idx: Option<usize>,
}

struct SingleBoxOutcome {
    is_hovered: bool,
    tapped_word: bool,
    copied: Option<(usize, String)>,
    dismissed: bool,
}

#[derive(Clone, Copy)]
enum BoxVisualState {
    RecentlyCopied,
    Active,
    Idle,
}

struct BoxPaintContext {
    box_idx: usize,
    ocr_generation: u64,
    boxes_revision: u64,
    video_rect: egui::Rect,
    quantized_video_rect: [i32; 4],
    pixels_per_point_bits: u32,
    box_rect: egui::Rect,
    text_color: egui::Color32,
}

#[derive(Clone, Copy)]
struct LineLayoutMetrics {
    video_rect: egui::Rect,
    line_rect: egui::Rect,
    text_color: egui::Color32,
    is_vertical: bool,
}

#[derive(Clone, Copy)]
struct CharCellQuery {
    index: usize,
    total: usize,
}

#[derive(Clone, Copy)]
struct GlyphFitSpec {
    character: char,
    cell: egui::Rect,
    font_size: f32,
    color: egui::Color32,
}

struct VisibleBoxPaintSpec {
    idx: usize,
    box_rect: egui::Rect,
    visual_state: BoxVisualState,
}

struct HoverKeyInput {
    pos: egui::Pos2,
    video_rect: egui::Rect,
    dict_gen_sig: (u64, bool, u64, u64, u64),
    mining_tag_hash: u64,
}

struct HoverLookupQuery {
    pos: egui::Pos2,
    video_rect: egui::Rect,
    tapped_word: bool,
}

enum HoverLookupAction {
    StationaryRefresh,
    Matched(Box<LookupMatchOutcome>),
    GracePeriod,
}

struct DictDbHandles {
    db: std::sync::Arc<std::sync::Mutex<Option<crate::dict::database::DictDatabase>>>,
    freq_db: std::sync::Arc<std::sync::Mutex<Option<crate::dict::frequency::FreqDatabase>>>,
    pitch_db: std::sync::Arc<std::sync::Mutex<Option<crate::dict::pitch::PitchDatabase>>>,
}

#[derive(Clone, Copy)]
struct AxisSpanBounds {
    video_origin: f32,
    video_len: f32,
    line_min: f32,
    line_len: f32,
}

struct LookupMatchOutcome {
    matched_box_idx: usize,
    matched_char_idx: usize,
    new_popup: crate::dict::models::DictPopupState,
    candidate_hover_key: Option<HoveredOcrCharKey>,
}

/// Returns the mining status and headword of the top-most dictionary entry (`entries[0]`)
/// in the currently open OCR dictionary popup, or `None` if no popup is open.
pub fn top_popup_entry_mine_info(state: &AppState) -> Option<(crate::bank::MineStatus, String)> {
    let popup = state.dict.popup.as_ref()?;
    let first = popup.entries.first()?;
    let status = popup.with_cached_sentence(|sentence, _| state.bank.status(first, sentence));
    Some((status, first.term.clone()))
}

fn write_clipboard_text(clipboard: &mut Option<arboard::Clipboard>, text: String) {
    if clipboard.is_none() {
        *clipboard = arboard::Clipboard::new().ok();
    }
    let failed = match clipboard.as_mut() {
        Some(cb) => cb.set_text(text.clone()).is_err(),
        None => true,
    };
    if !failed {
        return;
    }
    *clipboard = arboard::Clipboard::new().ok();
    if let Some(cb) = clipboard.as_mut() {
        let _ = cb.set_text(text);
    }
}

fn run_clipboard_worker(rx: crossbeam_channel::Receiver<String>) {
    let mut clipboard = arboard::Clipboard::new().ok();
    while let Ok(mut latest) = rx.recv() {
        while let Ok(newer) = rx.try_recv() {
            latest = newer;
        }
        write_clipboard_text(&mut clipboard, latest);
    }
}

fn enqueue_ocr_clipboard_copy(text: String) -> Result<(), &'static str> {
    static CLIPBOARD_TX: std::sync::OnceLock<Option<crossbeam_channel::Sender<String>>> =
        std::sync::OnceLock::new();
    let tx_opt = CLIPBOARD_TX.get_or_init(|| {
        let (tx, rx) = crossbeam_channel::bounded::<String>(16);
        std::thread::Builder::new()
            .name("ocr-clipboard".into())
            .spawn(move || run_clipboard_worker(rx))
            .ok()
            .map(|_| tx)
    });
    let Some(tx) = tx_opt.as_ref() else {
        return Err("Clipboard worker unavailable");
    };
    match tx.try_send(text) {
        Ok(()) => Ok(()),
        Err(crossbeam_channel::TrySendError::Full(text)) => tx
            .send(text)
            .map_err(|_| "Background clipboard worker disconnected"),
        Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
            Err("Background clipboard worker disconnected")
        }
    }
}

#[inline]
fn hash_optional_str(val: Option<&str>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    val.hash(&mut hasher);
    hasher.finish()
}

#[inline]
fn quantize_video_rect(rect: egui::Rect) -> [i32; 4] {
    [
        (rect.min.x * 16.0).round() as i32,
        (rect.min.y * 16.0).round() as i32,
        (rect.max.x * 16.0).round() as i32,
        (rect.max.y * 16.0).round() as i32,
    ]
}

fn extract_popup_mine_entry(state: &AppState, idx: usize) -> Option<MineEntryData> {
    let tag = state.bank.mining_tag();
    let popup = state.dict.popup.as_ref()?;
    let entry = popup.entries.get(idx)?;
    let request = crate::bank::MineRequest::from_lookup(
        entry,
        &popup.source_text,
        popup.char_range,
        tag.clone(),
    );
    Some(MineEntryData {
        request,
        term: entry.term.clone(),
        reading: entry.reading.clone(),
        tag,
    })
}

fn request_mine_twitch_clip(state: &mut AppState, ctx: &egui::Context, entry: &MineEntryData) {
    let clip_title =
        crate::twitch::clips::format_clip_title(&crate::twitch::clips::ClipTitleInput {
            term: entry.term.clone(),
            reading: entry.reading.clone(),
            tag: entry.tag.clone(),
        });
    let request_id = entry.request.request_id;
    match state.twitch.request_clip(clip_title, Some(request_id), ctx) {
        Ok(()) => state.info(format!(
            "Creating Twitch clip for '{}' (buffering {}s)...",
            entry.term,
            crate::twitch::clips::PRE_CLIP_BUFFER.as_secs()
        )),
        Err(e) => state.error(format!("Could not create Twitch clip: {e}")),
    }
}

/// Triggers mining (`+`) or mining with a 20s Twitch clip (`++`) for the entry at `idx`
/// in the currently open dictionary popup. Returns `true` if a mine request was queued.
pub fn execute_popup_mine_action(
    state: &mut AppState,
    ctx: &egui::Context,
    idx: usize,
    with_clip: bool,
) -> bool {
    let Some(entry) = extract_popup_mine_entry(state, idx) else {
        return false;
    };
    if !state.bank.request_mine(entry.request.clone()) {
        state.error("Another word is still being mined, try again.");
        ctx.request_repaint();
        return false;
    }
    if with_clip && state.steam_deck.is_none() {
        request_mine_twitch_clip(state, ctx, &entry);
    }
    ctx.request_repaint();
    true
}

/// Returns `true` when mouse/keyboard input passthrough ("hooked" mode) is active
/// for Gamescope, PC-88, or PC-98.
pub fn is_input_passthrough_active(state: &AppState) -> bool {
    state
        .gamescope_hook
        .as_ref()
        .is_some_and(|h| h.is_active && h.passthrough_enabled)
        || (state.pc88.is_active && state.pc88.passthrough_enabled)
        || (state.pc98.is_active && state.pc98.passthrough_enabled)
}

fn clear_crt_popup_primitives(state: &mut AppState) {
    if !state.ocr.internal.had_popup_primitives {
        return;
    }
    if let Some(ref r) = state.crt_renderer {
        r.lock().unwrap().popup_primitives.clear();
    }
    state.ocr.internal.had_popup_primitives = false;
}

fn clear_inactive_overlay(state: &mut AppState, clear_popup: bool) {
    state.ocr.is_box_hovered = false;
    state.ocr.internal.last_hovered_char = None;
    if clear_popup {
        state.dict.popup = None;
        if let Some(deck) = &mut state.steam_deck {
            deck.pinned_dictionary = false;
        }
    }
    clear_crt_popup_primitives(state);
}

fn is_modal_dialog_open(state: &AppState) -> bool {
    state.ui.show_quit_dialog
        || state.ui.show_stop_stream_dialog
        || state.ui.show_first_run_dialog
        || (!state.ui.control_window_open
            && state.config_load_error.is_some()
            && !state.ui.dismissed_config_error)
}

fn update_copy_feedback_timer(state: &mut AppState, overlay_blocked: bool) {
    if overlay_blocked {
        if let Some(ref mut feedback_time) = state.ocr.internal.copy_feedback_time {
            *feedback_time = Instant::now();
        }
        return;
    }
    let expired = state
        .ocr
        .internal
        .copy_feedback_time
        .is_some_and(|t| t.elapsed().as_millis() > 1500);
    if expired {
        state.ocr.last_copied_index = None;
        state.ocr.internal.copy_feedback_time = None;
    }
}

fn resolve_pointer_pos(ui: &egui::Ui) -> Option<egui::Pos2> {
    ui.input(|i| {
        i.pointer
            .hover_pos()
            .or(i.pointer.interact_pos())
            .or(i.pointer.latest_pos())
    })
}

fn build_overlay_frame_context(
    ui: &egui::Ui,
    state: &AppState,
    video_rect: egui::Rect,
) -> OverlayFrameContext {
    let overlay_blocked = state.whiteboard.open || is_modal_dialog_open(state);
    let pointer_pos = resolve_pointer_pos(ui);
    let pointer_in_popup = !overlay_blocked
        && pointer_pos.is_some_and(|pos| {
            state
                .dict
                .popup
                .as_ref()
                .is_some_and(|p| p.contains_pointer(pos))
        });
    OverlayFrameContext {
        video_rect,
        quantized_rect: quantize_video_rect(video_rect),
        ppp_bits: ui.ctx().pixels_per_point().to_bits(),
        pointer_pos,
        deck_mode: state.steam_deck.is_some(),
        overlay_blocked,
        pointer_in_popup,
        hide_for_mining_capture: state.bank.has_pending() && state.whiteboard.is_visible(),
        hide_boxes_for_screenshot: state.screenshot.has_pending(),
    }
}

fn box_screen_rect(video_rect: egui::Rect, ocr_box: &OcrBox) -> egui::Rect {
    let min_x = video_rect.min.x + (ocr_box.center_x - ocr_box.width / 2.0) * video_rect.width();
    let min_y = video_rect.min.y + (ocr_box.center_y - ocr_box.height / 2.0) * video_rect.height();
    let max_x = video_rect.min.x + (ocr_box.center_x + ocr_box.width / 2.0) * video_rect.width();
    let max_y = video_rect.min.y + (ocr_box.center_y + ocr_box.height / 2.0) * video_rect.height();
    egui::Rect::from_min_max(egui::pos2(min_x, min_y), egui::pos2(max_x, max_y))
}

fn line_screen_rect(video_rect: egui::Rect, line: &ParsedLine) -> egui::Rect {
    let min_x = video_rect.min.x + (line.center_x - line.width / 2.0) * video_rect.width();
    let min_y = video_rect.min.y + (line.center_y - line.height / 2.0) * video_rect.height();
    let max_x = video_rect.min.x + (line.center_x + line.width / 2.0) * video_rect.width();
    let max_y = video_rect.min.y + (line.center_y + line.height / 2.0) * video_rect.height();
    egui::Rect::from_min_max(egui::pos2(min_x, min_y), egui::pos2(max_x, max_y))
}

fn box_visual_style(state: BoxVisualState) -> (egui::Stroke, egui::Color32) {
    match state {
        BoxVisualState::RecentlyCopied => (
            egui::Stroke::new(2.5_f32, egui::Color32::from_rgb(46, 204, 113)),
            egui::Color32::from_rgba_unmultiplied(46, 204, 113, 80),
        ),
        BoxVisualState::Active => (
            egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(255, 215, 0)),
            egui::Color32::from_rgba_unmultiplied(14, 16, 22, 250),
        ),
        BoxVisualState::Idle => (
            egui::Stroke::new(
                1.5_f32,
                egui::Color32::from_rgba_unmultiplied(66, 133, 244, 210),
            ),
            egui::Color32::from_rgba_unmultiplied(66, 133, 244, 35),
        ),
    }
}

fn paint_visible_ocr_box(
    ui: &egui::Ui,
    state: &mut AppState,
    spec: VisibleBoxPaintSpec,
    ctx: &OverlayFrameContext,
) {
    let (stroke, fill) = box_visual_style(spec.visual_state);
    ui.painter().rect(spec.box_rect, 4.0, fill, stroke);
    if !matches!(spec.visual_state, BoxVisualState::Active) {
        return;
    }
    let paint_ctx = BoxPaintContext {
        box_idx: spec.idx,
        ocr_generation: state.ocr.current_generation(),
        boxes_revision: state.ocr.internal.boxes_revision,
        video_rect: ctx.video_rect,
        quantized_video_rect: ctx.quantized_rect,
        pixels_per_point_bits: ctx.ppp_bits,
        box_rect: spec.box_rect,
        text_color: egui::Color32::from_rgb(240, 243, 246),
    };
    let ocr_box = &state.ocr.boxes[spec.idx];
    let cache = &mut state.ocr.internal.box_glyph_cache;
    paint_ocr_box_cached(ui.painter(), ocr_box, &paint_ctx, cache);
}

fn attach_fallback_tooltip(response: egui::Response, state: &AppState, idx: usize) {
    let hint_label = if state.ocr.is_constant_scanning_active() {
        "📋 Click to copy"
    } else {
        "📋 Click to copy | Right-click to dismiss"
    };
    let tooltip_text = &state.ocr.boxes[idx].text;
    response.on_hover_ui(|ui| {
        ui.label(egui::RichText::new(tooltip_text).size(16.0).strong());
        ui.label(egui::RichText::new(hint_label).italics().weak());
    });
}

fn interact_box_response(ui: &mut egui::Ui, idx: usize, box_rect: egui::Rect) -> egui::Response {
    let box_id = ui.id().with("ocr_box").with(idx);
    let sense = egui::Sense {
        click: true,
        drag: false,
        focusable: false,
    };
    ui.interact(box_rect, box_id, sense)
}

fn resolve_box_visual_state(state: &AppState, idx: usize, is_active_box: bool) -> BoxVisualState {
    if state.ocr.last_copied_index == Some(idx) {
        BoxVisualState::RecentlyCopied
    } else if is_active_box {
        BoxVisualState::Active
    } else {
        BoxVisualState::Idle
    }
}

fn maybe_paint_ocr_box(
    ui: &egui::Ui,
    state: &mut AppState,
    spec: VisibleBoxPaintSpec,
    ctx: &OverlayFrameContext,
) {
    if state.ocr.hide_overlay || ctx.hide_for_mining_capture || ctx.hide_boxes_for_screenshot {
        return;
    }
    paint_visible_ocr_box(ui, state, spec, ctx);
}

fn interact_single_ocr_box(
    ui: &mut egui::Ui,
    state: &mut AppState,
    idx: usize,
    ctx: &OverlayFrameContext,
) -> SingleBoxOutcome {
    let box_rect = box_screen_rect(ctx.video_rect, &state.ocr.boxes[idx]);
    let response = interact_box_response(ui, idx, box_rect);
    let can_interact = !ctx.pointer_in_popup && !ctx.overlay_blocked;
    let is_hovered = (response.hovered() || (ctx.deck_mode && response.clicked())) && can_interact;
    let is_active_popup = state
        .dict
        .popup
        .as_ref()
        .is_some_and(|p| box_rect.expand(2.0).contains(p.word_rect.center()));
    if is_hovered && !crate::ui::video_player::is_software_mouse_active(state, true) {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let visual_state = resolve_box_visual_state(state, idx, is_hovered || is_active_popup);
    let spec = VisibleBoxPaintSpec {
        idx,
        box_rect,
        visual_state,
    };
    maybe_paint_ocr_box(ui, state, spec, ctx);
    let clicked = response.clicked() && can_interact;
    let copied = (clicked && !ctx.deck_mode).then(|| (idx, state.ocr.boxes[idx].text.clone()));
    let dismissed =
        !state.ocr.is_constant_scanning_active() && response.secondary_clicked() && can_interact;
    if state.dict.installed_metadata.is_none() && !ctx.overlay_blocked {
        attach_fallback_tooltip(response, state, idx);
    }
    SingleBoxOutcome {
        is_hovered,
        tapped_word: clicked && ctx.deck_mode,
        copied,
        dismissed,
    }
}

fn draw_and_interact_ocr_boxes(
    ui: &mut egui::Ui,
    state: &mut AppState,
    ctx: &OverlayFrameContext,
) -> BoxPassResult {
    let mut pass = BoxPassResult::default();
    for idx in 0..state.ocr.boxes.len() {
        let outcome = interact_single_ocr_box(ui, state, idx, ctx);
        pass.hovered_any_box |= outcome.is_hovered;
        pass.tapped_word |= outcome.tapped_word;
        if outcome.dismissed {
            pass.dismissed_box_idx = Some(idx);
        }
        if let Some(copied) = outcome.copied {
            pass.copied = Some(copied);
        }
    }
    pass
}

fn raw_line_matches_removed_line(bl: &ParsedLine, l: &ParsedLine) -> bool {
    let exact_match = bl.text == l.text
        && (bl.center_x - l.center_x).abs() < 1e-4
        && (bl.center_y - l.center_y).abs() < 1e-4;
    let min_x = bl.center_x - bl.width * 0.5;
    let max_x = bl.center_x + bl.width * 0.5;
    let min_y = bl.center_y - bl.height * 0.5;
    let max_y = bl.center_y + bl.height * 0.5;
    let trimmed = l.text.trim();
    let contained_match = !trimmed.is_empty()
        && l.center_x >= min_x - 1e-3
        && l.center_x <= max_x + 1e-3
        && l.center_y >= min_y - 1e-3
        && l.center_y <= max_y + 1e-3
        && bl.text.contains(trimmed);
    exact_match || contained_match
}

fn dismiss_ocr_box(state: &mut AppState, dismiss_idx: usize) {
    if dismiss_idx >= state.ocr.boxes.len() {
        return;
    }
    let removed = state.ocr.boxes.remove(dismiss_idx);
    state.ocr.raw_lines.retain(|l| {
        !removed
            .lines
            .iter()
            .any(|bl| raw_line_matches_removed_line(bl, l))
    });
    match state.ocr.last_copied_index {
        Some(last_idx) if last_idx == dismiss_idx => state.ocr.last_copied_index = None,
        Some(last_idx) if last_idx > dismiss_idx => {
            state.ocr.last_copied_index = Some(last_idx - 1);
        }
        _ => {}
    }
    state.ocr.invalidate_overlay_caches();
    state.dict.popup = None;
    if state.ocr.boxes.is_empty() {
        state.ocr.last_scan_time = None;
    }
}

fn apply_clipboard_copy_action(state: &mut AppState, copied: (usize, String)) {
    let (idx, text) = copied;
    match enqueue_ocr_clipboard_copy(text.clone()) {
        Ok(()) => {
            state.info(format!("Copied: {text}"));
            state.ocr.last_copied_index = Some(idx);
            state.ocr.internal.copy_feedback_time = Some(Instant::now());
        }
        Err(e) => state.error(format!("Failed to copy to clipboard: {e}")),
    }
}

fn apply_popup_grace_period(ui: &egui::Ui, state: &mut AppState) {
    state.ocr.internal.last_hovered_char = None;
    let Some(ref popup) = state.dict.popup else {
        return;
    };
    let elapsed = popup.last_hover_time.elapsed();
    if elapsed < POPUP_GRACE_PERIOD {
        ui.ctx()
            .request_repaint_after(POPUP_GRACE_PERIOD.saturating_sub(elapsed));
    } else {
        state.dict.popup = None;
    }
}

fn apply_or_merge_popup(state: &mut AppState, new_popup: crate::dict::models::DictPopupState) {
    match state.dict.popup.as_mut() {
        Some(current)
            if current.source_text == new_popup.source_text
                && current.char_range == new_popup.char_range =>
        {
            current.word_rect = new_popup.word_rect;
            current.extra_word_rects = new_popup.extra_word_rects;
            current.box_rect = new_popup.box_rect;
            current.entries = new_popup.entries;
            current.last_hover_time = new_popup.last_hover_time;
            current.last_word_hover_time = new_popup.last_word_hover_time;
        }
        _ => state.dict.popup = Some(new_popup),
    }
}

fn apply_lookup_match(
    ui: &egui::Ui,
    state: &mut AppState,
    matched: LookupMatchOutcome,
    pos: egui::Pos2,
) {
    let wait = state.dict.popup.as_ref().and_then(|current| {
        crate::dict::popup::popup_switch_wait(
            current,
            &matched.new_popup,
            pos,
            crate::dict::popup::POPUP_SWITCH_DELAY,
        )
    });
    if let Some(remaining) = wait {
        state.ocr.internal.last_hovered_char = None;
        ui.ctx().request_repaint_after(remaining);
        return;
    }
    apply_or_merge_popup(state, matched.new_popup);
    state.ocr.internal.last_hovered_char = matched
        .candidate_hover_key
        .filter(|k| k.box_idx == matched.matched_box_idx && k.char_idx == matched.matched_char_idx);
}

fn build_candidate_hover_key(state: &AppState, input: &HoverKeyInput) -> Option<HoveredOcrCharKey> {
    let (box_idx, char_idx) =
        crate::dict::lookup::resolve_ocr_hover_char(input.pos, &state.ocr.boxes, input.video_rect)?;
    Some(HoveredOcrCharKey {
        ocr_generation: state.ocr.current_generation(),
        boxes_revision: state.ocr.internal.boxes_revision,
        boxes_len: state.ocr.boxes.len(),
        box_idx,
        box_fingerprint: state.ocr.boxes[box_idx].layout_fingerprint(),
        char_idx,
        video_rect_bits: [
            input.video_rect.min.x.to_bits(),
            input.video_rect.min.y.to_bits(),
            input.video_rect.max.x.to_bits(),
            input.video_rect.max.y.to_bits(),
        ],
        dict_gen_sig: input.dict_gen_sig,
        mining_tag_hash: input.mining_tag_hash,
    })
}

fn build_dict_gen_sig(
    db: Option<&crate::dict::database::DictDatabase>,
    freq_db: Option<&crate::dict::frequency::FreqDatabase>,
    pitch_db: Option<&crate::dict::pitch::PitchDatabase>,
    custom_names_gen: u64,
) -> (u64, bool, u64, u64, u64) {
    (
        db.map_or(0, |d| d.generation),
        db.and_then(|d| d.particle_index()).is_some(),
        freq_db.map_or(0, |f| f.generation),
        pitch_db.map_or(0, |p| p.generation),
        custom_names_gen,
    )
}

fn is_stationary_hover(
    state: &AppState,
    candidate_hover_key: Option<HoveredOcrCharKey>,
    tapped_word: bool,
) -> bool {
    !tapped_word
        && state.dict.popup.is_some()
        && candidate_hover_key.is_some()
        && state.ocr.internal.last_hovered_char == candidate_hover_key
}

fn lookup_result_to_hover_action(
    lookup: Option<(usize, usize, crate::dict::models::DictPopupState)>,
    candidate_hover_key: Option<HoveredOcrCharKey>,
) -> HoverLookupAction {
    match lookup {
        Some((matched_box_idx, matched_char_idx, new_popup)) => {
            HoverLookupAction::Matched(Box::new(LookupMatchOutcome {
                matched_box_idx,
                matched_char_idx,
                new_popup,
                candidate_hover_key,
            }))
        }
        None => HoverLookupAction::GracePeriod,
    }
}

fn evaluate_hover_lookup(state: &AppState, query: HoverLookupQuery) -> HoverLookupAction {
    let db_guard = state.dict.db.lock().ok();
    let db = db_guard.as_ref().and_then(|g| g.as_ref());
    let freq_guard = state.dict.freq_db.lock().ok();
    let freq_db = freq_guard.as_ref().and_then(|g| g.as_ref());
    let pitch_guard = state.dict.pitch_db.lock().ok();
    let pitch_db = pitch_guard.as_ref().and_then(|g| g.as_ref());
    let current_tag = state.bank.mining_tag();
    let dict_gen_sig =
        build_dict_gen_sig(db, freq_db, pitch_db, state.bank.custom_names_generation);
    let candidate_hover_key = build_candidate_hover_key(
        state,
        &HoverKeyInput {
            pos: query.pos,
            video_rect: query.video_rect,
            dict_gen_sig,
            mining_tag_hash: hash_optional_str(current_tag.as_deref()),
        },
    );
    if is_stationary_hover(state, candidate_hover_key, query.tapped_word) {
        return HoverLookupAction::StationaryRefresh;
    }
    let lookup_ctx = crate::dict::lookup::LookupContext {
        db,
        freq_db,
        pitch_db,
        deinflector: crate::dict::global_deinflector(),
        custom_names: &state.bank.custom_names,
        current_tag: current_tag.as_deref(),
        custom_names_gen: state.bank.custom_names_generation,
    };
    let lookup = crate::dict::lookup::lookup_word_at_pointer_with_pitch_and_char(
        query.pos,
        &state.ocr.boxes,
        query.video_rect,
        &lookup_ctx,
    );
    lookup_result_to_hover_action(lookup, candidate_hover_key)
}

fn perform_box_hover_lookup(
    ui: &egui::Ui,
    state: &mut AppState,
    ctx: &OverlayFrameContext,
    tapped_word: bool,
) {
    let Some(pos) = ctx.pointer_pos else {
        return;
    };
    let has_db = state.dict.db.lock().is_ok_and(|g| g.is_some());
    if !has_db && state.bank.custom_names.is_empty() {
        return;
    }
    let query = HoverLookupQuery {
        pos,
        video_rect: ctx.video_rect,
        tapped_word,
    };
    match evaluate_hover_lookup(state, query) {
        HoverLookupAction::StationaryRefresh => {
            if let Some(current) = state.dict.popup.as_mut() {
                let now = Instant::now();
                current.last_hover_time = now;
                current.last_word_hover_time = now;
            }
        }
        HoverLookupAction::Matched(matched) => apply_lookup_match(ui, state, *matched, pos),
        HoverLookupAction::GracePeriod => apply_popup_grace_period(ui, state),
    }
}

fn update_deck_pin_state(
    ui: &egui::Ui,
    state: &mut AppState,
    ctx: &OverlayFrameContext,
    pass: &BoxPassResult,
) {
    if pass.tapped_word {
        state.steam_deck.as_mut().unwrap().pinned_dictionary = true;
        state.dict.popup = None;
        state.ocr.internal.last_hovered_char = None;
        return;
    }
    let dismissed_outside = ctx.deck_mode
        && ui.input(|i| i.pointer.primary_clicked())
        && !ctx.pointer_in_popup
        && !pass.hovered_any_box
        && !ctx.overlay_blocked;
    if dismissed_outside {
        state.dict.popup = None;
        state.ocr.internal.last_hovered_char = None;
        state.steam_deck.as_mut().unwrap().pinned_dictionary = false;
    }
}

fn update_dictionary_hover_state(
    ui: &egui::Ui,
    state: &mut AppState,
    ctx: &OverlayFrameContext,
    pass: &BoxPassResult,
) {
    if ctx.overlay_blocked {
        if let Some(ref mut popup) = state.dict.popup {
            popup.touch_all_hover_times(Instant::now());
        }
    }
    let is_popup_hovered = !ctx.overlay_blocked
        && (ctx.pointer_in_popup
            || state
                .dict
                .popup
                .as_ref()
                .is_some_and(|p| p.is_any_hovered()));
    update_deck_pin_state(ui, state, ctx, pass);
    let pinned = state
        .steam_deck
        .as_ref()
        .is_some_and(|deck| deck.pinned_dictionary);
    let should_update = (pass.tapped_word || !is_popup_hovered)
        && !ctx.overlay_blocked
        && (!pinned || pass.tapped_word);
    if !should_update {
        return;
    }
    if ctx.pointer_pos.is_some() && pass.hovered_any_box {
        perform_box_hover_lookup(ui, state, ctx, pass.tapped_word);
    } else {
        apply_popup_grace_period(ui, state);
    }
}

fn compute_popup_target_rect(
    _ui: &egui::Ui,
    state: &AppState,
    video_rect: egui::Rect,
) -> egui::Rect {
    if !state.dict.popup_under_crt {
        return video_rect;
    }
    let border_crop = [
        state.video.border_crop_left,
        state.video.border_crop_right,
        state.video.border_crop_top,
        state.video.border_crop_bottom,
    ];
    let underscan = [state.video.underscan_x, state.video.underscan_y];
    let overscan = [state.video.overscan_x, state.video.overscan_y];
    let filter = crate::devices::filter_type::CrtFilter::from_u8(
        state.crt_filter.load(std::sync::atomic::Ordering::Relaxed),
    );
    let is_crt_on = filter != crate::devices::filter_type::CrtFilter::Off;
    let retro_pc_frame = is_crt_on && state.video.retro_pc_frame;
    let curvature_active = is_crt_on
        && (filter == crate::devices::filter_type::CrtFilter::Lottes
            || (filter == crate::devices::filter_type::CrtFilter::Halo && state.halo.curvature));
    crate::dict::popup::calculate_crt_popup_safe_area(
        video_rect,
        &crate::dict::popup::CrtSafeAreaParams {
            border_crop,
            underscan,
            overscan,
            retro_pc_frame,
            curvature_active,
        },
    )
}

fn scan_nested_popup_word(
    handles: &DictDbHandles,
    bank: &crate::bank::BankState,
    text: &str,
    char_idx: usize,
) -> Option<(usize, usize, Vec<crate::dict::models::TermEntry>)> {
    let has_db = handles.db.lock().is_ok_and(|g| g.is_some());
    if !has_db && bank.custom_names.is_empty() {
        return None;
    }
    let db_guard = handles.db.lock().ok();
    let db = db_guard.as_ref().and_then(|g| g.as_ref());
    let freq_guard = handles.freq_db.lock().ok();
    let freq_db = freq_guard.as_ref().and_then(|g| g.as_ref());
    let pitch_guard = handles.pitch_db.lock().ok();
    let pitch_db = pitch_guard.as_ref().and_then(|g| g.as_ref());
    let current_tag = bank.mining_tag();
    let lookup_ctx = crate::dict::lookup::LookupContext {
        db,
        freq_db,
        pitch_db,
        deinflector: crate::dict::global_deinflector(),
        custom_names: &bank.custom_names,
        current_tag: current_tag.as_deref(),
        custom_names_gen: bank.custom_names_generation,
    };
    crate::dict::lookup::scan_text_at_char(text, char_idx, &lookup_ctx)
}

fn build_popup_draw_config(
    ui: &egui::Ui,
    state: &AppState,
    ctx: &OverlayFrameContext,
    video_rect: egui::Rect,
) -> crate::dict::popup::PopupDrawConfig {
    let scale = if ctx.deck_mode {
        crate::steam_deck::dictionary_scale(ui.ctx())
    } else {
        1.0
    };
    crate::dict::popup::PopupDrawConfig {
        video_rect,
        show_highlight: !state.ocr.hide_overlay && !ctx.hide_boxes_for_screenshot,
        popup_under_crt: state.dict.popup_under_crt,
        scale,
        can_clip: !ctx.deck_mode && state.twitch.is_stream_live(),
    }
}

fn render_dictionary_popup(
    ui: &mut egui::Ui,
    state: &mut AppState,
    ctx: &OverlayFrameContext,
    target_rect: egui::Rect,
) -> (
    Option<crate::dict::popup::PopupAction>,
    Vec<egui::ClippedPrimitive>,
) {
    if ctx.hide_for_mining_capture {
        return (None, Vec::new());
    }
    let config = build_popup_draw_config(ui, state, ctx, target_rect);
    let popup_sentence = state.dict.popup.as_ref().map(|p| p.cached_sentence_rc().0);
    let bank = &state.bank;
    let handles = DictDbHandles {
        db: state.dict.db.clone(),
        freq_db: state.dict.freq_db.clone(),
        pitch_db: state.dict.pitch_db.clone(),
    };
    let sentence_ref = popup_sentence.as_deref().unwrap_or("");
    let mut callbacks = crate::dict::popup::PopupCallbacks {
        mine_status: |entry: &crate::dict::models::TermEntry| bank.status(entry, sentence_ref),
        is_mined: |entry: &crate::dict::models::TermEntry| bank.is_entry_mined(entry),
        lookup_fn: Some(|text: &str, char_idx: usize| {
            scan_nested_popup_word(&handles, bank, text, char_idx)
        }),
    };
    crate::dict::popup::draw_dict_popup_with_lookup(
        ui,
        &mut state.dict.popup,
        &config,
        &mut callbacks,
    )
}

fn sync_crt_popup_primitives(state: &mut AppState, popup_primitives: Vec<egui::ClippedPrimitive>) {
    let has_primitives = !popup_primitives.is_empty();
    if !has_primitives && !state.ocr.internal.had_popup_primitives {
        return;
    }
    if let Some(ref r) = state.crt_renderer {
        r.lock().unwrap().popup_primitives = popup_primitives;
    }
    state.ocr.internal.had_popup_primitives = has_primitives;
}

fn delete_popup_custom_name(state: &mut AppState, ctx: &egui::Context, id: i64) {
    if let Err(e) = state.bank.delete_custom_name(id) {
        state.error(format!("Failed to delete custom name: {e}"));
        return;
    }
    state.info("Deleted custom name.");
    state.ocr.internal.last_hovered_char = None;
    let should_close = state
        .dict
        .popup
        .as_mut()
        .is_some_and(|popup| popup.remove_custom_name(id));
    if should_close {
        state.dict.popup = None;
    }
    crate::dict::lookup::invalidate_scan_cache();
    ctx.request_repaint();
}

fn handle_popup_action(
    state: &mut AppState,
    ctx: &egui::Context,
    action: crate::dict::popup::PopupAction,
) {
    match action {
        crate::dict::popup::PopupAction::Mine(idx) => {
            execute_popup_mine_action(state, ctx, idx, false);
        }
        crate::dict::popup::PopupAction::MineAndClip(idx) => {
            execute_popup_mine_action(state, ctx, idx, true);
        }
        crate::dict::popup::PopupAction::DeleteCustomName(id) => {
            delete_popup_custom_name(state, ctx, id);
        }
    }
}

/// Draws the interactive OCR bounding boxes and floating controls on top of the video feed.
pub fn draw_ocr_overlay(ui: &mut egui::Ui, state: &mut AppState, video_rect: egui::Rect) {
    let passthrough_active = is_input_passthrough_active(state);
    if passthrough_active
        || video_rect.width() <= 10.0
        || video_rect.height() <= 10.0
        || state.ocr.boxes.is_empty()
    {
        clear_inactive_overlay(state, passthrough_active || state.ocr.boxes.is_empty());
        return;
    }
    let ctx = build_overlay_frame_context(ui, state, video_rect);
    update_copy_feedback_timer(state, ctx.overlay_blocked);

    let pass = draw_and_interact_ocr_boxes(ui, state, &ctx);
    state.ocr.is_box_hovered = pass.hovered_any_box;

    if let Some(dismiss_idx) = pass.dismissed_box_idx {
        dismiss_ocr_box(state, dismiss_idx);
    }
    if let Some(copied) = pass.copied.clone() {
        apply_clipboard_copy_action(state, copied);
    }
    if pass.dismissed_box_idx.is_some() {
        clear_crt_popup_primitives(state);
        return;
    }

    update_dictionary_hover_state(ui, state, &ctx, &pass);
    let target_rect = compute_popup_target_rect(ui, state, video_rect);
    let (popup_action, popup_primitives) = render_dictionary_popup(ui, state, &ctx, target_rect);
    sync_crt_popup_primitives(state, popup_primitives);
    if let Some(action) = popup_action {
        handle_popup_action(state, ui.ctx(), action);
    }
}

#[inline]
fn ocr_cjk_font_family() -> egui::FontFamily {
    static FAMILY: std::sync::OnceLock<egui::FontFamily> = std::sync::OnceLock::new();
    FAMILY
        .get_or_init(|| egui::FontFamily::Name("GothicCJK".into()))
        .clone()
}

#[inline]
fn quantize_ocr_font_size(size: f32) -> f32 {
    if size >= 2.0 {
        (size * 4.0).floor() * 0.25
    } else {
        size
    }
}

fn build_ocr_box_glyphs(
    painter: &egui::Painter,
    ocr_box: &OcrBox,
    ctx: &BoxPaintContext,
) -> Vec<CachedOcrGlyph> {
    if ocr_box.lines.is_empty() {
        let layout = LineLayoutMetrics {
            video_rect: ctx.video_rect,
            line_rect: ctx.box_rect,
            text_color: ctx.text_color,
            is_vertical: ocr_box.writing_direction.is_vertical(),
        };
        return build_ocr_line_glyphs(painter, &ocr_box.text, &[], &layout);
    }
    ocr_box
        .lines
        .iter()
        .flat_map(|line| {
            let layout = LineLayoutMetrics {
                video_rect: ctx.video_rect,
                line_rect: line_screen_rect(ctx.video_rect, line),
                text_color: ctx.text_color,
                is_vertical: line.writing_direction.is_vertical(),
            };
            build_ocr_line_glyphs(painter, &line.text, &line.char_spans, &layout)
        })
        .collect()
}

fn paint_ocr_box_cached(
    painter: &egui::Painter,
    ocr_box: &OcrBox,
    ctx: &BoxPaintContext,
    cache: &mut HashMap<OcrBoxLayoutKey, Vec<CachedOcrGlyph>>,
) {
    let key = OcrBoxLayoutKey {
        ocr_generation: ctx.ocr_generation,
        boxes_revision: ctx.boxes_revision,
        box_idx: ctx.box_idx,
        box_fingerprint: ocr_box.layout_fingerprint(),
        quantized_video_rect: ctx.quantized_video_rect,
        pixels_per_point_bits: ctx.pixels_per_point_bits,
        color_rgba: ctx.text_color.to_array(),
    };
    if !cache.contains_key(&key) {
        if cache.len() >= MAX_CACHED_OCR_BOX_LAYOUTS {
            cache.clear();
        }
        cache.insert(key, build_ocr_box_glyphs(painter, ocr_box, ctx));
    }
    if let Some(glyphs) = cache.get(&key) {
        for glyph in glyphs {
            // Clipping also covers subpixel rounding and very narrow OCR spans.
            painter.with_clip_rect(glyph.clip_rect).galley(
                glyph.origin,
                glyph.galley.clone(),
                ctx.text_color,
            );
        }
    }
}

fn resolve_axis_span(
    query: CharCellQuery,
    char_spans: &[(f32, f32)],
    axis: AxisSpanBounds,
) -> (f32, f32) {
    if char_spans.len() == query.total {
        let (s0, s1) = char_spans[query.index];
        return (
            axis.video_origin + s0 * axis.video_len,
            axis.video_origin + s1 * axis.video_len,
        );
    }
    let step = axis.line_len / query.total as f32;
    (
        axis.line_min + query.index as f32 * step,
        axis.line_min + (query.index + 1) as f32 * step,
    )
}

fn compute_char_cell_rect(
    query: CharCellQuery,
    char_spans: &[(f32, f32)],
    layout: &LineLayoutMetrics,
) -> egui::Rect {
    let rect = layout.line_rect;
    if layout.is_vertical {
        let axis = AxisSpanBounds {
            video_origin: layout.video_rect.min.y,
            video_len: layout.video_rect.height(),
            line_min: rect.min.y,
            line_len: rect.height().max(0.0),
        };
        let (y0, y1) = resolve_axis_span(query, char_spans, axis);
        return egui::Rect::from_min_max(egui::pos2(rect.min.x, y0), egui::pos2(rect.max.x, y1));
    }
    let axis = AxisSpanBounds {
        video_origin: layout.video_rect.min.x,
        video_len: layout.video_rect.width(),
        line_min: rect.min.x,
        line_len: rect.width().max(0.0),
    };
    let (x0, x1) = resolve_axis_span(query, char_spans, axis);
    egui::Rect::from_min_max(egui::pos2(x0, rect.min.y), egui::pos2(x1, rect.max.y))
}

fn compute_line_font_size(chars: &[char], layout: &LineLayoutMetrics) -> f32 {
    let line_w = layout.line_rect.width().max(0.0);
    let line_h = layout.line_rect.height().max(0.0);
    let effective_count = chars
        .iter()
        .map(|&c| crate::ocr::lens::char_natural_weight(c))
        .sum::<f32>()
        .max(1.0);
    if layout.is_vertical {
        (line_w * 0.85).min(line_h / effective_count * 1.25)
    } else {
        (line_h * 0.85).min(line_w / effective_count * 1.25)
    }
    .min(72.0)
}

fn build_ocr_line_glyphs(
    painter: &egui::Painter,
    text: &str,
    char_spans: &[(f32, f32)],
    layout: &LineLayoutMetrics,
) -> Vec<CachedOcrGlyph> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    let font_size = compute_line_font_size(&chars, layout);
    let total = chars.len();
    chars
        .into_iter()
        .enumerate()
        .filter(|(_, c)| !c.is_whitespace())
        .filter_map(|(index, character)| {
            let cell = compute_char_cell_rect(CharCellQuery { index, total }, char_spans, layout);
            fit_ocr_glyph(
                painter,
                GlyphFitSpec {
                    character,
                    cell,
                    font_size,
                    color: layout.text_color,
                },
            )
        })
        .collect()
}

/// Paints an individual OCR text line character-by-character to guarantee exact alignment
/// with mouse hover coordinates and the dictionary popup highlight box.
#[cfg(test)]
fn paint_ocr_text_line(
    painter: &egui::Painter,
    text: &str,
    char_spans: &[(f32, f32)],
    layout: &LineLayoutMetrics,
) {
    for glyph in build_ocr_line_glyphs(painter, text, char_spans, layout) {
        // Clipping also covers subpixel rounding and very narrow OCR spans.
        painter.with_clip_rect(glyph.clip_rect).galley(
            glyph.origin,
            glyph.galley,
            layout.text_color,
        );
    }
}

/// Fit the actual font ink to its OCR hit cell. Logical minimum font sizes and
/// typographic advance widths can otherwise put visible ink in a neighbor's
/// selection cell, particularly at fractional/high DPI and for punctuation.
fn fit_ocr_glyph(painter: &egui::Painter, spec: GlyphFitSpec) -> Option<CachedOcrGlyph> {
    if !spec.cell.is_finite()
        || spec.cell.width() <= 0.0
        || spec.cell.height() <= 0.0
        || !spec.font_size.is_finite()
        || spec.font_size <= 0.0
    {
        return None;
    }
    let mut font_size = quantize_ocr_font_size(spec.font_size);
    let family = ocr_cjk_font_family();
    // Font rasterization rounds to physical pixels, so remeasure after sizing.
    for attempt in 0..3 {
        let galley = painter.layout_no_wrap(
            spec.character.to_string(),
            egui::FontId::new(font_size, family.clone()),
            spec.color,
        );
        let ink = galley.mesh_bounds;
        if !ink.is_positive() {
            return None;
        }
        let fit = (spec.cell.width() / ink.width())
            .min(spec.cell.height() / ink.height())
            .min(1.0);
        if fit >= 0.999 || attempt == 2 {
            let origin = spec.cell.center() - ink.center().to_vec2();
            return Some(CachedOcrGlyph {
                galley,
                origin,
                clip_rect: spec.cell,
            });
        }
        font_size = quantize_ocr_font_size(font_size * fit * 0.98);
    }
    None
}

#[cfg(test)]
fn paint_ocr_glyph(painter: &egui::Painter, spec: GlyphFitSpec) {
    if let Some(fitted) = fit_ocr_glyph(painter, spec) {
        // Clipping also covers subpixel rounding and very narrow OCR spans.
        painter
            .with_clip_rect(fitted.clip_rect)
            .galley(fitted.origin, fitted.galley, spec.color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ocr::{OcrBox, ParsedLine, WritingDirection};

    fn japanese_context(ppp: f32) -> egui::Context {
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(ppp);
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert(
            "test_jp".into(),
            egui::FontData::from_static(include_bytes!("../../assets/NotoSansJP-Regular.ttf")),
        );
        fonts.families.insert(
            egui::FontFamily::Name("GothicCJK".into()),
            vec!["test_jp".into()],
        );
        ctx.set_fonts(fonts);
        ctx
    }

    #[test]
    fn rasterized_ocr_ink_selects_its_character_at_fractional_dpi() {
        let characters = ['日', '本', '語'];
        let names: Vec<_> = characters
            .iter()
            .enumerate()
            .map(|(i, c)| crate::bank::database::CustomNameEntry {
                id: i as i64 + 1,
                created_at: 0,
                kanji: c.to_string(),
                furigana: String::new(),
                source_tag: None,
                notes: None,
            })
            .collect();
        for ppp in [1.0, 13.0 / 12.0, 1.25, 1.5, 13.0 / 6.0, 2.5, 3.0] {
            for vertical in [false, true] {
                for precise_spans in [false, true] {
                    let ctx = japanese_context(ppp);
                    let video = egui::Rect::from_min_size(
                        egui::pos2(17.0, 9.0),
                        egui::vec2(1280.0 / ppp, 800.0 / ppp),
                    );
                    let line_rect = egui::Rect::from_min_size(
                        video.min + egui::vec2(100.0 / ppp, 100.0 / ppp),
                        if vertical {
                            egui::vec2(16.0 / ppp, 48.0 / ppp)
                        } else {
                            egui::vec2(48.0 / ppp, 16.0 / ppp)
                        },
                    );
                    let spans: Vec<_> = if precise_spans {
                        (0..3)
                            .map(|i| {
                                (
                                    (100.0 + i as f32 * 16.0)
                                        / if vertical { 800.0 } else { 1280.0 },
                                    (116.0 + i as f32 * 16.0)
                                        / if vertical { 800.0 } else { 1280.0 },
                                )
                            })
                            .collect()
                    } else {
                        vec![]
                    };
                    let line = ParsedLine {
                        text: "日本語".into(),
                        center_x: (line_rect.center().x - video.min.x) / video.width(),
                        center_y: (line_rect.center().y - video.min.y) / video.height(),
                        width: line_rect.width() / video.width(),
                        height: line_rect.height() / video.height(),
                        writing_direction: if vertical {
                            WritingDirection::TopToBottom
                        } else {
                            WritingDirection::LeftToRight
                        },
                        char_spans: spans.clone(),
                        ..Default::default()
                    };
                    let ocr_box = OcrBox {
                        text: line.text.clone(),
                        center_x: line.center_x,
                        center_y: line.center_y,
                        width: line.width,
                        height: line.height,
                        writing_direction: line.writing_direction,
                        lines: vec![line],
                    };
                    let output = ctx.run(
                        egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(
                                egui::Pos2::ZERO,
                                video.max.to_vec2(),
                            )),
                            ..Default::default()
                        },
                        |ctx| {
                            paint_ocr_text_line(
                                &ctx.layer_painter(egui::LayerId::background()),
                                "日本語",
                                &spans,
                                &LineLayoutMetrics {
                                    video_rect: video,
                                    line_rect,
                                    text_color: egui::Color32::WHITE,
                                    is_vertical: vertical,
                                },
                            );
                        },
                    );
                    let atlas = output
                        .textures_delta
                        .set
                        .iter()
                        .find_map(|(_, delta)| {
                            if let egui::ImageData::Font(image) = &delta.image {
                                Some(image)
                            } else {
                                None
                            }
                        })
                        .unwrap();
                    let mut samples = 0;
                    for shape in &output.shapes {
                        let egui::Shape::Text(text) = &shape.shape else {
                            continue;
                        };
                        let expected = characters
                            .iter()
                            .position(|c| c.to_string() == text.galley.job.text)
                            .unwrap();
                        let mesh = &text.galley.rows[0].visuals.mesh;
                        let first = &mesh.vertices[0];
                        let last = &mesh.vertices[3];
                        for y in first.uv.y as usize..last.uv.y as usize {
                            for x in first.uv.x as usize..last.uv.x as usize {
                                if atlas.pixels[y * atlas.size[0] + x] < 0.5 {
                                    continue;
                                }
                                let point = text.pos
                                    + first.pos.to_vec2()
                                    + egui::vec2(
                                        (x as f32 + 0.5 - first.uv.x) / (last.uv.x - first.uv.x)
                                            * (last.pos.x - first.pos.x),
                                        (y as f32 + 0.5 - first.uv.y) / (last.uv.y - first.uv.y)
                                            * (last.pos.y - first.pos.y),
                                    );
                                if !shape.clip_rect.contains(point) {
                                    continue;
                                }
                                let lookup_ctx = crate::dict::lookup::LookupContext {
                                    db: None,
                                    freq_db: None,
                                    pitch_db: None,
                                    deinflector: crate::dict::global_deinflector(),
                                    custom_names: &names,
                                    current_tag: None,
                                    custom_names_gen: 1,
                                };
                                let popup = crate::dict::lookup::lookup_word_at_pointer(
                                    point,
                                    std::slice::from_ref(&ocr_box),
                                    video,
                                    &lookup_ctx,
                                )
                                .unwrap();
                                assert_eq!(
                                    popup.char_range,
                                    (expected, expected + 1),
                                    "ppp={ppp} vertical={vertical} point={point:?}"
                                );
                                samples += 1;
                            }
                        }
                    }
                    assert!(samples > 30, "No visible glyphs at ppp={ppp}");
                }
            }
        }
    }

    #[test]
    fn punctuation_ink_fits_narrow_hit_cells() {
        let ctx = japanese_context(13.0 / 6.0);
        let cells: Vec<_> = (0..4)
            .map(|i| {
                egui::Rect::from_min_size(
                    egui::pos2(10.0 + i as f32 * 10.0, 10.0),
                    egui::vec2(3.0, 8.0),
                )
            })
            .collect();
        let output = ctx.run(Default::default(), |ctx| {
            for (c, cell) in ['「', '。', '、', '」'].into_iter().zip(&cells) {
                paint_ocr_glyph(
                    &ctx.layer_painter(egui::LayerId::background()),
                    GlyphFitSpec {
                        character: c,
                        cell: *cell,
                        font_size: 32.0,
                        color: egui::Color32::WHITE,
                    },
                );
            }
        });
        let shapes: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| {
                if let egui::Shape::Text(text) = &shape.shape {
                    Some((shape, text))
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(shapes.len(), cells.len());
        for ((shape, text), cell) in shapes.into_iter().zip(cells) {
            let visible = text
                .galley
                .mesh_bounds
                .translate(text.pos.to_vec2())
                .intersect(shape.clip_rect);
            assert!(visible.is_positive());
            assert!(cell.contains_rect(visible));
        }
    }

    #[test]
    fn test_box_coordinate_mapping() {
        let video_rect =
            egui::Rect::from_min_size(egui::pos2(100.0, 100.0), egui::vec2(800.0, 600.0));
        let ocr_box = OcrBox {
            text: "テスト".to_string(),
            center_x: 0.5,
            center_y: 0.5,
            width: 0.2,
            height: 0.1,
            lines: Vec::new(),
            writing_direction: WritingDirection::LeftToRight,
        };

        let min_x =
            video_rect.min.x + (ocr_box.center_x - ocr_box.width / 2.0) * video_rect.width();
        let max_x =
            video_rect.min.x + (ocr_box.center_x + ocr_box.width / 2.0) * video_rect.width();
        let min_y =
            video_rect.min.y + (ocr_box.center_y - ocr_box.height / 2.0) * video_rect.height();
        let max_y =
            video_rect.min.y + (ocr_box.center_y + ocr_box.height / 2.0) * video_rect.height();

        // 100 + (0.5 - 0.1) * 800 = 100 + 320 = 420
        assert_eq!(min_x, 420.0);
        // 100 + (0.5 + 0.1) * 800 = 100 + 480 = 580
        assert_eq!(max_x, 580.0);
        // 100 + (0.5 - 0.05) * 600 = 100 + 270 = 370
        assert_eq!(min_y, 370.0);
        // 100 + (0.5 + 0.05) * 600 = 100 + 330 = 430
        assert_eq!(max_y, 430.0);
    }

    #[test]
    fn test_char_alignment_exact_match_with_lookup() {
        // Line spanning x: 200..400 (w: 200), y: 100..130 (h: 30)
        let text = "林檎を食べた";
        let chars: Vec<char> = text.chars().collect();
        let min_x = 200.0f32;
        let max_x = 400.0f32;
        let line_w = max_x - min_x;
        let char_w = line_w / chars.len() as f32; // 200 / 6 = 33.3333

        // For word "食べる" (indices 3..6):
        let word_start = 3;
        let word_end = 6;
        let word_min_x = min_x + (word_start as f32 / chars.len() as f32) * line_w;
        let word_max_x = min_x + (word_end as f32 / chars.len() as f32) * line_w;

        // Verify char centers of 3, 4, 5 fall strictly inside [word_min_x, word_max_x]
        for i in word_start..word_end {
            let center_x = min_x + (i as f32 + 0.5) * char_w;
            assert!(center_x > word_min_x);
            assert!(center_x < word_max_x);
        }

        // Verify char 2 ('を') center is before word_min_x
        let prev_center_x = min_x + (2.0 + 0.5) * char_w;
        assert!(prev_center_x < word_min_x);
    }

    #[test]
    fn test_vertical_char_alignment_exact_match() {
        // Vertical column spanning x: 100..130 (w: 30), y: 200..500 (h: 300)
        let text = "日本昔話";
        let chars: Vec<char> = text.chars().collect();
        let min_y = 200.0f32;
        let max_y = 500.0f32;
        let line_h = max_y - min_y;
        let char_h = line_h / chars.len() as f32; // 300 / 4 = 75

        // For word "昔話" (indices 2..4):
        let word_start = 2;
        let word_end = 4;
        let word_min_y = min_y + (word_start as f32 / chars.len() as f32) * line_h;
        let word_max_y = min_y + (word_end as f32 / chars.len() as f32) * line_h;

        // Verify char centers of 2, 3 fall strictly inside [word_min_y, word_max_y]
        for i in word_start..word_end {
            let center_y = min_y + (i as f32 + 0.5) * char_h;
            assert!(center_y > word_min_y);
            assert!(center_y < word_max_y);
        }
    }

    #[test]
    fn test_dismissal_cleans_boxes_and_raw_lines() {
        let mut ocr = crate::ocr::OcrState::default();
        let line1 = ParsedLine {
            text: "Box 1".to_string(),
            center_x: 0.2,
            center_y: 0.2,
            width: 0.1,
            height: 0.05,
            paragraph_idx: 0,
            writing_direction: WritingDirection::LeftToRight,
            ..Default::default()
        };
        let line2 = ParsedLine {
            text: "Box 2".to_string(),
            center_x: 0.5,
            center_y: 0.5,
            width: 0.1,
            height: 0.05,
            paragraph_idx: 1,
            writing_direction: WritingDirection::LeftToRight,
            ..Default::default()
        };

        ocr.raw_lines = vec![line1.clone(), line2.clone()];
        ocr.boxes = vec![
            OcrBox {
                text: "Box 1".to_string(),
                center_x: 0.2,
                center_y: 0.2,
                width: 0.1,
                height: 0.05,
                lines: vec![line1],
                writing_direction: WritingDirection::LeftToRight,
            },
            OcrBox {
                text: "Box 2".to_string(),
                center_x: 0.5,
                center_y: 0.5,
                width: 0.1,
                height: 0.05,
                lines: vec![line2],
                writing_direction: WritingDirection::LeftToRight,
            },
        ];

        // Simulate dismissing index 0
        let removed = ocr.boxes.remove(0);
        ocr.raw_lines.retain(|l| {
            !removed.lines.iter().any(|bl| {
                bl.text == l.text
                    && (bl.center_x - l.center_x).abs() < 1e-4
                    && (bl.center_y - l.center_y).abs() < 1e-4
            })
        });

        assert_eq!(ocr.boxes.len(), 1);
        assert_eq!(ocr.boxes[0].text, "Box 2");
        assert_eq!(ocr.raw_lines.len(), 1);
        assert_eq!(ocr.raw_lines[0].text, "Box 2");
    }

    #[test]
    fn test_hide_overlay_flag_defaults_to_false() {
        let mut state = crate::app::AppState::default();
        assert!(!state.ocr.hide_overlay);
        state.ocr.hide_overlay = true;
        assert!(state.ocr.hide_overlay);
    }

    #[test]
    fn test_modal_dialog_suppresses_ocr_box_hover_and_preserves_popup() {
        let ctx = japanese_context(1.0);
        let screen_rect =
            egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1920.0, 1080.0));
        let mut state = crate::app::AppState::default();
        state.ocr.boxes.push(OcrBox {
            text: "テスト".to_string(),
            center_x: 0.5,
            center_y: 0.5,
            width: 0.2,
            height: 0.1,
            lines: Vec::new(),
            writing_direction: WritingDirection::LeftToRight,
        });
        let stale = Instant::now() - std::time::Duration::from_secs(5);
        state.dict.popup = Some(crate::dict::models::DictPopupState {
            matched_term: "テスト".to_string(),
            source_text: "テスト".to_string(),
            char_range: (0, 3),
            word_rect: egui::Rect::from_min_size(egui::pos2(900.0, 500.0), egui::vec2(60.0, 30.0)),
            extra_word_rects: Vec::new(),
            box_rect: egui::Rect::from_min_size(egui::pos2(800.0, 490.0), egui::vec2(200.0, 50.0)),
            entries: Vec::new(),
            is_popup_hovered: false,
            popup_rect: None,
            last_hover_time: stale,
            last_word_hover_time: stale,
            child: None,
        });
        state.ui.show_quit_dialog = true;

        // Move pointer directly over the OCR box while the Quit dialog is open
        let raw = egui::RawInput {
            screen_rect: Some(screen_rect),
            events: vec![egui::Event::PointerMoved(egui::pos2(960.0, 540.0))],
            ..Default::default()
        };
        let _ = ctx.run(raw, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                draw_ocr_overlay(ui, &mut state, screen_rect);
            });
        });

        assert!(
            !state.ocr.is_box_hovered,
            "OCR boxes must not hover while quit dialog is open"
        );
        let popup = state
            .dict
            .popup
            .as_ref()
            .expect("Popup must remain open while quit dialog is open");
        assert!(popup.last_hover_time > stale);
    }

    #[test]
    fn test_stationary_hover_short_circuits_and_caches_box_galleys() {
        let ctx = egui::Context::default();
        ctx.set_pixels_per_point(1.5);
        let mut fonts = egui::FontDefinitions::default();
        let jp_font =
            egui::FontData::from_static(include_bytes!("../../assets/NotoSansJP-Regular.ttf"));
        fonts.font_data.insert("test_jp".into(), jp_font);
        fonts.families.insert(
            egui::FontFamily::Name("GothicCJK".into()),
            vec!["test_jp".into()],
        );
        fonts.families.insert(
            egui::FontFamily::Name(crate::dict::render::FONT_DICT_FAMILY.into()),
            vec!["test_jp".into()],
        );
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .push("test_jp".into());
        ctx.set_fonts(fonts);

        let screen_rect =
            egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1280.0, 720.0));
        let mut state = crate::app::AppState::default();
        state
            .bank
            .custom_names
            .push(crate::bank::database::CustomNameEntry {
                id: 1,
                created_at: 0,
                kanji: "日本語".to_string(),
                furigana: "にほんご".to_string(),
                source_tag: None,
                notes: Some("Japanese language".to_string()),
            });
        state.bank.custom_names_generation = 1;
        state.ocr.boxes.push(OcrBox {
            text: "日本語を学ぶ。".to_string(),
            center_x: 0.5,
            center_y: 0.5,
            width: 0.3,
            height: 0.08,
            lines: vec![ParsedLine {
                text: "日本語を学ぶ。".to_string(),
                center_x: 0.5,
                center_y: 0.5,
                width: 0.3,
                height: 0.08,
                writing_direction: WritingDirection::LeftToRight,
                ..Default::default()
            }],
            writing_direction: WritingDirection::LeftToRight,
        });

        // Frame 0: initial widget registration pass so egui hit-testing knows `box_id` bounds.
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    draw_ocr_overlay(ui, &mut state, screen_rect);
                });
            },
        );

        // Frame 1: hover over the first character '日' inside the box (x ~ 468, y ~ 360)
        let hover_pt = egui::pos2(468.0, 360.0);
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                events: vec![egui::Event::PointerMoved(hover_pt)],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    draw_ocr_overlay(ui, &mut state, screen_rect);
                });
            },
        );

        assert!(state.dict.popup.is_some());
        assert!(state.ocr.internal.last_hovered_char.is_some());
        assert_eq!(state.ocr.internal.box_glyph_cache.len(), 1);
        let first_galley_ptr = std::sync::Arc::as_ptr(
            &state
                .ocr
                .internal
                .box_glyph_cache
                .values()
                .next()
                .unwrap()
                .first()
                .unwrap()
                .galley,
        );
        let first_entries_ptr = state.dict.popup.as_ref().unwrap().entries.as_ptr();

        // Stationary second frame at exact same pointer position: reuses cached galleys
        // AND short-circuits hover lookup without replacing `popup.entries`.
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen_rect),
                events: vec![egui::Event::PointerMoved(hover_pt)],
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    draw_ocr_overlay(ui, &mut state, screen_rect);
                });
            },
        );

        let second_galley_ptr = std::sync::Arc::as_ptr(
            &state
                .ocr
                .internal
                .box_glyph_cache
                .values()
                .next()
                .unwrap()
                .first()
                .unwrap()
                .galley,
        );
        let second_entries_ptr = state.dict.popup.as_ref().unwrap().entries.as_ptr();
        assert_eq!(first_galley_ptr, second_galley_ptr);
        assert_eq!(first_entries_ptr, second_entries_ptr);

        // Verify cached sentence helper in top_popup_entry_mine_info
        let info = top_popup_entry_mine_info(&state).expect("mine info should resolve");
        assert_eq!(info.1, "日本語");
    }
}
