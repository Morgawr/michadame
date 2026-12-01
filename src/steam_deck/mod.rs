//! Opt-in Steam Deck state. Desktop startup never constructs this state.
use crate::{app::AppState, config};
use eframe::egui;
use std::collections::HashSet;
pub mod capture;
pub mod gamepad;
pub mod launch;
pub mod logging;
#[cfg(test)]
mod tests;

pub const UI_ZOOM: f32 = 0.5;

pub fn frame_interval(running: bool) -> std::time::Duration {
    std::time::Duration::from_nanos(1_000_000_000 / if running { 60 } else { 30 })
}

/// Keep the dictionary's physical size independent of the compact setup UI.
pub fn dictionary_scale(ctx: &egui::Context) -> f32 {
    0.2 / ctx.zoom_factor()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tab {
    Bank,
    #[default]
    Game,
    Settings,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Source {
    #[default]
    Steam,
    Pc88,
    Pc98,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Settings {
    #[default]
    Primary,
    Setup,
    Shaders,
    Geometry,
    Effects,
    Replay,
    Audio,
    Ocr,
    RetroPc,
    Controls,
}

impl Settings {
    /// The on-screen tabs and rear-button navigation share this order.
    pub const TABS: [(Self, &'static str); 10] = [
        (Self::Primary, "Primary"),
        (Self::Setup, "Setup & presets"),
        (Self::Shaders, "Shaders"),
        (Self::Geometry, "Geometry & bezel"),
        (Self::Effects, "Special FX"),
        (Self::Replay, "Replay"),
        (Self::Audio, "Game audio"),
        (Self::Ocr, "OCR & dictionary"),
        (Self::RetroPc, "PC-88 / PC-98"),
        (Self::Controls, "Controls"),
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TabDirection {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeckShortcut {
    StepTab(TabDirection),
    ToggleCursor,
    ToggleWhiteboard,
}

#[derive(Default)]
pub struct SteamDeckState {
    pub tab: Tab,
    pub settings: Settings,
    pub source: Source,
    pub pinned_dictionary: bool,
    pub reserved_keys: HashSet<egui::Key>,
    pub session: Option<std::path::PathBuf>,
    pub viewer_lease: Option<std::fs::File>,
    pub file_picker: Option<crate::ui::file_picker::FilePicker>,
    pub pitch_picker: Option<crossbeam_channel::Receiver<std::path::PathBuf>>,
    pub preset_picker: Option<crossbeam_channel::Receiver<std::path::PathBuf>>,
    pub selected_preset: String,
    pub preset_name: String,
    pub capture_target: Option<String>,
    pub game_display: Option<String>,
    pub launch_started: Option<std::time::Instant>,
    pub forwarded_keys: HashSet<egui::Key>,
    pub forwarded_modifiers_mask: u8,
    pub mouse_buttons: [bool; 3],
    pub ui_touch: bool,
    pub gamepad: Option<gamepad::Gamepad>,
    pub gamepad_error: Option<String>,
    pub last_launch_poll: Option<std::time::Instant>,
    pub original_appid: Option<u32>,
    pub game_appid: Option<u32>,
    pub focus_display: Option<String>,
    pub focus_handoff_pending: bool,
    pub menu_focus_override: u32,
    pub focus_worker: Option<launch::DeckFocusWorker>,
    pub capture_scan: Option<crossbeam_channel::Receiver<Option<String>>>,
    pub video_capture: Option<capture::Capture>,
    pub capture_error: Option<String>,
    pub capture_failures: u32,
    pub last_frame_stats_log: Option<std::time::Instant>,
}

impl SteamDeckState {
    fn step_settings_tab(&mut self, dir: TabDirection) {
        let current = Settings::TABS
            .iter()
            .position(|(tab, _)| *tab == self.settings)
            .expect("Every settings section has a tab");
        let next = match dir {
            TabDirection::Right => Some(current + 1),
            TabDirection::Left => current.checked_sub(1),
        };
        if let Some((tab, _)) = next.and_then(|index| Settings::TABS.get(index)) {
            self.settings = *tab;
        } else if dir == TabDirection::Left {
            self.tab = Tab::Game;
        }
    }

    fn step_tab(&mut self, dir: TabDirection) {
        match (self.tab, dir) {
            (Tab::Bank, TabDirection::Right) => self.tab = Tab::Game,
            (Tab::Game, TabDirection::Left) => self.tab = Tab::Bank,
            (Tab::Game, TabDirection::Right) => {
                self.tab = Tab::Settings;
                self.settings = Settings::Primary;
            }
            (Tab::Settings, dir) => self.step_settings_tab(dir),
            _ => {}
        }
    }
}

pub fn configure(state: &mut AppState, ctx: &egui::Context) {
    enforce_restrictions(state);
    state.ui.is_fullscreen = true;
    state.ui.control_window_open = false;
    ctx.set_zoom_factor(UI_ZOOM);
    let mut style = (*ctx.style()).clone();
    style.spacing.interact_size.y = 40.0;
    style.spacing.button_padding = egui::vec2(12.0, 10.0);
    style.spacing.item_spacing = egui::vec2(10.0, 10.0);
    style.spacing.scroll.bar_width = 14.0;
    style.spacing.scroll.floating = false;
    style.interaction.tooltip_delay = f32::INFINITY;
    ctx.set_style(style);
    config::apply_profile_to_state(state, &state.gamescope_profile.clone());
}

pub fn enforce_restrictions(state: &mut AppState) {
    state.ui.show_first_run_dialog = false;
    state.ui.reset_usb_on_startup = false;
    state.ui.studio_window_open = false;
    state.mic.config.enabled = false;
    state.mic.config.voice_changer.enabled = false;
    state.webcam.config.enabled = false;
    state.twitch.apply_config(Default::default());
    state.twitch.config.chat_overlay_enabled = false;
    state.twitch.config.niconico_enabled = false;
    state.twitch.config.alerts_enabled = false;
}

pub fn change_source(state: &mut AppState, source: Source) {
    if state.steam_deck.as_ref().unwrap().source == source {
        return;
    }
    config::save_config(state);
    state.steam_deck.as_mut().unwrap().source = source;
    match source {
        Source::Pc88 => state.retro_pc_system = crate::pc88::RetroPcSystem::Pc88,
        Source::Pc98 => state.retro_pc_system = crate::pc88::RetroPcSystem::Pc98,
        Source::Steam => {}
    }
    let profile = match source {
        Source::Steam => &state.gamescope_profile,
        Source::Pc88 => &state.pc88_profile,
        Source::Pc98 => &state.pc98_profile,
    }
    .clone();
    config::apply_profile_to_state(state, &profile);
}

fn classify_shortcut(
    key: egui::Key,
    modifiers: egui::Modifiers,
    typing: bool,
) -> Option<DeckShortcut> {
    if modifiers.ctrl && modifiers.shift && !modifiers.alt {
        return match key {
            egui::Key::ArrowLeft => Some(DeckShortcut::StepTab(TabDirection::Left)),
            egui::Key::ArrowRight => Some(DeckShortcut::StepTab(TabDirection::Right)),
            _ => None,
        };
    }
    if key == egui::Key::H && modifiers.is_none() && !typing {
        return Some(DeckShortcut::ToggleWhiteboard);
    }
    if key == egui::Key::Space && modifiers.ctrl && modifiers.alt && !modifiers.shift {
        return Some(DeckShortcut::ToggleCursor);
    }
    None
}

fn process_shortcut_event(
    event: &egui::Event,
    typing: bool,
    reserved: &mut HashSet<egui::Key>,
    actions: &mut Vec<DeckShortcut>,
) -> bool {
    let egui::Event::Key {
        key,
        pressed,
        repeat,
        modifiers,
        ..
    } = event
    else {
        return true;
    };
    let action = classify_shortcut(*key, *modifiers, typing);
    match (*pressed, action) {
        (true, Some(action)) => {
            reserved.insert(*key);
            if !repeat {
                actions.push(action);
            }
            false
        }
        (true, None) => true,
        (false, _) if reserved.remove(key) => false,
        (false, action) => action.is_none(),
    }
}

fn clear_widget_focus(ctx: &egui::Context) {
    ctx.memory_mut(|m| {
        if let Some(id) = m.focused() {
            m.surrender_focus(id);
        }
    });
}

fn execute_shortcut(state: &mut AppState, ctx: &egui::Context, action: DeckShortcut) {
    match action {
        DeckShortcut::StepTab(dir) => {
            let deck = state.steam_deck.as_mut().unwrap();
            deck.step_tab(dir);
            state.dict.popup = None;
            deck.pinned_dictionary = false;
            state.ui.reset_cursor_state_cache();
            state.ui.set_cursor_grab(ctx, egui::CursorGrab::None);
            clear_widget_focus(ctx);
        }
        DeckShortcut::ToggleCursor => toggle_cursor(state, ctx),
        DeckShortcut::ToggleWhiteboard => {
            state.steam_deck.as_mut().unwrap().tab = Tab::Game;
            state.whiteboard.toggle();
        }
    }
}

/// Consume only Deck actions, including their releases, before any game/UI sees them.
/// Ordinary keyboard/gamepad mappings never become desktop application shortcuts.
pub fn shortcuts(state: &mut AppState, ctx: &egui::Context) {
    let mut actions = Vec::new();
    let typing = ctx.wants_keyboard_input();
    let deck = state.steam_deck.as_mut().unwrap();
    ctx.input_mut(|input| {
        if !input.focused {
            deck.reserved_keys.clear();
        }
        input.events.retain(|event| {
            process_shortcut_event(event, typing, &mut deck.reserved_keys, &mut actions)
        });
    });
    for action in actions {
        execute_shortcut(state, ctx, action);
    }
}

pub fn toggle_cursor(state: &mut AppState, ctx: &egui::Context) {
    if let Some(hook) = &mut state.gamescope_hook {
        hook.toggle_passthrough();
    } else if state.pc88.is_active {
        state.pc88.toggle_passthrough();
    } else if state.pc98.is_active {
        state.pc98.toggle_passthrough();
    }
    if crate::ocr::overlay::is_input_passthrough_active(state) {
        state.ocr.is_box_hovered = false;
        state.dict.popup = None;
        if let Some(deck) = &mut state.steam_deck {
            deck.pinned_dictionary = false;
        }
        if let Some(renderer) = &state.crt_renderer {
            renderer.lock().unwrap().popup_primitives.clear();
        }
    }
    state.ui.reset_cursor_state_cache();
    state.ui.set_cursor_grab(ctx, egui::CursorGrab::None);
    ctx.memory_mut(|m| {
        m.stop_text_input();
        if let Some(id) = m.focused() {
            m.surrender_focus(id);
        }
    });
}

const MOD_BIT_CTRL: u8 = 1 << 0;
const MOD_BIT_SHIFT: u8 = 1 << 1;
const MOD_BIT_ALT: u8 = 1 << 2;
const MOD_BIT_LOGO: u8 = 1 << 3;

const EIS_MODIFIER_KEYS: [(u8, u32); 4] = [
    (MOD_BIT_CTRL, 29),
    (MOD_BIT_SHIFT, 42),
    (MOD_BIT_ALT, 56),
    (MOD_BIT_LOGO, 125),
];

const GAMESCOPE_MOUSE_BUTTONS: [(u32, egui::PointerButton); 3] = [
    (
        crate::gamescope::input::BTN_LEFT,
        egui::PointerButton::Primary,
    ),
    (
        crate::gamescope::input::BTN_RIGHT,
        egui::PointerButton::Secondary,
    ),
    (
        crate::gamescope::input::BTN_MIDDLE,
        egui::PointerButton::Middle,
    ),
];

fn modifiers_to_eis_mask(modifiers: egui::Modifiers) -> u8 {
    let flags = [
        (modifiers.ctrl, MOD_BIT_CTRL),
        (modifiers.shift, MOD_BIT_SHIFT),
        (modifiers.alt, MOD_BIT_ALT),
        (modifiers.mac_cmd, MOD_BIT_LOGO),
    ];
    flags
        .into_iter()
        .filter(|&(active, _)| active)
        .fold(0u8, |mask, (_, bit)| mask | bit)
}

pub(crate) fn sync_forwarded_modifiers(
    client: &mut crate::gamescope::input::GamescopeInputClient,
    current_mask: &mut u8,
    target_mask: u8,
) {
    let diff = *current_mask ^ target_mask;
    if diff == 0 {
        return;
    }
    for (bit, code) in EIS_MODIFIER_KEYS {
        if (diff & bit) != 0 {
            client.send_key(code, (target_mask & bit) != 0);
        }
    }
    *current_mask = target_mask;
}

pub(crate) fn release_forwarded_modifiers(
    client: &mut crate::gamescope::input::GamescopeInputClient,
    current_mask: &mut u8,
) {
    sync_forwarded_modifiers(client, current_mask, 0);
}

struct PointerContext {
    focused: bool,
    typing: bool,
    whiteboard_open: bool,
    mouse_enabled: bool,
    relative: bool,
    pos: Option<egui::Pos2>,
    video: egui::Rect,
}

struct InputFrame {
    events: Vec<egui::Event>,
    ptr: PointerContext,
}

struct KeyForwardEvent {
    key: egui::Key,
    physical_key: Option<egui::Key>,
    pressed: bool,
    modifiers: egui::Modifiers,
}

impl KeyForwardEvent {
    fn from_event(event: &egui::Event) -> Option<Self> {
        match event {
            egui::Event::Key {
                key,
                physical_key,
                pressed,
                modifiers,
                ..
            } => Some(Self {
                key: *key,
                physical_key: *physical_key,
                pressed: *pressed,
                modifiers: *modifiers,
            }),
            _ => None,
        }
    }
}

struct RetroInputConfig {
    numpad_arrow_keys: bool,
    mouse_sensitivity: f32,
}

fn is_passthrough_hooked(state: &AppState) -> bool {
    state
        .gamescope_hook
        .as_ref()
        .map(|h| h.passthrough_enabled)
        .unwrap_or(if state.pc88.is_active {
            state.pc88.passthrough_enabled
        } else {
            state.pc98.passthrough_enabled
        })
}

fn pointer_over_ocr_box(state: &AppState, pos: egui::Pos2, video: egui::Rect) -> bool {
    state.ocr.boxes.iter().any(|b| {
        egui::Rect::from_center_size(
            video.min + egui::vec2(b.center_x * video.width(), b.center_y * video.height()),
            egui::vec2(b.width * video.width(), b.height * video.height()),
        )
        .contains(pos)
    })
}

fn pointer_over_ui(
    state: &AppState,
    pos: Option<egui::Pos2>,
    video: egui::Rect,
    hooked: bool,
) -> bool {
    let in_game = state.steam_deck.as_ref().unwrap().tab == Tab::Game;
    let on_ocr = !hooked && pos.is_some_and(|p| pointer_over_ocr_box(state, p, video));
    let in_popup = !hooked
        && pos.is_some_and(|p| {
            state
                .dict
                .popup
                .as_ref()
                .is_some_and(|popup| popup.contains_pointer(p))
        });
    !in_game || state.whiteboard.open || in_popup || on_ocr || state.ui.show_quit_dialog
}

fn is_touch_input(ctx: &egui::Context) -> bool {
    ctx.input(|i| {
        i.any_touches()
            || i.events
                .iter()
                .any(|e| matches!(e, egui::Event::Touch { .. }))
    })
}

fn update_cursor_grab(
    state: &mut AppState,
    ctx: &egui::Context,
    ptr: &PointerContext,
    touch: bool,
) {
    let lock_cursor = ptr.mouse_enabled
        && !touch
        && (ptr.relative || state.pc88.is_active || state.pc98.is_active);
    let desired_grab = if lock_cursor {
        // Deck mode uses Xwayland, where Winit cannot lock the cursor. A
        // confined grab still supplies raw relative motion for hooked games.
        egui::CursorGrab::Confined
    } else {
        egui::CursorGrab::None
    };
    state.ui.set_cursor_grab(ctx, desired_grab);
}

fn compute_pointer_context(
    state: &mut AppState,
    ctx: &egui::Context,
    video: egui::Rect,
) -> PointerContext {
    let focused = ctx.input(|i| i.focused);
    let typing = ctx.wants_keyboard_input();
    let pos = ctx.input(|i| i.pointer.latest_pos());
    let hooked = is_passthrough_hooked(state);
    let pointer_ui = pointer_over_ui(state, pos, video, hooked);
    let has_popup = state.dict.popup.is_some();
    let deck = state.steam_deck.as_mut().unwrap();
    if ctx.input(|i| i.pointer.any_pressed()) {
        deck.ui_touch = !hooked || pointer_ui || has_popup;
    }
    let mouse_enabled = focused && !pointer_ui && !deck.ui_touch && hooked;
    let touch = is_touch_input(ctx);
    let relative = !touch
        && state
            .gamescope_hook
            .as_ref()
            .is_some_and(|h| h.is_cursor_hidden());
    let ptr = PointerContext {
        focused,
        typing,
        whiteboard_open: state.whiteboard.open,
        mouse_enabled,
        relative,
        pos,
        video,
    };
    update_cursor_grab(state, ctx, &ptr, touch);
    ptr
}

fn should_forward_key(
    ptr: &PointerContext,
    forwarded: &HashSet<egui::Key>,
    event: &KeyForwardEvent,
) -> bool {
    if event.pressed && (!ptr.focused || ptr.typing) {
        return false;
    }
    if !event.pressed && !forwarded.contains(&event.key) {
        return false;
    }
    !(ptr.whiteboard_open
        && event.modifiers.ctrl
        && matches!(event.key, egui::Key::Z | egui::Key::Y))
}

fn release_gamescope_keys(
    client: &mut crate::gamescope::input::GamescopeInputClient,
    deck: &mut SteamDeckState,
) {
    for code in deck
        .forwarded_keys
        .drain()
        .filter_map(crate::gamescope::input::egui_key_to_evdev)
    {
        client.send_key(code, false);
    }
    release_forwarded_modifiers(client, &mut deck.forwarded_modifiers_mask);
}

fn forward_single_gamescope_key(
    client: &mut crate::gamescope::input::GamescopeInputClient,
    deck: &mut SteamDeckState,
    ptr: &PointerContext,
    event: &KeyForwardEvent,
) {
    if !should_forward_key(ptr, &deck.forwarded_keys, event) {
        return;
    }
    let Some(code) = crate::gamescope::input::egui_key_to_evdev(event.key) else {
        return;
    };
    sync_forwarded_modifiers(
        client,
        &mut deck.forwarded_modifiers_mask,
        modifiers_to_eis_mask(event.modifiers),
    );
    client.send_key(code, event.pressed);
    if event.pressed {
        deck.forwarded_keys.insert(event.key);
    } else {
        deck.forwarded_keys.remove(&event.key);
    }
}

fn forward_gamescope_keys(
    client: &mut crate::gamescope::input::GamescopeInputClient,
    deck: &mut SteamDeckState,
    frame: &InputFrame,
) {
    if !frame.ptr.focused {
        release_gamescope_keys(client, deck);
    }
    for key_event in frame.events.iter().filter_map(KeyForwardEvent::from_event) {
        forward_single_gamescope_key(client, deck, &frame.ptr, &key_event);
    }
    if deck.forwarded_keys.is_empty() {
        release_forwarded_modifiers(client, &mut deck.forwarded_modifiers_mask);
    }
}

fn forward_gamescope_pointer(
    client: &mut crate::gamescope::input::GamescopeInputClient,
    resolution: (u32, u32),
    ctx: &egui::Context,
    ptr: &PointerContext,
) {
    if !ptr.mouse_enabled {
        return;
    }
    if ptr.relative {
        let delta = ctx.input(|i| i.pointer.motion().unwrap_or(i.pointer.delta()));
        client.send_pointer_motion(delta.x as f64, delta.y as f64);
    } else if let Some(pos) = ptr.pos.filter(|p| ptr.video.contains(*p)) {
        let x = ((pos.x - ptr.video.left()) / ptr.video.width()) as f64 * resolution.0 as f64;
        let y = ((pos.y - ptr.video.top()) / ptr.video.height()) as f64 * resolution.1 as f64;
        client.send_pointer_motion_absolute(x, y);
    }
}

fn forward_gamescope_buttons(
    client: &mut crate::gamescope::input::GamescopeInputClient,
    deck: &mut SteamDeckState,
    ctx: &egui::Context,
    mouse_enabled: bool,
) {
    for (idx, (code, button)) in GAMESCOPE_MOUSE_BUTTONS.into_iter().enumerate() {
        let down = mouse_enabled && ctx.input(|i| i.pointer.button_down(button));
        if down != deck.mouse_buttons[idx] {
            client.send_button(code, down);
            deck.mouse_buttons[idx] = down;
        }
    }
}

fn mouse_wheel_scale(unit: egui::MouseWheelUnit) -> f64 {
    match unit {
        egui::MouseWheelUnit::Point => 1.0 / 50.0,
        egui::MouseWheelUnit::Line => 1.0,
        egui::MouseWheelUnit::Page => 5.0,
    }
}

fn forward_gamescope_scroll(
    client: &mut crate::gamescope::input::GamescopeInputClient,
    events: &[egui::Event],
    mouse_enabled: bool,
) {
    if !mouse_enabled {
        return;
    }
    for (unit, delta) in events.iter().filter_map(|event| match event {
        egui::Event::MouseWheel { unit, delta, .. } => Some((*unit, *delta)),
        _ => None,
    }) {
        let scale = mouse_wheel_scale(unit);
        client.send_scroll(delta.x as f64 * scale, -delta.y as f64 * scale);
    }
}

fn forward_to_gamescope(
    hook: &mut crate::gamescope::GamescopeHookState,
    deck: &mut SteamDeckState,
    ctx: &egui::Context,
    frame: &InputFrame,
) {
    let resolution = hook
        .current_dmabuf_frame
        .as_ref()
        .map(|f| (f.width, f.height))
        .unwrap_or(hook.initial_resolution);
    let Some(client) = &mut hook.input_client else {
        deck.forwarded_modifiers_mask = 0;
        return;
    };
    if client.is_disconnected() {
        deck.forwarded_modifiers_mask = 0;
    }
    client.dispatch();
    forward_gamescope_keys(client, deck, frame);
    forward_gamescope_pointer(client, resolution, ctx, &frame.ptr);
    forward_gamescope_buttons(client, deck, ctx, frame.ptr.mouse_enabled);
    forward_gamescope_scroll(client, &frame.events, frame.ptr.mouse_enabled);
    client.dispatch();
}

fn ensure_gamepad_snapshot(deck: &mut SteamDeckState, focused: bool) -> (u16, [[i16; 2]; 2]) {
    if deck.gamepad.is_none() && deck.gamepad_error.is_none() {
        match gamepad::Gamepad::new() {
            Ok(pad) => deck.gamepad = Some(pad),
            Err(error) => {
                tracing::warn!("{error:#}");
                deck.gamepad_error = Some(error.to_string());
            }
        }
    }
    if !focused {
        return Default::default();
    }
    deck.gamepad
        .as_mut()
        .map(|pad| pad.snapshot())
        .unwrap_or_default()
}

fn apply_single_retro_key(
    input: &mut crate::pc98::Pc98InputState,
    deck: &mut SteamDeckState,
    numpad: bool,
    event: &KeyForwardEvent,
) {
    use crate::pc98::input as retro;
    retro::apply_pc98_key_event(
        &mut input.keys,
        retro::Pc98KeyEvent {
            key: event.key,
            physical_key: event.physical_key,
            pressed: event.pressed,
            modifiers: event.modifiers,
            numpad_arrow_keys: numpad,
        },
    );
    input.keys[retro::RETROK_LCTRL as usize] = event.modifiers.ctrl;
    input.keys[retro::RETROK_LSHIFT as usize] = event.modifiers.shift;
    input.keys[retro::RETROK_LALT as usize] = event.modifiers.alt;
    if event.pressed {
        deck.forwarded_keys.insert(event.key);
    } else {
        deck.forwarded_keys.remove(&event.key);
    }
}

fn forward_retro_keys(
    input: &mut crate::pc98::Pc98InputState,
    deck: &mut SteamDeckState,
    frame: &InputFrame,
    numpad: bool,
) {
    use crate::pc98::input as retro;
    for event in frame.events.iter().filter_map(KeyForwardEvent::from_event) {
        if should_forward_key(&frame.ptr, &deck.forwarded_keys, &event) {
            apply_single_retro_key(input, deck, numpad, &event);
        }
    }
    if deck.forwarded_keys.is_empty() {
        for key in [
            retro::RETROK_LCTRL,
            retro::RETROK_LSHIFT,
            retro::RETROK_LALT,
        ] {
            input.keys[key as usize] = false;
        }
    }
}

fn forward_retro_mouse(
    input: &mut crate::pc98::Pc98InputState,
    ctx: &egui::Context,
    mouse_enabled: bool,
    sensitivity: f32,
) {
    if mouse_enabled {
        let delta = ctx.input(|i| i.pointer.motion().unwrap_or(i.pointer.delta()))
            * sensitivity.clamp(0.05, 5.0);
        input.mouse_dx = input.mouse_dx.saturating_add(delta.x as i32);
        input.mouse_dy = input.mouse_dy.saturating_add(delta.y as i32);
    }
    input.mouse_left = mouse_enabled && ctx.input(|i| i.pointer.primary_down());
    input.mouse_right = mouse_enabled && ctx.input(|i| i.pointer.secondary_down());
    input.mouse_middle =
        mouse_enabled && ctx.input(|i| i.pointer.button_down(egui::PointerButton::Middle));
}

fn forward_to_retro_pc(state: &mut AppState, ctx: &egui::Context, frame: &InputFrame) {
    let deck = state.steam_deck.as_mut().unwrap();
    let (buttons, axes) = ensure_gamepad_snapshot(deck, frame.ptr.focused);
    let (shared, cfg) = if state.pc88.is_active {
        (
            &state.pc88.input_state,
            RetroInputConfig {
                numpad_arrow_keys: state.pc88.config.numpad_arrow_keys,
                mouse_sensitivity: state.pc88.config.mouse_sensitivity,
            },
        )
    } else {
        (
            &state.pc98.input_state,
            RetroInputConfig {
                numpad_arrow_keys: state.pc98.config.numpad_arrow_keys,
                mouse_sensitivity: state.pc98.config.mouse_sensitivity,
            },
        )
    };
    let Ok(mut input) = shared.lock() else {
        return;
    };
    if !frame.ptr.focused {
        input.release_all();
        deck.forwarded_keys.clear();
    }
    input.joypad_buttons = buttons;
    input.analog_axes = axes;
    forward_retro_keys(&mut input, deck, frame, cfg.numpad_arrow_keys);
    forward_retro_mouse(
        &mut input,
        ctx,
        frame.ptr.mouse_enabled,
        cfg.mouse_sensitivity,
    );
}

fn consume_non_typing_events(ctx: &egui::Context, ptr: &PointerContext) {
    // Keep editable fields usable. Otherwise mapped game controls cannot move widget focus.
    if ptr.typing {
        return;
    }
    let whiteboard_open = ptr.whiteboard_open;
    ctx.input_mut(|input| {
        input.events.retain(|event| match event {
            egui::Event::Key { key, modifiers, .. } => {
                whiteboard_open && modifiers.ctrl && matches!(key, egui::Key::Z | egui::Key::Y)
            }
            egui::Event::Text(_) => false,
            _ => true,
        });
    });
}

/// The Deck's gamepad remains owned by Steam/the game. This path forwards only
/// keyboard mappings and the hooked mouse, without stealing game buttons for UI.
pub fn forward_inputs(state: &mut AppState, ctx: &egui::Context, video: egui::Rect) {
    let events = ctx.input(|i| i.events.clone());
    let ptr = compute_pointer_context(state, ctx, video);
    let frame = InputFrame { events, ptr };
    if let Some(hook) = &mut state.gamescope_hook {
        let deck = state.steam_deck.as_mut().unwrap();
        forward_to_gamescope(hook, deck, ctx, &frame);
    } else {
        forward_to_retro_pc(state, ctx, &frame);
    }
    if !ctx.input(|i| i.pointer.any_down()) {
        state.steam_deck.as_mut().unwrap().ui_touch = false;
    }
    consume_non_typing_events(ctx, &frame.ptr);
}
