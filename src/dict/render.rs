use super::models::{GlossaryEntry, PitchAccent, TermEntry, TermKey};
use super::theme;
use eframe::egui::{self, text::LayoutJob, Color32, FontId, RichText, TextFormat};

pub const FONT_DICT_FAMILY: &str = "GothicCJK";

thread_local! {
    /// Scale applied to all dictionary fonts. The popup renders at 1.0 (it is drawn large
    /// over the video); other views (e.g. the mining bank) render the same content smaller.
    static DICT_SCALE: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) };
}

/// Current dictionary font scale.
#[inline]
pub fn dict_scale() -> f32 {
    DICT_SCALE.with(|s| s.get())
}

/// Runs `f` with all dictionary rendering scaled by `scale`.
pub fn with_dict_scale<R>(scale: f32, f: impl FnOnce() -> R) -> R {
    let previous = DICT_SCALE.with(|s| s.replace(scale));
    let result = f();
    DICT_SCALE.with(|s| s.set(previous));
    result
}

/// A single laid-out character inside a dictionary popup, with its bounding box in the
/// popup layer's local coordinate space and its visual line/row index.
#[derive(Clone, Debug)]
pub struct PlacedPopupChar {
    pub ch: char,
    pub rect: egui::Rect,
    pub row_idx: usize,
}

/// Result of probing which character inside a dictionary popup is under the pointer.
#[derive(Clone, Debug)]
pub struct PopupTextHit {
    pub chars: Vec<PlacedPopupChar>,
    pub hovered_char_idx: usize,
}

struct PopupHoverProbe {
    /// Pointer position in the popup layer's local coordinate space.
    local_pointer: egui::Pos2,
    /// Clip rect of the popup's scroll viewport in local coordinates.
    clip_rect: egui::Rect,
    /// True if an interactive button (`+`, `++`, delete custom name) was hovered.
    button_hovered: bool,
    /// The matched Japanese text run and character index under `local_pointer`, if any.
    hit: Option<PopupTextHit>,
}

thread_local! {
    static POPUP_HOVER_PROBE: std::cell::RefCell<Option<PopupHoverProbe>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs `f` while probing for a Japanese character under `local_pointer` (within `clip_rect`).
/// Returns the `f` result along with the `PopupTextHit` if `local_pointer` is hovering a
/// Japanese character and not hovering any action button.
pub fn with_popup_hover_probe<R>(
    local_pointer: Option<egui::Pos2>,
    clip_rect: egui::Rect,
    f: impl FnOnce() -> R,
) -> (R, Option<PopupTextHit>) {
    let probe = local_pointer
        .filter(|p| clip_rect.contains(*p))
        .map(|local_pointer| PopupHoverProbe {
            local_pointer,
            clip_rect,
            button_hovered: false,
            hit: None,
        });
    let prev = POPUP_HOVER_PROBE.with(|cell| cell.replace(probe));
    let result = f();
    let finished = POPUP_HOVER_PROBE.with(|cell| cell.replace(prev));
    let hit = finished.and_then(|p| (!p.button_hovered).then_some(p.hit).flatten());
    (result, hit)
}

fn mark_popup_button_hovered() {
    POPUP_HOVER_PROBE.with(|cell| {
        if let Some(probe) = cell.borrow_mut().as_mut() {
            probe.button_hovered = true;
        }
    });
}

fn is_popup_hover_probe_active() -> bool {
    POPUP_HOVER_PROBE.with(|cell| {
        cell.borrow()
            .as_ref()
            .is_some_and(|p| p.hit.is_none() && !p.button_hovered)
    })
}

fn extract_raw_galley_chars(
    galley_pos: egui::Pos2,
    galley: &egui::Galley,
    char_overrides: Option<&[char]>,
) -> Vec<(usize, PlacedPopupChar)> {
    let mut raw_chars = Vec::new();
    let mut global_idx = 0usize;
    for (row_idx, row) in galley.rows.iter().enumerate() {
        let row_min_y = galley_pos.y + row.rect.min.y;
        let row_max_y = galley_pos.y + row.rect.max.y;
        for g in &row.glyphs {
            let ch = char_overrides
                .and_then(|ov| ov.get(global_idx).copied())
                .unwrap_or(g.chr);
            let min_x = galley_pos.x + g.pos.x;
            let rect = egui::Rect::from_min_max(
                egui::pos2(min_x, row_min_y),
                egui::pos2(min_x + g.size.x, row_max_y),
            );
            raw_chars.push((global_idx, PlacedPopupChar { ch, rect, row_idx }));
            global_idx += 1;
        }
        if row.ends_with_newline {
            raw_chars.push((
                global_idx,
                PlacedPopupChar {
                    ch: '\n',
                    rect: egui::Rect::NOTHING,
                    row_idx,
                },
            ));
            global_idx += 1;
        }
    }
    raw_chars
}

fn find_hovered_raw_char(raw_chars: &[(usize, PlacedPopupChar)], ptr: egui::Pos2) -> Option<usize> {
    raw_chars
        .iter()
        .position(|(_, pc)| pc.rect.contains(ptr))
        .or_else(|| {
            raw_chars
                .iter()
                .position(|(_, pc)| pc.rect.is_positive() && pc.rect.expand(1.5).contains(ptr))
        })
}

fn build_galley_hit_without_ruby_rt(
    raw_chars: Vec<(usize, PlacedPopupChar)>,
    hovered_global_idx: usize,
    ruby_rt_ranges: &[std::ops::Range<usize>],
) -> Option<PopupTextHit> {
    let target_global_idx = ruby_rt_ranges
        .iter()
        .find(|r| r.contains(&hovered_global_idx))
        .map_or(hovered_global_idx, |r| r.start.saturating_sub(1));

    let mut chars = Vec::with_capacity(raw_chars.len());
    let mut hovered_char_idx = None;
    for (g_idx, pc) in raw_chars {
        if ruby_rt_ranges.iter().any(|r| r.contains(&g_idx)) {
            continue;
        }
        if g_idx == target_global_idx {
            hovered_char_idx = Some(chars.len());
        }
        chars.push(pc);
    }
    hovered_char_idx.map(|hovered_char_idx| PopupTextHit {
        chars,
        hovered_char_idx,
    })
}

fn record_galley_hit(
    galley_pos: egui::Pos2,
    galley: &egui::Galley,
    char_overrides: Option<&[char]>,
    ruby_rt_ranges: &[std::ops::Range<usize>],
) {
    POPUP_HOVER_PROBE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(probe) = borrow
            .as_mut()
            .filter(|p| p.hit.is_none() && !p.button_hovered)
        else {
            return;
        };
        let galley_rect = egui::Rect::from_min_size(galley_pos, galley.size())
            .intersect(probe.clip_rect)
            .expand(2.0);
        if !galley_rect.is_positive() || !galley_rect.contains(probe.local_pointer) {
            return;
        }

        let raw_chars = extract_raw_galley_chars(galley_pos, galley, char_overrides);
        let Some(hovered_raw_idx) = find_hovered_raw_char(&raw_chars, probe.local_pointer) else {
            return;
        };
        let (hovered_global_idx, ref hovered_pc) = raw_chars[hovered_raw_idx];
        if !crate::dict::lookup::is_japanese_lookup_char(hovered_pc.ch) {
            return;
        }
        probe.hit = build_galley_hit_without_ruby_rt(raw_chars, hovered_global_idx, ruby_rt_ranges);
    });
}

fn record_placed_chars_hit(chars: Vec<PlacedPopupChar>) {
    if chars.is_empty() {
        return;
    }
    POPUP_HOVER_PROBE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let Some(probe) = borrow.as_mut() else {
            return;
        };
        if probe.hit.is_some() || probe.button_hovered {
            return;
        }
        let ptr = probe.local_pointer;
        let hovered_idx = chars
            .iter()
            .position(|pc| pc.rect.contains(ptr))
            .or_else(|| {
                chars
                    .iter()
                    .position(|pc| pc.rect.is_positive() && pc.rect.expand(1.5).contains(ptr))
            });
        let Some(hovered_char_idx) = hovered_idx else {
            return;
        };
        if !crate::dict::lookup::is_japanese_lookup_char(chars[hovered_char_idx].ch) {
            return;
        }
        probe.hit = Some(PopupTextHit {
            chars,
            hovered_char_idx,
        });
    });
}

fn render_interactive_job(
    ui: &mut egui::Ui,
    mut job: LayoutJob,
    ruby_rt_ranges: &[std::ops::Range<usize>],
) -> egui::Response {
    job.wrap.max_width = ui.available_width();
    let galley = ui.fonts(|f| f.layout_job(job));
    let response = ui.label(galley.clone());
    record_galley_hit(response.rect.min, &galley, None, ruby_rt_ranges);
    response
}

fn render_interactive_text(
    ui: &mut egui::Ui,
    text: impl Into<String>,
    font_id: FontId,
    color: Color32,
) -> egui::Response {
    let job = LayoutJob::single_section(
        text.into(),
        TextFormat {
            font_id,
            color,
            ..Default::default()
        },
    );
    render_interactive_job(ui, job, &[])
}

const MAX_JSON_WALK_DEPTH: usize = 64;

#[inline]
pub fn dict_font(size: f32) -> FontId {
    static DICT_FAMILY: std::sync::OnceLock<egui::FontFamily> = std::sync::OnceLock::new();
    let family = DICT_FAMILY
        .get_or_init(|| egui::FontFamily::Name(FONT_DICT_FAMILY.into()))
        .clone();
    FontId::new(size * dict_scale(), family)
}

/// "Faded Indigo" retro palette (see [`super::theme`])
const COLOR_HEADWORD: Color32 = theme::HEAD;
const COLOR_READING: Color32 = theme::GOLD;
const COLOR_PITCH_ACCENT: Color32 = theme::BRICK;
const COLOR_DEINFLECT_BG: Color32 = theme::DEINFLECT_BG;
const COLOR_DEINFLECT_TEXT: Color32 = theme::DEINFLECT_TEXT;
const COLOR_TAG_BG: Color32 = theme::TAG_BG;
const COLOR_TAG_BORDER: Color32 = theme::TAG_BORDER;
const COLOR_TAG_TEXT: Color32 = theme::TAG_TEXT;
const COLOR_DEFINITION: Color32 = theme::TEXT;
const COLOR_EXAMPLE_JA: Color32 = theme::EXAMPLE_JA;
const COLOR_EXAMPLE_EN: Color32 = theme::EXAMPLE_EN;
const COLOR_EXAMPLE_BG: Color32 = theme::EXAMPLE_BG;
const COLOR_RUBY: Color32 = theme::GOLD;
const COLOR_MUTED: Color32 = theme::MUTED;
const COLOR_FREQ_BG: Color32 = theme::FREQ_BG;
const COLOR_FREQ_BORDER: Color32 = theme::FREQ_BORDER;
const COLOR_FREQ_TEXT: Color32 = theme::FREQ_TEXT;
const COLOR_MINED_BG: Color32 = theme::MINED_BG;
const COLOR_MINED_BORDER: Color32 = theme::MINED_BORDER;
const COLOR_MINED_TEXT: Color32 = theme::MINED_TEXT;

/// Circled numbers for sense indices ①..⑳
const CIRCLED_NUMBERS: &[&str] = &[
    "①", "②", "③", "④", "⑤", "⑥", "⑦", "⑧", "⑨", "⑩", "⑪", "⑫", "⑬", "⑭", "⑮", "⑯", "⑰", "⑱", "⑲",
    "⑳",
];

/// Action taken on an entry in the dictionary popup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryAction {
    None,
    Mine,
    MineAndClip,
    DeleteCustomName(i64),
}

/// Display options for [`render_term_entry`].
#[derive(Clone, Copy, Debug)]
pub struct EntryRenderOptions {
    pub index: usize,
    pub mine_status: Option<crate::bank::MineStatus>,
    pub is_mined: bool,
    pub can_clip: bool,
}

/// Typography and color styling for headword + reading layout and rendering.
#[derive(Clone, Copy, Debug)]
pub struct HeadwordStyle {
    pub term_size: f32,
    pub reading_size: f32,
    pub term_color: Color32,
    pub reading_color: Color32,
}

/// Color styling for [`render_pill_badge`].
#[derive(Clone, Copy, Debug)]
pub struct BadgeStyle {
    pub bg: Color32,
    pub fg: Color32,
    pub border: Color32,
}

/// Base kanji text and furigana reading for [`render_ruby_item`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RubyPair {
    pub base: String,
    pub rt: String,
}

/// Inputs for [`format_mined_chat_messages`].
#[derive(Clone, Debug)]
pub struct MinedChatInput {
    pub term: String,
    pub reading: String,
    pub sentence: String,
    pub definition: String,
}

fn entry_buttons_width(entry: &TermEntry, options: &EntryRenderOptions, button_size: f32) -> f32 {
    let has_mine = options.mine_status.is_some();
    let has_clip = has_mine && options.can_clip;
    let has_del = entry.custom_name_id.is_some();
    let count = usize::from(has_mine) + usize::from(has_clip) + usize::from(has_del);
    if count == 0 {
        0.0
    } else {
        count as f32 * button_size + (count - 1) as f32 * 8.0
    }
}

fn render_mine_action_buttons(
    ui: &mut egui::Ui,
    status: crate::bank::MineStatus,
    can_clip: bool,
    button_size: f32,
) -> EntryAction {
    let mut action = EntryAction::None;
    if render_mine_button(ui, status, button_size) {
        action = EntryAction::Mine;
    }
    if can_clip {
        ui.add_space(8.0);
        if render_mine_and_clip_button(ui, status, button_size) {
            action = EntryAction::MineAndClip;
        }
    }
    action
}

fn render_entry_action_buttons(
    ui: &mut egui::Ui,
    entry: &TermEntry,
    options: &EntryRenderOptions,
    button_size: f32,
) -> EntryAction {
    let mut action = EntryAction::None;
    let has_del = entry.custom_name_id.is_some();
    ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
        if let Some(status) = options.mine_status {
            action = render_mine_action_buttons(ui, status, options.can_clip, button_size);
            if has_del {
                ui.add_space(8.0);
            }
        }
        if let Some(name_id) = entry.custom_name_id {
            if render_delete_name_button(ui, button_size) {
                action = EntryAction::DeleteCustomName(name_id);
            }
        }
    });
    action
}

/// Renders a single dictionary entry inside the popup scroll area.
pub fn render_term_entry(
    ui: &mut egui::Ui,
    entry: &TermEntry,
    options: &EntryRenderOptions,
) -> EntryAction {
    if options.index > 0 {
        ui.add_space(10.0);
        theme::divider(ui, 2.0 * dict_scale());
        ui.add_space(6.0);
    }

    let button_size = 56.0;
    let buttons_width = entry_buttons_width(entry, options, button_size);
    let mut action = EntryAction::None;

    ui.horizontal(|ui| {
        let header_width = if buttons_width > 0.0 {
            (ui.available_width() - buttons_width - 12.0).max(100.0)
        } else {
            ui.available_width()
        };
        ui.allocate_ui_with_layout(
            egui::vec2(header_width, 0.0),
            egui::Layout::top_down(egui::Align::LEFT),
            |ui| render_entry_header(ui, entry, options.is_mined),
        );
        if buttons_width > 0.0 {
            action = render_entry_action_buttons(ui, entry, options, button_size);
        }
    });

    ui.add_space(6.0);
    render_glossaries(ui, entry);
    action
}

fn paint_trash_can_icon(
    painter: &egui::Painter,
    center: egui::Pos2,
    arm: f32,
    icon_color: Color32,
) {
    let pt = |x: f32, y: f32| center + egui::vec2(arm * x, arm * y);
    let stroke = egui::Stroke::new(1.5_f32, icon_color);
    let outer_lines = [
        [pt(-0.45, -1.15), pt(0.45, -1.15)],
        [pt(-1.25, -0.8), pt(1.25, -0.8)],
        [pt(-0.95, -0.5), pt(-0.75, 1.15)],
        [pt(-0.75, 1.15), pt(0.75, 1.15)],
        [pt(0.75, 1.15), pt(0.95, -0.5)],
    ];
    for seg in outer_lines {
        painter.line_segment(seg, stroke);
    }
    let inner = egui::Stroke::new(1.2_f32, icon_color);
    painter.line_segment([pt(-0.3, -0.1), pt(-0.25, 0.8)], inner);
    painter.line_segment([pt(0.3, -0.1), pt(0.25, 0.8)], inner);
}

/// Vector trash-can button to delete an entry from custom names.
fn render_delete_name_button(ui: &mut egui::Ui, size: f32) -> bool {
    let non_focus_click = egui::Sense {
        click: true,
        drag: false,
        focusable: false,
    };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), non_focus_click);
    let hovered = response.hovered();
    let (fill, icon_color) = if hovered {
        (theme::BUTTON_DANGER_HOVER, theme::DANGER_TEXT)
    } else {
        (COLOR_TAG_BG, COLOR_TAG_TEXT)
    };
    theme::paint_bevel(
        ui.painter(),
        rect,
        theme::BevelStyle {
            fill,
            pressed: response.is_pointer_button_down_on(),
            unit: 1.5,
        },
    );
    paint_trash_can_icon(ui.painter(), rect.center(), size * 0.22, icon_color);
    if hovered {
        mark_popup_button_hovered();
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response.on_hover_text("Delete from custom names").clicked()
}

struct MineButtonSpec {
    size: f32,
    glyph: &'static str,
    glyph_size: f32,
    face: Color32,
    face_hover: Color32,
}

/// Square bevel `＋` / `…` / `✔` button used to add an entry to the mining bank.
fn render_mine_button(ui: &mut egui::Ui, status: crate::bank::MineStatus, size: f32) -> bool {
    use crate::bank::MineStatus;
    let spec = MineButtonSpec {
        size,
        glyph: "+",
        glyph_size: size * 0.6,
        face: theme::BUTTON_MINE,
        face_hover: theme::BUTTON_MINE_HOVER,
    };
    let response = paint_bevel_mine_button(ui, status, &spec);
    let response = match status {
        MineStatus::Available => response.on_hover_text("Add to mining bank (B)"),
        MineStatus::Pending => response.on_hover_text("Saving…"),
        MineStatus::Mined => response.on_hover_text("Already in the mining bank"),
    };
    status == MineStatus::Available && response.clicked()
}

