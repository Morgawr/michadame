use super::models::{DictPopupState, TermEntry};
use super::render::{
    render_term_entry, EntryAction, EntryRenderOptions, PlacedPopupChar, PopupTextHit,
};
use super::theme;
use eframe::egui::{self, Stroke};

/// Line-width unit of the retro window chrome at popup scale 1.0.
const POPUP_CHROME_UNIT: f32 = 2.0;
/// Height of the footer row (`━━ 1 / 3 ━━ ▼`) below the entry list.
const POPUP_FOOTER_HEIGHT: f32 = 30.0;
/// After the cursor leaves the popup or the highlighted word, hovering a different word
/// only replaces the popup once this much time has passed.
pub const POPUP_SWITCH_DELAY: std::time::Duration = std::time::Duration::from_millis(300);
/// Hover dwell delay before a recursive child popup (`depth > 0`) opens when hovering a word
/// inside an already-open popup. Layer 0 (root OCR popup) opens with no delay.
pub const RECURSIVE_POPUP_HOVER_DELAY: std::time::Duration = std::time::Duration::from_millis(500);
/// Maximum number of stacked dictionary popups (root layer 0 + recursive child layers).
pub const MAX_POPUP_DEPTH: usize = 10;
/// Grace period before an unhovered child popup layer automatically closes.
const CHILD_POPUP_GRACE_PERIOD: std::time::Duration = std::time::Duration::from_millis(450);

fn popup_hover_dwell_key(depth: usize) -> egui::Id {
    egui::Id::new(("jitendex_dict_popup_hover_dwell", depth))
}

fn popup_layer_id(popup_under_crt: bool, depth: usize) -> egui::LayerId {
    match (popup_under_crt, depth) {
        (true, 0) => egui::LayerId::new(
            egui::Order::Background,
            egui::Id::new("jitendex_dict_popup_crt"),
        ),
        (false, 0) => egui::LayerId::new(
            egui::Order::Background,
            egui::Id::new("jitendex_dict_popup"),
        ),
        (true, d) => egui::LayerId::new(
            egui::Order::Background,
            egui::Id::new(("jitendex_dict_popup_crt", d)),
        ),
        (false, d) => egui::LayerId::new(
            egui::Order::Background,
            egui::Id::new(("jitendex_dict_popup", d)),
        ),
    }
}

fn popup_session_key(depth: usize) -> egui::Id {
    if depth == 0 {
        egui::Id::new("jitendex_dict_popup_session")
    } else {
        egui::Id::new(("jitendex_dict_popup_session", depth))
    }
}

fn popup_offset_key(depth: usize) -> egui::Id {
    if depth == 0 {
        egui::Id::new("jitendex_dict_popup_scroll_offset")
    } else {
        egui::Id::new(("jitendex_dict_popup_scroll_offset", depth))
    }
}

fn popup_scroll_id_source(depth: usize) -> egui::Id {
    if depth == 0 {
        egui::Id::new("jitendex_dict_popup_scroll")
    } else {
        egui::Id::new(("jitendex_dict_popup_scroll", depth))
    }
}

fn paint_word_highlight(
    painter: &egui::Painter,
    rects: impl Iterator<Item = egui::Rect>,
    inv_scale: f32,
) {
    // Dashed gold box, like a VN text cursor selection.
    for rect in rects {
        let r = rect.expand(3.0 * inv_scale);
        painter.rect_filled(r, 0.0, theme::WORD_HIGHLIGHT_FILL);
        let corners = [
            r.left_top(),
            r.right_top(),
            r.right_bottom(),
            r.left_bottom(),
            r.left_top(),
        ];
        painter.extend(egui::Shape::dashed_line(
            &corners,
            Stroke::new(2.0 * inv_scale, theme::WORD_HIGHLIGHT_STROKE),
            5.0 * inv_scale,
            3.0 * inv_scale,
        ));
    }
}

fn update_hover_and_expire_children(
    popup: &mut DictPopupState,
    hover_pos: Option<egui::Pos2>,
    now: std::time::Instant,
    depth: usize,
) -> bool {
    let child_active = if let Some(child) = popup.child.as_mut() {
        let active = update_hover_and_expire_children(child, hover_pos, now, depth + 1);
        if !active && child.last_hover_time.elapsed() >= CHILD_POPUP_GRACE_PERIOD {
            popup.child = None;
            false
        } else {
            active
        }
    } else {
        false
    };

    let on_word = hover_pos.is_some_and(|ptr| pointer_on_word(popup, ptr));
    let on_word_expanded = hover_pos.is_some_and(|ptr| popup.word_rect.expand(6.0).contains(ptr));
    let on_box = depth == 0 && hover_pos.is_some_and(|ptr| popup.box_rect.contains(ptr));

    if popup.is_popup_hovered || on_word || on_word_expanded || on_box || child_active {
        popup.last_hover_time = now;
    }
    if popup.is_popup_hovered || on_word || child_active {
        popup.last_word_hover_time = now;
    }

    popup.is_popup_hovered || on_word || on_word_expanded || child_active
}

/// True if `pos` is over the highlighted word (including parts wrapped onto other lines).
fn pointer_on_word(popup: &DictPopupState, pos: egui::Pos2) -> bool {
    std::iter::once(&popup.word_rect)
        .chain(popup.extra_word_rects.iter())
        .any(|r| r.expand(2.0).contains(pos))
}

/// Decides whether `new` (the word under the cursor at `pos`) may replace the `current`
/// popup. Returns `None` if it may, or the remaining wait otherwise: the cursor is still on
/// the current word, or left it / the popup less than `delay` ago.
pub fn popup_switch_wait(
    current: &DictPopupState,
    new: &DictPopupState,
    pos: egui::Pos2,
    delay: std::time::Duration,
) -> Option<std::time::Duration> {
    let same_word = current.source_text == new.source_text && current.char_range == new.char_range;
    if same_word {
        return None;
    }
    if pointer_on_word(current, pos) {
        return Some(delay);
    }
    let elapsed = current.last_word_hover_time.elapsed();
    (elapsed < delay).then(|| delay - elapsed)
}

/// Hash identifying what a popup shows (which lookup, which entries). Changes whenever the
/// popup switches to a different word, so per-popup UI state like scrolling can be reset.
fn popup_identity(popup: &DictPopupState) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    popup.source_text.hash(&mut h);
    popup.char_range.hash(&mut h);
    for e in &popup.entries {
        (&e.term, &e.reading, e.sequence).hash(&mut h);
    }
    h.finish()
}

/// User action triggered from an entry inside the popup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PopupAction {
    Mine(usize),
    MineAndClip(usize),
    DeleteCustomName(i64),
}

/// Static display configuration for rendering the dictionary popup stack over the video feed.
#[derive(Clone, Copy, Debug)]
pub struct PopupDrawConfig {
    pub video_rect: egui::Rect,
    pub show_highlight: bool,
    pub popup_under_crt: bool,
    pub scale: f32,
    pub can_clip: bool,
}

/// Placeholder lookup callback type when recursive lookup is disabled.
pub type NoLookupFn = fn(&str, usize) -> Option<(usize, usize, Vec<TermEntry>)>;

/// Callbacks connecting the popup renderer to the mining bank and optional recursive lookup.
pub struct PopupCallbacks<M, I, L> {
    pub mine_status: M,
    pub is_mined: I,
    pub lookup_fn: Option<L>,
}

/// CRT geometry and bezel/curvature parameters for [`calculate_crt_popup_safe_area`].
#[derive(Clone, Copy, Debug)]
pub struct CrtSafeAreaParams {
    pub border_crop: [f32; 4],
    pub underscan: [f32; 2],
    pub overscan: [f32; 2],
    pub retro_pc_frame: bool,
    pub curvature_active: bool,
}

#[derive(Clone, Copy)]
struct LayerRenderContext {
    depth: usize,
    config: PopupDrawConfig,
    hover_pos: Option<egui::Pos2>,
    any_popup_contains_pointer: bool,
    root_recently_hovered: bool,
    occluded_by_descendant: bool,
    is_leaf_layer: bool,
    transform: egui::emath::TSTransform,
    local_width: f32,
    local_height: f32,
}

struct ScrollSetup {
    scroll_id: egui::Id,
    prev_offset: f32,
    is_new_session: bool,
    external_scroll: f32,
}

struct RecursiveDwellInput {
    dwell_key: egui::Id,
    target_hash: u64,
    ptr: egui::Pos2,
    now: std::time::Instant,
    now_egui: f64,
}

struct PopupFooterState {
    current: usize,
    total: usize,
    more_below: bool,
}

struct TessellationConfig {
    ppp: f32,
    video_rect: egui::Rect,
    scale: f32,
    show_highlight: bool,
    can_clip: bool,
    layer_count: usize,
}

fn clear_popup_sessions(ctx: &egui::Context, from_depth: usize) {
    ctx.data_mut(|d| {
        for depth in from_depth..MAX_POPUP_DEPTH {
            d.remove::<(u64, u64)>(popup_session_key(depth));
            d.remove::<(u64, std::time::Instant, f64)>(popup_hover_dwell_key(depth));
        }
        if from_depth == 0 {
            d.remove::<CachedPopupTessellation>(popup_tess_cache_key());
        }
    });
}

/// Renders the word highlight and interactive popup window on top of the video feed.
pub fn draw_dict_popup<M, I>(
    ui: &mut egui::Ui,
    popup_state: &mut Option<DictPopupState>,
    config: &PopupDrawConfig,
    callbacks: &mut PopupCallbacks<M, I, NoLookupFn>,
) -> (Option<PopupAction>, Vec<egui::ClippedPrimitive>)
where
    M: Fn(&TermEntry) -> crate::bank::MineStatus,
    I: Fn(&TermEntry) -> bool,
{
    draw_dict_popup_with_lookup(ui, popup_state, config, callbacks)
}

type RenderedLayer = (egui::LayerId, egui::emath::TSTransform);

fn render_all_popup_layers<M, I, L>(
    ui: &mut egui::Ui,
    popup_state: &mut Option<DictPopupState>,
    frame_info: (PopupDrawConfig, Option<egui::Pos2>, bool, bool),
    callbacks: &mut PopupCallbacks<M, I, L>,
) -> (Option<PopupAction>, Vec<RenderedLayer>)
where
    M: Fn(&TermEntry) -> crate::bank::MineStatus,
    I: Fn(&TermEntry) -> bool,
    L: FnMut(&str, usize) -> Option<(usize, usize, Vec<TermEntry>)>,
{
    let (config, hover_pos, any_popup_contains_pointer, root_recently_hovered) = frame_info;
    let mut popup_action = None;
    let mut rendered_layers = Vec::new();
    let mut depth = 0usize;
    let mut current_opt = popup_state.as_mut();
    while let Some(popup) = current_opt {
        if depth >= MAX_POPUP_DEPTH || popup.entries.is_empty() {
            break;
        }
        let params = LayerFrameParams {
            depth,
            config,
            hover_pos,
            any_popup_contains_pointer,
            root_recently_hovered,
        };
        let (layer_action, rendered) = render_popup_layer(ui, popup, &params, callbacks);
        popup_action = layer_action.or(popup_action);
        rendered_layers.push(rendered);
        current_opt = popup.child.as_deref_mut();
        depth += 1;
    }
    (popup_action, rendered_layers)
}

fn finalize_popup_layers(
    ctx: &egui::Context,
    popup_state: &mut Option<DictPopupState>,
    rendered_layers: &[(egui::LayerId, egui::emath::TSTransform)],
    config_and_hover: (&PopupDrawConfig, Option<egui::Pos2>),
) -> Vec<egui::ClippedPrimitive> {
    let (config, hover_pos) = config_and_hover;
    clear_popup_sessions(ctx, rendered_layers.len());
    let primitives = if config.popup_under_crt {
        steal_and_tessellate_crt_layers(ctx, rendered_layers, config)
    } else {
        Vec::new()
    };
    for &(layer_id, _) in rendered_layers {
        ctx.move_to_top(layer_id);
    }
    if let Some(root) = popup_state.as_mut() {
        update_hover_and_expire_children(root, hover_pos, std::time::Instant::now(), 0);
    }
    primitives
}

/// Renders the word highlight and interactive popup window stack on top of the video feed,
/// supporting Yomitan-style recursive dictionary lookups when `callbacks.lookup_fn` is provided.
///
/// Mining buttons (`+` and `++`) are only rendered on the root popup layer (`depth == 0`).
/// Deeper recursive popup layers (`depth > 0`) never display mining buttons.
pub fn draw_dict_popup_with_lookup<M, I, L>(
    ui: &mut egui::Ui,
    popup_state: &mut Option<DictPopupState>,
    config: &PopupDrawConfig,
    callbacks: &mut PopupCallbacks<M, I, L>,
) -> (Option<PopupAction>, Vec<egui::ClippedPrimitive>)
where
    M: Fn(&TermEntry) -> crate::bank::MineStatus,
    I: Fn(&TermEntry) -> bool,
    L: FnMut(&str, usize) -> Option<(usize, usize, Vec<TermEntry>)>,
{
    if popup_state.as_ref().is_none_or(|p| p.entries.is_empty()) {
        clear_popup_sessions(ui.ctx(), 0);
        return (None, Vec::new());
    }
    let hover_pos = ui.input(|i| i.pointer.hover_pos());
    let any_contains = hover_pos.is_some_and(|ptr| {
        popup_state
            .as_ref()
            .is_some_and(|p| p.contains_pointer(ptr))
    });
    let root_recent = popup_state
        .as_ref()
        .is_some_and(|p| p.last_hover_time.elapsed().as_millis() < 50);

    let (popup_action, rendered_layers) = render_all_popup_layers(
        ui,
        popup_state,
        (*config, hover_pos, any_contains, root_recent),
        callbacks,
    );
    let primitives =
        finalize_popup_layers(ui.ctx(), popup_state, &rendered_layers, (config, hover_pos));
    (popup_action, primitives)
}

#[derive(Clone, Copy)]
struct LayerFrameParams {
    depth: usize,
    config: PopupDrawConfig,
    hover_pos: Option<egui::Pos2>,
    any_popup_contains_pointer: bool,
    root_recently_hovered: bool,
}

