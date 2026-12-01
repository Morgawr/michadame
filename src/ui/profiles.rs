use crate::{app::AppState, config};
use eframe::egui;

struct DedicatedProfileBanner {
    title: &'static str,
    color: egui::Color32,
    save_message: &'static str,
}

const GAMESCOPE_BANNER: DedicatedProfileBanner = DedicatedProfileBanner {
    title: "Gamescope Profile",
    color: egui::Color32::from_rgb(255, 215, 0),
    save_message: "Saved configuration to dedicated Gamescope profile",
};

const PC98_BANNER: DedicatedProfileBanner = DedicatedProfileBanner {
    title: "PC-98 Profile (Dedicated)",
    color: egui::Color32::from_rgb(140, 240, 160),
    save_message: "Saved configuration to dedicated PC-98 profile",
};

const PC88_BANNER: DedicatedProfileBanner = DedicatedProfileBanner {
    title: "PC-88 Profile (Dedicated)",
    color: egui::Color32::from_rgb(140, 240, 160),
    save_message: "Saved configuration to dedicated PC-88 profile",
};

const PS5_BANNER: DedicatedProfileBanner = DedicatedProfileBanner {
    title: "PS5 Remote Play Profile (Dedicated)",
    color: egui::Color32::from_rgb(120, 190, 255),
    save_message: "Saved configuration to dedicated PS5 Remote Play profile",
};

const VIDEO_BANNER: DedicatedProfileBanner = DedicatedProfileBanner {
    title: "Video Profile (Dedicated)",
    color: egui::Color32::from_rgb(100, 200, 255),
    save_message: "Saved configuration to dedicated video profile",
};

fn active_dedicated_profile(state: &AppState) -> Option<&'static DedicatedProfileBanner> {
    let candidates = [
        (
            state.gamescope_hook.as_ref().is_some_and(|g| g.is_active),
            &GAMESCOPE_BANNER,
        ),
        (state.pc98.is_active, &PC98_BANNER),
        (state.pc88.is_active, &PC88_BANNER),
        (state.ps5.is_active, &PS5_BANNER),
        (state.video_player.is_some(), &VIDEO_BANNER),
    ];
    candidates
        .into_iter()
        .find(|(active, _)| *active)
        .map(|(_, banner)| banner)
}

fn draw_muted_label(ui: &mut egui::Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .monospace()
            .size(11.0)
            .color(egui::Color32::from_rgb(150, 150, 150)),
    );
}

fn draw_dedicated_profile_bar(
    ui: &mut egui::Ui,
    state: &mut AppState,
    banner: &DedicatedProfileBanner,
) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        draw_muted_label(ui, "Profile:");
        ui.label(
            egui::RichText::new(banner.title)
                .monospace()
                .size(11.0)
                .strong()
                .color(banner.color),
        );
        if ui.button("Save Config").clicked() {
            config::save_config(state);
            state.info(banner.save_message);
            changed = true;
        }
    });
    changed
}

fn apply_active_profile(ctx: &egui::Context, state: &mut AppState) {
    let profile_to_apply = state.profiles.get(&state.active_profile).cloned();
    let audio_changed = profile_to_apply
        .as_ref()
        .is_some_and(|profile| config::apply_profile_to_state(state, profile));
    config::save_config(state);
    if audio_changed && state.hardware.active_audio_stream.is_some() {
        state.restart_audio_stream(ctx);
    }
}

fn draw_profile_selector(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let pre_selected = state.active_profile.clone();
    let mut combo_changed = false;
    egui::ComboBox::from_id_source("profile_selector")
        .selected_text(&state.active_profile)
        .show_ui(ui, |ui| {
            for key in state.profiles.keys() {
                combo_changed |= ui
                    .selectable_value(&mut state.active_profile, key.clone(), key)
                    .changed();
            }
        });

    if !combo_changed || pre_selected == state.active_profile {
        return false;
    }

    let outgoing_profile = config::build_profile_from_state(state);
    state.profiles.insert(pre_selected, outgoing_profile);
    apply_active_profile(ui.ctx(), state);
    state.info(format!("Switched to profile: {}", state.active_profile));
    true
}

fn draw_save_profile_button(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    if !ui.button("Save Config").clicked() {
        return false;
    }
    config::save_config(state);
    state.info(format!(
        "Saved configuration to profile: {}",
        state.active_profile
    ));
    true
}

fn draw_add_profile_controls(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    draw_muted_label(ui, "New:");
    ui.add(
        egui::TextEdit::singleline(&mut state.new_profile_name)
            .hint_text("Profile name")
            .desired_width(90.0),
    );
    let trimmed = state.new_profile_name.trim();
    let can_add = !trimmed.is_empty() && !state.profiles.contains_key(trimmed);
    if !ui.add_enabled(can_add, egui::Button::new("Add")).clicked() {
        return false;
    }

    let new_profile_name = state.new_profile_name.trim().to_string();
    let current_profile_data = config::build_profile_from_state(state);
    state
        .profiles
        .insert(state.active_profile.clone(), current_profile_data.clone());
    state
        .profiles
        .insert(new_profile_name.clone(), current_profile_data);
    state.active_profile = new_profile_name;
    state.new_profile_name.clear();

    config::save_config(state);
    state.info(format!(
        "Created and switched to profile: {}",
        state.active_profile
    ));
    true
}

fn draw_delete_profile_button(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    let delete_btn = egui::Button::new(
        egui::RichText::new("Delete").color(egui::Color32::from_rgb(255, 204, 204)),
    )
    .fill(egui::Color32::from_rgb(90, 24, 24))
    .stroke(egui::Stroke::new(
        1.0_f32,
        egui::Color32::from_rgb(122, 40, 40),
    ));
    if !ui
        .add_enabled(state.profiles.len() > 1, delete_btn)
        .clicked()
    {
        return false;
    }

    state.profiles.remove(&state.active_profile);
    state.active_profile = if state.profiles.contains_key("Default") {
        "Default".to_string()
    } else {
        state.profiles.keys().next().unwrap().clone()
    };
    apply_active_profile(ui.ctx(), state);
    state.info(format!(
        "Deleted profile. Switched to: {}",
        state.active_profile
    ));
    true
}

pub fn draw_profile_management(ui: &mut egui::Ui, state: &mut AppState) -> bool {
    if let Some(banner) = active_dedicated_profile(state) {
        return draw_dedicated_profile_bar(ui, state, banner);
    }
    let mut changed = false;
    ui.horizontal(|ui| {
        draw_muted_label(ui, "Profile:");
        changed |= draw_profile_selector(ui, state);
        changed |= draw_save_profile_button(ui, state);
        changed |= draw_add_profile_controls(ui, state);
        changed |= draw_delete_profile_button(ui, state);
    });
    changed
}