/// Square bevel `＋＋` / `…` / `✔` button used to add an entry to the mining bank and create a
/// Twitch clip.
fn render_mine_and_clip_button(
    ui: &mut egui::Ui,
    status: crate::bank::MineStatus,
    size: f32,
) -> bool {
    use crate::bank::MineStatus;
    let spec = MineButtonSpec {
        size,
        glyph: "++",
        glyph_size: size * 0.45,
        face: theme::BUTTON_CLIP,
        face_hover: theme::BUTTON_CLIP_HOVER,
    };
    let response = paint_bevel_mine_button(ui, status, &spec);
    let response = match status {
        MineStatus::Available => {
            response.on_hover_text("Add to mining bank and create 20s Twitch clip")
        }
        MineStatus::Pending => response.on_hover_text("Saving…"),
        MineStatus::Mined => response.on_hover_text("Already in the mining bank"),
    };
    status == MineStatus::Available && response.clicked()
}

#[derive(Clone, Copy)]
struct ButtonInteraction {
    hovered: bool,
    down: bool,
}

struct MineButtonVisuals {
    fill: Color32,
    glyph: &'static str,
    glyph_color: Color32,
    pressed: bool,
}

fn resolve_mine_button_visuals(
    status: crate::bank::MineStatus,
    spec: &MineButtonSpec,
    interaction: ButtonInteraction,
) -> MineButtonVisuals {
    use crate::bank::MineStatus;
    match status {
        MineStatus::Available => MineButtonVisuals {
            fill: if interaction.hovered {
                spec.face_hover
            } else {
                spec.face
            },
            glyph: spec.glyph,
            glyph_color: COLOR_HEADWORD,
            pressed: interaction.down,
        },
        MineStatus::Pending => MineButtonVisuals {
            fill: COLOR_TAG_BG,
            glyph: "…",
            glyph_color: COLOR_TAG_TEXT,
            pressed: false,
        },
        MineStatus::Mined => MineButtonVisuals {
            fill: COLOR_FREQ_BG,
            glyph: "✔",
            glyph_color: COLOR_FREQ_TEXT,
            pressed: true,
        },
    }
}

fn paint_mine_button_face(
    painter: &egui::Painter,
    rect: egui::Rect,
    spec: &MineButtonSpec,
    visuals: &MineButtonVisuals,
) {
    let bevel = theme::BevelStyle {
        fill: visuals.fill,
        pressed: visuals.pressed,
        unit: 1.5,
    };
    theme::paint_bevel(painter, rect, bevel);
    let glyph_size = if visuals.glyph == "++" {
        spec.glyph_size
    } else {
        spec.size * 0.6
    };
    let nudge = if visuals.pressed { 1.5 } else { 0.0 };
    let text_style = theme::ShadowTextStyle {
        anchor: egui::Align2::CENTER_CENTER,
        font: FontId::proportional(glyph_size),
        color: visuals.glyph_color,
        shadow: 2.0,
    };
    theme::paint_shadow_text(
        painter,
        rect.center() + egui::vec2(nudge, nudge),
        visuals.glyph,
        &text_style,
    );
}

/// Allocates and paints a PC-98 style bevel button for the mining actions. Mined entries are
/// drawn pressed-in with a `✔`.
fn paint_bevel_mine_button(
    ui: &mut egui::Ui,
    status: crate::bank::MineStatus,
    spec: &MineButtonSpec,
) -> egui::Response {
    use crate::bank::MineStatus;
    let sense = egui::Sense {
        click: true,
        drag: false,
        focusable: false,
    };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(spec.size, spec.size), sense);
    let interaction = ButtonInteraction {
        hovered: response.hovered() && status == MineStatus::Available,
        down: response.is_pointer_button_down_on(),
    };
    let visuals = resolve_mine_button_visuals(status, spec, interaction);
    paint_mine_button_face(ui.painter(), rect, spec, &visuals);
    if response.hovered() {
        mark_popup_button_hovered();
    }
    if interaction.hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    response
}

/// Combines a headword and its bracketed kana reading into a single `LayoutJob`,
/// ensuring typographic baseline alignment across differing font sizes.
pub fn build_headword_reading_job(key: &TermKey, style: &HeadwordStyle) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.append(
        &key.term,
        0.0,
        TextFormat {
            font_id: dict_font(style.term_size),
            color: style.term_color,
            ..Default::default()
        },
    );
    if !key.reading.is_empty() && key.reading != key.term {
        let space = (style.term_size * 0.16).max(5.0) * dict_scale();
        job.append(
            &format!("【{}】", key.reading),
            space,
            TextFormat {
                font_id: dict_font(style.reading_size),
                color: style.reading_color,
                ..Default::default()
            },
        );
    }
    job
}

/// Metadata for a single kana mora inside a pitch-annotated reading `LayoutJob`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MoraSpan {
    /// Index of the pitch pattern within `pitches`.
    pub pattern_idx: usize,
    /// 0-based index of this mora within the pattern's reading.
    pub mora_idx: usize,
    /// Total morae in this pitch pattern.
    pub total_morae: usize,
    /// Start character index (inclusive) in `LayoutJob::text`.
    pub char_start: usize,
    /// End character index (exclusive) in `LayoutJob::text`.
    pub char_end: usize,
    /// Whether this mora has high pitch.
    pub high: bool,
    /// Whether the mora (or virtual particle mora) immediately following this one has high pitch.
    pub high_next: bool,
    /// Whether this mora is nasalized (bidakuon `か゚`).
    pub is_nasal: bool,
    /// Whether this mora is devoiced (dotted circle).
    pub is_devoice: bool,
}

fn format_mora_for_nasal(mora: &str, is_nasal: bool) -> String {
    if !is_nasal {
        return mora.to_string();
    }
    let mut chars = mora.chars();
    let Some(first) = chars.next() else {
        return mora.to_string();
    };
    let mut s = String::new();
    s.push(crate::dict::pitch::strip_kana_dakuten(first).unwrap_or(first));
    s.extend(chars);
    s
}

fn effective_pitch_reading<'a>(pitch: &'a PitchAccent, key: &'a TermKey) -> &'a str {
    if !pitch.reading.is_empty() {
        pitch.reading.as_str()
    } else if !key.reading.is_empty() {
        key.reading.as_str()
    } else {
        key.term.as_str()
    }
}

struct PitchJobBuilder {
    job: LayoutJob,
    spans: Vec<MoraSpan>,
    reading_format: TextFormat,
    step_gap: f32,
    char_idx: usize,
    pending_leading_space: f32,
}

#[derive(Clone, Copy)]
struct MoraPosition {
    pattern_idx: usize,
    mora_idx: usize,
    total_morae: usize,
}

impl PitchJobBuilder {
    fn new(key: &TermKey, style: &HeadwordStyle) -> Self {
        let scale = dict_scale();
        let mut job = LayoutJob::default();
        let term_fmt = TextFormat {
            font_id: dict_font(style.term_size),
            color: style.term_color,
            ..Default::default()
        };
        let reading_format = TextFormat {
            font_id: dict_font(style.reading_size),
            color: style.reading_color,
            ..Default::default()
        };
        job.append(&key.term, 0.0, term_fmt);
        let open_space = (style.term_size * 0.16).max(5.0) * scale;
        job.append("【", open_space, reading_format.clone());
        Self {
            job,
            spans: Vec::new(),
            reading_format,
            step_gap: (style.reading_size * 0.18).max(4.5) * scale,
            char_idx: key.term.chars().count() + 1,
            pending_leading_space: 0.0,
        }
    }

    fn push_reading_text(&mut self, text: &str) -> usize {
        let char_len = text.chars().count();
        self.job.append(
            text,
            self.pending_leading_space,
            self.reading_format.clone(),
        );
        self.pending_leading_space = 0.0;
        self.char_idx += char_len;
        char_len
    }

    fn append_mora(&mut self, pos: MoraPosition, mora_str: &str, pitch: &PitchAccent) {
        let high = crate::dict::pitch::is_mora_pitch_high(pos.mora_idx, &pitch.pattern);
        let high_next = crate::dict::pitch::is_mora_pitch_high(pos.mora_idx + 1, &pitch.pattern);
        let mora_1based = (pos.mora_idx + 1) as u32;
        let is_nasal = pitch.nasal.contains(&mora_1based);
        let is_devoice = pitch.devoice.contains(&mora_1based);
        let display_mora = format_mora_for_nasal(mora_str, is_nasal);
        let char_start = self.char_idx;
        let char_len = self.push_reading_text(&display_mora);
        self.spans.push(MoraSpan {
            pattern_idx: pos.pattern_idx,
            mora_idx: pos.mora_idx,
            total_morae: pos.total_morae,
            char_start,
            char_end: char_start + char_len,
            high,
            high_next,
            is_nasal,
            is_devoice,
        });
        self.pending_leading_space = if high && !high_next {
            self.step_gap
        } else {
            0.0
        };
    }

    fn append_pattern(&mut self, pattern_idx: usize, pitch: &PitchAccent, key: &TermKey) {
        if pattern_idx > 0 {
            self.push_reading_text("・");
        }
        let r_str = effective_pitch_reading(pitch, key);
        let morae = crate::dict::pitch::split_kana_morae(r_str);
        if morae.is_empty() {
            self.push_reading_text(r_str);
            return;
        }
        let total_morae = morae.len();
        for (mora_idx, mora) in morae.iter().enumerate() {
            let pos = MoraPosition {
                pattern_idx,
                mora_idx,
                total_morae,
            };
            self.append_mora(pos, mora, pitch);
        }
    }
}

/// Builds a baseline-aligned `LayoutJob` for `key` and its pitch-accented reading(s),
/// returning both the `LayoutJob` and the per-mora span metadata for painting pitch markers.
pub fn build_headword_reading_pitch_job(
    key: &TermKey,
    pitches: &[PitchAccent],
    style: &HeadwordStyle,
) -> (LayoutJob, Vec<MoraSpan>) {
    if pitches.is_empty() {
        return (build_headword_reading_job(key, style), Vec::new());
    }
    let mut builder = PitchJobBuilder::new(key, style);
    for (p_idx, pitch) in pitches.iter().enumerate() {
        builder.append_pattern(p_idx, pitch, key);
    }
    builder
        .job
        .append("】", builder.pending_leading_space, builder.reading_format);
    (builder.job, builder.spans)
}

#[derive(Clone, Copy)]
struct PitchPaintStyle {
    reading_size: f32,
    color: Color32,
    scale: f32,
}

fn compute_row_min_ink_top(
    galley_pos: egui::Pos2,
    glyphs: &[&egui::epaint::text::Glyph],
    spans: &[MoraSpan],
    baseline_and_size: (f32, f32),
) -> f32 {
    let (baseline_y, scaled_reading_size) = baseline_and_size;
    let mut row_min = baseline_y - scaled_reading_size * 0.76;
    for other in spans {
        let Some(slice) = glyphs.get(other.char_start..other.char_end) else {
            continue;
        };
        for g in slice {
            if (galley_pos.y + g.pos.y - baseline_y).abs() < 1.0 {
                row_min = row_min.min(galley_pos.y + g.pos.y + g.uv_rect.offset.y);
            }
        }
    }
    row_min
}

fn connect_adjacent_high_bounds(
    galley_pos: egui::Pos2,
    glyphs: &[&egui::epaint::text::Glyph],
    spans: &[MoraSpan],
    idx_and_scale: (usize, f32),
) -> (f32, f32) {
    let (idx, scale) = idx_and_scale;
    let span = &spans[idx];
    let first_g = glyphs[span.char_start];
    let last_g = glyphs[span.char_end - 1];
    let mut left_x = galley_pos.x + first_g.pos.x + (1.0 * scale).max(0.5);
    let mut right_x = galley_pos.x + last_g.pos.x + last_g.size.x - (0.5 * scale);

    if span.high && idx > 0 {
        let prev = &spans[idx - 1];
        if prev.pattern_idx == span.pattern_idx
            && prev.high
            && prev.high_next
            && prev.char_end <= glyphs.len()
            && (glyphs[prev.char_end - 1].pos.y - first_g.pos.y).abs() < 1.0
        {
            let prev_g = glyphs[prev.char_end - 1];
            left_x = left_x.min(galley_pos.x + prev_g.pos.x + prev_g.size.x - (0.5 * scale));
        }
    }
    if span.high && span.high_next {
        if let Some(next) = spans.get(idx + 1).filter(|n| {
            n.pattern_idx == span.pattern_idx
                && n.high
                && n.char_start < glyphs.len()
                && (glyphs[n.char_start].pos.y - last_g.pos.y).abs() < 1.0
        }) {
            let next_g = glyphs[next.char_start];
            right_x = right_x.max(galley_pos.x + next_g.pos.x + (1.0 * scale).max(0.5));
        }
    }
    (left_x, right_x)
}

fn paint_mora_high_bar(
    painter: &egui::Painter,
    span: &MoraSpan,
    coords: (f32, f32, f32),
    style: PitchPaintStyle,
) {
    if !span.high {
        return;
    }
    let (left_x, right_x, overline_y) = coords;
    let scaled = style.reading_size * style.scale;
    let stroke = egui::Stroke::new((scaled * 0.065).clamp(1.3, 2.5), COLOR_PITCH_ACCENT);
    let has_downstep = !span.high_next;
    let bar_end_x = if has_downstep {
        right_x + (2.5 * style.scale).max(1.8)
    } else {
        right_x
    };
    painter.line_segment(
        [
            egui::pos2(left_x, overline_y),
            egui::pos2(bar_end_x, overline_y),
        ],
        stroke,
    );
    if has_downstep {
        let tick_len = (scaled * 0.32).max(4.5);
        painter.line_segment(
            [
                egui::pos2(bar_end_x, overline_y),
                egui::pos2(bar_end_x, overline_y + tick_len),
            ],
            stroke,
        );
    }
}

fn paint_mora_nasal_ring(
    painter: &egui::Painter,
    galley_pos: egui::Pos2,
    first_g: &egui::epaint::text::Glyph,
    style: PitchPaintStyle,
) {
    let scaled = style.reading_size * style.scale;
    let first_right_x = galley_pos.x + first_g.pos.x + first_g.size.x;
    let first_top_y = galley_pos.y + first_g.pos.y + first_g.uv_rect.offset.y;
    let nasal_r = (scaled * 0.085).max(1.6);
    let nasal_center = egui::pos2(first_right_x - nasal_r * 1.35, first_top_y + nasal_r * 1.15);
    painter.circle_stroke(
        nasal_center,
        nasal_r,
        egui::Stroke::new((1.3 * style.scale).max(1.0), style.color),
    );
}

fn paint_mora_devoice_circle(
    painter: &egui::Painter,
    galley_pos: egui::Pos2,
    span_glyphs: &[&egui::epaint::text::Glyph],
    bounds_and_style: (f32, f32, PitchPaintStyle),
) {
    let (left_x, right_x, style) = bounds_and_style;
    let (mut ink_top, mut ink_bottom) = (f32::MAX, f32::MIN);
    for g in span_glyphs {
        let top = galley_pos.y + g.pos.y + g.uv_rect.offset.y;
        ink_top = ink_top.min(top);
        ink_bottom = ink_bottom.max(top + g.uv_rect.size.y);
    }
    if ink_top >= ink_bottom {
        return;
    }
    let center = egui::pos2((left_x + right_x) * 0.5, (ink_top + ink_bottom) * 0.5);
    let radius = ((right_x - left_x).max(ink_bottom - ink_top) * 0.52).max(4.0);
    let stroke = egui::Stroke::new((1.2 * style.scale).max(1.0), style.color);
    let num_dashes = 12;
    for i in 0..num_dashes {
        let a0 = (i as f32 / num_dashes as f32) * std::f32::consts::TAU;
        let a1 = ((i as f32 + 0.5) / num_dashes as f32) * std::f32::consts::TAU;
        let p0 = center + egui::vec2(a0.cos(), a0.sin()) * radius;
        let p1 = center + egui::vec2(a1.cos(), a1.sin()) * radius;
        painter.line_segment([p0, p1], stroke);
    }
}

fn paint_single_mora_accent(
    painter: &egui::Painter,
    galley_pos: egui::Pos2,
    glyphs_and_spans: (&[&egui::epaint::text::Glyph], &[MoraSpan], usize),
    style: PitchPaintStyle,
) {
    let (glyphs, spans, idx) = glyphs_and_spans;
    let span = &spans[idx];
    if span.char_start >= span.char_end || span.char_end > glyphs.len() {
        return;
    }
    let scaled_reading_size = style.reading_size * style.scale;
    let pitch_gap = (scaled_reading_size * 0.16).max(3.5);
    let first_g = glyphs[span.char_start];
    let baseline_y = galley_pos.y + first_g.pos.y;
    let row_min_ink_top =
        compute_row_min_ink_top(galley_pos, glyphs, spans, (baseline_y, scaled_reading_size));
    let (left_x, right_x) =
        connect_adjacent_high_bounds(galley_pos, glyphs, spans, (idx, style.scale));
    paint_mora_high_bar(
        painter,
        span,
        (left_x, right_x, row_min_ink_top - pitch_gap),
        style,
    );
    if span.is_nasal {
        paint_mora_nasal_ring(painter, galley_pos, first_g, style);
    }
    if span.is_devoice {
        let span_glyphs = &glyphs[span.char_start..span.char_end];
        paint_mora_devoice_circle(painter, galley_pos, span_glyphs, (left_x, right_x, style));
    }
}