fn build_layer_render_context(
    popup: &DictPopupState,
    params: &LayerFrameParams,
    placement: PopupPlacement,
    transform: egui::emath::TSTransform,
) -> LayerRenderContext {
    let occluded = params.hover_pos.is_some_and(|ptr| {
        popup
            .child
            .as_ref()
            .is_some_and(|c| c.contains_pointer(ptr))
    });
    LayerRenderContext {
        depth: params.depth,
        config: params.config,
        hover_pos: params.hover_pos,
        any_popup_contains_pointer: params.any_popup_contains_pointer,
        root_recently_hovered: params.root_recently_hovered,
        occluded_by_descendant: occluded,
        is_leaf_layer: popup.child.is_none(),
        transform,
        local_width: placement.width / params.config.scale,
        local_height: placement.height / params.config.scale,
    }
}

fn configure_layer_transform(
    ctx: &egui::Context,
    popup: &DictPopupState,
    params: &LayerFrameParams,
) -> (egui::LayerId, egui::Pos2, LayerRenderContext) {
    let cfg = params.config;
    let placement = calculate_popup_placement(
        popup.word_rect,
        980.0 * cfg.scale,
        760.0 * cfg.scale,
        cfg.video_rect,
    );
    let layer_id = popup_layer_id(cfg.popup_under_crt, params.depth);
    let transform = if cfg.scale == 1.0 {
        egui::emath::TSTransform::IDENTITY
    } else {
        egui::emath::TSTransform::new(placement.pos.to_vec2(), cfg.scale)
    };
    ctx.set_transform_layer(layer_id, transform);
    let layer_ctx = build_layer_render_context(popup, params, placement, transform);
    let area_pos = if cfg.scale == 1.0 {
        placement.pos
    } else {
        egui::Pos2::ZERO
    };
    (layer_id, area_pos, layer_ctx)
}

fn render_popup_layer<M, I, L>(
    ui: &mut egui::Ui,
    popup: &mut DictPopupState,
    params: &LayerFrameParams,
    callbacks: &mut PopupCallbacks<M, I, L>,
) -> (
    Option<PopupAction>,
    (egui::LayerId, egui::emath::TSTransform),
)
where
    M: Fn(&TermEntry) -> crate::bank::MineStatus,
    I: Fn(&TermEntry) -> bool,
    L: FnMut(&str, usize) -> Option<(usize, usize, Vec<TermEntry>)>,
{
    if params.depth == 0 && params.config.show_highlight {
        let rects = std::iter::once(popup.word_rect).chain(popup.extra_word_rects.iter().copied());
        paint_word_highlight(ui.painter(), rects, 1.0);
    }
    let (layer_id, area_pos, layer_ctx) = configure_layer_transform(ui.ctx(), popup, params);
    let mut is_pointer_in_popup = false;
    let mut layer_action = None;
    let area_response = egui::Area::new(layer_id.id)
        .fixed_pos(area_pos)
        .order(layer_id.order)
        .show(ui.ctx(), |ui| {
            let (act, in_popup) = draw_popup_area_contents(ui, popup, &layer_ctx, callbacks);
            layer_action = act;
            is_pointer_in_popup = in_popup;
        });

    popup.popup_rect = Some(layer_ctx.transform * area_response.response.rect);
    popup.is_popup_hovered = is_pointer_in_popup && !layer_ctx.occluded_by_descendant;
    (layer_action, (layer_id, layer_ctx.transform))
}

fn paint_layer_window_chrome(
    ui: &egui::Ui,
    chrome_idx: egui::layers::ShapeIdx,
    rect: egui::Rect,
    scale: f32,
) {
    let time = ui.input(|i| i.time);
    ui.painter().set(
        chrome_idx,
        egui::Shape::Vec(theme::window_shapes(
            ui.ctx(),
            rect,
            theme::WindowStyle {
                unit: POPUP_CHROME_UNIT,
                texel: 1.0 / scale.max(0.01),
                time: Some(time),
            },
        )),
    );
    theme::request_animation_repaint(ui.ctx(), time);
}

fn configure_popup_area_ui(ui: &mut egui::Ui, layer_ctx: &LayerRenderContext) {
    ui.style_mut().interaction.selectable_labels = false;
    if layer_ctx.config.scale != 1.0 {
        ui.set_max_size(egui::vec2(
            layer_ctx.local_width + 48.0,
            layer_ctx.local_height + 36.0,
        ));
        ui.set_clip_rect(layer_ctx.transform.inverse() * layer_ctx.config.video_rect);
    }
    theme::apply_widget_visuals(ui);
}

fn draw_popup_area_contents<M, I, L>(
    ui: &mut egui::Ui,
    popup: &mut DictPopupState,
    layer_ctx: &LayerRenderContext,
    callbacks: &mut PopupCallbacks<M, I, L>,
) -> (Option<PopupAction>, bool)
where
    M: Fn(&TermEntry) -> crate::bank::MineStatus,
    I: Fn(&TermEntry) -> bool,
    L: FnMut(&str, usize) -> Option<(usize, usize, Vec<TermEntry>)>,
{
    configure_popup_area_ui(ui, layer_ctx);
    let chrome_idx = ui.painter().add(egui::Shape::Noop);
    let frame = egui::Frame::none().inner_margin(egui::Margin::symmetric(24.0, 18.0));
    let response = frame.show(ui, |ui| {
        draw_popup_frame_body(ui, popup, layer_ctx, callbacks)
    });
    let (layer_action, button_clicked) = response.inner;
    let rect = response.response.rect;
    paint_layer_window_chrome(ui, chrome_idx, rect, layer_ctx.config.scale);
    let screen_rect = layer_ctx.transform * rect;
    let in_popup = handle_layer_pointer_click(ui, popup, layer_ctx, (screen_rect, button_clicked));
    (layer_action, in_popup)
}

fn handle_layer_pointer_click(
    ui: &egui::Ui,
    popup: &mut DictPopupState,
    layer_ctx: &LayerRenderContext,
    rect_and_clicked: (egui::Rect, bool),
) -> bool {
    let (screen_popup_rect, button_clicked) = rect_and_clicked;
    let Some(ptr) = layer_ctx.hover_pos else {
        return false;
    };
    if !screen_popup_rect.contains(ptr) {
        return false;
    }
    if !layer_ctx.occluded_by_descendant
        && !button_clicked
        && ui.input(|i| i.pointer.button_clicked(egui::PointerButton::Primary))
    {
        popup.child = None;
    }
    true
}

fn detect_new_popup_session(ctx: &egui::Context, popup: &DictPopupState, depth: usize) -> bool {
    let session_key = popup_session_key(depth);
    let identity = popup_identity(popup);
    let frame_nr = ctx.frame_nr();
    let last: Option<(u64, u64)> = ctx.data(|d| d.get_temp(session_key));
    let is_new =
        last.is_none_or(|(last_id, last_frame)| last_id != identity || last_frame + 1 < frame_nr);
    ctx.data_mut(|d| d.insert_temp(session_key, (identity, frame_nr)));
    is_new
}

fn take_external_scroll_delta(ctx: &egui::Context, layer_ctx: &LayerRenderContext) -> f32 {
    if layer_ctx.is_leaf_layer
        && !layer_ctx.any_popup_contains_pointer
        && layer_ctx.root_recently_hovered
    {
        ctx.input_mut(|i| std::mem::take(&mut i.smooth_scroll_delta.y))
    } else {
        0.0
    }
}

fn prepare_layer_scroll(
    ui: &egui::Ui,
    popup: &DictPopupState,
    layer_ctx: &LayerRenderContext,
    scroll_max_h: f32,
) -> (egui::ScrollArea, ScrollSetup) {
    let external_scroll = take_external_scroll_delta(ui.ctx(), layer_ctx);
    let is_new_session = detect_new_popup_session(ui.ctx(), popup, layer_ctx.depth);
    let prev_offset: f32 = ui
        .ctx()
        .data(|d| d.get_temp(popup_offset_key(layer_ctx.depth)))
        .unwrap_or(0.0);
    let scroll_id_source = popup_scroll_id_source(layer_ctx.depth);
    let scroll_id = ui.make_persistent_id(egui::Id::new(scroll_id_source));
    let mut scroll_area = egui::ScrollArea::vertical()
        .id_source(scroll_id_source)
        .auto_shrink([false, false])
        .max_height(scroll_max_h);
    if is_new_session {
        egui::scroll_area::State::default().store(ui.ctx(), scroll_id);
        scroll_area = scroll_area.vertical_scroll_offset(0.0);
    } else if external_scroll != 0.0 {
        scroll_area = scroll_area.vertical_scroll_offset(
            (prev_offset - external_scroll / layer_ctx.config.scale).max(0.0),
        );
    }
    let setup = ScrollSetup {
        scroll_id,
        prev_offset,
        is_new_session,
        external_scroll,
    };
    (scroll_area, setup)
}

fn compute_probe_local_pos(
    ui: &egui::Ui,
    popup: &DictPopupState,
    layer_ctx: &LayerRenderContext,
    has_lookup: bool,
) -> Option<egui::Pos2> {
    let can_probe = has_lookup
        && layer_ctx.depth + 1 < MAX_POPUP_DEPTH
        && popup.popup_rect.is_some()
        && !layer_ctx.occluded_by_descendant
        && !ui.input(|i| i.pointer.any_down());
    if !can_probe {
        return None;
    }
    layer_ctx
        .hover_pos
        .filter(|&ptr| popup.popup_rect.is_some_and(|r| r.contains(ptr)))
        .map(|ptr| layer_ctx.transform.inverse() * ptr)
}

fn finalize_layer_scroll_and_footer(
    ui: &mut egui::Ui,
    popup: &mut DictPopupState,
    scroll: &ScrollSetup,
    metrics: (&egui::scroll_area::ScrollAreaOutput<()>, &[f32], usize),
) {
    let (scroll_output, entry_tops, depth) = metrics;
    debug_assert_eq!(scroll_output.id, scroll.scroll_id);
    let offset = scroll_output.state.offset.y;
    ui.ctx()
        .data_mut(|d| d.insert_temp(popup_offset_key(depth), offset));
    if !scroll.is_new_session && (offset - scroll.prev_offset).abs() > 0.5 {
        popup.child = None;
    }

    let viewport_top = scroll_output.inner_rect.top();
    let current = entry_tops
        .iter()
        .rposition(|&top| top <= viewport_top + 24.0)
        .unwrap_or(0)
        + 1;
    let more_below =
        offset + scroll_output.inner_rect.height() < scroll_output.content_size.y - 1.0;
    draw_popup_footer(
        ui,
        PopupFooterState {
            current,
            total: popup.entries.len(),
            more_below,
        },
    );
    if scroll.external_scroll != 0.0 {
        ui.ctx().request_repaint();
    }
}

fn draw_popup_frame_body<M, I, L>(
    ui: &mut egui::Ui,
    popup: &mut DictPopupState,
    layer_ctx: &LayerRenderContext,
    callbacks: &mut PopupCallbacks<M, I, L>,
) -> (Option<PopupAction>, bool)
where
    M: Fn(&TermEntry) -> crate::bank::MineStatus,
    I: Fn(&TermEntry) -> bool,
    L: FnMut(&str, usize) -> Option<(usize, usize, Vec<TermEntry>)>,
{
    ui.set_width(layer_ctx.local_width);
    ui.set_max_height(layer_ctx.local_height);
    ui.spacing_mut().item_spacing = egui::vec2(8.0, 5.0);
    let scroll_max_h = (layer_ctx.local_height - 36.0 - POPUP_FOOTER_HEIGHT).max(40.0);
    let (scroll_area, scroll) = prepare_layer_scroll(ui, popup, layer_ctx, scroll_max_h);
    let probe_pos = compute_probe_local_pos(ui, popup, layer_ctx, callbacks.lookup_fn.is_some());
    let mut entry_tops = Vec::with_capacity(popup.entries.len());
    let mut result = (None, false);
    let scroll_output = scroll_area.show(ui, |ui| {
        ui.spacing_mut().item_spacing = egui::vec2(8.0, 5.0);
        let probe_in = (probe_pos, &mut entry_tops, &*callbacks);
        let (act, clicked, hit) = render_layer_entries_with_probe(ui, popup, layer_ctx, probe_in);
        result = (act, clicked);
        update_recursive_child_from_hit(ui, popup, layer_ctx, (hit, callbacks.lookup_fn.as_mut()));
        paint_child_highlight(ui, popup, layer_ctx);
    });
    let metrics = (&scroll_output, entry_tops.as_slice(), layer_ctx.depth);
    finalize_layer_scroll_and_footer(ui, popup, &scroll, metrics);
    result
}

fn map_entry_action(
    action: EntryAction,
    entry_idx: usize,
    layer_ctx: &LayerRenderContext,
) -> Option<PopupAction> {
    match action {
        EntryAction::Mine if layer_ctx.depth == 0 => Some(PopupAction::Mine(entry_idx)),
        EntryAction::MineAndClip if layer_ctx.depth == 0 => {
            Some(PopupAction::MineAndClip(entry_idx))
        }
        EntryAction::DeleteCustomName(id) => Some(PopupAction::DeleteCustomName(id)),
        _ => None,
    }
}

fn render_layer_entries_with_probe<M, I, L>(
    ui: &mut egui::Ui,
    popup: &DictPopupState,
    layer_ctx: &LayerRenderContext,
    probe_and_cb: (Option<egui::Pos2>, &mut Vec<f32>, &PopupCallbacks<M, I, L>),
) -> (Option<PopupAction>, bool, Option<PopupTextHit>)
where
    M: Fn(&TermEntry) -> crate::bank::MineStatus,
    I: Fn(&TermEntry) -> bool,
{
    let (probe_local_pos, entry_tops, callbacks) = probe_and_cb;
    let mut layer_action = None;
    let mut button_clicked = false;
    let scroll_clip = ui.clip_rect();
    let (_, text_hit) = super::render::with_popup_hover_probe(probe_local_pos, scroll_clip, || {
        for (idx, entry) in popup.entries.iter().enumerate() {
            entry_tops.push(ui.cursor().top());
            let opts = EntryRenderOptions {
                index: idx,
                mine_status: (layer_ctx.depth == 0).then(|| (callbacks.mine_status)(entry)),
                is_mined: (callbacks.is_mined)(entry),
                can_clip: layer_ctx.depth == 0 && layer_ctx.config.can_clip,
            };
            let action = render_term_entry(ui, entry, &opts);
            if !layer_ctx.occluded_by_descendant {
                if let Some(mapped) = map_entry_action(action, idx, layer_ctx) {
                    layer_action = Some(mapped);
                    button_clicked = true;
                }
            }
        }
    });
    (layer_action, button_clicked, text_hit)
}

