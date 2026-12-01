//! Single-line text input with a dropdown of fuzzy-matched tag suggestions.
//!
//! The dropdown is shown while the field has keyboard focus. Up/Down highlight a
//! suggestion, Enter/Tab accept it, clicking picks one, and Escape cancels.

use crate::bank::tags;
use eframe::egui;

const MAX_SUGGESTIONS: usize = 8;

/// Visual and focus configuration for a [`tag_input`] field.
#[derive(Debug, Clone, Copy)]
pub struct TagInputConfig {
    pub id: egui::Id,
    pub hint: &'static str,
    pub width: f32,
    pub request_focus: bool,
}

pub struct TagInputOutput {
    /// Editing finished: Enter was pressed, a suggestion was picked or focus moved away.
    pub committed: bool,
    /// Editing was abandoned with Escape (not reported as `committed`).
    pub cancelled: bool,
}

struct SuggestionNav {
    selected: Option<usize>,
    picked: Option<String>,
}

fn consume_suggestion_keys(
    input: &mut egui::InputState,
    shown: &[String],
    selected: &mut Option<usize>,
) -> Option<String> {
    if shown.is_empty() {
        return None;
    }
    if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) {
        *selected = Some(selected.map_or(0, |s| (s + 1).min(shown.len() - 1)));
    }
    if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) {
        *selected = selected.and_then(|s| s.checked_sub(1));
    }
    let idx = (*selected)?;
    input
        .consume_key(egui::Modifiers::NONE, egui::Key::Enter)
        .then(|| shown[idx].clone())
}

fn handle_keyboard_navigation(
    ui: &mut egui::Ui,
    text: &str,
    known: &[String],
    mut selected: Option<usize>,
) -> SuggestionNav {
    let shown = tags::suggest(text, known, MAX_SUGGESTIONS);
    if selected.is_some_and(|s| s >= shown.len()) {
        selected = None;
    }
    let picked = ui.input_mut(|i| consume_suggestion_keys(i, &shown, &mut selected));
    SuggestionNav { selected, picked }
}

fn draw_suggestions_popup(
    ui: &egui::Ui,
    anchor: &egui::Response,
    suggestions: &[String],
    selected: Option<usize>,
) -> Option<String> {
    if suggestions.is_empty() {
        return None;
    }
    let mut picked = None;
    egui::Area::new(anchor.id.with("suggestions"))
        .order(egui::Order::Foreground)
        .fixed_pos(anchor.rect.left_bottom() + egui::vec2(0.0, 2.0))
        .show(ui.ctx(), |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.set_min_width(anchor.rect.width() - 12.0);
                for (i, suggestion) in suggestions.iter().enumerate() {
                    let r = ui.add(egui::SelectableLabel::new(
                        selected == Some(i),
                        suggestion.as_str(),
                    ));
                    // Pick on press: the text field loses focus at that moment.
                    if r.is_pointer_button_down_on() || r.clicked() {
                        picked = Some(suggestion.clone());
                    }
                }
            });
        });
    picked
}

struct FocusKeys {
    lost_focus: bool,
    cancelled: bool,
    tab: bool,
}

fn read_focus_keys(ui: &egui::Ui, response: &egui::Response) -> FocusKeys {
    let lost_focus = response.lost_focus();
    let (escape, tab) = ui.input(|i| {
        (
            i.key_pressed(egui::Key::Escape),
            i.key_pressed(egui::Key::Tab),
        )
    });
    FocusKeys {
        lost_focus,
        cancelled: lost_focus && escape,
        tab,
    }
}

impl SuggestionNav {
    fn resolve_dropdown(
        &mut self,
        ui: &egui::Ui,
        response: &egui::Response,
        suggestions: &[String],
        keys: &FocusKeys,
    ) {
        // Tab moves focus before widgets run, so accept the highlighted suggestion here.
        if self.picked.is_none() && keys.lost_focus && keys.tab {
            self.picked = self.selected.and_then(|idx| suggestions.get(idx).cloned());
        }
        // Show the dropdown while focused, and also on the frame focus is lost: pressing on a
        // suggestion takes focus away from the text field, and the pick must still register.
        if (response.has_focus() || (keys.lost_focus && !keys.cancelled)) && self.picked.is_none() {
            if response.changed() {
                self.selected = None;
            }
            self.picked = draw_suggestions_popup(ui, response, suggestions, self.selected);
        }
    }

    fn finish_frame(
        mut self,
        ui: &mut egui::Ui,
        text: &mut String,
        response: &egui::Response,
        keys: &FocusKeys,
    ) -> TagInputOutput {
        if let Some(p) = &self.picked {
            *text = p.clone();
            ui.memory_mut(|m| m.surrender_focus(response.id));
            self.selected = None;
        }
        if !response.has_focus() {
            self.selected = None;
        }
        ui.data_mut(|d| d.insert_temp(response.id.with("selected"), self.selected));
        TagInputOutput {
            committed: self.picked.is_some() || (keys.lost_focus && !keys.cancelled),
            cancelled: keys.cancelled,
        }
    }
}

fn load_or_navigate_suggestions(
    ui: &mut egui::Ui,
    id: egui::Id,
    text: &str,
    known: &[String],
) -> SuggestionNav {
    let had_focus = ui.memory(|m| m.has_focus(id));
    let stored_selected: Option<usize> =
        ui.data(|d| d.get_temp(id.with("selected"))).unwrap_or(None);
    if had_focus {
        handle_keyboard_navigation(ui, text, known, stored_selected)
    } else {
        SuggestionNav {
            selected: stored_selected,
            picked: None,
        }
    }
}

/// Draws the input. `known` is the list of existing tags, most recently used first.
pub fn tag_input(
    ui: &mut egui::Ui,
    text: &mut String,
    known: &[String],
    config: TagInputConfig,
) -> TagInputOutput {
    let id = ui.make_persistent_id(config.id);
    let had_focus = ui.memory(|m| m.has_focus(id));

    // Keyboard navigation of the suggestions shown last frame. This must run before the
    // TextEdit so it doesn't also act on these keys.
    let mut nav = load_or_navigate_suggestions(ui, id, text, known);

    let response = egui::TextEdit::singleline(text)
        .id(id)
        .hint_text(config.hint)
        .desired_width(config.width)
        .show(ui)
        .response;
    if config.request_focus && !had_focus {
        response.request_focus();
    }

    let keys = read_focus_keys(ui, &response);
    let needs_suggestions = nav.picked.is_none()
        && (response.has_focus() || (keys.lost_focus && (keys.tab || !keys.cancelled)));
    let suggestions = if needs_suggestions {
        tags::suggest(text, known, MAX_SUGGESTIONS)
    } else {
        Vec::new()
    };
    nav.resolve_dropdown(ui, &response, &suggestions, &keys);
    nav.finish_frame(ui, text, &response, &keys)
}