/// Paints pitch accent overlines, downstep ticks (`┐`),
/// nasal handakuten rings (`゜`), and devoiced dotted circles onto `painter`.
fn paint_pitch_accents(
    painter: &egui::Painter,
    galley_pos: egui::Pos2,
    galley_and_spans: (&egui::Galley, &[MoraSpan]),
    style: PitchPaintStyle,
) {
    let (galley, spans) = galley_and_spans;
    if spans.is_empty() {
        return;
    }
    let glyphs: Vec<_> = galley.rows.iter().flat_map(|r| r.glyphs.iter()).collect();
    if glyphs.is_empty() {
        return;
    }
    for idx in 0..spans.len() {
        paint_single_mora_accent(painter, galley_pos, (&glyphs, spans, idx), style);
    }
}

fn build_unstripped_pitch_chars(key: &TermKey, pitches: &[PitchAccent]) -> Vec<char> {
    let mut chars: Vec<char> = key.term.chars().collect();
    chars.push('【');
    for (p_idx, pitch) in pitches.iter().enumerate() {
        if p_idx > 0 {
            chars.push('・');
        }
        chars.extend(effective_pitch_reading(pitch, key).chars());
    }
    chars.push('】');
    chars
}

/// Renders a headword and its bracketed kana reading with optional pitch accent markers,
/// preserving typographic baseline alignment.
pub fn render_headword_and_reading(
    ui: &mut egui::Ui,
    key: &TermKey,
    pitches: &[PitchAccent],
    style: &HeadwordStyle,
) -> egui::Response {
    let scale = dict_scale();
    let (mut job, spans) = build_headword_reading_pitch_job(key, pitches, style);
    job.wrap.max_width = ui.available_width();
    let galley = ui.fonts(|f| f.layout_job(job));
    let shadow_idx = ui.painter().add(egui::Shape::Noop);
    let response = ui.label(galley.clone());
    let unstripped = spans
        .iter()
        .any(|s| s.is_nasal)
        .then(|| build_unstripped_pitch_chars(key, pitches));
    record_galley_hit(response.rect.min, &galley, unstripped.as_deref(), &[]);
    let target = TextShadowTarget {
        idx: shadow_idx,
        pos: response.rect.min,
        offset: (style.term_size * scale * 0.06).max(1.0),
    };
    set_text_shadow(ui, target, galley.clone());
    if !spans.is_empty() {
        let pitch_style = PitchPaintStyle {
            reading_size: style.reading_size,
            color: style.reading_color,
            scale,
        };
        let pos = response.rect.min;
        paint_pitch_accents(ui.painter(), pos, (&galley, &spans), pitch_style);
    }
    response
}

struct TextShadowTarget {
    idx: egui::layers::ShapeIdx,
    pos: egui::Pos2,
    offset: f32,
}

/// Fills the placeholder shape `target.idx` with a hard, offset shadow copy of `galley`.
fn set_text_shadow(ui: &egui::Ui, target: TextShadowTarget, galley: std::sync::Arc<egui::Galley>) {
    ui.painter().set(
        target.idx,
        egui::Shape::galley_with_override_text_color(
            target.pos + egui::vec2(target.offset, target.offset),
            galley,
            theme::EDGE,
        ),
    );
}

fn render_header_primary_row(ui: &mut egui::Ui, entry: &TermEntry, is_mined: bool, scale: f32) {
    let headword_style = HeadwordStyle {
        term_size: 48.0,
        reading_size: 34.0,
        term_color: COLOR_HEADWORD,
        reading_color: COLOR_READING,
    };
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(8.0 * scale, 4.0 * scale);
        render_headword_and_reading(ui, &entry.key(), &entry.pitches, &headword_style);

        if entry.custom_name_id.is_some() {
            render_pill_badge(
                ui,
                "Custom Name",
                BadgeStyle {
                    bg: theme::CUSTOM_BG,
                    fg: theme::CUSTOM_TEXT,
                    border: theme::CUSTOM_BORDER,
                },
            );
        }
        if is_mined {
            render_pill_badge(
                ui,
                "✔ Mined",
                BadgeStyle {
                    bg: COLOR_MINED_BG,
                    fg: COLOR_MINED_TEXT,
                    border: COLOR_MINED_BORDER,
                },
            )
            .on_hover_text("Already in the mining bank");
        }
    });
}

const TAG_BADGE_STYLE: BadgeStyle = BadgeStyle {
    bg: COLOR_TAG_BG,
    fg: COLOR_TAG_TEXT,
    border: COLOR_TAG_BORDER,
};
const FREQ_BADGE_STYLE: BadgeStyle = BadgeStyle {
    bg: COLOR_FREQ_BG,
    fg: COLOR_FREQ_TEXT,
    border: COLOR_FREQ_BORDER,
};
const DEINFLECT_BADGE_STYLE: BadgeStyle = BadgeStyle {
    bg: COLOR_DEINFLECT_BG,
    fg: COLOR_DEINFLECT_TEXT,
    border: theme::DEINFLECT_BORDER,
};

fn collect_display_tags(entry: &TermEntry) -> Vec<&str> {
    entry
        .definition_tags
        .as_deref()
        .unwrap_or("")
        .split_whitespace()
        .filter(|t| !t.is_empty() && *t != "★" && *t != "form" && *t != "P")
        .collect()
}

fn render_header_metadata_row(ui: &mut egui::Ui, entry: &TermEntry, scale: f32) {
    let tags_to_show = collect_display_tags(entry);
    let has_any = entry.frequency.is_some()
        || !entry.inflection_reasons.is_empty()
        || !tags_to_show.is_empty()
        || entry.custom_tag.is_some();
    if !has_any {
        return;
    }

    ui.add_space(3.0 * scale);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0 * scale, 4.0 * scale);
        if let Some(tag) = &entry.custom_tag {
            render_pill_badge(ui, &format!("🏷 {tag}"), TAG_BADGE_STYLE);
        }
        if let Some(freq) = &entry.frequency {
            render_pill_badge(ui, &freq.display_text(), FREQ_BADGE_STYLE);
        }
        if !entry.inflection_reasons.is_empty() {
            let trail = entry.inflection_reasons.join(" ← ");
            render_pill_badge(ui, &format!("← {trail}"), DEINFLECT_BADGE_STYLE);
        }
        for tag in tags_to_show {
            render_pill_badge(ui, tag, TAG_BADGE_STYLE);
        }
    });
}

/// Renders the headword, reading, frequency, deinflection and tag badges of an entry.
pub fn render_entry_header(ui: &mut egui::Ui, entry: &TermEntry, is_mined: bool) {
    let scale = dict_scale();
    render_header_primary_row(ui, entry, is_mined, scale);
    render_header_metadata_row(ui, entry, scale);
}

/// Pre-parsed formatting span for scale-independent interactive text layout jobs.
#[derive(Clone, Debug, PartialEq)]
pub struct PrebuiltJobSection {
    pub byte_range: std::ops::Range<usize>,
    pub base_font_size: f32,
    pub color: Color32,
    pub italics: bool,
    pub is_default_format: bool,
}

/// Pre-parsed text and formatting sections ready to instantiate an egui `LayoutJob` at current `dict_scale()`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PrebuiltInteractiveJob {
    pub text: String,
    pub sections: Vec<PrebuiltJobSection>,
    pub ruby_rt_ranges: Vec<std::ops::Range<usize>>,
}

impl PrebuiltInteractiveJob {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    fn to_layout_job(&self) -> LayoutJob {
        let mut sections = Vec::with_capacity(self.sections.len());
        for sec in &self.sections {
            let format = if sec.is_default_format {
                TextFormat::default()
            } else {
                TextFormat {
                    font_id: dict_font(sec.base_font_size),
                    color: sec.color,
                    italics: sec.italics,
                    ..Default::default()
                }
            };
            sections.push(egui::text::LayoutSection {
                leading_space: 0.0,
                byte_range: sec.byte_range.clone(),
                format,
            });
        }
        LayoutJob {
            text: self.text.clone(),
            sections,
            ..Default::default()
        }
    }
}

/// Pre-parsed Japanese/English example sentence inside a dictionary sense.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedExampleNode {
    pub ja_segments: Vec<RubySegment>,
    pub en_text: String,
}

/// Pre-parsed cross-reference ("See also") item inside a dictionary sense.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedXrefNode {
    pub target: Option<PrebuiltInteractiveJob>,
    pub gloss_display: Option<String>,
}

/// Pre-parsed numbered dictionary sense.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedSenseNode {
    pub sense_num: String,
    pub def_str: String,
    pub notes: Vec<String>,
    pub examples: Vec<ParsedExampleNode>,
    pub xrefs: Vec<ParsedXrefNode>,
}

/// Compact pre-parsed intermediate representation (IR) for Yomitan / Jitendex glossary entries,
/// eliminating per-frame `serde_json::Value` map lookups, subtree searches, and HTML tag scans.
#[derive(Clone, Debug, PartialEq)]
pub enum GlossaryNode {
    CustomNameNotes(String),
    NumberedText {
        number_prefix: Option<String>,
        job: PrebuiltInteractiveJob,
    },
    PlainHtml(PrebuiltInteractiveJob),
    Deinflection(String),
    SenseGroup {
        tags: Vec<String>,
        senses: Vec<ParsedSenseNode>,
    },
    Forms(String),
    Attribution(String),
    ListItem {
        symbol: String,
        content: Option<PrebuiltInteractiveJob>,
    },
    RubyItem(RubyPair),
    Break,
    InlineRubyFlow(Vec<RubySegment>),
    InlineWrapped(PrebuiltInteractiveJob),
    Table(Vec<GlossaryNode>),
    Group(Vec<GlossaryNode>),
}

const MAX_GLOSSARY_IR_CACHE_ENTRIES: usize = 256;
const MAX_STRUCTURED_IR_CACHE_ENTRIES: usize = 128;

struct GlossaryIrCacheSlot {
    sequence: i64,
    custom_name_id: Option<i64>,
    glossary_ptr: usize,
    glossary_len: usize,
    content_hash: Option<u64>,
    term: String,
    reading: String,
    nodes: std::rc::Rc<[GlossaryNode]>,
}

thread_local! {
    static GLOSSARY_IR_CACHE: std::cell::RefCell<std::collections::VecDeque<GlossaryIrCacheSlot>> =
        const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
    static STRUCTURED_IR_CACHE: std::cell::RefCell<std::collections::VecDeque<(u64, std::rc::Rc<[GlossaryNode]>)>> =
        const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
}

fn hash_json_number(n: &serde_json::Number, hasher: &mut impl std::hash::Hasher) {
    use std::hash::Hash;
    2u8.hash(hasher);
    if let Some(i) = n.as_i64() {
        i.hash(hasher);
    } else if let Some(u) = n.as_u64() {
        u.hash(hasher);
    } else if let Some(f) = n.as_f64() {
        f.to_bits().hash(hasher);
    }
}

fn hash_json_value_linear(
    val: &serde_json::Value,
    hasher: &mut impl std::hash::Hasher,
    depth: usize,
) {
    use std::hash::Hash;
    if depth > MAX_JSON_WALK_DEPTH {
        0xFFu8.hash(hasher);
        return;
    }
    match val {
        serde_json::Value::Null => 0u8.hash(hasher),
        serde_json::Value::Bool(b) => (1u8, b).hash(hasher),
        serde_json::Value::Number(n) => hash_json_number(n, hasher),
        serde_json::Value::String(s) => (3u8, s).hash(hasher),
        serde_json::Value::Array(arr) => {
            (4u8, arr.len()).hash(hasher);
            for item in arr {
                hash_json_value_linear(item, hasher, depth + 1);
            }
        }
        serde_json::Value::Object(map) => {
            (5u8, map.len()).hash(hasher);
            for (k, v) in map {
                k.hash(hasher);
                hash_json_value_linear(v, hasher, depth + 1);
            }
        }
    }
}

fn compute_glossary_slice_hash(glossary: &[GlossaryEntry]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    glossary.len().hash(&mut hasher);
    for item in glossary {
        match item {
            GlossaryEntry::Text(t) => {
                0u8.hash(&mut hasher);
                t.hash(&mut hasher);
            }
            GlossaryEntry::Structured(v) => {
                1u8.hash(&mut hasher);
                hash_json_value_linear(v, &mut hasher, 0);
            }
        }
    }
    hasher.finish()
}

fn compute_structured_value_hash(val: &serde_json::Value) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hash_json_value_linear(val, &mut hasher, 0);
    hasher.finish()
}

fn promote_glossary_cache_slot(
    cache: &mut std::collections::VecDeque<GlossaryIrCacheSlot>,
    pos: usize,
    glossary_ptr: Option<usize>,
) -> std::rc::Rc<[GlossaryNode]> {
    if pos == 0 && glossary_ptr.is_none() {
        return cache[0].nodes.clone();
    }
    let mut slot = cache.remove(pos).unwrap();
    if let Some(ptr) = glossary_ptr {
        slot.glossary_ptr = ptr;
    }
    let rc = slot.nodes.clone();
    cache.push_front(slot);
    rc
}

fn lookup_glossary_cache_hit(
    cache: &mut std::collections::VecDeque<GlossaryIrCacheSlot>,
    entry: &TermEntry,
    glossary_ptr: usize,
) -> Option<std::rc::Rc<[GlossaryNode]>> {
    let glossary_len = entry.glossary.len();
    let has_stable_id = entry.sequence != 0 || entry.custom_name_id.is_some();
    if has_stable_id {
        if let Some(pos) = cache.iter().position(|slot| {
            slot.sequence == entry.sequence
                && slot.custom_name_id == entry.custom_name_id
                && slot.glossary_ptr == glossary_ptr
                && slot.glossary_len == glossary_len
                && slot.term == entry.term
                && slot.reading == entry.reading
        }) {
            return Some(promote_glossary_cache_slot(cache, pos, None));
        }
    }

    let content_hash = compute_glossary_slice_hash(&entry.glossary);
    let pos = cache.iter_mut().position(|slot| {
        slot.sequence == entry.sequence
            && slot.custom_name_id == entry.custom_name_id
            && slot.glossary_len == glossary_len
            && slot.term == entry.term
            && slot.reading == entry.reading
            && *slot
                .content_hash
                .get_or_insert_with(|| content_hash.wrapping_add(1))
                == content_hash
    })?;
    Some(promote_glossary_cache_slot(cache, pos, Some(glossary_ptr)))
}

pub(crate) fn cached_entry_glossary_ir(entry: &TermEntry) -> std::rc::Rc<[GlossaryNode]> {
    let glossary_ptr = entry.glossary.as_ptr() as usize;
    let glossary_len = entry.glossary.len();

    GLOSSARY_IR_CACHE.with(|cache_cell| {
        if let Some(hit) =
            lookup_glossary_cache_hit(&mut cache_cell.borrow_mut(), entry, glossary_ptr)
        {
            return hit;
        }
        let content_hash = compute_glossary_slice_hash(&entry.glossary);
        let parsed: std::rc::Rc<[GlossaryNode]> = parse_entry_glossaries(entry).into();
        let mut cache = cache_cell.borrow_mut();
        if cache.len() >= MAX_GLOSSARY_IR_CACHE_ENTRIES {
            cache.pop_back();
        }
        cache.push_front(GlossaryIrCacheSlot {
            sequence: entry.sequence,
            custom_name_id: entry.custom_name_id,
            glossary_ptr,
            glossary_len,
            content_hash: Some(content_hash),
            term: entry.term.clone(),
            reading: entry.reading.clone(),
            nodes: parsed.clone(),
        });
        parsed
    })
}

fn parse_custom_name_glossaries(entry: &TermEntry) -> Vec<GlossaryNode> {
    match entry.glossary.first() {
        Some(GlossaryEntry::Text(notes)) if !notes.trim().is_empty() => {
            vec![GlossaryNode::CustomNameNotes(notes.clone())]
        }
        _ => Vec::new(),
    }
}

fn parse_structured_glossary_item(val: &serde_json::Value, nodes: &mut Vec<GlossaryNode>) {
    if let Some((term, reasons)) = as_deinflection_glossary(val) {
        let text = if reasons.is_empty() {
            term.to_string()
        } else {
            format!("{term}  ({})", reasons.join(", "))
        };
        nodes.push(GlossaryNode::Deinflection(text));
    } else {
        parse_structured_entry_inner(val, nodes, 0);
    }
}

/// Parses all glossaries / senses of a `TermEntry` into compact `GlossaryNode` IR.
pub fn parse_entry_glossaries(entry: &TermEntry) -> Vec<GlossaryNode> {
    if entry.custom_name_id.is_some() {
        return parse_custom_name_glossaries(entry);
    }

    let mut nodes = Vec::with_capacity(entry.glossary.len());
    let multi = entry.glossary.len() > 1;
    for (g_idx, item) in entry.glossary.iter().enumerate() {
        match item {
            GlossaryEntry::Text(text) => {
                nodes.push(GlossaryNode::NumberedText {
                    number_prefix: multi.then(|| format!("{}.", g_idx + 1)),
                    job: parse_plain_html_job(text),
                });
            }
            GlossaryEntry::Structured(val) => parse_structured_glossary_item(val, &mut nodes),
        }
    }
    nodes
}

fn json_data_content(obj: &serde_json::Map<String, serde_json::Value>) -> &str {
    obj.get("data")
        .and_then(|d| d.get("content"))
        .and_then(|c| c.as_str())
        .unwrap_or("")
}

/// Parses a standalone Yomitan / Jitendex structured JSON value into `GlossaryNode` IR.
pub fn parse_structured_entry(val: &serde_json::Value) -> Vec<GlossaryNode> {
    let mut nodes = Vec::new();
    parse_structured_entry_inner(val, &mut nodes, 0);
    nodes
}

fn dispatch_structured_object(
    val: &serde_json::Value,
    obj: &serde_json::Map<String, serde_json::Value>,
    out: &mut Vec<GlossaryNode>,
    depth: usize,
) {
    match json_data_content(obj) {
        "sense-groups" => {
            if let Some(content) = obj.get("content") {
                parse_sense_groups(content, out);
            }
        }
        "sense-group" => out.push(parse_single_sense_group(val)),
        "forms" => {
            if let Some(forms_node) = parse_forms(val) {
                out.push(forms_node);
            }
        }
        "attribution" => {
            if let Some(attr_node) = parse_attribution(val) {
                out.push(attr_node);
            }
        }
        _ => parse_generic_node(val, out, depth + 1),
    }
}