fn collect_hit_row_rects(
    matched_slice: &[PlacedPopupChar],
    hovered_row: usize,
) -> (egui::Rect, Vec<(usize, egui::Rect)>) {
    let mut primary_rect = egui::Rect::NOTHING;
    let mut row_rects: Vec<(usize, egui::Rect)> = Vec::new();
    for pc in matched_slice {
        if !pc.rect.is_positive() {
            continue;
        }
        if pc.row_idx == hovered_row {
            primary_rect = primary_rect.union(pc.rect);
        } else if let Some((_, r)) = row_rects.iter_mut().find(|(row, _)| *row == pc.row_idx) {
            *r = r.union(pc.rect);
        } else {
            row_rects.push((pc.row_idx, pc.rect));
        }
    }
    if !primary_rect.is_positive() {
        for (_, r) in &row_rects {
            primary_rect = primary_rect.union(*r);
        }
        row_rects.clear();
    }
    (primary_rect, row_rects)
}

fn hash_recursive_target(text: &str, char_range: (usize, usize), primary_rect: egui::Rect) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    char_range.hash(&mut h);
    (primary_rect.min.x.round() as i32).hash(&mut h);
    (primary_rect.min.y.round() as i32).hash(&mut h);
    h.finish()
}

fn make_child_popup_state(
    source_text: String,
    char_range: (usize, usize),
    rects: (egui::Rect, Vec<egui::Rect>),
    entries_and_now: (Vec<TermEntry>, std::time::Instant),
) -> DictPopupState {
    let (word_rect, extra_word_rects) = rects;
    let (entries, now) = entries_and_now;
    DictPopupState {
        matched_term: entries[0].term.clone(),
        source_text,
        char_range,
        word_rect,
        extra_word_rects,
        box_rect: word_rect,
        entries,
        is_popup_hovered: false,
        popup_rect: None,
        last_hover_time: now,
        last_word_hover_time: now,
        child: None,
    }
}

fn build_recursive_candidate<L>(
    hit: &PopupTextHit,
    lookup: &mut L,
    transform: egui::emath::TSTransform,
    now: std::time::Instant,
) -> Option<(DictPopupState, u64)>
where
    L: FnMut(&str, usize) -> Option<(usize, usize, Vec<TermEntry>)>,
{
    let text: String = hit.chars.iter().map(|pc| pc.ch).collect();
    let (start_char, end_char, entries) = lookup(&text, hit.hovered_char_idx)?;
    let end_char = end_char.min(hit.chars.len());
    if start_char >= end_char || entries.is_empty() {
        return None;
    }
    let hovered_row = hit.chars[hit.hovered_char_idx].row_idx;
    let (primary_rect, row_rects) =
        collect_hit_row_rects(&hit.chars[start_char..end_char], hovered_row);
    if !primary_rect.is_positive() {
        return None;
    }

    let word_rect = transform * primary_rect;
    let extra_word_rects = row_rects.into_iter().map(|(_, r)| transform * r).collect();
    let target_hash = hash_recursive_target(&text, (start_char, end_char), primary_rect);
    let state = make_child_popup_state(
        text,
        (start_char, end_char),
        (word_rect, extra_word_rects),
        (entries, now),
    );
    Some((state, target_hash))
}

fn is_same_open_child(existing: &DictPopupState, candidate: &DictPopupState) -> bool {
    existing.source_text == candidate.source_text
        && existing.char_range == candidate.char_range
        && (existing.word_rect.center() - candidate.word_rect.center()).length() < 8.0
}

fn refresh_open_child_geometry(
    existing: &mut DictPopupState,
    candidate: DictPopupState,
    now: std::time::Instant,
) {
    existing.word_rect = candidate.word_rect;
    existing.extra_word_rects = candidate.extra_word_rects;
    existing.box_rect = candidate.box_rect;
    existing.last_hover_time = now;
    existing.last_word_hover_time = now;
}

fn store_child_dwell(ctx: &egui::Context, dwell: &RecursiveDwellInput) {
    ctx.data_mut(|d| {
        d.insert_temp(
            dwell.dwell_key,
            (dwell.target_hash, dwell.now, dwell.now_egui),
        )
    });
}

fn child_dwell_elapsed(
    dwell: &RecursiveDwellInput,
    start_instant: std::time::Instant,
    start_egui: f64,
) -> std::time::Duration {
    let egui_elapsed = std::time::Duration::from_secs_f64((dwell.now_egui - start_egui).max(0.0));
    dwell
        .now
        .saturating_duration_since(start_instant)
        .max(egui_elapsed)
}

fn open_or_delay_child_popup(
    ctx: &egui::Context,
    popup: &mut DictPopupState,
    candidate: DictPopupState,
    dwell: &RecursiveDwellInput,
) {
    let switch_wait = popup
        .child
        .as_deref()
        .and_then(|e| popup_switch_wait(e, &candidate, dwell.ptr, POPUP_SWITCH_DELAY));
    if let Some(wait) = switch_wait {
        ctx.request_repaint_after(wait);
    } else {
        popup.child = Some(Box::new(candidate));
    }
}

fn apply_child_hover_dwell(
    ctx: &egui::Context,
    popup: &mut DictPopupState,
    candidate: DictPopupState,
    dwell: &RecursiveDwellInput,
) {
    if let Some(existing) = popup
        .child
        .as_deref_mut()
        .filter(|e| is_same_open_child(e, &candidate))
    {
        refresh_open_child_geometry(existing, candidate, dwell.now);
        store_child_dwell(ctx, dwell);
        return;
    }

    let prev_dwell: Option<(u64, std::time::Instant, f64)> =
        ctx.data(|d| d.get_temp(dwell.dwell_key));
    let Some((_, start_instant, start_egui)) =
        prev_dwell.filter(|&(prev_hash, _, _)| prev_hash == dwell.target_hash)
    else {
        store_child_dwell(ctx, dwell);
        ctx.request_repaint_after(RECURSIVE_POPUP_HOVER_DELAY);
        return;
    };

    let elapsed = child_dwell_elapsed(dwell, start_instant, start_egui);
    if elapsed < RECURSIVE_POPUP_HOVER_DELAY {
        ctx.request_repaint_after(RECURSIVE_POPUP_HOVER_DELAY - elapsed);
    } else {
        open_or_delay_child_popup(ctx, popup, candidate, dwell);
    }
}

fn update_recursive_child_from_hit<L>(
    ui: &egui::Ui,
    popup: &mut DictPopupState,
    layer_ctx: &LayerRenderContext,
    hit_and_lookup: (Option<PopupTextHit>, Option<&mut L>),
) where
    L: FnMut(&str, usize) -> Option<(usize, usize, Vec<TermEntry>)>,
{
    let dwell_key = popup_hover_dwell_key(layer_ctx.depth);
    let now = std::time::Instant::now();
    let candidate_hit = match (hit_and_lookup.0, hit_and_lookup.1, layer_ctx.hover_pos) {
        (Some(hit), Some(lookup), Some(ptr)) => {
            build_recursive_candidate(&hit, lookup, layer_ctx.transform, now)
                .map(|(cand, hash)| (cand, hash, ptr))
        }
        _ => None,
    };
    if let Some((candidate, target_hash, ptr)) = candidate_hit {
        let dwell = RecursiveDwellInput {
            dwell_key,
            target_hash,
            ptr,
            now,
            now_egui: ui.input(|i| i.time),
        };
        apply_child_hover_dwell(ui.ctx(), popup, candidate, &dwell);
    } else if !layer_ctx.occluded_by_descendant {
        ui.ctx()
            .data_mut(|d| d.remove::<(u64, std::time::Instant, f64)>(dwell_key));
    }
}

fn paint_child_highlight(ui: &egui::Ui, popup: &DictPopupState, layer_ctx: &LayerRenderContext) {
    if !layer_ctx.config.show_highlight {
        return;
    }
    let Some(child) = popup.child.as_ref() else {
        return;
    };
    let inv_t = layer_ctx.transform.inverse();
    let rects = std::iter::once(inv_t * child.word_rect)
        .chain(child.extra_word_rects.iter().map(|&r| inv_t * r));
    paint_word_highlight(ui.painter(), rects, 1.0 / layer_ctx.config.scale.max(0.01));
}

fn steal_layer_shapes(
    ctx: &egui::Context,
    layer_id: egui::LayerId,
    transform: egui::emath::TSTransform,
) -> Vec<egui::epaint::ClippedShape> {
    let mut clipped_shapes = ctx
        .graphics_mut(|g| {
            g.get_mut(layer_id).map(|list| {
                let shapes = list.all_entries().cloned().collect::<Vec<_>>();
                for idx in 0..shapes.len() {
                    list.reset_shape(egui::layers::ShapeIdx(idx));
                }
                shapes
            })
        })
        .unwrap_or_default();
    for clipped in &mut clipped_shapes {
        clipped.clip_rect = transform * clipped.clip_rect;
        clipped.shape.transform(transform);
    }
    clipped_shapes
}

fn steal_and_tessellate_crt_layers(
    ctx: &egui::Context,
    rendered_layers: &[(egui::LayerId, egui::emath::TSTransform)],
    config: &PopupDrawConfig,
) -> Vec<egui::ClippedPrimitive> {
    let all_clipped_shapes: Vec<_> = rendered_layers
        .iter()
        .flat_map(|&(layer_id, transform)| steal_layer_shapes(ctx, layer_id, transform))
        .collect();
    if all_clipped_shapes.is_empty() {
        return Vec::new();
    }
    let tess_cfg = TessellationConfig {
        ppp: ctx.pixels_per_point(),
        video_rect: config.video_rect,
        scale: config.scale,
        show_highlight: config.show_highlight,
        can_clip: config.can_clip,
        layer_count: rendered_layers.len(),
    };
    tessellate_popup_shapes_cached(ctx, all_clipped_shapes, &tess_cfg)
}

#[derive(Clone)]
struct CachedPopupTessellation {
    signature: u64,
    primitives: std::sync::Arc<[egui::ClippedPrimitive]>,
}

#[inline]
fn popup_tess_cache_key() -> egui::Id {
    egui::Id::new("dict_popup_crt_tess_cache")
}

#[cfg(test)]
thread_local! {
    static POPUP_TESS_MISS_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn hash_rect_bits(rect: egui::Rect, hasher: &mut impl std::hash::Hasher) {
    use std::hash::Hash;
    rect.min.x.to_bits().hash(hasher);
    rect.min.y.to_bits().hash(hasher);
    rect.max.x.to_bits().hash(hasher);
    rect.max.y.to_bits().hash(hasher);
}

fn hash_vertex(v: &egui::epaint::Vertex, hasher: &mut impl std::hash::Hasher) {
    use std::hash::Hash;
    v.pos.x.to_bits().hash(hasher);
    v.pos.y.to_bits().hash(hasher);
    v.uv.x.to_bits().hash(hasher);
    v.uv.y.to_bits().hash(hasher);
    v.color.to_array().hash(hasher);
}

fn hash_vertex_endpoints(verts: &[egui::epaint::Vertex], hasher: &mut impl std::hash::Hasher) {
    use std::hash::Hash;
    verts.len().hash(hasher);
    if let Some(first) = verts.first() {
        hash_vertex(first, hasher);
    }
    if let Some(last) = verts.last() {
        hash_vertex(last, hasher);
    }
}

fn hash_rect_shape(r: &egui::epaint::RectShape, hasher: &mut impl std::hash::Hasher) {
    use std::hash::Hash;
    5u8.hash(hasher);
    hash_rect_bits(r.rect, hasher);
    r.rounding.nw.to_bits().hash(hasher);
    r.rounding.ne.to_bits().hash(hasher);
    r.rounding.sw.to_bits().hash(hasher);
    r.rounding.se.to_bits().hash(hasher);
    r.fill.to_array().hash(hasher);
    r.stroke.width.to_bits().hash(hasher);
    r.stroke.color.to_array().hash(hasher);
    r.fill_texture_id.hash(hasher);
}

fn hash_text_shape(t: &egui::epaint::TextShape, hasher: &mut impl std::hash::Hasher) {
    use std::hash::Hash;
    6u8.hash(hasher);
    t.pos.x.to_bits().hash(hasher);
    t.pos.y.to_bits().hash(hasher);
    t.fallback_color.to_array().hash(hasher);
    t.override_text_color.map(|c| c.to_array()).hash(hasher);
    t.underline.width.to_bits().hash(hasher);
    t.underline.color.to_array().hash(hasher);
    t.angle.to_bits().hash(hasher);
    t.galley.job.text.hash(hasher);
    hash_rect_bits(t.galley.mesh_bounds, hasher);
    t.galley.rows.len().hash(hasher);
    for row in &t.galley.rows {
        hash_vertex_endpoints(&row.visuals.mesh.vertices, hasher);
    }
}

fn hash_path_shape(p: &egui::epaint::PathShape, hasher: &mut impl std::hash::Hasher) {
    use std::hash::Hash;
    4u8.hash(hasher);
    p.points.len().hash(hasher);
    for pt in &p.points {
        pt.x.to_bits().hash(hasher);
        pt.y.to_bits().hash(hasher);
    }
    p.closed.hash(hasher);
    p.fill.to_array().hash(hasher);
    p.stroke.width.to_bits().hash(hasher);
}

fn hash_circle_shape(c: &egui::epaint::CircleShape, hasher: &mut impl std::hash::Hasher) {
    use std::hash::Hash;
    2u8.hash(hasher);
    c.center.x.to_bits().hash(hasher);
    c.center.y.to_bits().hash(hasher);
    c.radius.to_bits().hash(hasher);
    c.fill.to_array().hash(hasher);
    c.stroke.width.to_bits().hash(hasher);
    c.stroke.color.to_array().hash(hasher);
}

fn hash_line_segment(
    points: &[egui::Pos2; 2],
    stroke: &Stroke,
    hasher: &mut impl std::hash::Hasher,
) {
    use std::hash::Hash;
    3u8.hash(hasher);
    points[0].x.to_bits().hash(hasher);
    points[0].y.to_bits().hash(hasher);
    points[1].x.to_bits().hash(hasher);
    points[1].y.to_bits().hash(hasher);
    stroke.width.to_bits().hash(hasher);
    stroke.color.to_array().hash(hasher);
}

fn hash_shape_for_tessellation(
    shape: &egui::Shape,
    hasher: &mut impl std::hash::Hasher,
    cacheable: &mut bool,
) {
    use std::hash::Hash;
    match shape {
        egui::Shape::Noop => 0u8.hash(hasher),
        egui::Shape::Vec(shapes) => {
            1u8.hash(hasher);
            shapes.len().hash(hasher);
            for child in shapes {
                hash_shape_for_tessellation(child, hasher, cacheable);
                if !*cacheable {
                    return;
                }
            }
        }
        egui::Shape::Circle(c) => hash_circle_shape(c, hasher),
        egui::Shape::LineSegment { points, stroke } => hash_line_segment(points, stroke, hasher),
        egui::Shape::Path(p) => hash_path_shape(p, hasher),
        egui::Shape::Rect(r) => hash_rect_shape(r, hasher),
        egui::Shape::Text(t) => hash_text_shape(t, hasher),
        egui::Shape::Mesh(m) => {
            7u8.hash(hasher);
            m.texture_id.hash(hasher);
            m.indices.len().hash(hasher);
            hash_vertex_endpoints(&m.vertices, hasher);
        }
        _ => *cacheable = false,
    }
}

fn compute_tessellation_signature(
    clipped_shapes: &[egui::epaint::ClippedShape],
    cfg: &TessellationConfig,
) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    cfg.ppp.to_bits().hash(&mut hasher);
    hash_rect_bits(cfg.video_rect, &mut hasher);
    cfg.scale.to_bits().hash(&mut hasher);
    cfg.show_highlight.hash(&mut hasher);
    cfg.can_clip.hash(&mut hasher);
    cfg.layer_count.hash(&mut hasher);
    clipped_shapes.len().hash(&mut hasher);

    let mut cacheable = true;
    for cs in clipped_shapes {
        hash_rect_bits(cs.clip_rect, &mut hasher);
        hash_shape_for_tessellation(&cs.shape, &mut hasher, &mut cacheable);
        if !cacheable {
            return None;
        }
    }
    Some(hasher.finish())
}

