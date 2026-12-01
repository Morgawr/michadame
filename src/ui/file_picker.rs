//! File selection inside the existing Deck viewport, including in Game Mode.
use eframe::egui;
use std::path::{Path, PathBuf};

/// Selection mode for [`FilePicker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilePickerMode {
    /// Pick a file, optionally filtered by a case-insensitive extension (without leading dot).
    File { extension: Option<&'static str> },
    /// Pick a directory.
    Folder,
}

/// Configuration for creating a [`FilePicker`].
#[derive(Debug, Clone)]
pub struct FilePickerConfig {
    pub title: String,
    pub initial: PathBuf,
    pub mode: FilePickerMode,
}

enum PickerAction {
    None,
    Navigate(PathBuf),
    Select(PathBuf),
}

pub struct FilePicker {
    title: String,
    directory: PathBuf,
    path_text: String,
    mode: FilePickerMode,
    entries: Vec<(PathBuf, bool)>,
    select: Option<Box<dyn FnOnce(PathBuf) + Send>>,
}

fn resolve_initial_directory(initial: &Path) -> PathBuf {
    if initial.is_dir() {
        initial.to_path_buf()
    } else if initial.is_file() {
        initial.parent().unwrap_or(Path::new("/")).to_path_buf()
    } else {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/"))
    }
}

fn entry_matches_mode(path: &Path, is_dir: bool, mode: FilePickerMode) -> bool {
    if is_dir {
        return true;
    }
    match mode {
        FilePickerMode::Folder => false,
        FilePickerMode::File { extension } => extension.is_none_or(|ext| {
            path.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case(ext))
        }),
    }
}

impl FilePicker {
    pub fn new(config: FilePickerConfig, select: impl FnOnce(PathBuf) + Send + 'static) -> Self {
        let directory = resolve_initial_directory(&config.initial);
        let mut picker = Self {
            title: config.title,
            path_text: directory.to_string_lossy().into_owned(),
            directory,
            mode: config.mode,
            entries: Vec::new(),
            select: Some(Box::new(select)),
        };
        picker.refresh();
        picker
    }

    fn refresh(&mut self) {
        let mode = self.mode;
        self.entries = std::fs::read_dir(&self.directory)
            .map(|entries| {
                entries
                    .flatten()
                    .filter_map(|entry| {
                        let path = entry.path();
                        let directory = path.is_dir();
                        entry_matches_mode(&path, directory, mode).then_some((path, directory))
                    })
                    .collect()
            })
            .unwrap_or_default();
        self.entries.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| a.0.file_name().cmp(&b.0.file_name()))
        });
    }

    fn navigate(&mut self, path: PathBuf) {
        if path.is_dir() {
            self.directory = path;
            self.path_text = self.directory.to_string_lossy().into_owned();
            self.refresh();
        }
    }

    fn draw_nav_bar(&mut self, ui: &mut egui::Ui) -> Option<PathBuf> {
        let mut next_directory = None;
        let shortcuts = [
            ("Home", std::env::var_os("HOME").map(PathBuf::from)),
            ("SD cards", Some(PathBuf::from("/run/media"))),
            ("/", Some(PathBuf::from("/"))),
        ];
        ui.horizontal_wrapped(|ui| {
            if ui.button("Up").clicked() {
                next_directory = self.directory.parent().map(Path::to_path_buf);
            }
            for (name, path) in shortcuts
                .into_iter()
                .filter_map(|(n, p)| p.filter(|d| d.is_dir()).map(|d| (n, d)))
            {
                if ui.button(name).clicked() {
                    next_directory = Some(path);
                }
            }
            if ui.button("Refresh").clicked() {
                self.refresh();
            }
        });
        next_directory
    }

    fn draw_path_controls(&mut self, ui: &mut egui::Ui) -> PickerAction {
        let mut action = PickerAction::None;
        let edit = ui.add_sized(
            [ui.available_width(), 40.0],
            egui::TextEdit::singleline(&mut self.path_text),
        );
        if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            let path = PathBuf::from(self.path_text.trim());
            if path.is_dir() {
                action = PickerAction::Navigate(path);
            } else if self.mode != FilePickerMode::Folder && path.is_file() {
                action = PickerAction::Select(path);
            }
        }
        if self.mode == FilePickerMode::Folder && ui.button("Select this folder").clicked() {
            action = PickerAction::Select(self.directory.clone());
        }
        action
    }

    fn draw_entries_list(&self, ui: &mut egui::Ui) -> PickerAction {
        let mut action = PickerAction::None;
        egui::ScrollArea::vertical()
            .id_source("deck_picker_files")
            .auto_shrink([false, false])
            .max_height((ui.available_height() - 12.0).max(80.0))
            .show(ui, |ui| {
                for (path, directory) in &self.entries {
                    let prefix = if *directory { "▸ " } else { "" };
                    let name = path.file_name().unwrap_or_default().to_string_lossy();
                    let label = format!("{prefix}{name}");
                    if ui
                        .add_sized([ui.available_width(), 40.0], egui::Button::new(label))
                        .clicked()
                    {
                        action = if *directory {
                            PickerAction::Navigate(path.clone())
                        } else {
                            PickerAction::Select(path.clone())
                        };
                    }
                }
            });
        action
    }

    fn draw_contents(&mut self, ui: &mut egui::Ui) -> PickerAction {
        let nav_action = self
            .draw_nav_bar(ui)
            .map_or(PickerAction::None, PickerAction::Navigate);
        let path_action = self.draw_path_controls(ui);
        ui.separator();
        let list_action = self.draw_entries_list(ui);
        for candidate in [list_action, path_action, nav_action] {
            if !matches!(candidate, PickerAction::None) {
                return candidate;
            }
        }
        PickerAction::None
    }

    /// Returns true when selected or cancelled. Does not open a native window.
    pub fn show(&mut self, ctx: &egui::Context) -> bool {
        let mut open = true;
        let size =
            (ctx.screen_rect().size() - egui::vec2(32.0, 48.0)).max(egui::vec2(240.0, 200.0));
        let action = egui::Window::new(&self.title)
            .id(egui::Id::new("deck_file_picker"))
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .fixed_size(size)
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| self.draw_contents(ui))
            .and_then(|resp| resp.inner)
            .unwrap_or(PickerAction::None);

        match action {
            PickerAction::Navigate(directory) => self.navigate(directory),
            PickerAction::Select(path) => {
                if let Some(select) = self.select.take() {
                    select(path);
                }
                return true;
            }
            PickerAction::None => {}
        }
        !open
    }
}