fn parse_structured_entry_inner(
    val: &serde_json::Value,
    out: &mut Vec<GlossaryNode>,
    depth: usize,
) {
    if depth > MAX_JSON_WALK_DEPTH {
        return;
    }
    if let serde_json::Value::Array(arr) = val {
        for item in arr {
            parse_structured_entry_inner(item, out, depth + 1);
        }
        return;
    }
    let Some(obj) = val.as_object() else {
        if let Some(s) = val.as_str() {
            out.push(GlossaryNode::PlainHtml(parse_plain_html_job(s)));
        }
        return;
    };
    if obj.get("type").and_then(|v| v.as_str()) == Some("structured-content") {
        if let Some(content) = obj.get("content") {
            parse_structured_entry_inner(content, out, depth + 1);
        }
        return;
    }
    dispatch_structured_object(val, obj, out, depth);
}

fn parse_sense_group_item(item: &serde_json::Value, out: &mut Vec<GlossaryNode>) {
    let Some(obj) = item.as_object() else {
        parse_generic_node(item, out, 0);
        return;
    };
    match json_data_content(obj) {
        "sense-group" => out.push(parse_single_sense_group(item)),
        "forms" => {
            if let Some(forms_node) = parse_forms(item) {
                out.push(forms_node);
            }
        }
        _ => parse_generic_node(item, out, 0),
    }
}

fn parse_sense_groups(content: &serde_json::Value, out: &mut Vec<GlossaryNode>) {
    match content {
        serde_json::Value::Array(arr) => {
            for item in arr {
                parse_sense_group_item(item, out);
            }
        }
        serde_json::Value::Object(_) => out.push(parse_single_sense_group(content)),
        _ => {}
    }
}

fn parse_single_sense_group(group: &serde_json::Value) -> GlossaryNode {
    let mut tags = Vec::new();
    collect_tags(group, &mut tags);

    let mut sense_vals = Vec::new();
    collect_nodes_by_data_content(group, "sense", &mut sense_vals);

    let senses = sense_vals
        .iter()
        .enumerate()
        .map(|(s_idx, sense_val)| parse_sense(sense_val, s_idx))
        .collect();

    GlossaryNode::SenseGroup { tags, senses }
}

fn resolve_sense_number(sense_val: &serde_json::Value, index: usize) -> String {
    let list_style = sense_val
        .as_object()
        .and_then(|s| s.get("style"))
        .and_then(|s| s.get("listStyleType"))
        .and_then(|t| t.as_str())
        .map(|s| s.trim_matches('"'))
        .unwrap_or("");
    if !list_style.is_empty() && list_style != "none" {
        list_style.to_string()
    } else if index < CIRCLED_NUMBERS.len() {
        CIRCLED_NUMBERS[index].to_string()
    } else {
        format!("{}.", index + 1)
    }
}

fn parse_sense_notes(sense_val: &serde_json::Value) -> Vec<String> {
    let mut note_vals = Vec::new();
    collect_nodes_by_data_content(sense_val, "sense-note", &mut note_vals);
    collect_nodes_by_data_content(sense_val, "info-gloss", &mut note_vals);
    note_vals
        .into_iter()
        .filter_map(|note| {
            let label = find_node_by_data_content(note, "sense-note-label")
                .or_else(|| find_node_by_data_content(note, "info-gloss-label"))
                .map(|n| extract_plain_text_from_node(Some(n)))
                .unwrap_or_else(|| "Note".to_string());
            let content = find_node_by_data_content(note, "sense-note-content")
                .or_else(|| find_node_by_data_content(note, "info-gloss-content"))
                .map(|n| extract_plain_text_from_node(Some(n)))
                .unwrap_or_default();
            let note_text = if !content.is_empty() {
                format!("{label}: {content}")
            } else {
                extract_plain_text_from_node(Some(note))
            };
            (!note_text.is_empty()).then_some(note_text)
        })
        .collect()
}

fn parse_sense_examples(sense_val: &serde_json::Value) -> Vec<ParsedExampleNode> {
    let mut example_vals = Vec::new();
    collect_nodes_by_data_content(sense_val, "example-sentence", &mut example_vals);
    example_vals
        .into_iter()
        .map(|ex| ParsedExampleNode {
            ja_segments: find_node_by_data_content(ex, "example-sentence-a")
                .map(extract_ruby_segments)
                .unwrap_or_default(),
            en_text: find_node_by_data_content(ex, "example-sentence-b")
                .map(extract_en_sentence_text)
                .unwrap_or_default(),
        })
        .collect()
}

fn parse_sense_xrefs(sense_val: &serde_json::Value) -> Vec<ParsedXrefNode> {
    let mut xref_vals = Vec::new();
    collect_nodes_by_data_content(sense_val, "xref", &mut xref_vals);
    xref_vals
        .into_iter()
        .map(|xref| {
            let target = find_node_by_data_content(xref, "xref-content").map(parse_inline_node_job);
            let gloss_text = find_node_by_data_content(xref, "xref-glossary")
                .map(|n| extract_plain_text_from_node(Some(n)))
                .unwrap_or_default();
            ParsedXrefNode {
                target,
                gloss_display: (!gloss_text.is_empty()).then(|| format!("— {gloss_text}")),
            }
        })
        .collect()
}

fn parse_sense(sense_val: &serde_json::Value, index: usize) -> ParsedSenseNode {
    let sense_num = resolve_sense_number(sense_val, index);
    let mut defs = Vec::new();
    if let Some(glossary_node) = find_node_by_data_content(sense_val, "glossary") {
        collect_definitions(glossary_node, &mut defs);
    }
    let def_str = if !defs.is_empty() {
        defs.join("; ")
    } else {
        extract_plain_text_excluding_extras(sense_val)
    };
    ParsedSenseNode {
        sense_num,
        def_str,
        notes: parse_sense_notes(sense_val),
        examples: parse_sense_examples(sense_val),
        xrefs: parse_sense_xrefs(sense_val),
    }
}

fn parse_forms(forms_val: &serde_json::Value) -> Option<GlossaryNode> {
    let mut form_words = Vec::new();
    collect_definitions(forms_val, &mut form_words);
    (!form_words.is_empty()).then(|| GlossaryNode::Forms(form_words.join(", ")))
}

fn parse_attribution(attr_val: &serde_json::Value) -> Option<GlossaryNode> {
    let text = extract_plain_text_from_node(Some(attr_val));
    (!text.is_empty()).then_some(GlossaryNode::Attribution(text))
}

fn parse_inline_or_nested(content: &serde_json::Value, out: &mut Vec<GlossaryNode>, depth: usize) {
    if content.is_string() || !is_inline_only(content) {
        parse_generic_node(content, out, depth + 1);
        return;
    }
    if contains_ruby(content) {
        let mut segments = extract_ruby_segments(content);
        normalize_glyphs(&mut segments);
        out.push(GlossaryNode::InlineRubyFlow(segments));
    } else {
        out.push(GlossaryNode::InlineWrapped(parse_inline_node_job(content)));
    }
}

fn parse_generic_list_item(map: &serde_json::Map<String, serde_json::Value>) -> GlossaryNode {
    let symbol = map
        .get("style")
        .and_then(|s| s.get("listStyleType"))
        .and_then(|t| t.as_str())
        .map(|s| s.trim_matches('"'))
        .unwrap_or("•")
        .to_string();
    let content = map.get("content").map(parse_inline_node_job);
    GlossaryNode::ListItem { symbol, content }
}

fn parse_wrapped_children(
    map: &serde_json::Map<String, serde_json::Value>,
    depth: usize,
    inline_capable: bool,
) -> Vec<GlossaryNode> {
    let Some(content) = map.get("content") else {
        return Vec::new();
    };
    let mut children = Vec::new();
    if inline_capable {
        parse_inline_or_nested(content, &mut children, depth);
    } else {
        parse_generic_node(content, &mut children, depth + 1);
    }
    children
}

fn parse_generic_object(
    map: &serde_json::Map<String, serde_json::Value>,
    out: &mut Vec<GlossaryNode>,
    depth: usize,
) {
    let tag = map.get("tag").and_then(|v| v.as_str()).unwrap_or("");
    match tag {
        "ul" | "ol" => {
            let children = parse_wrapped_children(map, depth, false);
            if !children.is_empty() {
                out.push(GlossaryNode::Group(children));
            }
        }
        "li" => out.push(parse_generic_list_item(map)),
        "ruby" => {
            let (base, rt) = extract_ruby_components(map);
            out.push(GlossaryNode::RubyItem(RubyPair { base, rt }));
        }
        "br" => out.push(GlossaryNode::Break),
        "table" => {
            let children = parse_wrapped_children(map, depth, true);
            if !children.is_empty() {
                out.push(GlossaryNode::Table(children));
            }
        }
        _ => {
            if let Some(content) = map.get("content") {
                parse_inline_or_nested(content, out, depth);
            }
        }
    }
}

fn parse_generic_node(node: &serde_json::Value, out: &mut Vec<GlossaryNode>, depth: usize) {
    if depth > MAX_JSON_WALK_DEPTH {
        return;
    }
    match node {
        serde_json::Value::String(s) => {
            out.push(GlossaryNode::PlainHtml(parse_plain_html_job(s)));
        }
        serde_json::Value::Array(arr) => {
            for child in arr {
                parse_generic_node(child, out, depth + 1);
            }
        }
        serde_json::Value::Object(map) => parse_generic_object(map, out, depth),
        _ => {}
    }
}

/// Renders pre-parsed `GlossaryNode` IR slices directly into `ui`.
pub fn render_glossary_nodes(ui: &mut egui::Ui, nodes: &[GlossaryNode]) {
    for node in nodes {
        render_glossary_node(ui, node);
    }
}

fn render_prebuilt_interactive_job(ui: &mut egui::Ui, prebuilt: &PrebuiltInteractiveJob) {
    if !prebuilt.is_empty() {
        render_interactive_job(ui, prebuilt.to_layout_job(), &prebuilt.ruby_rt_ranges);
    }
}

fn render_numbered_text_node(
    ui: &mut egui::Ui,
    number_prefix: Option<&str>,
    job: &PrebuiltInteractiveJob,
) {
    ui.horizontal_wrapped(|ui| {
        if let Some(prefix) = number_prefix {
            ui.label(
                RichText::new(prefix)
                    .font(dict_font(34.0))
                    .strong()
                    .color(COLOR_READING),
            );
        }
        render_prebuilt_interactive_job(ui, job);
    });
    ui.add_space(4.0);
}

fn render_sense_group_node(ui: &mut egui::Ui, tags: &[String], senses: &[ParsedSenseNode]) {
    if !tags.is_empty() {
        ui.horizontal_wrapped(|ui| {
            for tag in tags {
                render_pill_badge(ui, tag, TAG_BADGE_STYLE);
            }
        });
        ui.add_space(4.0);
    }
    for sense in senses {
        render_parsed_sense(ui, sense);
    }
}

fn render_forms_node(ui: &mut egui::Ui, forms_str: &str) {
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new("Forms: ")
                .font(dict_font(30.0))
                .strong()
                .color(COLOR_MUTED),
        );
        render_interactive_text(ui, forms_str, dict_font(32.0), COLOR_HEADWORD);
    });
}

fn render_list_item_node(
    ui: &mut egui::Ui,
    symbol: &str,
    content: Option<&PrebuiltInteractiveJob>,
) {
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(symbol)
                .font(dict_font(30.0))
                .color(COLOR_MUTED),
        );
        if let Some(job) = content {
            render_prebuilt_interactive_job(ui, job);
        }
    });
}

fn render_glossary_node(ui: &mut egui::Ui, node: &GlossaryNode) {
    match node {
        GlossaryNode::CustomNameNotes(notes) => {
            ui.horizontal_wrapped(|ui| {
                render_interactive_text(ui, notes, dict_font(32.0), COLOR_DEFINITION);
            });
        }
        GlossaryNode::NumberedText { number_prefix, job } => {
            render_numbered_text_node(ui, number_prefix.as_deref(), job);
        }
        GlossaryNode::PlainHtml(job) => render_prebuilt_interactive_job(ui, job),
        GlossaryNode::Deinflection(text) => {
            render_interactive_text(ui, text, dict_font(28.0), COLOR_MUTED);
            ui.add_space(4.0);
        }
        GlossaryNode::SenseGroup { tags, senses } => render_sense_group_node(ui, tags, senses),
        GlossaryNode::Forms(forms_str) => render_forms_node(ui, forms_str),
        GlossaryNode::Attribution(text) => {
            ui.add_space(6.0);
            ui.label(RichText::new(text).font(dict_font(24.0)).color(COLOR_MUTED));
        }
        GlossaryNode::ListItem { symbol, content } => {
            render_list_item_node(ui, symbol, content.as_ref());
        }
        GlossaryNode::RubyItem(ruby) => render_ruby_item(ui, ruby),
        GlossaryNode::Break => ui.add_space(2.0),
        GlossaryNode::InlineRubyFlow(segments) => render_ruby_flow(ui, segments, None),
        GlossaryNode::InlineWrapped(job) => {
            ui.horizontal_wrapped(|ui| render_prebuilt_interactive_job(ui, job));
        }
        GlossaryNode::Table(children) | GlossaryNode::Group(children) => {
            render_glossary_nodes(ui, children);
        }
    }
}

fn render_parsed_sense_example(ui: &mut egui::Ui, ex: &ParsedExampleNode) {
    ui.add_space(4.0);
    let frame_resp = egui::Frame::none()
        .fill(COLOR_EXAMPLE_BG)
        .rounding(egui::Rounding::ZERO)
        .stroke(egui::Stroke::NONE)
        .inner_margin(egui::Margin {
            left: 14.0,
            right: 10.0,
            top: 6.0,
            bottom: 6.0,
        })
        .show(ui, |ui| {
            if !ex.ja_segments.is_empty() {
                render_ruby_flow(ui, &ex.ja_segments, Some("例  "));
            }
            if !ex.en_text.is_empty() {
                ui.add_space(3.0);
                ui.horizontal_wrapped(|ui| {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(&ex.en_text)
                            .font(dict_font(27.0))
                            .italics()
                            .color(COLOR_EXAMPLE_EN),
                    );
                });
            }
        });
    let r = frame_resp.response.rect;
    ui.painter().vline(
        r.min.x + 2.0,
        r.y_range(),
        egui::Stroke::new(4.0_f32, theme::EXAMPLE_ACCENT),
    );
}

fn render_parsed_sense_xref(ui: &mut egui::Ui, xref: &ParsedXrefNode) {
    ui.add_space(3.0);
    ui.horizontal_wrapped(|ui| {
        ui.add_space(20.0);
        ui.label(RichText::new("🔗").font(dict_font(28.0)).color(COLOR_MUTED));
        if let Some(target) = &xref.target {
            render_prebuilt_interactive_job(ui, target);
        }
        if let Some(gloss_display) = &xref.gloss_display {
            render_interactive_text(ui, gloss_display, dict_font(30.0), COLOR_TAG_TEXT);
        }
    });
}

fn render_parsed_sense(ui: &mut egui::Ui, sense: &ParsedSenseNode) {
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(&sense.sense_num)
                .font(dict_font(36.0))
                .strong()
                .color(COLOR_READING),
        );
        render_interactive_text(ui, &sense.def_str, dict_font(34.0), COLOR_DEFINITION);
    });
    for note_text in &sense.notes {
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.add_space(32.0);
            ui.label(RichText::new("ℹ").font(dict_font(28.0)).color(COLOR_MUTED));
            render_interactive_text(ui, note_text, dict_font(30.0), COLOR_TAG_TEXT);
        });
    }
    for ex in &sense.examples {
        render_parsed_sense_example(ui, ex);
    }
    for xref in &sense.xrefs {
        render_parsed_sense_xref(ui, xref);
    }
    ui.add_space(6.0);
}

/// Renders all glossaries / senses of an entry using cached pre-parsed `GlossaryNode` IR.
pub fn render_glossaries(ui: &mut egui::Ui, entry: &TermEntry) {
    let nodes = cached_entry_glossary_ir(entry);
    render_glossary_nodes(ui, &nodes);
}

/// Recognizes Yomitan's deinflection glossary item: `[uninflected_term, [reason, ...]]`.
fn as_deinflection_glossary(val: &serde_json::Value) -> Option<(&str, Vec<&str>)> {
    let arr = val.as_array()?;
    let [term, reasons] = arr.as_slice() else {
        return None;
    };
    let term = term.as_str()?;
    let reasons = reasons
        .as_array()?
        .iter()
        .map(|r| r.as_str())
        .collect::<Option<Vec<_>>>()?;
    Some((term, reasons))
}

/// Renders a small square-edged chip badge (e.g. for tags or deinflections).
pub fn render_pill_badge(ui: &mut egui::Ui, text: &str, style: BadgeStyle) -> egui::Response {
    let scale = dict_scale();
    let padding = egui::vec2(10.0, 4.0) * scale;
    let font_id = dict_font(23.0);
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), font_id, style.fg);

    let desired_size = galley.size() + padding * 2.0;
    let (rect, response) = ui.allocate_exact_size(desired_size, egui::Sense::hover());

    ui.painter().rect(
        rect,
        0.0,
        style.bg,
        egui::Stroke::new((2.0 * scale).max(1.0), style.border),
    );

    let text_pos = rect.min + padding;
    ui.painter().galley(text_pos, galley, style.fg);
    response
}

/// Top-level dispatcher for Yomitan / Jitendex structured content.
pub fn render_structured_entry(ui: &mut egui::Ui, val: &serde_json::Value) {
    let content_hash = compute_structured_value_hash(val);
    let nodes = STRUCTURED_IR_CACHE.with(|cache_cell| {
        {
            let mut cache = cache_cell.borrow_mut();
            if let Some(pos) = cache.iter().position(|(h, _)| *h == content_hash) {
                if pos > 0 {
                    let slot = cache.remove(pos).unwrap();
                    let rc = slot.1.clone();
                    cache.push_front(slot);
                    return rc;
                }
                return cache[0].1.clone();
            }
        }
        let parsed: std::rc::Rc<[GlossaryNode]> = parse_structured_entry(val).into();
        let mut cache = cache_cell.borrow_mut();
        if cache.len() >= MAX_STRUCTURED_IR_CACHE_ENTRIES {
            cache.pop_back();
        }
        cache.push_front((content_hash, parsed.clone()));
        parsed
    });
    render_glossary_nodes(ui, &nodes);
}