fn tessellate_popup_shapes_cached(
    ctx: &egui::Context,
    clipped_shapes: Vec<egui::epaint::ClippedShape>,
    cfg: &TessellationConfig,
) -> Vec<egui::ClippedPrimitive> {
    let Some(signature) = compute_tessellation_signature(&clipped_shapes, cfg) else {
        #[cfg(test)]
        POPUP_TESS_MISS_COUNT.with(|c| c.set(c.get() + 1));
        return ctx.tessellate(clipped_shapes, cfg.ppp);
    };

    let cache_id = popup_tess_cache_key();
    if let Some(hit) = ctx.data(|d| {
        d.get_temp::<CachedPopupTessellation>(cache_id)
            .filter(|entry| entry.signature == signature)
    }) {
        return hit.primitives.to_vec();
    }

    #[cfg(test)]
    POPUP_TESS_MISS_COUNT.with(|c| c.set(c.get() + 1));

    let primitives = ctx.tessellate(clipped_shapes, cfg.ppp);
    let shared: std::sync::Arc<[egui::ClippedPrimitive]> = primitives.clone().into();
    ctx.data_mut(|d| {
        d.insert_temp(
            cache_id,
            CachedPopupTessellation {
                signature,
                primitives: shared,
            },
        );
    });
    primitives
}

fn paint_footer_blink_cursor(ui: &egui::Ui, pos: egui::Pos2, more_below: bool) {
    if !theme::blink_on(ui.input(|i| i.time)) {
        return;
    }
    let style = theme::ShadowTextStyle {
        anchor: egui::Align2::CENTER_CENTER,
        font: super::render::dict_font(24.0),
        color: if more_below { theme::GOLD } else { theme::RULE },
        shadow: 2.0,
    };
    theme::paint_shadow_text(ui.painter(), pos, "▼", &style);
}

/// Footer row of the popup: `━━━ 1 / 3 ━━━ ▼`. The page cursor blinks (gold while more
/// content is below, dim violet once the end is reached).
fn draw_popup_footer(ui: &mut egui::Ui, state: PopupFooterState) {
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), POPUP_FOOTER_HEIGHT),
        egui::Sense::hover(),
    );
    let painter = ui.painter();
    let center = rect.center();
    let label = format!("{} / {}", state.current, state.total);
    let galley = painter.layout_no_wrap(label, super::render::dict_font(22.0), theme::MUTED);
    let half = galley.size().x * 0.5 + 14.0;
    let rule_len = 150.0f32.min(rect.width() * 0.3);
    let stroke = Stroke::new(3.0_f32, theme::RULE);
    painter.hline(
        center.x - half - rule_len..=center.x - half,
        center.y,
        stroke,
    );
    painter.hline(
        center.x + half..=center.x + half + rule_len,
        center.y,
        stroke,
    );
    painter.galley(center - galley.size() * 0.5, galley, theme::MUTED);
    paint_footer_blink_cursor(
        ui,
        egui::pos2(center.x + half + rule_len + 22.0, center.y),
        state.more_below,
    );
}

/// Placement result containing the top-left position and dimensions for the popup.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PopupPlacement {
    pub pos: egui::Pos2,
    pub width: f32,
    pub height: f32,
}

fn choose_vertical_placement(
    word_rect: egui::Rect,
    desired_h: f32,
    video_rect: egui::Rect,
    margin: f32,
) -> (f32, f32) {
    let space_above = (word_rect.min.y - margin - (video_rect.min.y + margin)).max(0.0);
    let space_below = ((video_rect.max.y - margin) - (word_rect.max.y + margin)).max(0.0);
    let (place_above, max_avail_h) = if space_above >= desired_h {
        (true, space_above)
    } else if space_below >= desired_h {
        (false, space_below)
    } else if space_above >= space_below {
        (true, space_above)
    } else {
        (false, space_below)
    };
    let actual_h = desired_h.min(max_avail_h).max(60.0);
    let y = if place_above {
        (word_rect.min.y - margin - actual_h).max(video_rect.min.y + margin)
    } else {
        (word_rect.max.y + margin)
            .min((video_rect.max.y - margin - actual_h).max(video_rect.min.y + margin))
    };
    (y, actual_h)
}

/// Calculates smart placement for the popup window, keeping it strictly inside video_rect
/// and anchoring directly to the specific line (word_rect) the user is hovering on.
pub fn calculate_popup_placement(
    word_rect: egui::Rect,
    desired_w: f32,
    desired_h: f32,
    video_rect: egui::Rect,
) -> PopupPlacement {
    let margin = 10.0;
    let (y, actual_h) = choose_vertical_placement(word_rect, desired_h, video_rect, margin);
    let max_avail_w = (video_rect.width() - 2.0 * margin).max(200.0);
    let actual_w = desired_w.min(max_avail_w);
    let x = (word_rect.min.x - 16.0).clamp(
        video_rect.min.x + margin,
        (video_rect.max.x - actual_w - margin).max(video_rect.min.x + margin),
    );
    PopupPlacement {
        pos: egui::pos2(x, y),
        width: actual_w,
        height: actual_h,
    }
}

/// Calculates smart placement for the popup window, keeping it strictly inside video_rect.
/// Retained for backwards compatibility in tests and external calls.
pub fn calculate_clamped_popup_pos(
    word_rect: egui::Rect,
    popup_w: f32,
    popup_h: f32,
    video_rect: egui::Rect,
) -> egui::Pos2 {
    calculate_popup_placement(word_rect, popup_w, popup_h, video_rect).pos
}

fn clamp_non_inverted_rect(
    mut min: egui::Pos2,
    mut max: egui::Pos2,
    fallback_rect: egui::Rect,
) -> egui::Rect {
    if min.x >= max.x {
        let mid = (fallback_rect.min.x + fallback_rect.max.x) * 0.5;
        min.x = mid - 50.0;
        max.x = mid + 50.0;
    }
    if min.y >= max.y {
        let mid = (fallback_rect.min.y + fallback_rect.max.y) * 0.5;
        min.y = mid - 50.0;
        max.y = mid + 50.0;
    }
    egui::Rect::from_min_max(min, max)
}

/// Calculates the exact visible CRT raster surface bounds in egui screen coordinates.
/// Accounts for aspect-fitted video rect, border crops, and underscan/overscan.
pub fn calculate_crt_raster_surface(
    video_rect: egui::Rect,
    border_crop: [f32; 4],
    underscan: [f32; 2],
    overscan: [f32; 2],
) -> egui::Rect {
    let w = video_rect.width();
    let h = video_rect.height();
    let sx = (1.0 + underscan[0]).max(0.01);
    let sy = (1.0 + underscan[1]).max(0.01);
    let vis_u_min = (0.5 + (overscan[0] - 0.5) * sx).clamp(0.0, 1.0);
    let vis_u_max = (0.5 + (overscan[0] + 0.5) * sx).clamp(0.0, 1.0);
    let vis_v_min = (0.5 + (overscan[1] - 0.5) * sy).clamp(0.0, 1.0);
    let vis_v_max = (0.5 + (overscan[1] + 0.5) * sy).clamp(0.0, 1.0);

    let crop_u_min = border_crop[0].clamp(0.0, 0.45);
    let crop_u_max = (1.0 - border_crop[1].clamp(0.0, 0.45)).clamp(0.0, 1.0);
    let crop_v_min = border_crop[2].clamp(0.0, 0.45);
    let crop_v_max = (1.0 - border_crop[3].clamp(0.0, 0.45)).clamp(0.0, 1.0);

    let min = egui::pos2(
        video_rect.min.x + w * vis_u_min.max(crop_u_min),
        video_rect.min.y + h * vis_v_min.max(crop_v_min),
    );
    let max = egui::pos2(
        video_rect.min.x + w * vis_u_max.min(crop_u_max),
        video_rect.min.y + h * vis_v_max.min(crop_v_max),
    );
    clamp_non_inverted_rect(min, max, video_rect)
}

