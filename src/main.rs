mod app;
mod bank;
mod config;
mod devices;
pub mod dict;
pub mod gamescope;
mod ocr;
pub mod pc88;
pub mod pc98;
mod portable;
pub mod ps5;
mod replay;
pub mod screenshot;
#[cfg(test)]
#[path = "../tests/support/software_gl.rs"]
pub(crate) mod software_gl;
mod steam_deck;
mod twitch;
mod ui;
mod video;
mod vtuber;

use anyhow::Result;
use eframe::egui;

#[derive(Clone, Copy, PartialEq, Eq)]
enum LaunchMode {
    Desktop,
    SteamDeck,
}

impl LaunchMode {
    fn from_env() -> Self {
        if std::env::args_os().any(|arg| arg == "--steam-deck") {
            Self::SteamDeck
        } else {
            Self::Desktop
        }
    }

    fn is_steam_deck(self) -> bool {
        matches!(self, Self::SteamDeck)
    }
}

struct AppIcon {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

fn initialize_runtime_environment(mode: LaunchMode) {
    crate::portable::initialize();
    if mode.is_steam_deck() {
        crate::steam_deck::logging::initialize();
    } else {
        tracing_subscriber::fmt::init();
    }
    // Game Mode identifies the viewer by its X11 STEAM_GAME property. Choose
    // Xwayland when available, before the UI or any worker threads are started.
    if mode.is_steam_deck() && std::env::var_os("DISPLAY").is_some() {
        std::env::remove_var("WAYLAND_DISPLAY");
    }
}

fn load_app_icon() -> AppIcon {
    let icon = image::load_from_memory(include_bytes!("../assets/logo.png"))
        .expect("Failed to load application icon")
        .to_rgba8();
    let (width, height) = icon.dimensions();
    AppIcon {
        width,
        height,
        rgba: icon.into_raw(),
    }
}

fn build_native_options(mode: LaunchMode, icon: &AppIcon) -> eframe::NativeOptions {
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([640.0, 480.0])
        .with_min_inner_size([320.0, 240.0])
        .with_icon(egui::IconData {
            rgba: icon.rgba.clone(),
            width: icon.width,
            height: icon.height,
        });
    if mode.is_steam_deck() {
        viewport = viewport
            .with_inner_size([1280.0, 800.0])
            .with_fullscreen(true);
    }
    eframe::NativeOptions {
        viewport,
        persist_window: !mode.is_steam_deck(),
        vsync: mode.is_steam_deck(),
        ..Default::default()
    }
}

fn build_font_definitions() -> egui::FontDefinitions {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "roboto_slab".to_owned(),
        egui::FontData::from_static(include_bytes!("../assets/RobotoSlab-Regular.ttf")).tweak(
            egui::FontTweak {
                scale: 1.05,
                ..Default::default()
            },
        ),
    );
    fonts.font_data.insert(
        "noto_sans_jp".to_owned(),
        egui::FontData::from_static(include_bytes!("../assets/NotoSansJP-Regular.ttf")),
    );
    fonts.font_data.insert(
        "noto_emoji".to_owned(),
        egui::FontData::from_static(include_bytes!("../assets/NotoColorEmoji-Regular.ttf")),
    );
    register_font_families(&mut fonts);
    fonts
}

fn register_font_families(fonts: &mut egui::FontDefinitions) {
    let gothic_cjk = ["noto_sans_jp", "roboto_slab", "noto_emoji"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    fonts
        .families
        .insert(egui::FontFamily::Name("GothicCJK".into()), gothic_cjk);

    let default_fallbacks: Vec<String> = ["roboto_slab", "noto_sans_jp", "noto_emoji"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        if let Some(entries) = fonts.families.get_mut(&family) {
            entries.extend(default_fallbacks.iter().cloned());
        }
    }
}

fn main() -> Result<(), eframe::Error> {
    let mode = LaunchMode::from_env();
    initialize_runtime_environment(mode);
    let icon = load_app_icon();
    let options = build_native_options(mode, &icon);
    let creator = move |cc: &eframe::CreationContext| {
        cc.egui_ctx.set_fonts(build_font_definitions());
        Box::new(app::init_app_state_with_logo(
            cc,
            mode.is_steam_deck(),
            Some((icon.width, icon.height, icon.rgba)),
        )) as Box<dyn eframe::App>
    };
    let res = eframe::run_native("Michadame Viewer", options, Box::new(creator));
    if let Err(ref e) = res {
        tracing::error!("Application error: {e}");
    }
    res
}