#[cfg(test)]
fn render_structured_entry_inner(ui: &mut egui::Ui, val: &serde_json::Value, depth: usize) {
    if depth > MAX_JSON_WALK_DEPTH {
        return;
    }
    if let serde_json::Value::Array(arr) = val {
        for item in arr {
            render_structured_entry_inner(ui, item, depth + 1);
        }
        return;
    }

    let Some(obj) = val.as_object() else {
        if let Some(s) = val.as_str() {
            render_plain_html_text(ui, s);
        }
        return;
    };

    let content_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if content_type == "structured-content" {
        if let Some(content) = obj.get("content") {
            render_structured_entry_inner(ui, content, depth + 1);
        }
        return;
    }

    let data_content = obj
        .get("data")
        .and_then(|d| d.get("content"))
        .and_then(|c| c.as_str())
        .unwrap_or("");

    match data_content {
        "sense-groups" => {
            if let Some(content) = obj.get("content") {
                render_sense_groups(ui, content);
            }
        }
        "sense-group" => {
            render_single_sense_group(ui, val);
        }
        "forms" => {
            render_forms(ui, val);
        }
        "attribution" => {
            render_attribution(ui, val);
        }
        _ => {
            render_generic_node(ui, val, depth + 1);
        }
    }
}

/// Renders a group of senses and forms.
#[cfg(test)]
fn render_sense_groups(ui: &mut egui::Ui, content: &serde_json::Value) {
    match content {
        serde_json::Value::Array(arr) => {
            for item in arr {
                if let Some(obj) = item.as_object() {
                    let dc = obj
                        .get("data")
                        .and_then(|d| d.get("content"))
                        .and_then(|c| c.as_str())
                        .unwrap_or("");
                    match dc {
                        "sense-group" => render_single_sense_group(ui, item),
                        "forms" => render_forms(ui, item),
                        _ => render_generic_node(ui, item, 0),
                    }
                } else {
                    render_generic_node(ui, item, 0);
                }
            }
        }
        serde_json::Value::Object(_) => {
            render_single_sense_group(ui, content);
        }
        _ => {}
    }
}

/// Renders a single sense group (POS tags followed by numbered senses).
#[cfg(test)]
fn render_single_sense_group(ui: &mut egui::Ui, group: &serde_json::Value) {
    // 1. Part-of-speech & misc pills
    let mut tags = Vec::new();
    collect_tags(group, &mut tags);
    if !tags.is_empty() {
        ui.horizontal_wrapped(|ui| {
            for tag in &tags {
                render_pill_badge(ui, tag, TAG_BADGE_STYLE);
            }
        });
        ui.add_space(4.0);
    }

    // 2. Find and render all numbered senses
    let mut senses = Vec::new();
    collect_nodes_by_data_content(group, "sense", &mut senses);

    for (s_idx, sense_val) in senses.iter().enumerate() {
        render_sense(ui, sense_val, s_idx);
    }
}

/// Renders an individual numbered dictionary sense.
#[cfg(test)]
fn render_sense(ui: &mut egui::Ui, sense_val: &serde_json::Value, index: usize) {
    let sense = sense_val.as_object();

    // A. Sense number (e.g. ①, ②, ③)
    let list_style = sense
        .and_then(|s| s.get("style"))
        .and_then(|s| s.get("listStyleType"))
        .and_then(|t| t.as_str())
        .map(|s| s.trim_matches('"'))
        .unwrap_or("");

    let sense_num = if !list_style.is_empty() && list_style != "none" {
        list_style.to_string()
    } else if index < CIRCLED_NUMBERS.len() {
        CIRCLED_NUMBERS[index].to_string()
    } else {
        format!("{}.", index + 1)
    };

    // B. Definition synonyms from "glossary" ul/li
    let mut defs = Vec::new();
    if let Some(glossary_node) = find_node_by_data_content(sense_val, "glossary") {
        collect_definitions(glossary_node, &mut defs);
    }

    let def_str = if !defs.is_empty() {
        defs.join("; ")
    } else {
        extract_plain_text_excluding_extras(sense_val)
    };

    // Render definition line
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(&sense_num)
                .font(dict_font(36.0))
                .strong()
                .color(COLOR_READING),
        );
        render_interactive_text(ui, &def_str, dict_font(34.0), COLOR_DEFINITION);
    });

    // C. Sense notes / info-gloss
    let mut notes = Vec::new();
    collect_nodes_by_data_content(sense_val, "sense-note", &mut notes);
    collect_nodes_by_data_content(sense_val, "info-gloss", &mut notes);

    for note in notes {
        let label = find_node_by_data_content(note, "sense-note-label")
            .or_else(|| find_node_by_data_content(note, "info-gloss-label"))
            .map(|n| extract_plain_text_from_node(Some(n)))
            .unwrap_or_else(|| "Note".to_string());

        let content = find_node_by_data_content(note, "sense-note-content")
            .or_else(|| find_node_by_data_content(note, "info-gloss-content"))
            .map(|n| extract_plain_text_from_node(Some(n)))
            .unwrap_or_default();

        let note_text = if !content.is_empty() {
            format!("{label}: {content}")
        } else {
            extract_plain_text_from_node(Some(note))
        };

        if !note_text.is_empty() {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.add_space(32.0);
                ui.label(RichText::new("ℹ").font(dict_font(28.0)).color(COLOR_MUTED));
                render_interactive_text(ui, note_text, dict_font(30.0), COLOR_TAG_TEXT);
            });
        }
    }

    // D. Example sentences
    let mut examples = Vec::new();
    collect_nodes_by_data_content(sense_val, "example-sentence", &mut examples);

    for ex in examples {
        let ja_node = find_node_by_data_content(ex, "example-sentence-a");
        let en_text = find_node_by_data_content(ex, "example-sentence-b")
            .map(extract_en_sentence_text)
            .unwrap_or_default();

        ui.add_space(4.0);
        let accent_color = theme::EXAMPLE_ACCENT;
        let frame_resp = egui::Frame::none()
            .fill(COLOR_EXAMPLE_BG)
            .rounding(egui::Rounding::ZERO)
            .stroke(egui::Stroke::NONE)
            .inner_margin(egui::Margin {
                left: 14.0,
                right: 10.0,
                top: 6.0,
                bottom: 6.0,
            })
            .show(ui, |ui| {
                // Japanese sentence with vertical ruby furigana
                if let Some(ja) = ja_node {
                    render_ruby_sentence(ui, ja);
                }
                // English translation below
                if !en_text.is_empty() {
                    ui.add_space(3.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(en_text)
                                .font(dict_font(27.0))
                                .italics()
                                .color(COLOR_EXAMPLE_EN),
                        );
                    });
                }
            });
        let r = frame_resp.response.rect;
        ui.painter().vline(
            r.min.x + 2.0,
            r.y_range(),
            egui::Stroke::new(4.0_f32, accent_color),
        );
    }

    // E. Cross references ("See also")
    let mut xrefs = Vec::new();
    collect_nodes_by_data_content(sense_val, "xref", &mut xrefs);

    for xref in xrefs {
        let target_node = find_node_by_data_content(xref, "xref-content");
        let gloss_text = find_node_by_data_content(xref, "xref-glossary")
            .map(|n| extract_plain_text_from_node(Some(n)))
            .unwrap_or_default();

        ui.add_space(3.0);
        ui.horizontal_wrapped(|ui| {
            ui.add_space(20.0);
            ui.label(RichText::new("🔗").font(dict_font(28.0)).color(COLOR_MUTED));
            if let Some(target) = target_node {
                render_inline_content(ui, target);
            }
            if !gloss_text.is_empty() {
                render_interactive_text(
                    ui,
                    format!("— {gloss_text}"),
                    dict_font(30.0),
                    COLOR_TAG_TEXT,
                );
            }
        });
    }

    ui.add_space(6.0);
}

/// Renders variant forms table/row.
#[cfg(test)]
fn render_forms(ui: &mut egui::Ui, forms_val: &serde_json::Value) {
    let mut form_words = Vec::new();
    collect_definitions(forms_val, &mut form_words);

    if !form_words.is_empty() {
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new("Forms: ")
                    .font(dict_font(30.0))
                    .strong()
                    .color(COLOR_MUTED),
            );
            render_interactive_text(ui, form_words.join(", "), dict_font(32.0), COLOR_HEADWORD);
        });
    }
}

/// Renders attribution footer.
#[cfg(test)]
fn render_attribution(ui: &mut egui::Ui, attr_val: &serde_json::Value) {
    let text = extract_plain_text_from_node(Some(attr_val));
    if !text.is_empty() {
        ui.add_space(6.0);
        ui.label(RichText::new(text).font(dict_font(24.0)).color(COLOR_MUTED));
    }
}

/// Generic fallback renderer for arbitrary HTML/structured nodes.
#[cfg(test)]
fn render_generic_node(ui: &mut egui::Ui, node: &serde_json::Value, depth: usize) {
    if depth > MAX_JSON_WALK_DEPTH {
        return;
    }
    match node {
        serde_json::Value::String(s) => {
            render_plain_html_text(ui, s);
        }
        serde_json::Value::Array(arr) => {
            for child in arr {
                render_generic_node(ui, child, depth + 1);
            }
        }
        serde_json::Value::Object(map) => {
            let tag = map.get("tag").and_then(|v| v.as_str()).unwrap_or("");
            match tag {
                "ul" | "ol" => {
                    if let Some(content) = map.get("content") {
                        render_generic_node(ui, content, depth + 1);
                    }
                }
                "li" => {
                    let list_symbol = map
                        .get("style")
                        .and_then(|s| s.get("listStyleType"))
                        .and_then(|t| t.as_str())
                        .map(|s| s.trim_matches('"'))
                        .unwrap_or("•");

                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(list_symbol)
                                .font(dict_font(30.0))
                                .color(COLOR_MUTED),
                        );
                        if let Some(content) = map.get("content") {
                            render_inline_content(ui, content);
                        }
                    });
                }
                "ruby" => {
                    render_ruby_inline(ui, map);
                }
                "br" => {
                    ui.add_space(2.0);
                }
                _ => {
                    let Some(content) = map.get("content") else {
                        return;
                    };
                    // Inline-only content (text, links, ruby, spans) must stay on one line,
                    // e.g. a redirect `⟶ <a><ruby>熱<rt>あつ</rt></ruby>い</a>`, instead of
                    // rendering each child as its own widget/line.
                    if !content.is_string() && is_inline_only(content) {
                        if contains_ruby(content) {
                            let mut segments = extract_ruby_segments(content);
                            normalize_glyphs(&mut segments);
                            render_ruby_flow(ui, &segments, None);
                        } else {
                            ui.horizontal_wrapped(|ui| render_inline_content(ui, content));
                        }
                    } else {
                        render_generic_node(ui, content, depth + 1);
                    }
                }
            }
        }
        _ => {}
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum RubySegment {
    Ruby { base: String, rt: String },
    Plain(String),
}

pub fn is_cjk_char(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x309F | // Hiragana
        0x30A0..=0x30FF | // Katakana
        0x4E00..=0x9FFF | // CJK Unified Ideographs
        0x3400..=0x4DBF | // CJK Extension A
        0x3000..=0x303F | // CJK Symbols and Punctuation
        0xFF01..=0xFF0F | // Fullwidth punctuation
        0xFF1A..=0xFF20 |
        0xFF3B..=0xFF40 |
        0xFF5B..=0xFF60
    )
}

pub fn push_plain_text_segments(s: &str, out: &mut Vec<RubySegment>) {
    let mut run_start: Option<usize> = None;
    for (idx, c) in s.char_indices() {
        if is_cjk_char(c) || c.is_whitespace() {
            if let Some(start) = run_start.take() {
                out.push(RubySegment::Plain(s[start..idx].to_string()));
            }
            let end = idx + c.len_utf8();
            out.push(RubySegment::Plain(s[idx..end].to_string()));
        } else if run_start.is_none() {
            run_start = Some(idx);
        }
    }
    if let Some(start) = run_start {
        out.push(RubySegment::Plain(s[start..].to_string()));
    }
}

pub fn extract_ruby_segments(node: &serde_json::Value) -> Vec<RubySegment> {
    let mut segments = Vec::new();
    collect_ruby_segments_recursive(node, &mut segments, 0);
    segments
}

fn collect_ruby_object_segments(
    map: &serde_json::Map<String, serde_json::Value>,
    out: &mut Vec<RubySegment>,
    depth: usize,
) {
    let tag = map.get("tag").and_then(|v| v.as_str()).unwrap_or("");
    if tag != "ruby" {
        if let Some(content) = map.get("content") {
            collect_ruby_segments_recursive(content, out, depth + 1);
        }
        return;
    }
    let (base, rt) = extract_ruby_components(map);
    if base.is_empty() {
        return;
    }
    if !rt.is_empty() {
        out.push(RubySegment::Ruby { base, rt });
    } else {
        push_plain_text_segments(&base, out);
    }
}

fn collect_ruby_segments_recursive(
    val: &serde_json::Value,
    out: &mut Vec<RubySegment>,
    depth: usize,
) {
    if depth > MAX_JSON_WALK_DEPTH {
        return;
    }
    match val {
        serde_json::Value::String(s) => push_plain_text_segments(s, out),
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_ruby_segments_recursive(item, out, depth + 1);
            }
        }
        serde_json::Value::Object(map) => collect_ruby_object_segments(map, out, depth),
        _ => {}
    }
}

fn ruby_rt_glyph_bottom(galley_rt: &egui::Galley) -> f32 {
    galley_rt
        .rows
        .first()
        .and_then(|r| r.glyphs.first())
        .map(|g| g.pos.y + g.uv_rect.offset.y + g.uv_rect.size.y)
        .unwrap_or(galley_rt.size().y * 0.80)
}

fn ruby_base_glyph_top(galley_base: &egui::Galley) -> f32 {
    galley_base
        .rows
        .first()
        .and_then(|r| r.glyphs.first())
        .map(|g| g.pos.y + g.uv_rect.offset.y)
        .unwrap_or(galley_base.size().y * 0.18)
}

/// Calculates vertical placement for ruby furigana snugly atop base kanji.
/// Returns `(base_y_offset, total_h)`.
pub fn calculate_ruby_metrics(sample_rt: &egui::Galley, sample_base: &egui::Galley) -> (f32, f32) {
    let rt_bottom = ruby_rt_glyph_bottom(sample_rt);
    let (base_top, base_bottom) = sample_base
        .rows
        .first()
        .and_then(|r| r.glyphs.first())
        .map(|g| {
            let top = g.pos.y + g.uv_rect.offset.y;
            (top, top + g.uv_rect.size.y)
        })
        .unwrap_or((sample_base.size().y * 0.18, sample_base.size().y * 0.84));

    // Snug 2.0px gap directly between bottom edge of furigana and top edge of base kanji
    let ruby_gap = 2.0;
    let base_y_offset = (rt_bottom + ruby_gap - base_top).max(0.0);
    // Bounding box height: bottom of base glyph + 3.0px baseline breathing room
    let total_h = (base_y_offset + base_bottom + 3.0).ceil();
    (base_y_offset, total_h)
}

fn push_ruby_placed_chars(
    out: &mut Vec<PlacedPopupChar>,
    rect: egui::Rect,
    base_pos: egui::Pos2,
    galley_and_row: (&egui::Galley, usize),
) {
    let (galley_base, row_idx) = galley_and_row;
    for row in &galley_base.rows {
        let n = row.glyphs.len();
        for (i, g) in row.glyphs.iter().enumerate() {
            let mut min_x = base_pos.x + g.pos.x;
            let mut max_x = min_x + g.size.x;
            if i == 0 {
                min_x = min_x.min(rect.min.x);
            }
            if i + 1 == n {
                max_x = max_x.max(rect.max.x);
            }
            out.push(PlacedPopupChar {
                ch: g.chr,
                rect: egui::Rect::from_min_max(
                    egui::pos2(min_x, rect.min.y),
                    egui::pos2(max_x, rect.max.y),
                ),
                row_idx,
            });
        }
    }
}

/// Renders a single ruby element with furigana placed directly on top of the kanji.
pub fn render_ruby_item(ui: &mut egui::Ui, ruby: &RubyPair) {
    if ruby.base.is_empty() {
        return;
    }
    let galley_rt = ui
        .painter()
        .layout_no_wrap(ruby.rt.clone(), dict_font(20.0), COLOR_RUBY);
    let galley_base =
        ui.painter()
            .layout_no_wrap(ruby.base.clone(), dict_font(38.0), COLOR_EXAMPLE_JA);
    let w = galley_rt.size().x.max(galley_base.size().x);
    if w <= 0.0 {
        return;
    }
    let (base_y_offset, total_h) = calculate_ruby_metrics(&galley_rt, &galley_base);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, total_h), egui::Sense::hover());

    let target_bottom = base_y_offset + ruby_base_glyph_top(&galley_base) - 2.0;
    let rt_y = (target_bottom - ruby_rt_glyph_bottom(&galley_rt)).max(0.0);
    let rt_pos = egui::pos2(
        rect.min.x + (w - galley_rt.size().x) / 2.0,
        rect.min.y + rt_y,
    );
    ui.painter().galley(rt_pos, galley_rt, COLOR_RUBY);

    let base_pos = egui::pos2(
        rect.min.x + (w - galley_base.size().x) / 2.0,
        rect.min.y + base_y_offset,
    );
    if is_popup_hover_probe_active() {
        let mut placed_chars = Vec::new();
        push_ruby_placed_chars(&mut placed_chars, rect, base_pos, (&galley_base, 0));
        record_placed_chars_hit(placed_chars);
    }
    ui.painter().galley(base_pos, galley_base, COLOR_EXAMPLE_JA);
}