/// Calculates the safe area boundary EXCLUSIVELY for positioning the floating dictionary popup window.
pub fn calculate_crt_popup_safe_area(
    video_rect: egui::Rect,
    params: &CrtSafeAreaParams,
) -> egui::Rect {
    let raster = calculate_crt_raster_surface(
        video_rect,
        params.border_crop,
        params.underscan,
        params.overscan,
    );
    let mut min = raster.min;
    let mut max = raster.max;
    let w = video_rect.width();
    let h = video_rect.height();

    if params.retro_pc_frame {
        min.y += h * 0.065;
        max.y -= h * 0.100;
        min.x += w * 0.055;
        max.x -= w * 0.055;
    }
    if params.curvature_active {
        min.x += w * 0.025;
        max.x -= w * 0.025;
        min.y += h * 0.025;
        max.y -= h * 0.025;
    }
    clamp_non_inverted_rect(min, max, video_rect)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn deck_scaled_popup_keeps_mining_hit_target_and_crt_geometry_aligned() {
        for under_crt in [false, true] {
            let ctx = egui::Context::default();
            let mut fonts = egui::FontDefinitions::default();
            let family = fonts.families[&egui::FontFamily::Proportional].clone();
            fonts
                .families
                .insert(egui::FontFamily::Name("GothicCJK".into()), family);
            ctx.set_fonts(fonts);
            let video = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(591.0, 369.0));
            let word = egui::Rect::from_min_size(egui::pos2(200.0, 180.0), egui::vec2(40.0, 20.0));
            let mut popup = Some(DictPopupState {
                matched_term: "test".into(),
                source_text: "test".into(),
                char_range: (0, 4),
                word_rect: word,
                extra_word_rects: vec![],
                box_rect: word,
                entries: vec![super::super::models::TermEntry {
                    term: "test".into(),
                    reading: String::new(),
                    definition_tags: None,
                    rules: String::new(),
                    score: 0.0,
                    glossary: vec![super::super::models::GlossaryEntry::Text(
                        "A compact definition".into(),
                    )],
                    sequence: 1,
                    term_tags: None,
                    inflection_reasons: vec![],
                    frequency: None,
                    pitches: vec![],
                    custom_name_id: None,
                    custom_tag: None,
                }],
                is_popup_hovered: false,
                popup_rect: None,
                last_hover_time: Instant::now(),
                last_word_hover_time: Instant::now(),
                child: None,
            });
            let mut draw = |events: Vec<egui::Event>| {
                let mut result = (None, Vec::new());
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(video),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let cfg = PopupDrawConfig {
                                video_rect: video,
                                show_highlight: true,
                                popup_under_crt: under_crt,
                                scale: 0.2,
                                can_clip: false,
                            };
                            let mut cb = PopupCallbacks {
                                mine_status: |_: &TermEntry| crate::bank::MineStatus::Available,
                                is_mined: |_: &TermEntry| false,
                                lookup_fn: None,
                            };
                            result = draw_dict_popup(ui, &mut popup, &cfg, &mut cb);
                        });
                    },
                );
                (result, popup.as_ref().unwrap().popup_rect.unwrap())
            };
            let mut rect = video;
            for frame in 0..4 {
                let (result, bounds) = draw(vec![]);
                rect = bounds;
                assert_eq!(result.0, None);
                // Area uses its first frame to measure the popup invisibly.
                if frame > 0 {
                    assert_eq!(!result.1.is_empty(), under_crt);
                }
            }
            assert!(rect.width() < 220.0, "{rect:?}");
            assert!(rect.height() < 170.0, "{rect:?}");
            assert!(video.contains_rect(rect), "{rect:?}");
            let point = egui::pos2(
                rect.right() - (24.0 + 28.0) * 0.2,
                rect.top() + (18.0 + 28.0) * 0.2,
            );
            for pressed in [true, false] {
                let ((action, _), _) = draw(vec![
                    egui::Event::PointerMoved(point),
                    egui::Event::PointerButton {
                        pos: point,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ]);
                if !pressed {
                    assert_eq!(action, Some(PopupAction::Mine(0)));
                }
            }
        }
    }

    #[test]
    fn test_calculate_crt_popup_safe_area_insets() {
        let video_rect =
            egui::Rect::from_min_size(egui::pos2(100.0, 100.0), egui::vec2(1000.0, 800.0));
        let crop = [0.05, 0.05, 0.10, 0.10]; // 5% L/R (50px), 10% T/B (80px)
        let vp = calculate_crt_popup_safe_area(
            video_rect,
            &CrtSafeAreaParams {
                border_crop: crop,
                underscan: [0.0, 0.0],
                overscan: [0.0, 0.0],
                retro_pc_frame: false,
                curvature_active: false,
            },
        );
        assert_eq!(vp.min.x, 150.0);
        assert_eq!(vp.max.x, 1050.0);
        assert_eq!(vp.min.y, 180.0);
        assert_eq!(vp.max.y, 820.0);

        // With retro frame and curvature
        let vp_retro = calculate_crt_popup_safe_area(
            video_rect,
            &CrtSafeAreaParams {
                border_crop: [0.0, 0.0, 0.0, 0.0],
                underscan: [0.0, 0.0],
                overscan: [0.0, 0.0],
                retro_pc_frame: true,
                curvature_active: true,
            },
        );
        assert!(vp_retro.min.x > video_rect.min.x);
        assert!(vp_retro.max.x < video_rect.max.x);
        assert!(vp_retro.min.y > video_rect.min.y);
        assert!(vp_retro.max.y < video_rect.max.y);
    }

    #[test]
    fn test_calculate_crt_raster_surface_bounds() {
        let video_rect =
            egui::Rect::from_min_size(egui::pos2(100.0, 100.0), egui::vec2(1000.0, 800.0));
        let surface =
            calculate_crt_raster_surface(video_rect, [0.0, 0.0, 0.0, 0.0], [0.0, 0.0], [0.0, 0.0]);
        // Default raster surface must match the entire video rect without safe margin shrinkage
        assert_eq!(surface, video_rect);

        // Border crop
        let cropped = calculate_crt_raster_surface(
            video_rect,
            [0.05, 0.05, 0.10, 0.10],
            [0.0, 0.0],
            [0.0, 0.0],
        );
        assert_eq!(cropped.min.x, 150.0);
        assert_eq!(cropped.max.x, 1050.0);
        assert_eq!(cropped.min.y, 180.0);
        assert_eq!(cropped.max.y, 820.0);

        // Viewport with retro frame must be strictly smaller than raster surface
        let vp_retro = calculate_crt_popup_safe_area(
            video_rect,
            &CrtSafeAreaParams {
                border_crop: [0.0, 0.0, 0.0, 0.0],
                underscan: [0.0, 0.0],
                overscan: [0.0, 0.0],
                retro_pc_frame: true,
                curvature_active: true,
            },
        );
        assert!(vp_retro.min.x > surface.min.x);
        assert!(vp_retro.max.x < surface.max.x);
        assert!(vp_retro.min.y > surface.min.y);
        assert!(vp_retro.max.y < surface.max.y);
    }

    #[test]
    fn test_calculate_crt_popup_safe_area_underscan_and_overscan() {
        let video_rect =
            egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1000.0, 1000.0));
        // Underscan -0.1 (shrunk by 10% -> 5% inset on left and right)
        let vp_under = calculate_crt_popup_safe_area(
            video_rect,
            &CrtSafeAreaParams {
                border_crop: [0.0, 0.0, 0.0, 0.0],
                underscan: [-0.1, -0.2],
                overscan: [0.0, 0.0],
                retro_pc_frame: false,
                curvature_active: false,
            },
        );
        assert!((vp_under.min.x - 50.0).abs() < 0.01);
        assert!((vp_under.max.x - 950.0).abs() < 0.01);
        assert!((vp_under.min.y - 100.0).abs() < 0.01);
        assert!((vp_under.max.y - 900.0).abs() < 0.01);

        // Overscan +0.05 X (shifted right by 50px)
        let vp_over = calculate_crt_popup_safe_area(
            video_rect,
            &CrtSafeAreaParams {
                border_crop: [0.0, 0.0, 0.0, 0.0],
                underscan: [0.0, 0.0],
                overscan: [0.05, 0.0],
                retro_pc_frame: false,
                curvature_active: false,
            },
        );
        assert!((vp_over.min.x - 50.0).abs() < 0.01);
        assert!((vp_over.max.x - 1000.0).abs() < 0.01);
    }

    fn popup_at(
        x: f32,
        char_range: (usize, usize),
        last_word_hover_time: Instant,
    ) -> DictPopupState {
        let word_rect = egui::Rect::from_min_size(egui::pos2(x, 100.0), egui::vec2(40.0, 30.0));
        DictPopupState {
            matched_term: "語".into(),
            source_text: "今日は暑いね".into(),
            char_range,
            word_rect,
            extra_word_rects: vec![],
            box_rect: egui::Rect::from_min_size(egui::pos2(0.0, 100.0), egui::vec2(400.0, 30.0)),
            entries: vec![],
            is_popup_hovered: false,
            popup_rect: None,
            last_hover_time: last_word_hover_time,
            last_word_hover_time,
            child: None,
        }
    }

    #[test]
    fn switching_to_another_word_waits_after_leaving_current_word() {
        let delay = Duration::from_millis(300);
        let on_next_word = egui::pos2(70.0, 110.0);
        let next = popup_at(60.0, (3, 5), Instant::now());

        // Just left the current word: the neighbor must wait out the remaining delay.
        let current = popup_at(0.0, (0, 2), Instant::now());
        let wait = popup_switch_wait(&current, &next, on_next_word, delay).unwrap();
        assert!(wait > Duration::from_millis(250) && wait <= delay);

        // Left long enough ago: switch immediately.
        let stale = Instant::now() - Duration::from_millis(400);
        let current = popup_at(0.0, (0, 2), stale);
        assert_eq!(
            popup_switch_wait(&current, &next, on_next_word, delay),
            None
        );

        // Still on the current word (e.g. overlapping lookup): never switch.
        assert!(popup_switch_wait(&current, &next, egui::pos2(10.0, 110.0), delay).is_some());

        // Same word is always accepted.
        let same = popup_at(0.0, (0, 2), Instant::now());
        let current = popup_at(0.0, (0, 2), Instant::now());
        assert_eq!(
            popup_switch_wait(&current, &same, egui::pos2(10.0, 110.0), delay),
            None
        );
    }

    #[test]
    fn test_calculate_clamped_popup_pos_stays_in_video_rect() {
        let video_rect =
            egui::Rect::from_min_size(egui::pos2(100.0, 100.0), egui::vec2(800.0, 600.0));
        let word_rect = egui::Rect::from_min_size(egui::pos2(800.0, 650.0), egui::vec2(50.0, 30.0));

        let pos = calculate_clamped_popup_pos(word_rect, 400.0, 300.0, video_rect);

        assert!(pos.x >= video_rect.min.x);
        assert!(pos.x + 400.0 <= video_rect.max.x + 1.0);
        assert!(pos.y >= video_rect.min.y);
        assert!(pos.y + 300.0 <= video_rect.max.y + 1.0);
        // Word is at 650 -> popup should be above the word
        assert!(pos.y < word_rect.min.y);

        // Word at the very top (110) -> no room above, should render below word
        let top_word = egui::Rect::from_min_size(egui::pos2(200.0, 110.0), egui::vec2(50.0, 30.0));
        let pos_top = calculate_clamped_popup_pos(top_word, 400.0, 300.0, video_rect);
        assert!(pos_top.y > top_word.max.y);
    }

    #[test]
    fn test_calculate_popup_placement_follows_hovered_line() {
        let video_rect =
            egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1920.0, 1080.0));
        // Multiline text: line 1 at y: 700..740, line 2 at y: 750..790
        // Hovering on word on line 2:
        let line2_word =
            egui::Rect::from_min_max(egui::pos2(650.0, 750.0), egui::pos2(750.0, 790.0));

        let placement_above = calculate_popup_placement(line2_word, 980.0, 760.0, video_rect);
        // Popup bottom must be 10px above line 2 (750 - 10 = 740), NOT above line 1 (700)!
        assert!((placement_above.pos.y + placement_above.height - 740.0).abs() < 1.0);
        assert!(placement_above.pos.y >= video_rect.min.y);
        // Horizontal placement anchored to line2_word (650 - 16 = 634)
        assert_eq!(placement_above.pos.x, 634.0);

        // Near top: line 1 at y: 80..120
        let line1_word =
            egui::Rect::from_min_max(egui::pos2(800.0, 80.0), egui::pos2(880.0, 120.0));
        let placement_below = calculate_popup_placement(line1_word, 980.0, 760.0, video_rect);
        // Popup top must be 10px below line 1 (120 + 10 = 130)
        assert!((placement_below.pos.y - 130.0).abs() < 1.0);
        assert_eq!(placement_below.pos.x, 784.0);
    }

    #[test]
    fn test_draw_dict_popup_can_clip_flag() {
        let ctx = egui::Context::default();
        let mut fonts = egui::FontDefinitions::default();
        let prop = fonts
            .families
            .get(&egui::FontFamily::Proportional)
            .cloned()
            .unwrap_or_default();
        fonts
            .families
            .insert(egui::FontFamily::Name("GothicCJK".into()), prop);
        ctx.set_fonts(fonts);

        let video_rect =
            egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1920.0, 1080.0));
        let mut popup_state = Some(DictPopupState {
            matched_term: "飽きる".into(),
            source_text: "飽きる".into(),
            char_range: (0, 3),
            word_rect: egui::Rect::from_min_size(egui::pos2(100.0, 100.0), egui::vec2(40.0, 30.0)),
            extra_word_rects: vec![],
            box_rect: egui::Rect::from_min_size(egui::pos2(100.0, 100.0), egui::vec2(100.0, 30.0)),
            entries: vec![super::super::models::TermEntry {
                term: "飽きる".into(),
                reading: "あきる".into(),
                definition_tags: None,
                rules: String::new(),
                score: 0.0,
                glossary: vec![],
                sequence: 1,
                term_tags: None,
                inflection_reasons: vec![],
                frequency: None,
                pitches: vec![],
                custom_name_id: None,
                custom_tag: None,
            }],
            is_popup_hovered: false,
            popup_rect: None,
            last_hover_time: Instant::now(),
            last_word_hover_time: Instant::now(),
            child: None,
        });

        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let mut cb = PopupCallbacks {
                    mine_status: |_: &TermEntry| crate::bank::MineStatus::Available,
                    is_mined: |_: &TermEntry| false,
                    lookup_fn: None,
                };
                let cfg = PopupDrawConfig {
                    video_rect,
                    show_highlight: true,
                    popup_under_crt: false,
                    scale: 1.0,
                    can_clip: false,
                };
                let (action, _) = draw_dict_popup(ui, &mut popup_state, &cfg, &mut cb);
                assert_eq!(action, None);

                let cfg_clip = PopupDrawConfig {
                    can_clip: true,
                    ..cfg
                };
                let (action_clip, _) = draw_dict_popup(ui, &mut popup_state, &cfg_clip, &mut cb);
                assert_eq!(action_clip, None);
            });
        });
    }

    #[test]
    fn test_quit_and_stop_stream_dialogs_clickable_over_centered_dict_popup() {
        for popup_under_crt in [false, true] {
            let ctx = egui::Context::default();
            let mut fonts = egui::FontDefinitions::default();
            let prop = fonts
                .families
                .get(&egui::FontFamily::Proportional)
                .cloned()
                .unwrap_or_default();
            fonts
                .families
                .insert(egui::FontFamily::Name("GothicCJK".into()), prop);
            ctx.set_fonts(fonts);

            let screen_rect =
                egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1920.0, 1080.0));
            let mut state = crate::app::AppState::default();
            state.ui.video_window_open = true;
            state.ui.show_quit_dialog = true;
            state.dict.popup_under_crt = popup_under_crt;

            // Place word at (600, 400) so the popup renders just below it (pos ~ (584, 440))
            // and covers the screen center (960, 540) where "Quit?" / "Stop Stream?" are anchored.
            let centered_popup = || DictPopupState {
                matched_term: "飽きる".into(),
                source_text: "飽きる".into(),
                char_range: (0, 3),
                word_rect: egui::Rect::from_min_size(
                    egui::pos2(600.0, 400.0),
                    egui::vec2(40.0, 30.0),
                ),
                extra_word_rects: vec![],
                box_rect: egui::Rect::from_min_size(
                    egui::pos2(580.0, 400.0),
                    egui::vec2(120.0, 30.0),
                ),
                entries: (0..6)
                    .map(|i| super::super::models::TermEntry {
                        term: "飽きる".into(),
                        reading: "あきる".into(),
                        definition_tags: None,
                        rules: String::new(),
                        score: 0.0,
                        glossary: vec![super::super::models::GlossaryEntry::Text(
                            "to get tired of; to lose interest in; to have enough of".into(),
                        )],
                        sequence: i + 1,
                        term_tags: None,
                        inflection_reasons: vec![],
                        frequency: None,
                        pitches: vec![],
                        custom_name_id: None,
                        custom_tag: None,
                    })
                    .collect(),
                is_popup_hovered: false,
                popup_rect: None,
                last_hover_time: Instant::now(),
                last_word_hover_time: Instant::now(),
                child: None,
            };

            // Frame 1: Dialog is shown first (before popup opens), simulating the dialog
            // already existing before the popup layer is created/re-created.
            let raw = egui::RawInput {
                screen_rect: Some(screen_rect),
                ..Default::default()
            };
            let _ = ctx.run(raw.clone(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    crate::ui::dialogs::show_quit_dialog(&mut state, ctx, ui);
                });
            });

            // Frames 2..4: Popup is now open covering the screen center alongside the Quit dialog.
            state.dict.popup = Some(centered_popup());
            for _ in 0..2 {
                let _ = ctx.run(raw.clone(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let cfg = PopupDrawConfig {
                            video_rect: screen_rect,
                            show_highlight: true,
                            popup_under_crt,
                            scale: 1.0,
                            can_clip: false,
                        };
                        let mut cb = PopupCallbacks {
                            mine_status: |_: &TermEntry| crate::bank::MineStatus::Available,
                            is_mined: |_: &TermEntry| false,
                            lookup_fn: None,
                        };
                        let _ = draw_dict_popup(ui, &mut state.dict.popup, &cfg, &mut cb);
                        crate::ui::dialogs::show_quit_dialog(&mut state, ctx, ui);
                    });
                });
            }

            let popup_rect = state.dict.popup.as_ref().unwrap().popup_rect.unwrap();
            assert!(
                popup_rect.contains(screen_rect.center()),
                "Popup must cover screen center: {popup_rect:?}"
            );

            // Verify that at the center of the screen, hit-testing resolves to the Quit? window
            // (Order::Middle), NOT the dictionary popup.
            let top_layer = ctx.layer_id_at(screen_rect.center()).unwrap();
            assert_eq!(top_layer.order, egui::Order::Middle);

            let quit_window_rect = ctx
                .memory(|m| m.area_rect(top_layer.id))
                .expect("Quit? window rect must exist");
            assert!(popup_rect.intersects(quit_window_rect));

            // Click "Yes, quit" (left button near bottom-left of the Quit? window)
            let yes_pos = egui::pos2(
                quit_window_rect.left() + 45.0,
                quit_window_rect.bottom() - 18.0,
            );
            let mut close_sent = false;
            for pressed in [true, false] {
                let out = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen_rect),
                        events: vec![
                            egui::Event::PointerMoved(yes_pos),
                            egui::Event::PointerButton {
                                pos: yes_pos,
                                button: egui::PointerButton::Primary,
                                pressed,
                                modifiers: egui::Modifiers::NONE,
                            },
                        ],
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let cfg = PopupDrawConfig {
                                video_rect: screen_rect,
                                show_highlight: true,
                                popup_under_crt,
                                scale: 1.0,
                                can_clip: false,
                            };
                            let mut cb = PopupCallbacks {
                                mine_status: |_: &TermEntry| crate::bank::MineStatus::Available,
                                is_mined: |_: &TermEntry| false,
                                lookup_fn: None,
                            };
                            let _ = draw_dict_popup(ui, &mut state.dict.popup, &cfg, &mut cb);
                            crate::ui::dialogs::show_quit_dialog(&mut state, ctx, ui);
                        });
                    },
                );
                close_sent |= out
                    .viewport_output
                    .get(&egui::ViewportId::ROOT)
                    .is_some_and(|v| v.commands.contains(&egui::ViewportCommand::Close));
            }
            assert!(
                close_sent,
                "Clicking 'Yes, quit' over OCR popup failed (popup_under_crt={popup_under_crt})"
            );

            // Also verify "Stop Stream?" dialog "Yes, stop stream" button works over the OCR popup
            state.ui.show_quit_dialog = false;
            state.ui.show_stop_stream_dialog = true;
            for _ in 0..2 {
                let _ = ctx.run(raw.clone(), |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let cfg = PopupDrawConfig {
                            video_rect: screen_rect,
                            show_highlight: true,
                            popup_under_crt,
                            scale: 1.0,
                            can_clip: false,
                        };
                        let mut cb = PopupCallbacks {
                            mine_status: |_: &TermEntry| crate::bank::MineStatus::Available,
                            is_mined: |_: &TermEntry| false,
                            lookup_fn: None,
                        };
                        let _ = draw_dict_popup(ui, &mut state.dict.popup, &cfg, &mut cb);
                        crate::ui::dialogs::show_stop_stream_dialog(&mut state, ctx, ui, ctx);
                    });
                });
            }
            let stop_layer = ctx.layer_id_at(screen_rect.center()).unwrap();
            assert_eq!(stop_layer.order, egui::Order::Middle);
            let stop_window_rect = ctx
                .memory(|m| m.area_rect(stop_layer.id))
                .expect("Stop Stream? window rect must exist");
            let yes_stop_pos = egui::pos2(
                stop_window_rect.left() + 60.0,
                stop_window_rect.bottom() - 18.0,
            );
            for pressed in [true, false] {
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen_rect),
                        events: vec![
                            egui::Event::PointerMoved(yes_stop_pos),
                            egui::Event::PointerButton {
                                pos: yes_stop_pos,
                                button: egui::PointerButton::Primary,
                                pressed,
                                modifiers: egui::Modifiers::NONE,
                            },
                        ],
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let cfg = PopupDrawConfig {
                                video_rect: screen_rect,
                                show_highlight: true,
                                popup_under_crt,
                                scale: 1.0,
                                can_clip: false,
                            };
                            let mut cb = PopupCallbacks {
                                mine_status: |_: &TermEntry| crate::bank::MineStatus::Available,
                                is_mined: |_: &TermEntry| false,
                                lookup_fn: None,
                            };
                            let _ = draw_dict_popup(ui, &mut state.dict.popup, &cfg, &mut cb);
                            crate::ui::dialogs::show_stop_stream_dialog(&mut state, ctx, ui, ctx);
                        });
                    },
                );
            }
            assert!(
                !state.ui.video_window_open,
                "Clicking 'Yes, stop stream' over OCR popup failed (popup_under_crt={popup_under_crt})"
            );
        }
    }

    #[test]
    fn test_dict_popup_drag_scroll_momentum_catch_and_reverse_does_not_crash() {
        for popup_under_crt in [false, true] {
            let ctx = egui::Context::default();
            let mut fonts = egui::FontDefinitions::default();
            let prop = fonts
                .families
                .get(&egui::FontFamily::Proportional)
                .cloned()
                .unwrap_or_default();
            fonts
                .families
                .insert(egui::FontFamily::Name("GothicCJK".into()), prop);
            ctx.set_fonts(fonts);

            let video_rect =
                egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1920.0, 1080.0));
            let mut popup_state = Some(DictPopupState {
                matched_term: "飽きる".into(),
                source_text: "飽きる".into(),
                char_range: (0, 3),
                word_rect: egui::Rect::from_min_size(
                    egui::pos2(400.0, 100.0),
                    egui::vec2(40.0, 30.0),
                ),
                extra_word_rects: vec![],
                box_rect: egui::Rect::from_min_size(
                    egui::pos2(380.0, 100.0),
                    egui::vec2(120.0, 30.0),
                ),
                entries: (0..20)
                    .map(|i| super::super::models::TermEntry {
                        term: format!("飽きる{i}"),
                        reading: "あきる".into(),
                        definition_tags: Some("v1 vi".into()),
                        rules: String::new(),
                        score: 0.0,
                        glossary: vec![
                            super::super::models::GlossaryEntry::Text(
                                "to get tired of; to lose interest in; to have enough of".into(),
                            ),
                            super::super::models::GlossaryEntry::Text(
                                "to become sated; to grow weary of".into(),
                            ),
                        ],
                        sequence: i + 1,
                        term_tags: None,
                        inflection_reasons: vec![],
                        frequency: None,
                        pitches: vec![],
                        custom_name_id: None,
                        custom_tag: None,
                    })
                    .collect(),
                is_popup_hovered: false,
                popup_rect: None,
                last_hover_time: Instant::now(),
                last_word_hover_time: Instant::now(),
                child: None,
            });

            let offset_key = egui::Id::new("jitendex_dict_popup_scroll_offset");
            let mut time = 0.0f64;
            let mut run_frame = |events: Vec<egui::Event>| -> (f32, egui::Rect) {
                time += 1.0 / 60.0;
                let raw = egui::RawInput {
                    screen_rect: Some(video_rect),
                    time: Some(time),
                    predicted_dt: 1.0 / 60.0,
                    events,
                    ..Default::default()
                };
                let _ = ctx.run(raw, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let cfg = PopupDrawConfig {
                            video_rect,
                            show_highlight: true,
                            popup_under_crt,
                            scale: 1.0,
                            can_clip: false,
                        };
                        let mut cb = PopupCallbacks {
                            mine_status: |_: &TermEntry| crate::bank::MineStatus::Available,
                            is_mined: |_: &TermEntry| false,
                            lookup_fn: None,
                        };
                        let _ = draw_dict_popup(ui, &mut popup_state, &cfg, &mut cb);
                    });
                });
                (
                    ctx.data(|d| d.get_temp::<f32>(offset_key)).unwrap_or(0.0),
                    popup_state.as_ref().unwrap().popup_rect.unwrap(),
                )
            };

            // Warm up layout so ScrollArea knows content_is_too_large
            let mut popup_rect = video_rect;
            for _ in 0..3 {
                popup_rect = run_frame(vec![]).1;
            }
            let grab_x = popup_rect.left() + 120.0; // Directly over headword/definition labels
            let start_y = popup_rect.top() + 500.0;

            // 1. Click and drag upwards on the content to scroll down the list with velocity
            run_frame(vec![
                egui::Event::PointerMoved(egui::pos2(grab_x, start_y)),
                egui::Event::PointerButton {
                    pos: egui::pos2(grab_x, start_y),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
            for step in 1..=6 {
                let y = start_y - step as f32 * 45.0;
                run_frame(vec![egui::Event::PointerMoved(egui::pos2(grab_x, y))]);
            }
            let end_drag1_y = start_y - 6.0 * 45.0;
            let (offset_at_release, _) = run_frame(vec![egui::Event::PointerButton {
                pos: egui::pos2(grab_x, end_drag1_y),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }]);
            assert!(
                offset_at_release > 100.0,
                "Expected drag-to-scroll to move down: {offset_at_release}"
            );

            // 2. Let inertia/momentum carry the list further down for a few frames
            let mut offset_in_momentum = offset_at_release;
            for _ in 0..4 {
                offset_in_momentum = run_frame(vec![]).0;
            }
            assert!(
                offset_in_momentum > offset_at_release,
                "Expected inertia/momentum to continue scrolling down ({offset_at_release} -> {offset_in_momentum})"
            );

            // 3. Grab the moving list again directly on a label and reverse flow back up (drag down)
            let catch_y = popup_rect.top() + 200.0;
            run_frame(vec![
                egui::Event::PointerMoved(egui::pos2(grab_x, catch_y)),
                egui::Event::PointerButton {
                    pos: egui::pos2(grab_x, catch_y),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
            let mut reversed_offset = offset_in_momentum;
            for step in 1..=8 {
                let y = catch_y + step as f32 * 50.0;
                reversed_offset =
                    run_frame(vec![egui::Event::PointerMoved(egui::pos2(grab_x, y))]).0;
            }
            run_frame(vec![egui::Event::PointerButton {
                pos: egui::pos2(grab_x, catch_y + 400.0),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }]);
            for _ in 0..4 {
                reversed_offset = run_frame(vec![]).0;
            }

            assert!(
                reversed_offset < offset_in_momentum,
                "Reversing drag should scroll back up ({offset_in_momentum} -> {reversed_offset})"
            );
        }
    }

    #[test]
    fn test_dict_popup_momentum_does_not_transfer_to_new_popup_after_dismiss_or_switch() {
        let ctx = egui::Context::default();
        let mut fonts = egui::FontDefinitions::default();
        let prop = fonts
            .families
            .get(&egui::FontFamily::Proportional)
            .cloned()
            .unwrap_or_default();
        fonts
            .families
            .insert(egui::FontFamily::Name("GothicCJK".into()), prop);
        ctx.set_fonts(fonts);

        let video_rect =
            egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1920.0, 1080.0));
        let make_popup = |word: &str| DictPopupState {
            matched_term: word.into(),
            source_text: word.into(),
            char_range: (0, word.chars().count()),
            word_rect: egui::Rect::from_min_size(egui::pos2(400.0, 100.0), egui::vec2(40.0, 30.0)),
            extra_word_rects: vec![],
            box_rect: egui::Rect::from_min_size(egui::pos2(380.0, 100.0), egui::vec2(120.0, 30.0)),
            entries: (0..20)
                .map(|i| super::super::models::TermEntry {
                    term: format!("{word}{i}"),
                    reading: "あきる".into(),
                    definition_tags: Some("v1 vi".into()),
                    rules: String::new(),
                    score: 0.0,
                    glossary: vec![super::super::models::GlossaryEntry::Text(
                        "to get tired of; to lose interest in; to have enough of".into(),
                    )],
                    sequence: i + 1,
                    term_tags: None,
                    inflection_reasons: vec![],
                    frequency: None,
                    pitches: vec![],
                    custom_name_id: None,
                    custom_tag: None,
                })
                .collect(),
            is_popup_hovered: false,
            popup_rect: None,
            last_hover_time: Instant::now(),
            last_word_hover_time: Instant::now(),
            child: None,
        };

        let mut popup_state = Some(make_popup("飽きる"));
        let offset_key = egui::Id::new("jitendex_dict_popup_scroll_offset");
        let time = std::cell::Cell::new(0.0f64);

        let run_frame =
            |popup_state: &mut Option<DictPopupState>, events: Vec<egui::Event>| -> f32 {
                time.set(time.get() + 1.0 / 60.0);
                let raw = egui::RawInput {
                    screen_rect: Some(video_rect),
                    time: Some(time.get()),
                    predicted_dt: 1.0 / 60.0,
                    events,
                    ..Default::default()
                };
                let _ = ctx.run(raw, |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let cfg = PopupDrawConfig {
                            video_rect,
                            show_highlight: true,
                            popup_under_crt: true,
                            scale: 1.0,
                            can_clip: false,
                        };
                        let mut cb = PopupCallbacks {
                            mine_status: |_: &TermEntry| crate::bank::MineStatus::Available,
                            is_mined: |_: &TermEntry| false,
                            lookup_fn: None,
                        };
                        let _ = draw_dict_popup(ui, popup_state, &cfg, &mut cb);
                    });
                });
                ctx.data(|d| d.get_temp::<f32>(offset_key)).unwrap_or(0.0)
            };

        for _ in 0..3 {
            run_frame(&mut popup_state, vec![]);
        }
        let popup_rect = popup_state.as_ref().unwrap().popup_rect.unwrap();
        let grab_x = popup_rect.left() + 120.0;
        let start_y = popup_rect.top() + 500.0;

        // Flick-drag popup 1 so it has strong downward kinetic scrolling momentum
        let flick = |popup_state: &mut Option<DictPopupState>| {
            run_frame(
                popup_state,
                vec![
                    egui::Event::PointerMoved(egui::pos2(grab_x, start_y)),
                    egui::Event::PointerButton {
                        pos: egui::pos2(grab_x, start_y),
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            for step in 1..=5 {
                let y = start_y - step as f32 * 50.0;
                run_frame(
                    popup_state,
                    vec![egui::Event::PointerMoved(egui::pos2(grab_x, y))],
                );
            }
            let release_y = start_y - 250.0;
            let off1 = run_frame(
                popup_state,
                vec![egui::Event::PointerButton {
                    pos: egui::pos2(grab_x, release_y),
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
            let off2 = run_frame(popup_state, vec![]);
            assert!(
                off2 > off1,
                "Popup should be actively scrolling with momentum ({off1} -> {off2})"
            );
        };

        flick(&mut popup_state);

        // Case 1: Dismiss popup while it still has momentum, then open a new popup (even for the same word)
        popup_state = None;
        run_frame(&mut popup_state, vec![]);
        popup_state = Some(make_popup("飽きる"));
        for frame in 0..5 {
            let offset = run_frame(&mut popup_state, vec![]);
            assert_eq!(
                offset, 0.0,
                "Reopened popup after dismissal must not inherit momentum (frame {frame})"
            );
        }

        // Case 2: Flick again, then switch directly to another word's popup without a dismissal gap
        flick(&mut popup_state);
        popup_state = Some(make_popup("食べる"));
        for frame in 0..5 {
            let offset = run_frame(&mut popup_state, vec![]);
            assert_eq!(
                offset, 0.0,
                "Switched popup must not inherit momentum from previous word (frame {frame})"
            );
        }
    }

    fn setup_japanese_test_ctx() -> egui::Context {
        let ctx = egui::Context::default();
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

    fn simple_entry(
        term: &str,
        reading: &str,
        gloss: &str,
        seq: i64,
    ) -> super::super::models::TermEntry {
        super::super::models::TermEntry {
            term: term.into(),
            reading: reading.into(),
            definition_tags: Some("n".into()),
            rules: String::new(),
            score: 100.0,
            glossary: vec![super::super::models::GlossaryEntry::Text(gloss.into())],
            sequence: seq,
            term_tags: None,
            inflection_reasons: vec![],
            frequency: None,
            pitches: vec![],
            custom_name_id: None,
            custom_tag: None,
        }
    }

    #[test]
    fn test_recursive_popup_chain_crt_modes_and_layout_bounds() {
        for popup_under_crt in [false, true] {
            let ctx = setup_japanese_test_ctx();
            let safe_rect =
                egui::Rect::from_min_size(egui::pos2(60.0, 50.0), egui::vec2(1800.0, 960.0));
            let root_word =
                egui::Rect::from_min_size(egui::pos2(400.0, 120.0), egui::vec2(80.0, 32.0));

            let mut popup_state = Some(DictPopupState {
                matched_term: "図書館".into(),
                source_text: "図書館".into(),
                char_range: (0, 3),
                word_rect: root_word,
                extra_word_rects: vec![],
                box_rect: root_word,
                entries: vec![simple_entry(
                    "図書館",
                    "としょかん",
                    "書物を集めて公開する施設",
                    1,
                )],
                is_popup_hovered: false,
                popup_rect: None,
                last_hover_time: Instant::now(),
                last_word_hover_time: Instant::now(),
                child: None,
            });

            let lookup =
                |text: &str,
                 char_idx: usize|
                 -> Option<(usize, usize, Vec<super::super::models::TermEntry>)> {
                    let chars: Vec<char> = text.chars().collect();
                    let tail: String = chars.get(char_idx..)?.iter().collect();
                    if tail.starts_with("書物") {
                        Some((
                            char_idx,
                            char_idx + 2,
                            vec![simple_entry("書物", "しょもつ", "本や書籍のこと", 2)],
                        ))
                    } else if tail.starts_with("書籍") {
                        Some((
                            char_idx,
                            char_idx + 2,
                            vec![simple_entry("書籍", "しょせき", "印刷された冊子", 3)],
                        ))
                    } else {
                        None
                    }
                };

            let sim_time = std::cell::Cell::new(1.0f64);
            let run_frame_at =
                |popup_state: &mut Option<DictPopupState>, t: f64, events: Vec<egui::Event>| {
                    sim_time.set(t);
                    let mut out = (None, Vec::new());
                    let _ = ctx.run(
                        egui::RawInput {
                            screen_rect: Some(safe_rect),
                            time: Some(t),
                            events,
                            ..Default::default()
                        },
                        |ctx| {
                            egui::CentralPanel::default().show(ctx, |ui| {
                                let cfg = PopupDrawConfig {
                                    video_rect: safe_rect,
                                    show_highlight: true,
                                    popup_under_crt,
                                    scale: 1.0,
                                    can_clip: true,
                                };
                                let mut cb = PopupCallbacks {
                                    mine_status: |_: &TermEntry| crate::bank::MineStatus::Available,
                                    is_mined: |_: &TermEntry| false,
                                    lookup_fn: Some(lookup),
                                };
                                out = draw_dict_popup_with_lookup(ui, popup_state, &cfg, &mut cb);
                            });
                        },
                    );
                    out
                };

            // Warm up layer 0 (layer 0 has no delay)
            let mut layer0_prims = 0;
            for i in 0..3 {
                let (_, prims) = run_frame_at(&mut popup_state, 1.0 + i as f64 * 0.016, vec![]);
                layer0_prims = prims.len();
            }
            assert_eq!(popup_state.as_ref().unwrap().deepest_depth(), 0);
            let rect0 = popup_state.as_ref().unwrap().popup_rect.unwrap();
            assert!(
                safe_rect.contains_rect(rect0),
                "{rect0:?} not in {safe_rect:?}"
            );
            if popup_under_crt {
                assert!(layer0_prims > 0);
            } else {
                assert_eq!(layer0_prims, 0);
            }

            // Scan inside layer 0 to find where "書物" is rendered, verify it does NOT open
            // before RECURSIVE_POPUP_HOVER_DELAY (0.5s), and opens once 0.5s has elapsed.
            let mut opened_layer1 = false;
            let mut y = rect0.top() + 80.0;
            let mut t = 2.0f64;
            while y < rect0.bottom() - 30.0 && !opened_layer1 {
                let mut x = rect0.left() + 24.0;
                while x < rect0.left() + 300.0 {
                    t += 1.0;
                    // Initial hover at time `t`: must not open immediately
                    run_frame_at(
                        &mut popup_state,
                        t,
                        vec![egui::Event::PointerMoved(egui::pos2(x, y))],
                    );
                    assert!(
                        popup_state.as_ref().unwrap().child.is_none(),
                        "Recursive popup must wait for 0.5s hover delay before opening"
                    );
                    // At t + 0.3s (< 0.5s): still must not open
                    run_frame_at(
                        &mut popup_state,
                        t + 0.3,
                        vec![egui::Event::PointerMoved(egui::pos2(x, y))],
                    );
                    assert!(popup_state.as_ref().unwrap().child.is_none());
                    // At t + 0.55s (>= 0.5s): opens if pointer is over "書物"
                    run_frame_at(
                        &mut popup_state,
                        t + 0.55,
                        vec![egui::Event::PointerMoved(egui::pos2(x, y))],
                    );
                    if popup_state.as_ref().unwrap().child.is_some() {
                        opened_layer1 = true;
                        break;
                    }
                    x += 18.0;
                }
                y += 18.0;
            }
            assert!(
                opened_layer1,
                "Hovering '書物' in layer 0 definition for 0.5s must open recursive popup layer 1 (under_crt={popup_under_crt})"
            );

            // Settle layer 1 layout
            let mut layer1_prims = 0;
            let layer1_word_center = popup_state
                .as_ref()
                .unwrap()
                .child
                .as_ref()
                .unwrap()
                .word_rect
                .center();
            for i in 0..3 {
                let (_, prims) = run_frame_at(
                    &mut popup_state,
                    t + 0.6 + i as f64 * 0.016,
                    vec![egui::Event::PointerMoved(layer1_word_center)],
                );
                layer1_prims = prims.len();
            }
            assert_eq!(popup_state.as_ref().unwrap().deepest_depth(), 1);
            let child1 = popup_state.as_ref().unwrap().child.as_ref().unwrap();
            assert_eq!(child1.matched_term, "書物");
            let rect1 = child1.popup_rect.unwrap();
            assert!(
                safe_rect.contains_rect(rect1),
                "Layer 1 rect {rect1:?} must stay inside safe_rect {safe_rect:?}"
            );
            assert!(
                !rect1.intersects(child1.word_rect),
                "Layer 1 rect {rect1:?} must not cover its anchor word_rect {:?}",
                child1.word_rect
            );
            if popup_under_crt {
                assert!(
                    layer1_prims > layer0_prims,
                    "CRT primitives must include both layer 0 and layer 1 ({layer1_prims} <= {layer0_prims})"
                );
            }

            // Now scan inside layer 1 to find "書籍" and open layer 2 (grandchild popup) after 0.5s dwell
            let mut opened_layer2 = false;
            let mut y = rect1.top() + 80.0;
            while y < rect1.bottom() - 30.0 && !opened_layer2 {
                let mut x = rect1.left() + 24.0;
                while x < rect1.left() + 300.0 {
                    t += 1.0;
                    run_frame_at(
                        &mut popup_state,
                        t,
                        vec![egui::Event::PointerMoved(egui::pos2(x, y))],
                    );
                    run_frame_at(
                        &mut popup_state,
                        t + 0.55,
                        vec![egui::Event::PointerMoved(egui::pos2(x, y))],
                    );
                    if let Some(c2) = popup_state
                        .as_ref()
                        .unwrap()
                        .child
                        .as_ref()
                        .and_then(|c| c.child.as_ref())
                    {
                        if c2.matched_term == "書籍" {
                            opened_layer2 = true;
                            break;
                        }
                        popup_state.as_mut().unwrap().child.as_mut().unwrap().child = None;
                    }
                    x += 18.0;
                }
                y += 18.0;
            }
            assert!(
                opened_layer2,
                "Hovering '書籍' in layer 1 definition for 0.5s must open recursive popup layer 2 (under_crt={popup_under_crt})"
            );

            let layer2_word_center = popup_state
                .as_ref()
                .unwrap()
                .child
                .as_ref()
                .unwrap()
                .child
                .as_ref()
                .unwrap()
                .word_rect
                .center();
            for i in 0..3 {
                run_frame_at(
                    &mut popup_state,
                    t + 0.6 + i as f64 * 0.016,
                    vec![egui::Event::PointerMoved(layer2_word_center)],
                );
            }
            assert_eq!(popup_state.as_ref().unwrap().deepest_depth(), 2);
            let child2 = popup_state
                .as_ref()
                .unwrap()
                .child
                .as_ref()
                .unwrap()
                .child
                .as_ref()
                .unwrap();
            assert_eq!(child2.matched_term, "書籍");
            let rect2 = child2.popup_rect.unwrap();
            assert!(
                safe_rect.contains_rect(rect2),
                "Layer 2 rect {rect2:?} must stay inside safe_rect {safe_rect:?}"
            );
        }
    }

    #[test]
    fn test_recursive_same_word_with_furigana_and_hover_delay() {
        let ctx = setup_japanese_test_ctx();
        let safe_rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1920.0, 1080.0));
        let root_word = egui::Rect::from_min_size(egui::pos2(400.0, 120.0), egui::vec2(80.0, 32.0));

        // Root popup is for "確か", and its structured content contains an example sentence
        // with furigana `<ruby>確<rt>たし</rt></ruby>かだ`.
        let structured_sense = serde_json::json!({
            "type": "structured-content",
            "content": {
                "tag": "div",
                "data": { "content": "sense-group" },
                "content": [
                    {
                        "tag": "div",
                        "data": { "content": "sense" },
                        "content": [
                            {
                                "tag": "ul",
                                "data": { "content": "glossary" },
                                "content": [
                                    { "tag": "li", "content": "certain; sure; definite" }
                                ]
                            },
                            {
                                "tag": "div",
                                "data": { "content": "example-sentence" },
                                "content": [
                                    {
                                        "tag": "div",
                                        "data": { "content": "example-sentence-a" },
                                        "content": [
                                            {
                                                "tag": "ruby",
                                                "content": [
                                                    "確",
                                                    { "tag": "rt", "content": "たし" }
                                                ]
                                            },
                                            "かだ"
                                        ]
                                    }
                                ]
                            }
                        ]
                    }
                ]
            }
        });

        let tashika_entry = super::super::models::TermEntry {
            term: "確か".into(),
            reading: "たしか".into(),
            definition_tags: Some("adj-na adv".into()),
            rules: String::new(),
            score: 100.0,
            glossary: vec![super::super::models::GlossaryEntry::Structured(
                structured_sense,
            )],
            sequence: 1,
            term_tags: None,
            inflection_reasons: vec![],
            frequency: None,
            pitches: vec![],
            custom_name_id: None,
            custom_tag: None,
        };

        let mut popup_state = Some(DictPopupState {
            matched_term: "確か".into(),
            source_text: "確か".into(),
            char_range: (0, 2),
            word_rect: root_word,
            extra_word_rects: vec![],
            box_rect: root_word,
            entries: vec![tashika_entry.clone()],
            is_popup_hovered: false,
            popup_rect: None,
            last_hover_time: Instant::now(),
            last_word_hover_time: Instant::now(),
            child: None,
        });

        let lookup = |text: &str,
                      char_idx: usize|
         -> Option<(usize, usize, Vec<super::super::models::TermEntry>)> {
            let chars: Vec<char> = text.chars().collect();
            let tail: String = chars.get(char_idx..)?.iter().collect();
            if tail.starts_with("確か") {
                Some((char_idx, char_idx + 2, vec![tashika_entry.clone()]))
            } else {
                None
            }
        };

        let run_frame_at =
            |popup_state: &mut Option<DictPopupState>, t: f64, events: Vec<egui::Event>| {
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(safe_rect),
                        time: Some(t),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let cfg = PopupDrawConfig {
                                video_rect: safe_rect,
                                show_highlight: true,
                                popup_under_crt: false,
                                scale: 1.0,
                                can_clip: false,
                            };
                            let mut cb = PopupCallbacks {
                                mine_status: |_: &TermEntry| crate::bank::MineStatus::Available,
                                is_mined: |_: &TermEntry| false,
                                lookup_fn: Some(lookup),
                            };
                            let _ = draw_dict_popup_with_lookup(ui, popup_state, &cfg, &mut cb);
                        });
                    },
                );
            };

        for i in 0..3 {
            run_frame_at(&mut popup_state, 1.0 + i as f64 * 0.016, vec![]);
        }
        let rect0 = popup_state.as_ref().unwrap().popup_rect.unwrap();

        // Scan the example sentence area (below the English definition line) for `<ruby>確<rt>たし</rt></ruby>かだ`
        let mut ruby_word_rect = None;
        let mut t = 10.0f64;
        let mut y = rect0.top() + 140.0;
        while y < rect0.bottom() - 20.0 && ruby_word_rect.is_none() {
            let mut x = rect0.left() + 40.0;
            while x < rect0.left() + 260.0 {
                t += 1.0;
                run_frame_at(
                    &mut popup_state,
                    t,
                    vec![egui::Event::PointerMoved(egui::pos2(x, y))],
                );
                run_frame_at(
                    &mut popup_state,
                    t + 0.55,
                    vec![egui::Event::PointerMoved(egui::pos2(x, y))],
                );
                if let Some(child) = popup_state.as_ref().unwrap().child.as_ref() {
                    if child.source_text == "確かだ" {
                        assert_eq!(child.matched_term, "確か");
                        assert_eq!(child.char_range, (0, 2));
                        ruby_word_rect = Some(child.word_rect);
                        break;
                    }
                    popup_state.as_mut().unwrap().child = None;
                }
                x += 12.0;
            }
            y += 12.0;
        }
        let ruby_rect = ruby_word_rect
            .expect("Hovering `<ruby>確<rt>たし</rt></ruby>か` inside `確か` must open recursive popup for `確か`");

        // Also verify hovering specifically near the TOP of `ruby_rect` (where the furigana `たし` sits)
        // opens the recursive popup for `確か` after 0.5s.
        popup_state.as_mut().unwrap().child = None;
        t += 1.0;
        run_frame_at(
            &mut popup_state,
            t,
            vec![egui::Event::PointerMoved(egui::pos2(0.0, 0.0))],
        );
        let furigana_pos = egui::pos2(ruby_rect.left() + 8.0, ruby_rect.top() + 4.0);
        t += 1.0;
        run_frame_at(
            &mut popup_state,
            t,
            vec![egui::Event::PointerMoved(furigana_pos)],
        );
        assert!(
            popup_state.as_ref().unwrap().child.is_none(),
            "Must not open before 0.5s dwell on furigana"
        );
        run_frame_at(
            &mut popup_state,
            t + 0.55,
            vec![egui::Event::PointerMoved(furigana_pos)],
        );
        let child = popup_state.as_ref().unwrap().child.as_ref().expect(
            "Hovering on the furigana `たし` of `<ruby>確<rt>たし</rt></ruby>か` must open `確か`",
        );
        assert_eq!(child.matched_term, "確か");
        assert_eq!(child.source_text, "確かだ");
        assert_eq!(child.char_range, (0, 2));
    }

    #[test]
    fn test_mining_buttons_only_on_first_layer_and_mouse_click_depth_awareness() {
        for popup_under_crt in [false, true] {
            let ctx = setup_japanese_test_ctx();
            let screen_rect =
                egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1920.0, 1080.0));
            let root_word =
                egui::Rect::from_min_size(egui::pos2(400.0, 120.0), egui::vec2(80.0, 32.0));

            // Place child popup so it overlaps the top-right corner of parent popup (layer 0),
            // right where layer 0's `+` and `++` mining buttons live!
            let make_stack = || {
                let mut root = DictPopupState {
                    matched_term: "図書館".into(),
                    source_text: "図書館".into(),
                    char_range: (0, 3),
                    word_rect: root_word,
                    extra_word_rects: vec![],
                    box_rect: root_word,
                    entries: vec![simple_entry("図書館", "としょかん", "本を読む場所", 1)],
                    is_popup_hovered: false,
                    popup_rect: None,
                    last_hover_time: Instant::now(),
                    last_word_hover_time: Instant::now(),
                    child: None,
                };
                // Anchor child word near (650, 120) so child popup's placement overlaps root popup's
                // top-right mining buttons around x ~ 1250..1360, y ~ 160..240.
                let child_word =
                    egui::Rect::from_min_size(egui::pos2(650.0, 120.0), egui::vec2(60.0, 32.0));
                root.child = Some(Box::new(DictPopupState {
                    matched_term: "書物".into(),
                    source_text: "本を読む場所".into(),
                    char_range: (0, 1),
                    word_rect: child_word,
                    extra_word_rects: vec![],
                    box_rect: child_word,
                    entries: vec![simple_entry("書物", "しょもつ", "書籍のこと", 2)],
                    is_popup_hovered: false,
                    popup_rect: None,
                    last_hover_time: Instant::now(),
                    last_word_hover_time: Instant::now(),
                    child: None,
                }));
                root
            };

            let mut popup_state = Some(make_stack());
            let run_frame = |popup_state: &mut Option<DictPopupState>, events: Vec<egui::Event>| {
                let mut action = None;
                let _ = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen_rect),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            let cfg = PopupDrawConfig {
                                video_rect: screen_rect,
                                show_highlight: true,
                                popup_under_crt,
                                scale: 1.0,
                                can_clip: true, // so both + and ++ exist on layer 0
                            };
                            let mut cb = PopupCallbacks {
                                mine_status: |_: &TermEntry| crate::bank::MineStatus::Available,
                                is_mined: |_: &TermEntry| false,
                                lookup_fn: None,
                            };
                            action = draw_dict_popup(ui, popup_state, &cfg, &mut cb).0;
                        });
                    },
                );
                action
            };

            for _ in 0..3 {
                run_frame(&mut popup_state, vec![]);
            }

            let rect0 = popup_state.as_ref().unwrap().popup_rect.unwrap();
            let rect1 = popup_state
                .as_ref()
                .unwrap()
                .child
                .as_ref()
                .unwrap()
                .popup_rect
                .unwrap();
            assert!(
                rect0.intersects(rect1),
                "Expected rect0 {rect0:?} and rect1 {rect1:?} to overlap"
            );

            // 1. Verify Z-order: at the overlap region, egui's top layer is layer 1 (not layer 0).
            let overlap = rect0.intersect(rect1);
            assert!(overlap.is_positive());
            let top_layer = ctx.layer_id_at(overlap.center()).unwrap();
            assert_eq!(top_layer, popup_layer_id(popup_under_crt, 1));
            assert_eq!(
                popup_state
                    .as_ref()
                    .unwrap()
                    .topmost_layer_at(overlap.center()),
                Some(1)
            );

            // 2. Verify mining buttons (+ and ++) are NOT present on layer 1 (depth == 1):
            // Click where `+` and `++` would be in layer 1's top-right corner.
            let layer1_plus_pos =
                egui::pos2(rect1.right() - 24.0 - 28.0, rect1.top() + 18.0 + 28.0);
            let layer1_clip_pos = egui::pos2(
                rect1.right() - 24.0 - 56.0 - 8.0 - 28.0,
                rect1.top() + 18.0 + 28.0,
            );
            for pos in [layer1_plus_pos, layer1_clip_pos] {
                for pressed in [true, false] {
                    let action = run_frame(
                        &mut popup_state,
                        vec![
                            egui::Event::PointerMoved(pos),
                            egui::Event::PointerButton {
                                pos,
                                button: egui::PointerButton::Primary,
                                pressed,
                                modifiers: egui::Modifiers::NONE,
                            },
                        ],
                    );
                    assert_eq!(
                        action, None,
                        "Recursive popup (depth > 0) must NEVER show or trigger + or ++ mining buttons"
                    );
                }
            }

            // 3. Verify mouse click depth occlusion: clicking layer 0's `+` button position
            // WHILE it is covered by layer 1 must NOT trigger mining on layer 0 and must NOT
            // dismiss layer 1!
            let layer0_plus_pos =
                egui::pos2(rect0.right() - 24.0 - 28.0, rect0.top() + 18.0 + 28.0);
            assert!(
                rect1.contains(layer0_plus_pos),
                "Layer 1 {rect1:?} must cover layer 0's + button at {layer0_plus_pos:?}"
            );
            for pressed in [true, false] {
                let action = run_frame(
                    &mut popup_state,
                    vec![
                        egui::Event::PointerMoved(layer0_plus_pos),
                        egui::Event::PointerButton {
                            pos: layer0_plus_pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
                assert_eq!(
                    action, None,
                    "Clicking inside child popup over parent's + button must not click through to parent"
                );
            }
            assert!(
                popup_state.as_ref().unwrap().child.is_some(),
                "Clicking inside child popup must not dismiss child popup"
            );

            // 4. Clicking on an exposed (un-occluded) area of layer 0 dismisses child popup (layer 1).
            let exposed_layer0_pos = egui::pos2(rect0.left() + 40.0, rect0.top() + 120.0);
            assert!(rect0.contains(exposed_layer0_pos) && !rect1.contains(exposed_layer0_pos));
            for pressed in [true, false] {
                run_frame(
                    &mut popup_state,
                    vec![
                        egui::Event::PointerMoved(exposed_layer0_pos),
                        egui::Event::PointerButton {
                            pos: exposed_layer0_pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
            assert!(
                popup_state.as_ref().unwrap().child.is_none(),
                "Clicking exposed parent popup area must dismiss deeper child popup"
            );

            // 5. Now that layer 0 is un-occluded, clicking layer 0's `+` and `++` buttons works!
            let mut mined = false;
            for pressed in [true, false] {
                let action = run_frame(
                    &mut popup_state,
                    vec![
                        egui::Event::PointerMoved(layer0_plus_pos),
                        egui::Event::PointerButton {
                            pos: layer0_plus_pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
                if !pressed {
                    mined = action == Some(PopupAction::Mine(0));
                }
            }
            assert!(mined, "Layer 0 + button must trigger PopupAction::Mine(0)");

            let layer0_clip_pos = egui::pos2(
                rect0.right() - 24.0 - 56.0 - 8.0 - 28.0,
                rect0.top() + 18.0 + 28.0,
            );
            let mut mined_and_clipped = false;
            for pressed in [true, false] {
                let action = run_frame(
                    &mut popup_state,
                    vec![
                        egui::Event::PointerMoved(layer0_clip_pos),
                        egui::Event::PointerButton {
                            pos: layer0_clip_pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
                if !pressed {
                    mined_and_clipped = action == Some(PopupAction::MineAndClip(0));
                }
            }
            assert!(
                mined_and_clipped,
                "Layer 0 ++ button must trigger PopupAction::MineAndClip(0)"
            );
        }
    }

    #[test]
    fn test_popup_under_crt_caches_tessellation_and_preserves_noop_paintlist() {
        let ctx = egui::Context::default();
        let mut fonts = egui::FontDefinitions::default();
        let family = fonts.families[&egui::FontFamily::Proportional].clone();
        fonts
            .families
            .insert(egui::FontFamily::Name("GothicCJK".into()), family);
        ctx.set_fonts(fonts);
        let video_rect =
            egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(1920.0, 1080.0));
        let word_rect =
            egui::Rect::from_min_size(egui::pos2(400.0, 800.0), egui::vec2(120.0, 40.0));
        let mut popup_state = Some(DictPopupState {
            matched_term: "食べる".into(),
            source_text: "食べる".into(),
            char_range: (0, 3),
            word_rect,
            extra_word_rects: vec![],
            box_rect: word_rect,
            entries: vec![super::super::models::TermEntry {
                term: "食べる".into(),
                reading: "たべる".into(),
                definition_tags: None,
                rules: String::new(),
                score: 0.0,
                glossary: vec![super::super::models::GlossaryEntry::Text(
                    "to eat; to consume".into(),
                )],
                sequence: 100,
                term_tags: None,
                inflection_reasons: vec![],
                frequency: None,
                pitches: vec![],
                custom_name_id: None,
                custom_tag: None,
            }],
            is_popup_hovered: false,
            popup_rect: None,
            last_hover_time: Instant::now(),
            last_word_hover_time: Instant::now(),
            child: None,
        });

        let run_crt_frame = |popup_state: &mut Option<DictPopupState>,
                             mine_status: crate::bank::MineStatus,
                             time: f64| {
            let mut prims = Vec::new();
            let layer_id = popup_layer_id(true, 0);
            let mut paint_list_len = 0usize;
            let mut all_noop = false;
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(video_rect),
                    time: Some(time),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        let cfg = PopupDrawConfig {
                            video_rect,
                            show_highlight: true,
                            popup_under_crt: true,
                            scale: 1.0,
                            can_clip: true,
                        };
                        let mut cb = PopupCallbacks {
                            mine_status: |_: &TermEntry| mine_status,
                            is_mined: |_: &TermEntry| {
                                mine_status != crate::bank::MineStatus::Available
                            },
                            lookup_fn: None::<NoLookupFn>,
                        };
                        let (_, p) = draw_dict_popup_with_lookup(ui, popup_state, &cfg, &mut cb);
                        prims = p;
                    });
                    ctx.graphics_mut(|g| {
                        if let Some(list) = g.get_mut(layer_id) {
                            let entries: Vec<_> = list.all_entries().collect();
                            paint_list_len = entries.len();
                            all_noop = entries
                                .iter()
                                .all(|cs| matches!(cs.shape, egui::Shape::Noop));
                        }
                    });
                },
            );
            let _ = out;
            (prims, paint_list_len, all_noop)
        };

        // Frame 0 is egui::Area's invisible sizing pass; Frame 1+ paints visible shapes.
        let _ = run_crt_frame(&mut popup_state, crate::bank::MineStatus::Available, 0.05);

        let m0 = POPUP_TESS_MISS_COUNT.with(|c| c.get());
        let (prims1, len1, noop1) =
            run_crt_frame(&mut popup_state, crate::bank::MineStatus::Available, 0.1);
        let m1 = POPUP_TESS_MISS_COUNT.with(|c| c.get());
        assert!(!prims1.is_empty());
        assert!(len1 > 0, "PaintList length must be preserved (not drained)");
        assert!(
            noop1,
            "All popup layer shapes must be overwritten with Shape::Noop"
        );
        assert_eq!(m1, m0 + 1);

        // Stationary frame within same blink/gem step: reuses cached tessellation (0 misses)
        // while still overwriting PaintList entries with Shape::Noop!
        let (prims2, len2, noop2) =
            run_crt_frame(&mut popup_state, crate::bank::MineStatus::Available, 0.2);
        let m2 = POPUP_TESS_MISS_COUNT.with(|c| c.get());
        assert_eq!(prims2.len(), prims1.len());
        assert_eq!(len2, len1);
        assert!(noop2);
        assert_eq!(
            m2, m1,
            "Unchanged popup frame must reuse cached CRT tessellation"
        );

        // Changing mining status immediately invalidates the signature and re-tessellates!
        let (prims3, _, noop3) =
            run_crt_frame(&mut popup_state, crate::bank::MineStatus::Mined, 0.2);
        let m3 = POPUP_TESS_MISS_COUNT.with(|c| c.get());
        assert!(!prims3.is_empty());
        assert!(noop3);
        assert_eq!(
            m3,
            m2 + 1,
            "Mining status visual change must invalidate cached CRT tessellation"
        );
    }
}