/// Renders a complete Japanese example sentence with furigana stacked neatly on top of the kanji.
pub fn render_ruby_sentence(ui: &mut egui::Ui, node: &serde_json::Value) {
    let segments = extract_ruby_segments(node);
    render_ruby_flow(ui, &segments, Some("例  "));
}

struct RubyFlowMetrics {
    font_base: FontId,
    font_rt: FontId,
    base_y_offset: f32,
    total_h: f32,
    target_bottom: f32,
}

struct RubyProbeTracker {
    active: bool,
    placed_chars: Vec<PlacedPopupChar>,
    current_line_y: Option<f32>,
    line_idx: usize,
}

impl RubyProbeTracker {
    fn new() -> Self {
        Self {
            active: is_popup_hover_probe_active(),
            placed_chars: Vec::new(),
            current_line_y: None,
            line_idx: 0,
        }
    }

    fn advance_line(&mut self, rect_min_y: f32) {
        if !self.active {
            return;
        }
        match self.current_line_y {
            Some(prev_y) if (rect_min_y - prev_y).abs() > 4.0 => {
                self.line_idx += 1;
                self.current_line_y = Some(rect_min_y);
            }
            None => self.current_line_y = Some(rect_min_y),
            _ => {}
        }
    }

    fn record_plain(&mut self, rect: egui::Rect, base_pos: egui::Pos2, galley: &egui::Galley) {
        if !self.active {
            return;
        }
        for row in &galley.rows {
            for g in &row.glyphs {
                let min_x = base_pos.x + g.pos.x;
                let max_x = min_x + g.size.x;
                self.placed_chars.push(PlacedPopupChar {
                    ch: g.chr,
                    rect: egui::Rect::from_min_max(
                        egui::pos2(min_x, rect.min.y),
                        egui::pos2(max_x, rect.max.y),
                    ),
                    row_idx: self.line_idx,
                });
            }
        }
    }
}

fn render_ruby_flow_badge(
    ui: &mut egui::Ui,
    badge: &str,
    sample_base: &egui::Galley,
    metrics: &RubyFlowMetrics,
) {
    let badge_galley = ui
        .painter()
        .layout_no_wrap(badge.to_string(), dict_font(28.0), COLOR_MUTED);
    let badge_y_offset = if let (Some(r_base), Some(r_badge)) =
        (sample_base.rows.first(), badge_galley.rows.first())
    {
        let base_ascent = r_base
            .glyphs
            .first()
            .map(|g| g.ascent)
            .unwrap_or(sample_base.size().y * 0.77);
        let badge_ascent = r_badge
            .glyphs
            .first()
            .map(|g| g.ascent)
            .unwrap_or(badge_galley.size().y * 0.77);
        metrics.base_y_offset + (base_ascent - badge_ascent)
    } else {
        metrics.base_y_offset + (sample_base.size().y - badge_galley.size().y) / 2.0
    };
    let (badge_rect, _) = ui.allocate_exact_size(
        egui::vec2(badge_galley.size().x, metrics.total_h),
        egui::Sense::hover(),
    );
    ui.painter().galley(
        egui::pos2(badge_rect.min.x, badge_rect.min.y + badge_y_offset),
        badge_galley,
        COLOR_MUTED,
    );
}

fn render_ruby_flow_ruby_cell(
    ui: &mut egui::Ui,
    galleys: (std::sync::Arc<egui::Galley>, std::sync::Arc<egui::Galley>),
    metrics: &RubyFlowMetrics,
    tracker: &mut RubyProbeTracker,
) {
    let (galley_base, galley_rt) = galleys;
    let w = galley_rt.size().x.max(galley_base.size().x);
    if w <= 0.0 {
        return;
    }
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, metrics.total_h), egui::Sense::hover());
    tracker.advance_line(rect.min.y);

    let rt_y = (metrics.target_bottom - ruby_rt_glyph_bottom(&galley_rt)).max(0.0);
    let rt_pos = egui::pos2(
        rect.min.x + (w - galley_rt.size().x) / 2.0,
        rect.min.y + rt_y,
    );
    ui.painter().galley(rt_pos, galley_rt, COLOR_RUBY);

    let base_pos = egui::pos2(
        rect.min.x + (w - galley_base.size().x) / 2.0,
        rect.min.y + metrics.base_y_offset,
    );
    if tracker.active {
        push_ruby_placed_chars(
            &mut tracker.placed_chars,
            rect,
            base_pos,
            (&galley_base, tracker.line_idx),
        );
    }
    ui.painter().galley(base_pos, galley_base, COLOR_EXAMPLE_JA);
}

fn render_ruby_flow_segment(
    ui: &mut egui::Ui,
    seg: &RubySegment,
    metrics: &RubyFlowMetrics,
    tracker: &mut RubyProbeTracker,
) {
    match seg {
        RubySegment::Ruby { base, rt } => {
            let galley_rt =
                ui.painter()
                    .layout_no_wrap(rt.clone(), metrics.font_rt.clone(), COLOR_RUBY);
            let galley_base = ui.painter().layout_no_wrap(
                base.clone(),
                metrics.font_base.clone(),
                COLOR_EXAMPLE_JA,
            );
            render_ruby_flow_ruby_cell(ui, (galley_base, galley_rt), metrics, tracker);
        }
        RubySegment::Plain(text) => {
            let galley = ui.painter().layout_no_wrap(
                text.clone(),
                metrics.font_base.clone(),
                COLOR_EXAMPLE_JA,
            );
            let w = galley.size().x;
            if w <= 0.0 {
                return;
            }
            let (rect, _) =
                ui.allocate_exact_size(egui::vec2(w, metrics.total_h), egui::Sense::hover());
            tracker.advance_line(rect.min.y);
            let base_pos = egui::pos2(rect.min.x, rect.min.y + metrics.base_y_offset);
            tracker.record_plain(rect, base_pos, &galley);
            ui.painter().galley(base_pos, galley, COLOR_EXAMPLE_JA);
        }
    }
}

/// Renders ruby/plain segments as one wrapped line of text, with furigana on top of the
/// kanji and all text sharing the same baseline. `badge` is an optional muted prefix.
fn render_ruby_flow(ui: &mut egui::Ui, segments: &[RubySegment], badge: Option<&str>) {
    if segments.is_empty() {
        return;
    }
    let font_base = dict_font(38.0);
    let font_rt = dict_font(20.0);
    let sample_rt = ui
        .painter()
        .layout_no_wrap("あ".to_string(), font_rt.clone(), COLOR_RUBY);
    let sample_base =
        ui.painter()
            .layout_no_wrap("あ".to_string(), font_base.clone(), COLOR_EXAMPLE_JA);
    let (base_y_offset, total_h) = calculate_ruby_metrics(&sample_rt, &sample_base);
    let metrics = RubyFlowMetrics {
        font_base,
        font_rt,
        base_y_offset,
        total_h,
        target_bottom: base_y_offset + ruby_base_glyph_top(&sample_base) - 2.0,
    };
    let mut tracker = RubyProbeTracker::new();

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(0.0, 4.0);
        if let Some(badge) = badge {
            render_ruby_flow_badge(ui, badge, &sample_base, &metrics);
        }
        for seg in segments {
            render_ruby_flow_segment(ui, seg, &metrics, &mut tracker);
        }
    });
    if tracker.active {
        record_placed_chars_hit(tracker.placed_chars);
    }
}

/// Tags whose content flows inline (on the same line as surrounding text).
fn is_inline_tag(tag: &str) -> bool {
    matches!(
        tag,
        "" | "span"
            | "a"
            | "ruby"
            | "rt"
            | "rp"
            | "b"
            | "strong"
            | "i"
            | "em"
            | "sup"
            | "sub"
            | "small"
    )
}

/// True if `node` consists only of text and inline elements (no blocks like div/ul/li/br).
fn is_inline_only(node: &serde_json::Value) -> bool {
    is_inline_only_depth(node, 0)
}

fn is_inline_only_depth(node: &serde_json::Value, depth: usize) -> bool {
    if depth > MAX_JSON_WALK_DEPTH {
        return false;
    }
    match node {
        serde_json::Value::String(_) => true,
        serde_json::Value::Array(arr) => arr.iter().all(|c| is_inline_only_depth(c, depth + 1)),
        serde_json::Value::Object(map) => {
            let tag = map.get("tag").and_then(|v| v.as_str()).unwrap_or("");
            is_inline_tag(tag)
                && map
                    .get("content")
                    .is_none_or(|c| is_inline_only_depth(c, depth + 1))
        }
        _ => true,
    }
}

/// True if `node` contains a `<ruby>` element anywhere.
fn contains_ruby(node: &serde_json::Value) -> bool {
    contains_ruby_depth(node, 0)
}

fn contains_ruby_depth(node: &serde_json::Value, depth: usize) -> bool {
    if depth > MAX_JSON_WALK_DEPTH {
        return false;
    }
    match node {
        serde_json::Value::Array(arr) => arr.iter().any(|c| contains_ruby_depth(c, depth + 1)),
        serde_json::Value::Object(map) => {
            map.get("tag").and_then(|v| v.as_str()) == Some("ruby")
                || map
                    .get("content")
                    .is_some_and(|c| contains_ruby_depth(c, depth + 1))
        }
        _ => false,
    }
}

/// Glyphs used by Jitendex that the dictionary font lacks, mapped to renderable ones.
fn normalize_glyphs(segments: &mut [RubySegment]) {
    for seg in segments {
        if let RubySegment::Plain(text) = seg {
            if text.contains('⟶') {
                *text = text.replace('⟶', "→");
            }
        }
    }
}

#[derive(Clone, Copy)]
struct PrebuiltSectionStyle {
    base_font_size: f32,
    color: Color32,
    italics: bool,
    is_default_format: bool,
}

fn push_raw_prebuilt_section(
    job: &mut PrebuiltInteractiveJob,
    text: &str,
    style: PrebuiltSectionStyle,
) {
    let start = job.text.len();
    job.text.push_str(text);
    job.sections.push(PrebuiltJobSection {
        byte_range: start..job.text.len(),
        base_font_size: style.base_font_size,
        color: style.color,
        italics: style.italics,
        is_default_format: style.is_default_format,
    });
}

fn append_to_prebuilt_job(
    job: &mut PrebuiltInteractiveJob,
    text: &str,
    style: PrebuiltSectionStyle,
) {
    if text.is_empty() {
        return;
    }
    if let Some(last_char) = job.text.chars().last() {
        let first_char = text.chars().next().unwrap();
        if !job.text.ends_with(' ')
            && !job.text.ends_with('\n')
            && !text.starts_with(' ')
            && should_insert_space(last_char, first_char)
        {
            push_raw_prebuilt_section(job, " ", style);
        }
    }
    push_raw_prebuilt_section(job, text, style);
}

fn parse_inline_node_job(node: &serde_json::Value) -> PrebuiltInteractiveJob {
    let mut job = PrebuiltInteractiveJob::default();
    build_prebuilt_job_from_node(node, &mut job, false, 0);
    job
}

fn append_ruby_to_prebuilt_job(
    map: &serde_json::Map<String, serde_json::Value>,
    job: &mut PrebuiltInteractiveJob,
) {
    let (base, rt) = extract_ruby_components(map);
    let base_style = PrebuiltSectionStyle {
        base_font_size: 36.0,
        color: COLOR_EXAMPLE_JA,
        italics: false,
        is_default_format: false,
    };
    append_to_prebuilt_job(job, &base, base_style);
    if rt.is_empty() {
        return;
    }
    let start_char = job.text.chars().count();
    let rt_style = PrebuiltSectionStyle {
        base_font_size: 24.0,
        color: COLOR_RUBY,
        italics: false,
        is_default_format: false,
    };
    append_to_prebuilt_job(job, &format!("({rt})"), rt_style);
    let end_char = job.text.chars().count();
    if end_char > start_char {
        job.ruby_rt_ranges.push(start_char..end_char);
    }
}

fn build_prebuilt_job_from_object(
    map: &serde_json::Map<String, serde_json::Value>,
    job: &mut PrebuiltInteractiveJob,
    is_bold: bool,
    depth: usize,
) {
    let tag = map.get("tag").and_then(|v| v.as_str()).unwrap_or("");
    match tag {
        "b" | "strong" => {
            if let Some(content) = map.get("content") {
                build_prebuilt_job_from_node(content, job, true, depth + 1);
            }
        }
        "ruby" => append_ruby_to_prebuilt_job(map, job),
        _ => {
            if let Some(content) = map.get("content") {
                build_prebuilt_job_from_node(content, job, is_bold, depth + 1);
            }
        }
    }
}

fn build_prebuilt_job_from_node(
    node: &serde_json::Value,
    job: &mut PrebuiltInteractiveJob,
    is_bold: bool,
    depth: usize,
) {
    if depth > MAX_JSON_WALK_DEPTH {
        return;
    }
    match node {
        serde_json::Value::String(s) => {
            let style = PrebuiltSectionStyle {
                base_font_size: 34.0,
                color: if is_bold {
                    COLOR_HEADWORD
                } else {
                    COLOR_DEFINITION
                },
                italics: false,
                is_default_format: false,
            };
            append_to_prebuilt_job(job, s, style);
        }
        serde_json::Value::Array(arr) => {
            for child in arr {
                build_prebuilt_job_from_node(child, job, is_bold, depth + 1);
            }
        }
        serde_json::Value::Object(map) => build_prebuilt_job_from_object(map, job, is_bold, depth),
        _ => {}
    }
}

/// Renders inline content (handling ruby, bold, plain text) using LayoutJob.
pub fn render_inline_content(ui: &mut egui::Ui, node: &serde_json::Value) {
    let prebuilt = parse_inline_node_job(node);
    render_prebuilt_interactive_job(ui, &prebuilt);
}

/// Determines whether an automatic space is needed between two adjacent text fragments.
fn should_insert_space(last: char, first: char) -> bool {
    let last_is_ascii =
        last.is_ascii_alphanumeric() || last == ']' || last == ')' || last == '.' || last == ',';
    let first_is_ascii = first.is_ascii_alphanumeric() || first == '(' || first == '[';
    last_is_ascii && first_is_ascii
}

/// Renders ruby text with furigana on top.
#[cfg(test)]
fn render_ruby_inline(ui: &mut egui::Ui, map: &serde_json::Map<String, serde_json::Value>) {
    let (base, rt) = extract_ruby_components(map);
    render_ruby_item(ui, &RubyPair { base, rt });
}

fn push_ruby_component_item(item: &serde_json::Value, out: &mut RubyPair) {
    match item {
        serde_json::Value::String(s) => out.base.push_str(s),
        serde_json::Value::Object(obj) => {
            let tag = obj.get("tag").and_then(|v| v.as_str()).unwrap_or("");
            if tag == "rt" {
                out.rt
                    .push_str(&extract_plain_text_from_node(obj.get("content")));
            } else {
                out.base.push_str(&extract_plain_text_from_node(Some(item)));
            }
        }
        _ => {}
    }
}

pub fn extract_ruby_components(
    map: &serde_json::Map<String, serde_json::Value>,
) -> (String, String) {
    let mut pair = RubyPair {
        base: String::new(),
        rt: String::new(),
    };
    let Some(content) = map.get("content") else {
        return (pair.base, pair.rt);
    };
    if let Some(arr) = content.as_array() {
        for item in arr {
            push_ruby_component_item(item, &mut pair);
        }
    } else if let Some(s) = content.as_str() {
        pair.base.push_str(s);
    }
    (pair.base, pair.rt)
}

/// Recursively collects all definition texts from `<li>` elements.
fn collect_definitions(node: &serde_json::Value, out: &mut Vec<String>) {
    collect_definitions_depth(node, out, 0);
}

fn collect_definition_object(
    map: &serde_json::Map<String, serde_json::Value>,
    out: &mut Vec<String>,
    depth: usize,
) {
    let tag = map.get("tag").and_then(|v| v.as_str()).unwrap_or("");
    if tag == "li" {
        let text = extract_plain_text_from_node(map.get("content"));
        if !text.is_empty() {
            out.push(text);
        }
    } else if let Some(content) = map.get("content") {
        collect_definitions_depth(content, out, depth + 1);
    }
}

fn collect_definitions_depth(node: &serde_json::Value, out: &mut Vec<String>, depth: usize) {
    if depth > MAX_JSON_WALK_DEPTH {
        return;
    }
    match node {
        serde_json::Value::Object(map) => collect_definition_object(map, out, depth),
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_definitions_depth(item, out, depth + 1);
            }
        }
        _ => {}
    }
}

/// Extracts English sentence text from `example-sentence-b`, omitting attribution footnotes.
fn extract_en_sentence_text(node: &serde_json::Value) -> String {
    let mut parts = Vec::new();
    collect_en_text_recursive(node, &mut parts, 0);
    parts.join(" ").trim().to_string()
}

fn collect_en_text_recursive(val: &serde_json::Value, out: &mut Vec<String>, depth: usize) {
    if depth > MAX_JSON_WALK_DEPTH {
        return;
    }
    match val {
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_en_text_recursive(item, out, depth + 1);
            }
        }
        serde_json::Value::Object(map) => {
            if json_data_content(map) == "attribution-footnote" {
                return;
            }
            if let Some(content) = map.get("content") {
                collect_en_text_recursive(content, out, depth + 1);
            }
        }
        _ => {}
    }
}

/// Extracts plain text from a sense, skipping extra-info blocks.
fn extract_plain_text_excluding_extras(val: &serde_json::Value) -> String {
    let mut out = String::new();
    collect_text_skip_extras(val, &mut out, 0);
    out.trim().to_string()
}

fn collect_text_skip_extras(val: &serde_json::Value, out: &mut String, depth: usize) {
    if depth > MAX_JSON_WALK_DEPTH {
        return;
    }
    match val {
        serde_json::Value::String(s) => {
            if !out.is_empty() && !out.ends_with(' ') && !s.starts_with(' ') {
                out.push(' ');
            }
            out.push_str(s);
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_text_skip_extras(item, out, depth + 1);
            }
        }
        serde_json::Value::Object(map) => {
            let dc = json_data_content(map);
            if matches!(
                dc,
                "extra-info" | "example-sentence" | "xref" | "sense-note" | "info-gloss"
            ) {
                return;
            }
            if let Some(content) = map.get("content") {
                collect_text_skip_extras(content, out, depth + 1);
            }
        }
        _ => {}
    }
}

fn push_tag_children<'a>(
    content: &'a serde_json::Value,
    next_depth: usize,
    stack: &mut Vec<(&'a serde_json::Value, usize)>,
) {
    match content {
        serde_json::Value::Array(arr) => {
            for c in arr.iter().rev() {
                stack.push((c, next_depth));
            }
        }
        serde_json::Value::Object(_) => stack.push((content, next_depth)),
        _ => {}
    }
}

/// Collects all tags (POS, field, dialect, misc) in a node.
fn collect_tags(node: &serde_json::Value, out: &mut Vec<String>) {
    let mut stack = vec![(node, 0usize)];
    while let Some((current, depth)) = stack.pop() {
        if depth > MAX_JSON_WALK_DEPTH {
            continue;
        }
        let serde_json::Value::Object(map) = current else {
            continue;
        };
        let is_tag = matches!(
            json_data_content(map),
            "part-of-speech-info" | "field-info" | "misc-info" | "dialect-info"
        );
        if is_tag {
            let tag_text = extract_plain_text_from_node(map.get("content"));
            if !tag_text.is_empty() && !out.contains(&tag_text) {
                out.push(tag_text);
            }
        } else if let Some(content) = map.get("content") {
            push_tag_children(content, depth + 1, &mut stack);
        }
    }
}

/// Recursively finds the first node where `data.content == target`.
fn find_node_by_data_content<'a>(
    val: &'a serde_json::Value,
    target: &str,
) -> Option<&'a serde_json::Value> {
    find_node_by_data_content_depth(val, target, 0)
}

fn find_node_by_data_content_depth<'a>(
    val: &'a serde_json::Value,
    target: &str,
    depth: usize,
) -> Option<&'a serde_json::Value> {
    if depth > MAX_JSON_WALK_DEPTH {
        return None;
    }
    match val {
        serde_json::Value::Object(map) => {
            if json_data_content(map) == target {
                return Some(val);
            }
            map.get("content")
                .and_then(|c| find_node_by_data_content_depth(c, target, depth + 1))
        }
        serde_json::Value::Array(arr) => arr
            .iter()
            .find_map(|item| find_node_by_data_content_depth(item, target, depth + 1)),
        _ => None,
    }
}

/// Recursively collects all nodes where `data.content == target`.
fn collect_nodes_by_data_content<'a>(
    val: &'a serde_json::Value,
    target: &str,
    out: &mut Vec<&'a serde_json::Value>,
) {
    collect_nodes_by_data_content_depth(val, target, out, 0);
}

fn collect_nodes_by_data_content_depth<'a>(
    val: &'a serde_json::Value,
    target: &str,
    out: &mut Vec<&'a serde_json::Value>,
    depth: usize,
) {
    if depth > MAX_JSON_WALK_DEPTH {
        return;
    }
    match val {
        serde_json::Value::Object(map) => {
            if json_data_content(map) == target {
                out.push(val);
                return;
            }
            if let Some(content) = map.get("content") {
                collect_nodes_by_data_content_depth(content, target, out, depth + 1);
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_nodes_by_data_content_depth(item, target, out, depth + 1);
            }
        }
        _ => {}
    }
}

/// Extracts all recursive plain text from a JSON node.
pub fn extract_plain_text_from_node(node: Option<&serde_json::Value>) -> String {
    let mut result = String::new();
    if let Some(val) = node {
        collect_text_recursive(val, &mut result, 0);
    }
    result.trim().to_string()
}

fn collect_text_recursive(val: &serde_json::Value, out: &mut String, depth: usize) {
    if depth > MAX_JSON_WALK_DEPTH {
        return;
    }
    match val {
        serde_json::Value::String(s) => {
            if !out.is_empty() && !out.ends_with(' ') && !s.starts_with(' ') {
                out.push(' ');
            }
            out.push_str(s);
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                collect_text_recursive(item, out, depth + 1);
            }
        }
        serde_json::Value::Object(map) => {
            if let Some(content) = map.get("content") {
                collect_text_recursive(content, out, depth + 1);
            }
        }
        _ => {}
    }
}

#[derive(Clone, Copy, Default)]
struct HtmlInlineStyle {
    bold: bool,
    italic: bool,
}

fn apply_html_tag(tag: &str, style: &mut HtmlInlineStyle, job: &mut PrebuiltInteractiveJob) {
    match tag {
        "b" | "strong" => style.bold = true,
        "/b" | "/strong" => style.bold = false,
        "i" | "em" => style.italic = true,
        "/i" | "/em" => style.italic = false,
        "br" | "br/" | "br /" => {
            let nl_style = PrebuiltSectionStyle {
                base_font_size: 0.0,
                color: Color32::TRANSPARENT,
                italics: false,
                is_default_format: true,
            };
            push_raw_prebuilt_section(job, "\n", nl_style);
        }
        _ => {}
    }
}

fn parse_plain_html_job(text: &str) -> PrebuiltInteractiveJob {
    let mut remaining = text;
    let mut style = HtmlInlineStyle::default();
    let mut job = PrebuiltInteractiveJob::default();

    while !remaining.is_empty() {
        let Some(tag_start) = remaining.find('<') else {
            append_styled_prebuilt(&mut job, remaining, style);
            break;
        };
        if tag_start > 0 {
            append_styled_prebuilt(&mut job, &remaining[..tag_start], style);
        }
        let Some(tag_end) = remaining[tag_start..].find('>') else {
            append_styled_prebuilt(&mut job, &remaining[tag_start..], style);
            break;
        };
        apply_html_tag(
            &remaining[tag_start + 1..tag_start + tag_end],
            &mut style,
            &mut job,
        );
        remaining = &remaining[tag_start + tag_end + 1..];
    }

    job
}

fn append_styled_prebuilt(job: &mut PrebuiltInteractiveJob, text: &str, style: HtmlInlineStyle) {
    let section_style = PrebuiltSectionStyle {
        base_font_size: if style.bold { 36.0 } else { 34.0 },
        color: if style.bold {
            COLOR_HEADWORD
        } else {
            COLOR_DEFINITION
        },
        italics: style.italic,
        is_default_format: false,
    };
    append_to_prebuilt_job(job, text, section_style);
}

/// Renders plain HTML text snippets with support for simple `<b>`, `<i>`, `<br>` tags.
#[cfg(test)]
fn render_plain_html_text(ui: &mut egui::Ui, text: &str) {
    let prebuilt = parse_plain_html_job(text);
    render_prebuilt_interactive_job(ui, &prebuilt);
}

/// Strips HTML tags from a plain glossary string.
fn strip_html_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    for c in text.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out.trim().to_string()
}

fn extract_sense_plain_text(sense: &serde_json::Value) -> String {
    let mut defs = Vec::new();
    if let Some(glossary_node) = find_node_by_data_content(sense, "glossary") {
        collect_definitions(glossary_node, &mut defs);
    }
    if defs.is_empty() {
        extract_plain_text_excluding_extras(sense)
    } else {
        defs.join("; ")
    }
}

fn collect_structured_plain_senses(val: &serde_json::Value, senses: &mut Vec<String>) {
    if let Some((term, reasons)) = as_deinflection_glossary(val) {
        let formatted = if reasons.is_empty() {
            term.to_string()
        } else {
            format!("{term} ({})", reasons.join(", "))
        };
        senses.push(formatted);
        return;
    }
    let mut sense_nodes = Vec::new();
    collect_nodes_by_data_content(val, "sense", &mut sense_nodes);
    if sense_nodes.is_empty() {
        let text = extract_plain_text_excluding_extras(val);
        if !text.is_empty() {
            senses.push(text);
        }
        return;
    }
    for sense in sense_nodes {
        let text = extract_sense_plain_text(sense);
        if !text.is_empty() {
            senses.push(text);
        }
    }
}

/// Builds a plain-text summary of all senses of an entry, one sense per line, numbered
/// like the popup ("① to eat; ...") when there is more than one sense.
pub fn glossary_plain_text(entry: &TermEntry) -> String {
    let mut senses: Vec<String> = Vec::new();
    for item in &entry.glossary {
        match item {
            GlossaryEntry::Text(text) => {
                let text = strip_html_tags(text);
                if !text.is_empty() {
                    senses.push(text);
                }
            }
            GlossaryEntry::Structured(val) => collect_structured_plain_senses(val, &mut senses),
        }
    }
    if senses.len() <= 1 {
        return senses.pop().unwrap_or_default();
    }
    senses
        .iter()
        .enumerate()
        .map(|(i, s)| match CIRCLED_NUMBERS.get(i) {
            Some(n) => format!("{n} {s}"),
            None => format!("{}. {s}", i + 1),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Maximum message length supported by Twitch IRC PRIVMSG.
pub const TWITCH_MAX_MESSAGE_CHARS: usize = 500;

/// Truncates a message to `max_chars` code points, appending trailing `...` if truncated.
pub fn truncate_chat_message(text: &str, max_chars: usize) -> String {
    let char_count = text.chars().count();
    if char_count <= max_chars {
        text.to_string()
    } else {
        let cutoff = max_chars.saturating_sub(3);
        let prefix: String = text.chars().take(cutoff).collect();
        format!("{}...", prefix.trim_end())
    }
}

fn compact_semicolon_text_for_chat(text: &str) -> String {
    text.replace(['\r', '\n'], " ")
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(3)
        .collect::<Vec<_>>()
        .join(" / ")
}

fn extract_chat_sense_from_node(node: &serde_json::Value) -> String {
    let mut defs = Vec::new();
    if let Some(glossary_node) = find_node_by_data_content(node, "glossary") {
        collect_definitions(glossary_node, &mut defs);
    }
    if !defs.is_empty() {
        return defs
            .into_iter()
            .map(|d| d.replace(['\r', '\n'], " ").trim().to_string())
            .filter(|d| !d.is_empty())
            .take(3)
            .collect::<Vec<_>>()
            .join(" / ");
    }
    compact_semicolon_text_for_chat(&extract_plain_text_excluding_extras(node))
}

fn collect_structured_chat_senses(val: &serde_json::Value, senses: &mut Vec<String>) {
    if let Some((term, _reasons)) = as_deinflection_glossary(val) {
        senses.push(term.to_string());
        return;
    }
    let mut sense_nodes = Vec::new();
    collect_nodes_by_data_content(val, "sense", &mut sense_nodes);
    let targets: Vec<&serde_json::Value> = if sense_nodes.is_empty() {
        vec![val]
    } else {
        sense_nodes
    };
    for node in targets {
        let sense_str = extract_chat_sense_from_node(node);
        if !sense_str.is_empty() {
            senses.push(sense_str);
        }
    }
}

/// Compacts a dictionary entry into a single-line summary suitable for Twitch chat:
/// - Up to 3 English equivalent translations per definition/sense separated by ` / `.
/// - Multiple definitions/senses separated by ` || `.
/// - Omit extra details like example sentences, frequency, tags, or deinflection trail.
pub fn compact_definition_for_chat(entry: &TermEntry) -> String {
    let mut senses: Vec<String> = Vec::new();
    for item in &entry.glossary {
        match item {
            GlossaryEntry::Text(text) => {
                let compacted = compact_semicolon_text_for_chat(&strip_html_tags(text));
                if !compacted.is_empty() {
                    senses.push(compacted);
                }
            }
            GlossaryEntry::Structured(val) => collect_structured_chat_senses(val, &mut senses),
        }
    }
    let joined = senses.join(" || ");
    joined.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Formats the two chat messages for a mined vocabulary entry:
/// - MSG1: `<word>(reading) - <sentence>` (or `<word> - <sentence>` if reading is empty or identical to word)
/// - MSG2: `<word> - <jitendex definition>`
pub fn format_mined_chat_messages(input: &MinedChatInput) -> (String, String) {
    let clean_term = input.term.split_whitespace().collect::<Vec<_>>().join(" ");
    let clean_reading = input
        .reading
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let clean_sentence = input.sentence.replace(['\r', '\n'], " ").trim().to_string();
    let clean_def = input
        .definition
        .replace(['\r', '\n'], " ")
        .trim()
        .to_string();

    let term_with_reading = if clean_reading.is_empty() || clean_reading == clean_term {
        clean_term.clone()
    } else {
        format!("{clean_term}({clean_reading})")
    };

    let raw_msg1 = if clean_sentence.is_empty() {
        term_with_reading
    } else {
        format!("{term_with_reading} - {clean_sentence}")
    };

    let raw_msg2 = if clean_def.is_empty() {
        clean_term
    } else {
        format!("{clean_term} - {clean_def}")
    };

    let msg1 = truncate_chat_message(&raw_msg1, TWITCH_MAX_MESSAGE_CHARS);
    let msg2 = truncate_chat_message(&raw_msg2, TWITCH_MAX_MESSAGE_CHARS);

    (msg1, msg2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_redirect_glossary_is_single_inline_run() {
        let redirect = serde_json::json!({
            "tag": "div",
            "data": { "content": "redirect-glossary" },
            "content": ["⟶", {
                "tag": "a",
                "href": "?query=熱い",
                "content": [{ "tag": "ruby", "content": ["熱", { "tag": "rt", "content": "あつ" }] }, "い"]
            }]
        });
        let content = &redirect["content"];
        assert!(is_inline_only(content));
        assert!(contains_ruby(content));
        let mut segs = extract_ruby_segments(content);
        normalize_glyphs(&mut segs);
        assert_eq!(
            segs,
            vec![
                RubySegment::Plain("→".into()),
                RubySegment::Ruby {
                    base: "熱".into(),
                    rt: "あつ".into()
                },
                RubySegment::Plain("い".into()),
            ]
        );

        // Block content is not flattened
        let block =
            serde_json::json!([{ "tag": "ul", "content": [{ "tag": "li", "content": "x" }] }]);
        assert!(!is_inline_only(&block));
    }

    #[test]
    fn test_as_deinflection_glossary() {
        let v = serde_json::json!(["熱い", ["redirected from あっつい"]]);
        assert_eq!(
            as_deinflection_glossary(&v),
            Some(("熱い", vec!["redirected from あっつい"]))
        );
        assert!(as_deinflection_glossary(&serde_json::json!(["a", "b"])).is_none());
        assert!(
            as_deinflection_glossary(&serde_json::json!({"type": "structured-content"})).is_none()
        );
    }

    #[test]
    fn test_extract_ruby_components() {
        let json: serde_json::Value = serde_json::json!({
            "tag": "ruby",
            "content": [
                "僕",
                {
                    "tag": "rt",
                    "content": "ぼく"
                }
            ]
        });

        let (base, rt) = extract_ruby_components(json.as_object().unwrap());
        assert_eq!(base, "僕");
        assert_eq!(rt, "ぼく");
    }

    #[test]
    fn test_extract_plain_text_from_node() {
        let json: serde_json::Value = serde_json::json!({
            "tag": "div",
            "content": [
                {
                    "tag": "span",
                    "content": "Hello"
                },
                {
                    "tag": "span",
                    "content": "World"
                }
            ]
        });

        let text = extract_plain_text_from_node(Some(&json));
        assert_eq!(text, "Hello World");
    }

    #[test]
    fn test_collect_definitions_joining() {
        let json: serde_json::Value = serde_json::json!({
            "tag": "ul",
            "data": { "content": "glossary" },
            "content": [
                { "tag": "li", "content": "to change" },
                { "tag": "li", "content": "to be transformed" },
                { "tag": "li", "content": "to be altered" },
                { "tag": "li", "content": "to vary" }
            ]
        });

        let mut defs = Vec::new();
        collect_definitions(&json, &mut defs);
        assert_eq!(
            defs,
            vec!["to change", "to be transformed", "to be altered", "to vary"]
        );
        assert_eq!(
            defs.join("; "),
            "to change; to be transformed; to be altered; to vary"
        );
    }

    #[test]
    fn test_extract_en_sentence_text_strips_footnote() {
        let json: serde_json::Value = serde_json::json!({
            "tag": "div",
            "data": { "content": "example-sentence-b" },
            "content": [
                { "tag": "span", "content": "My e-mail address has been changed." },
                { "tag": "span", "data": { "content": "attribution-footnote" }, "content": "[1]" }
            ]
        });

        let text = extract_en_sentence_text(&json);
        assert_eq!(text, "My e-mail address has been changed.");
    }

    #[test]
    fn test_should_insert_space() {
        assert!(should_insert_space('e', 'u')); // "Note" + "usu"
        assert!(should_insert_space(']', 'S')); // "[3]" + "See"
        assert!(should_insert_space(')', 'a')); // "(n)" + "apple"
        assert!(should_insert_space('.', 'I')); // "inc." + "It"
        assert!(!should_insert_space('る', '变')); // Japanese characters
    }

    #[test]
    fn test_collect_tags() {
        let json: serde_json::Value = serde_json::json!({
            "tag": "div",
            "content": [
                {
                    "tag": "span",
                    "data": { "content": "part-of-speech-info" },
                    "content": "v5r"
                },
                {
                    "tag": "span",
                    "data": { "content": "misc-info" },
                    "content": "uk"
                }
            ]
        });

        let mut tags = Vec::new();
        collect_tags(&json, &mut tags);
        assert_eq!(tags, vec!["v5r", "uk"]);
    }

    #[test]
    fn test_extract_ruby_segments_for_example_sentence() {
        let json: serde_json::Value = serde_json::json!({
            "content": [
                {
                    "tag": "ruby",
                    "content": [
                        "私",
                        { "tag": "rt", "content": "わたし" }
                    ]
                },
                "は、",
                {
                    "tag": "span",
                    "content": [
                        {
                            "tag": "ruby",
                            "content": [
                                "ＣＤ",
                                { "tag": "rt", "content": "シーディー" }
                            ]
                        }
                    ]
                },
                "を得た"
            ]
        });

        let segments = extract_ruby_segments(&json);
        assert_eq!(
            segments,
            vec![
                RubySegment::Ruby {
                    base: "私".to_string(),
                    rt: "わたし".to_string()
                },
                RubySegment::Plain("は".to_string()),
                RubySegment::Plain("、".to_string()),
                RubySegment::Ruby {
                    base: "ＣＤ".to_string(),
                    rt: "シーディー".to_string()
                },
                RubySegment::Plain("を".to_string()),
                RubySegment::Plain("得".to_string()),
                RubySegment::Plain("た".to_string()),
            ]
        );
    }

    #[test]
    fn test_is_cjk_char() {
        assert!(is_cjk_char('あ'));
        assert!(is_cjk_char('ア'));
        assert!(is_cjk_char('漢'));
        assert!(is_cjk_char('、'));
        assert!(!is_cjk_char('a'));
        assert!(!is_cjk_char('1'));
    }

    #[test]
    fn test_calculate_ruby_metrics_produces_tight_gap() {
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
        let font_base = dict_font(38.0);
        let font_rt = dict_font(20.0);
        let galley_base =
            ctx.fonts(|f| f.layout_no_wrap("私".to_string(), font_base, Color32::WHITE));
        let galley_rt =
            ctx.fonts(|f| f.layout_no_wrap("わたし".to_string(), font_rt, Color32::WHITE));

        let (base_y_offset, total_h) = calculate_ruby_metrics(&galley_rt, &galley_base);

        // base_y_offset should tuck the base galley upwards into the ruby descent zone (~14-16px)
        assert!(
            base_y_offset > 10.0 && base_y_offset < 20.0,
            "base_y_offset: {base_y_offset}"
        );
        // total_h should be significantly more compact than the naive sum (rt_h + base_h ≈ 84px)
        assert!(total_h < 72.0, "total_h: {total_h}");

        // Verify visual gap between bottom of ruby glyph and top of base glyph
        let g_rt = &galley_rt.rows[0].glyphs[0];
        let rt_glyph_bottom = g_rt.pos.y + g_rt.uv_rect.offset.y + g_rt.uv_rect.size.y;
        let g_base = &galley_base.rows[0].glyphs[0];
        let base_glyph_top = base_y_offset + g_base.pos.y + g_base.uv_rect.offset.y;
        let gap = base_glyph_top - rt_glyph_bottom;
        assert!(
            (gap - 2.0).abs() < 0.1,
            "Calculated visual gap was {gap} instead of 2.0"
        );
    }

    #[test]
    fn test_header_layout_job_baseline_alignment() {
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
            &TermKey::new("暗い", "くらい"),
            &HeadwordStyle {
                term_size: 48.0,
                reading_size: 34.0,
                term_color: COLOR_HEADWORD,
                reading_color: COLOR_READING,
            },
        );

        let galley = ctx.fonts(|f| f.layout_job(job));
        assert_eq!(galley.rows.len(), 1);
        let baseline_y = galley.rows[0].glyphs[0].pos.y;
        for g in &galley.rows[0].glyphs {
            assert!(
                (g.pos.y - baseline_y).abs() < f32::EPSILON,
                "Glyph '{}' pos.y ({}) did not match headword baseline ({})",
                g.chr,
                g.pos.y,
                baseline_y
            );
        }
    }

    #[test]
    fn test_compact_definition_for_chat_matching_spec() {
        let entry = TermEntry {
            term: "飽きる".into(),
            reading: "あきる".into(),
            definition_tags: None,
            rules: "".into(),
            score: 0.0,
            glossary: vec![GlossaryEntry::Structured(serde_json::json!({
                "type": "structured-content",
                "content": [
                    {
                        "tag": "div",
                        "data": { "content": "sense" },
                        "content": [
                            {
                                "tag": "ul",
                                "data": { "content": "glossary" },
                                "content": [
                                    { "tag": "li", "content": "to get tired of" },
                                    { "tag": "li", "content": "to tire of" },
                                    { "tag": "li", "content": "to lose interest in" },
                                    { "tag": "li", "content": "to be fed up with" }
                                ]
                            }
                        ]
                    },
                    {
                        "tag": "div",
                        "data": { "content": "sense" },
                        "content": [
                            {
                                "tag": "ul",
                                "data": { "content": "glossary" },
                                "content": [
                                    { "tag": "li", "content": "to become sated" },
                                    { "tag": "li", "content": "to become satiated" }
                                ]
                            }
                        ]
                    }
                ]
            }))],
            sequence: 1,
            term_tags: None,
            inflection_reasons: vec![],
            frequency: None,
            pitches: vec![],
            custom_name_id: None,
            custom_tag: None,
        };

        let compacted = compact_definition_for_chat(&entry);
        assert_eq!(
            compacted,
            "to get tired of / to tire of / to lose interest in || to become sated / to become satiated"
        );

        let (msg1, msg2) = format_mined_chat_messages(&MinedChatInput {
            term: entry.term.clone(),
            reading: entry.reading.clone(),
            sentence: "それは、いつまで見ていても飽きることがない。".to_string(),
            definition: compacted.clone(),
        });
        assert_eq!(
            msg1,
            "飽きる(あきる) - それは、いつまで見ていても飽きることがない。"
        );
        assert_eq!(
            msg2,
            "飽きる - to get tired of / to tire of / to lose interest in || to become sated / to become satiated"
        );

        let (kana_msg1, _) = format_mined_chat_messages(&MinedChatInput {
            term: "する".to_string(),
            reading: "する".to_string(),
            sentence: "ゲームをする。".to_string(),
            definition: "to do".to_string(),
        });
        assert_eq!(kana_msg1, "する - ゲームをする。");
    }

    #[test]
    fn test_truncate_chat_message_edge_cases() {
        let short = "飽きる - 短い文";
        assert_eq!(truncate_chat_message(short, 500), short);

        let exactly_500: String = "a".repeat(500);
        assert_eq!(truncate_chat_message(&exactly_500, 500), exactly_500);

        let over_500: String = "a".repeat(505);
        let truncated = truncate_chat_message(&over_500, 500);
        assert_eq!(truncated.chars().count(), 500);
        assert!(truncated.ends_with("..."));
        assert_eq!(truncated, format!("{}...", "a".repeat(497)));
    }

    #[test]
    fn test_render_term_entry_with_clip() {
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

        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let entry = TermEntry {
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
                };
                let action = render_term_entry(
                    ui,
                    &entry,
                    &EntryRenderOptions {
                        index: 0,
                        mine_status: Some(crate::bank::MineStatus::Available),
                        is_mined: false,
                        can_clip: true,
                    },
                );
                assert_eq!(action, EntryAction::None);

                let action_no_clip = render_term_entry(
                    ui,
                    &entry,
                    &EntryRenderOptions {
                        index: 0,
                        mine_status: Some(crate::bank::MineStatus::Available),
                        is_mined: false,
                        can_clip: false,
                    },
                );
                assert_eq!(action_no_clip, EntryAction::None);
            });
        });
    }

    #[test]
    fn test_build_headword_reading_pitch_job_multi_pitch_and_nasal_devoice() {
        use crate::dict::models::PitchPattern;

        let pitches = vec![
            PitchAccent {
                reading: "かがみ".to_string(),
                pattern: PitchPattern::Downstep(3),
                nasal: vec![2],
                devoice: vec![1],
                tags: vec![],
            },
            PitchAccent {
                reading: "かがみ".to_string(),
                pattern: PitchPattern::Downstep(0),
                nasal: vec![],
                devoice: vec![],
                tags: vec![],
            },
        ];

        let (job, spans) = build_headword_reading_pitch_job(
            &TermKey::new("鏡", "かがみ"),
            &pitches,
            &HeadwordStyle {
                term_size: 48.0,
                reading_size: 34.0,
                term_color: COLOR_HEADWORD,
                reading_color: COLOR_READING,
            },
        );

        // First pattern's 2nd mora ('が') is nasalized so dakuten is stripped -> "かかみ",
        // second pattern is not nasalized -> "かがみ".
        assert_eq!(job.text, "鏡【かかみ・かがみ】");
        assert_eq!(spans.len(), 6);

        // Pattern 0: Downstep(3) -> L H H (drop after 3rd mora)
        assert_eq!(spans[0].pattern_idx, 0);
        assert!(!spans[0].high);
        assert!(spans[0].high_next);
        assert!(spans[0].is_devoice);
        assert!(!spans[0].is_nasal);

        assert_eq!(spans[1].pattern_idx, 0);
        assert!(spans[1].high);
        assert!(spans[1].high_next);
        assert!(spans[1].is_nasal);
        assert!(!spans[1].is_devoice);

        assert_eq!(spans[2].pattern_idx, 0);
        assert!(spans[2].high);
        assert!(!spans[2].high_next); // downstep after 3rd mora

        // Pattern 1: Downstep(0) -> L H H (no drop after 3rd mora)
        assert_eq!(spans[3].pattern_idx, 1);
        assert!(!spans[3].high);
        assert!(spans[4].high);
        assert!(spans[5].high);
        assert!(spans[5].high_next);
    }

    #[test]
    fn test_render_headword_and_reading_with_pitches_baseline_and_paint() {
        use crate::dict::models::PitchPattern;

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

        let pitches = vec![
            PitchAccent {
                reading: "きっしゃ".to_string(),
                pattern: PitchPattern::Downstep(1),
                nasal: vec![],
                devoice: vec![1],
                tags: vec![],
            },
            PitchAccent {
                reading: "きっしゃ".to_string(),
                pattern: PitchPattern::Downstep(0),
                nasal: vec![],
                devoice: vec![],
                tags: vec![],
            },
        ];

        let key = TermKey::new("汽車", "きっしゃ");
        let style = HeadwordStyle {
            term_size: 48.0,
            reading_size: 34.0,
            term_color: COLOR_HEADWORD,
            reading_color: COLOR_READING,
        };
        let (job, spans) = build_headword_reading_pitch_job(&key, &pitches, &style);
        let _ = ctx.run(Default::default(), |ctx| {
            let galley = ctx.fonts(|f| f.layout_job(job.clone()));
            assert_eq!(galley.rows.len(), 1);
            let baseline_y = galley.rows[0].glyphs[0].pos.y;
            for g in &galley.rows[0].glyphs {
                assert!(
                    (g.pos.y - baseline_y).abs() < f32::EPSILON,
                    "Glyph '{}' pos.y ({}) did not match headword baseline ({})",
                    g.chr,
                    g.pos.y,
                    baseline_y
                );
            }
            assert_eq!(spans.len(), 6); // 3 morae ("き", "っ", "しゃ") x 2 patterns

            egui::CentralPanel::default().show(ctx, |ui| {
                let resp = render_headword_and_reading(ui, &key, &pitches, &style);
                assert!(resp.rect.width() > 0.0);
            });
        });
    }

    #[test]
    fn test_glossary_node_ir_matches_structured_json_rendering() {
        fn make_ctx() -> egui::Context {
            let ctx = egui::Context::default();
            ctx.set_pixels_per_point(1.25);
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert(
                "noto_sans_jp".to_owned(),
                egui::FontData::from_static(include_bytes!("../../assets/NotoSansJP-Regular.ttf")),
            );
            fonts.families.insert(
                egui::FontFamily::Name("GothicCJK".into()),
                vec!["noto_sans_jp".to_owned()],
            );
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .push("noto_sans_jp".to_owned());
            ctx.set_fonts(fonts);
            ctx
        }

        fn summarize_shapes(shapes: &[egui::epaint::ClippedShape]) -> Vec<String> {
            shapes
                .iter()
                .map(|cs| match &cs.shape {
                    egui::Shape::Text(t) => format!(
                        "T:{:?}:{:.2},{:.2}:{:?}:{:?}:{:?}",
                        t.galley.job.text,
                        t.pos.x,
                        t.pos.y,
                        t.fallback_color,
                        t.override_text_color,
                        cs.clip_rect
                    ),
                    egui::Shape::Rect(r) => format!(
                        "R:{:?}:{:?}:{:?}:{:?}",
                        r.rect, r.fill, r.stroke, cs.clip_rect
                    ),
                    egui::Shape::LineSegment { points, stroke } => {
                        format!("L:{points:?}:{stroke:?}:{:?}", cs.clip_rect)
                    }
                    other => format!("O:{other:?}:{:?}", cs.clip_rect),
                })
                .collect()
        }

        let complex_json: serde_json::Value = serde_json::from_str(
            r#"{
            "type": "structured-content",
            "content": [
                {
                    "tag": "div",
                    "data": { "content": "sense-groups" },
                    "content": [
                        {
                            "tag": "div",
                            "data": { "content": "sense-group" },
                            "content": [
                                {
                                    "tag": "span",
                                    "data": { "content": "part-of-speech-info" },
                                    "content": "v1"
                                },
                                {
                                    "tag": "span",
                                    "data": { "content": "misc-info" },
                                    "content": "uk"
                                },
                                {
                                    "tag": "div",
                                    "data": { "content": "sense" },
                                    "content": [
                                        {
                                            "tag": "ul",
                                            "data": { "content": "glossary" },
                                            "content": [
                                                { "tag": "li", "content": "to eat" },
                                                { "tag": "li", "content": "to live on (e.g. a salary)" }
                                            ]
                                        },
                                        {
                                            "tag": "div",
                                            "data": { "content": "sense-note" },
                                            "content": [
                                                { "tag": "span", "data": { "content": "sense-note-label" }, "content": "Usage" },
                                                { "tag": "span", "data": { "content": "sense-note-content" }, "content": "often polite" }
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
                                                        { "tag": "ruby", "content": ["朝ご飯", { "tag": "rt", "content": "あさごはん" }] },
                                                        "をCD付きで",
                                                        { "tag": "ruby", "content": ["食", { "tag": "rt", "content": "た" }] },
                                                        "べる。"
                                                    ]
                                                },
                                                {
                                                    "tag": "div",
                                                    "data": { "content": "example-sentence-b" },
                                                    "content": [
                                                        { "tag": "span", "content": "To eat breakfast with a CD." },
                                                        { "tag": "span", "data": { "content": "attribution-footnote" }, "content": "[1]" }
                                                    ]
                                                }
                                            ]
                                        },
                                        {
                                            "tag": "div",
                                            "data": { "content": "xref" },
                                            "content": [
                                                {
                                                    "tag": "span",
                                                    "data": { "content": "xref-content" },
                                                    "content": {
                                                        "tag": "a",
                                                        "href": "?query=飲む",
                                                        "content": [
                                                            { "tag": "b", "content": "See" },
                                                            { "tag": "ruby", "content": ["飲", { "tag": "rt", "content": "の" }] },
                                                            "む"
                                                        ]
                                                    }
                                                },
                                                {
                                                    "tag": "span",
                                                    "data": { "content": "xref-glossary" },
                                                    "content": "to drink"
                                                }
                                            ]
                                        }
                                    ]
                                }
                            ]
                        },
                        {
                            "tag": "table",
                            "data": { "content": "forms" },
                            "content": [
                                { "tag": "li", "content": "喰べる" },
                                { "tag": "li", "content": "たべる" }
                            ]
                        }
                    ]
                },
                {
                    "tag": "div",
                    "content": [
                        "⟶",
                        {
                            "tag": "a",
                            "href": "?query=熱い",
                            "content": [{ "tag": "ruby", "content": ["熱", { "tag": "rt", "content": "あつ" }] }, "い"]
                        }
                    ]
                },
                {
                    "tag": "ul",
                    "content": [
                        {
                            "tag": "li",
                            "style": { "listStyleType": "\"★\"" },
                            "content": [{ "tag": "b", "content": "Important" }, "item"]
                        }
                    ]
                },
                { "tag": "br" },
                {
                    "tag": "table",
                    "content": [
                        {
                            "tag": "tr",
                            "content": [
                                { "tag": "td", "content": "<b>Cell 1</b><br><i>italic</i>" },
                                { "tag": "td", "content": [{ "tag": "span", "content": "Cell 2" }] }
                            ]
                        }
                    ]
                },
                {
                    "tag": "div",
                    "data": { "content": "attribution" },
                    "content": "JMdict / Jitendex"
                }
            ]
        }"#,
        )
        .unwrap();

        let parsed = parse_structured_entry(&complex_json);
        assert!(parsed
            .iter()
            .any(|n| matches!(n, GlossaryNode::SenseGroup { .. })));
        assert!(parsed.iter().any(|n| matches!(n, GlossaryNode::Forms(_))));
        assert!(parsed
            .iter()
            .any(|n| matches!(n, GlossaryNode::InlineRubyFlow(_))));
        assert!(parsed.iter().any(|n| matches!(n, GlossaryNode::Table(_))));
        assert!(parsed.iter().any(|n| matches!(n, GlossaryNode::Break)));
        assert!(parsed
            .iter()
            .any(|n| matches!(n, GlossaryNode::Attribution(_))));

        let raw_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 1200.0),
            )),
            ..Default::default()
        };

        let ctx_legacy = make_ctx();
        let out_legacy = ctx_legacy.run(raw_input.clone(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                render_structured_entry_inner(ui, &complex_json, 0);
            });
        });

        let ctx_ir = make_ctx();
        let out_ir = ctx_ir.run(raw_input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                render_structured_entry(ui, &complex_json);
            });
        });

        assert_eq!(
            summarize_shapes(&out_legacy.shapes),
            summarize_shapes(&out_ir.shapes)
        );

        // Also verify entry-level IR cache reuses the exact Rc allocation across frames.
        let entry = TermEntry {
            term: "食べる".into(),
            reading: "たべる".into(),
            definition_tags: None,
            rules: "v1".into(),
            score: 100.0,
            glossary: vec![GlossaryEntry::Structured(complex_json)],
            sequence: 1358280,
            term_tags: None,
            inflection_reasons: vec![],
            frequency: None,
            pitches: vec![],
            custom_name_id: None,
            custom_tag: None,
        };
        let ir_a = cached_entry_glossary_ir(&entry);
        let ir_b = cached_entry_glossary_ir(&entry);
        assert!(std::rc::Rc::ptr_eq(&ir_a, &ir_b));
    }
}
