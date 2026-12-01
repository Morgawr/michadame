use super::{Pc98InputState, Pc98State};
use eframe::egui;

pub const RETRO_DEVICE_NONE: u32 = 0;
pub const RETRO_DEVICE_JOYPAD: u32 = 1;
pub const RETRO_DEVICE_MOUSE: u32 = 2;
pub const RETRO_DEVICE_KEYBOARD: u32 = 3;
pub const RETRO_DEVICE_ANALOG: u32 = 5;

pub const RETRO_DEVICE_ID_MOUSE_X: u32 = 0;
pub const RETRO_DEVICE_ID_MOUSE_Y: u32 = 1;
pub const RETRO_DEVICE_ID_MOUSE_LEFT: u32 = 2;
pub const RETRO_DEVICE_ID_MOUSE_RIGHT: u32 = 3;
pub const RETRO_DEVICE_ID_MOUSE_WHEELUP: u32 = 4;
pub const RETRO_DEVICE_ID_MOUSE_WHEELDOWN: u32 = 5;
pub const RETRO_DEVICE_ID_MOUSE_MIDDLE: u32 = 6;

pub const RETRO_DEVICE_ID_JOYPAD_B: u32 = 0;
pub const RETRO_DEVICE_ID_JOYPAD_Y: u32 = 1;
pub const RETRO_DEVICE_ID_JOYPAD_SELECT: u32 = 2;
pub const RETRO_DEVICE_ID_JOYPAD_START: u32 = 3;
pub const RETRO_DEVICE_ID_JOYPAD_UP: u32 = 4;
pub const RETRO_DEVICE_ID_JOYPAD_DOWN: u32 = 5;
pub const RETRO_DEVICE_ID_JOYPAD_LEFT: u32 = 6;
pub const RETRO_DEVICE_ID_JOYPAD_RIGHT: u32 = 7;
pub const RETRO_DEVICE_ID_JOYPAD_A: u32 = 8;
pub const RETRO_DEVICE_ID_JOYPAD_X: u32 = 9;

pub const RETROK_BACKSPACE: u32 = 8;
pub const RETROK_TAB: u32 = 9;
pub const RETROK_RETURN: u32 = 13;
pub const RETROK_PAUSE: u32 = 19;
pub const RETROK_ESCAPE: u32 = 27;
pub const RETROK_SPACE: u32 = 32;
pub const RETROK_QUOTE: u32 = 39;
pub const RETROK_PLUS: u32 = 43;
pub const RETROK_COMMA: u32 = 44;
pub const RETROK_MINUS: u32 = 45;
pub const RETROK_PERIOD: u32 = 46;
pub const RETROK_SLASH: u32 = 47;
pub const RETROK_0: u32 = 48;
pub const RETROK_1: u32 = 49;
pub const RETROK_2: u32 = 50;
pub const RETROK_3: u32 = 51;
pub const RETROK_4: u32 = 52;
pub const RETROK_5: u32 = 53;
pub const RETROK_6: u32 = 54;
pub const RETROK_7: u32 = 55;
pub const RETROK_8: u32 = 56;
pub const RETROK_9: u32 = 57;
pub const RETROK_COLON: u32 = 58;
pub const RETROK_SEMICOLON: u32 = 59;
pub const RETROK_EQUALS: u32 = 61;
pub const RETROK_LEFTBRACKET: u32 = 91;
pub const RETROK_BACKSLASH: u32 = 92;
pub const RETROK_RIGHTBRACKET: u32 = 93;
pub const RETROK_BACKQUOTE: u32 = 96;
pub const RETROK_A: u32 = 97;
pub const RETROK_B: u32 = 98;
pub const RETROK_C: u32 = 99;
pub const RETROK_D: u32 = 100;
pub const RETROK_E: u32 = 101;
pub const RETROK_F: u32 = 102;
pub const RETROK_G: u32 = 103;
pub const RETROK_H: u32 = 104;
pub const RETROK_I: u32 = 105;
pub const RETROK_J: u32 = 106;
pub const RETROK_K: u32 = 107;
pub const RETROK_L: u32 = 108;
pub const RETROK_M: u32 = 109;
pub const RETROK_N: u32 = 110;
pub const RETROK_O: u32 = 111;
pub const RETROK_P: u32 = 112;
pub const RETROK_Q: u32 = 113;
pub const RETROK_R: u32 = 114;
pub const RETROK_S: u32 = 115;
pub const RETROK_T: u32 = 116;
pub const RETROK_U: u32 = 117;
pub const RETROK_V: u32 = 118;
pub const RETROK_W: u32 = 119;
pub const RETROK_X: u32 = 120;
pub const RETROK_Y: u32 = 121;
pub const RETROK_Z: u32 = 122;
pub const RETROK_DELETE: u32 = 127;

pub const RETROK_KP0: u32 = 256;
pub const RETROK_KP1: u32 = 257;
pub const RETROK_KP2: u32 = 258;
pub const RETROK_KP3: u32 = 259;
pub const RETROK_KP4: u32 = 260;
pub const RETROK_KP5: u32 = 261;
pub const RETROK_KP6: u32 = 262;
pub const RETROK_KP7: u32 = 263;
pub const RETROK_KP8: u32 = 264;
pub const RETROK_KP9: u32 = 265;
pub const RETROK_KP_PERIOD: u32 = 266;
pub const RETROK_KP_DIVIDE: u32 = 267;
pub const RETROK_KP_MULTIPLY: u32 = 268;
pub const RETROK_KP_MINUS: u32 = 269;
pub const RETROK_KP_PLUS: u32 = 270;
pub const RETROK_KP_ENTER: u32 = 271;
pub const RETROK_KP_EQUALS: u32 = 272;

pub const RETROK_UP: u32 = 273;
pub const RETROK_DOWN: u32 = 274;
pub const RETROK_RIGHT: u32 = 275;
pub const RETROK_LEFT: u32 = 276;
pub const RETROK_INSERT: u32 = 277;
pub const RETROK_HOME: u32 = 278;
pub const RETROK_END: u32 = 279;
pub const RETROK_PAGEUP: u32 = 280;
pub const RETROK_PAGEDOWN: u32 = 281;
pub const RETROK_F1: u32 = 282;
pub const RETROK_F2: u32 = 283;
pub const RETROK_F3: u32 = 284;
pub const RETROK_F4: u32 = 285;
pub const RETROK_F5: u32 = 286;
pub const RETROK_F6: u32 = 287;
pub const RETROK_F7: u32 = 288;
pub const RETROK_F8: u32 = 289;
pub const RETROK_F9: u32 = 290;
pub const RETROK_F10: u32 = 291;
pub const RETROK_F11: u32 = 292;
pub const RETROK_F12: u32 = 293;

pub const RETROK_RSHIFT: u32 = 303;
pub const RETROK_LSHIFT: u32 = 304;
pub const RETROK_RCTRL: u32 = 305;
pub const RETROK_LCTRL: u32 = 306;
pub const RETROK_RALT: u32 = 307;
pub const RETROK_LALT: u32 = 308;
pub const RETROK_LSUPER: u32 = 311;

pub fn numpad_digit_to_retrok(key: egui::Key) -> Option<u32> {
    use egui::Key;
    match key {
        Key::Num0 => Some(RETROK_KP0),
        Key::Num1 => Some(RETROK_KP1),
        Key::Num2 => Some(RETROK_KP2),
        Key::Num3 => Some(RETROK_KP3),
        Key::Num4 => Some(RETROK_KP4),
        Key::Num5 => Some(RETROK_KP5),
        Key::Num6 => Some(RETROK_KP6),
        Key::Num7 => Some(RETROK_KP7),
        Key::Num8 => Some(RETROK_KP8),
        Key::Num9 => Some(RETROK_KP9),
        _ => None,
    }
}

pub fn top_row_digit_to_retrok(key: egui::Key) -> Option<u32> {
    use egui::Key;
    match key {
        Key::Num0 => Some(RETROK_0),
        Key::Num1 => Some(RETROK_1),
        Key::Num2 => Some(RETROK_2),
        Key::Num3 => Some(RETROK_3),
        Key::Num4 => Some(RETROK_4),
        Key::Num5 => Some(RETROK_5),
        Key::Num6 => Some(RETROK_6),
        Key::Num7 => Some(RETROK_7),
        Key::Num8 => Some(RETROK_8),
        Key::Num9 => Some(RETROK_9),
        _ => None,
    }
}

const EGUI_NON_DIGIT_KEY_MAP: &[(egui::Key, u32)] = &[
    (egui::Key::ArrowDown, RETROK_DOWN),
    (egui::Key::ArrowLeft, RETROK_LEFT),
    (egui::Key::ArrowRight, RETROK_RIGHT),
    (egui::Key::ArrowUp, RETROK_UP),
    (egui::Key::Escape, RETROK_ESCAPE),
    (egui::Key::Tab, RETROK_TAB),
    (egui::Key::Backspace, RETROK_BACKSPACE),
    (egui::Key::Enter, RETROK_RETURN),
    (egui::Key::Space, RETROK_SPACE),
    (egui::Key::Insert, RETROK_INSERT),
    (egui::Key::Delete, RETROK_DELETE),
    (egui::Key::Home, RETROK_HOME),
    (egui::Key::End, RETROK_END),
    (egui::Key::PageUp, RETROK_PAGEUP),
    (egui::Key::PageDown, RETROK_PAGEDOWN),
    (egui::Key::Colon, RETROK_QUOTE),
    (egui::Key::Comma, RETROK_COMMA),
    (egui::Key::Backslash, RETROK_BACKSLASH),
    (egui::Key::Slash, RETROK_SLASH),
    (egui::Key::Minus, RETROK_MINUS),
    (egui::Key::Period, RETROK_PERIOD),
    (egui::Key::Plus, RETROK_KP_PLUS),
    (egui::Key::Equals, RETROK_EQUALS),
    (egui::Key::Semicolon, RETROK_SEMICOLON),
    (egui::Key::OpenBracket, RETROK_LEFTBRACKET),
    (egui::Key::CloseBracket, RETROK_RIGHTBRACKET),
    (egui::Key::Backtick, RETROK_BACKQUOTE),
    (egui::Key::A, RETROK_A),
    (egui::Key::B, RETROK_B),
    (egui::Key::C, RETROK_C),
    (egui::Key::D, RETROK_D),
    (egui::Key::E, RETROK_E),
    (egui::Key::F, RETROK_F),
    (egui::Key::G, RETROK_G),
    (egui::Key::H, RETROK_H),
    (egui::Key::I, RETROK_I),
    (egui::Key::J, RETROK_J),
    (egui::Key::K, RETROK_K),
    (egui::Key::L, RETROK_L),
    (egui::Key::M, RETROK_M),
    (egui::Key::N, RETROK_N),
    (egui::Key::O, RETROK_O),
    (egui::Key::P, RETROK_P),
    (egui::Key::Q, RETROK_Q),
    (egui::Key::R, RETROK_R),
    (egui::Key::S, RETROK_S),
    (egui::Key::T, RETROK_T),
    (egui::Key::U, RETROK_U),
    (egui::Key::V, RETROK_V),
    (egui::Key::W, RETROK_W),
    (egui::Key::X, RETROK_X),
    (egui::Key::Y, RETROK_Y),
    (egui::Key::Z, RETROK_Z),
    (egui::Key::F1, RETROK_F1),
    (egui::Key::F2, RETROK_F2),
    (egui::Key::F3, RETROK_F3),
    (egui::Key::F4, RETROK_F4),
    (egui::Key::F5, RETROK_F5),
    (egui::Key::F6, RETROK_F6),
    (egui::Key::F7, RETROK_F7),
    (egui::Key::F8, RETROK_F8),
    (egui::Key::F9, RETROK_F9),
    (egui::Key::F10, RETROK_F10),
    (egui::Key::F11, RETROK_F11),
    (egui::Key::F12, RETROK_F12),
];

pub fn egui_key_to_retrok(key: egui::Key) -> Option<u32> {
    numpad_digit_to_retrok(key).or_else(|| {
        EGUI_NON_DIGIT_KEY_MAP
            .iter()
            .find(|&&(candidate, _)| candidate == key)
            .map(|&(_, code)| code)
    })
}

#[derive(Debug, Clone, Copy)]
pub struct Pc98KeyEvent {
    pub key: egui::Key,
    pub physical_key: Option<egui::Key>,
    pub pressed: bool,
    pub modifiers: egui::Modifiers,
    pub numpad_arrow_keys: bool,
}

#[derive(Debug, Clone, Copy)]
struct DualKeyBinding {
    primary: u32,
    secondary: u32,
    prefer_primary: bool,
}

fn apply_dual_key_binding(keys: &mut [bool; 512], binding: DualKeyBinding, pressed: bool) {
    if !pressed {
        keys[binding.primary as usize] = false;
        keys[binding.secondary as usize] = false;
        return;
    }
    let chosen = if binding.prefer_primary {
        binding.primary
    } else {
        binding.secondary
    };
    keys[chosen as usize] = true;
}

fn arrow_key_binding(key: egui::Key, numpad_arrow_keys: bool) -> Option<DualKeyBinding> {
    let (primary, secondary) = match key {
        egui::Key::ArrowUp => (RETROK_KP8, RETROK_UP),
        egui::Key::ArrowDown => (RETROK_KP2, RETROK_DOWN),
        egui::Key::ArrowLeft => (RETROK_KP4, RETROK_LEFT),
        egui::Key::ArrowRight => (RETROK_KP6, RETROK_RIGHT),
        _ => return None,
    };
    Some(DualKeyBinding {
        primary,
        secondary,
        prefer_primary: numpad_arrow_keys,
    })
}

fn physical_numpad_override(key: egui::Key, physical_key: Option<egui::Key>) -> Option<u32> {
    let phys = physical_key.filter(|&p| p != key)?;
    numpad_digit_to_retrok(phys)
}

/// Applies an `egui::Event::Key` to the PC-98 key state array, translating:
/// - Physical Numpad keys (even when host NumLock is OFF, where `physical_key` is `Num0..9`
///   and `key` is `Arrow*`/`Home`/`End`/`PageUp`/`PageDown`/`Insert`) to `RETROK_KP0..9`.
/// - Arrow keys (`ArrowUp`/`Down`/`Left`/`Right`) to PC-98 Numpad `8`/`2`/`4`/`6`
///   (`RETROK_KP8`/`KP2`/`KP4`/`KP6`) when `numpad_arrow_keys` is enabled, or dedicated
///   PC-98 cursor keys (`RETROK_UP`/`DOWN`/`LEFT`/`RIGHT`) when disabled.
/// - Unshifted `Num0..9` to `RETROK_KP0..9` (so 8-way Numpad movement works in games while
///   still producing ASCII `'0'..'9'` in DOS), and shifted `Num0..9` to `RETROK_0..9` for
///   top-row punctuation (`! " # $ % & ' ( )`).
pub fn apply_pc98_key_event(keys: &mut [bool; 512], event: Pc98KeyEvent) {
    if let Some(kp_code) = physical_numpad_override(event.key, event.physical_key) {
        keys[kp_code as usize] = event.pressed;
        return;
    }
    if let Some(binding) = arrow_key_binding(event.key, event.numpad_arrow_keys) {
        apply_dual_key_binding(keys, binding, event.pressed);
        return;
    }
    if let (Some(kp_code), Some(top_code)) = (
        numpad_digit_to_retrok(event.key),
        top_row_digit_to_retrok(event.key),
    ) {
        let binding = DualKeyBinding {
            primary: top_code,
            secondary: kp_code,
            prefer_primary: event.modifiers.shift,
        };
        apply_dual_key_binding(keys, binding, event.pressed);
        return;
    }
    if let Some(code) = egui_key_to_retrok(event.key)
        .or_else(|| event.physical_key.and_then(egui_key_to_retrok))
        .filter(|&c| (c as usize) < keys.len())
    {
        keys[code as usize] = event.pressed;
    }
}

#[derive(Debug, Clone, Copy)]
struct RetroInputForwardConfig {
    mouse_sensitivity: f32,
    numpad_arrow_keys: bool,
}

fn read_relative_mouse_motion(ctx: &egui::Context) -> egui::Vec2 {
    ctx.input(|i| {
        i.pointer
            .motion()
            .filter(|m| m.x != 0.0 || m.y != 0.0)
            .unwrap_or_else(|| i.pointer.delta())
    })
}

fn apply_mouse_motion(state: &mut Pc98InputState, raw_motion: egui::Vec2, sensitivity: f32) {
    if raw_motion.x == 0.0 && raw_motion.y == 0.0 {
        return;
    }
    let sens = sensitivity.clamp(0.05, 5.0);
    state.mouse_rem_x += raw_motion.x * sens;
    state.mouse_rem_y += raw_motion.y * sens;
    let dx = state.mouse_rem_x.trunc() as i32;
    let dy = state.mouse_rem_y.trunc() as i32;
    state.mouse_rem_x -= dx as f32;
    state.mouse_rem_y -= dy as f32;
    state.mouse_dx = state.mouse_dx.saturating_add(dx);
    state.mouse_dy = state.mouse_dy.saturating_add(dy);
}

fn apply_modifier_keys(state: &mut Pc98InputState, mods: egui::Modifiers) {
    state.keys[RETROK_LSHIFT as usize] = mods.shift;
    state.keys[RETROK_LCTRL as usize] = mods.ctrl;
    state.keys[RETROK_RCTRL as usize] = mods.ctrl;
    state.keys[RETROK_LALT as usize] = mods.alt;
    state.keys[RETROK_LSUPER as usize] = mods.mac_cmd;
}

fn is_reserved_shortcut(key: egui::Key, modifiers: egui::Modifiers) -> bool {
    modifiers.shift
        && matches!(
            key,
            egui::Key::Tab | egui::Key::F5 | egui::Key::F6 | egui::Key::F7 | egui::Key::F9
        )
}

fn apply_egui_event(state: &mut Pc98InputState, event: egui::Event, numpad_arrow_keys: bool) {
    match event {
        egui::Event::PointerButton {
            button, pressed, ..
        } => match button {
            egui::PointerButton::Primary => state.mouse_left = pressed,
            egui::PointerButton::Secondary => state.mouse_right = pressed,
            egui::PointerButton::Middle => state.mouse_middle = pressed,
            _ => {}
        },
        egui::Event::Key {
            key,
            physical_key,
            pressed,
            modifiers,
            ..
        } if !is_reserved_shortcut(key, modifiers) => {
            apply_pc98_key_event(
                &mut state.keys,
                Pc98KeyEvent {
                    key,
                    physical_key,
                    pressed,
                    modifiers,
                    numpad_arrow_keys,
                },
            );
        }
        _ => {}
    }
}

fn forward_retro_inputs(
    state: &mut Pc98InputState,
    ctx: &egui::Context,
    config: RetroInputForwardConfig,
) -> egui::Modifiers {
    apply_mouse_motion(
        state,
        read_relative_mouse_motion(ctx),
        config.mouse_sensitivity,
    );
    let mods = ctx.input(|i| i.modifiers);
    apply_modifier_keys(state, mods);

    let events = ctx.input(|i| i.events.clone());
    for event in events {
        apply_egui_event(state, event, config.numpad_arrow_keys);
    }
    mods
}

/// Forwards keyboard, modifier, and relative mouse inputs to the active PC-98 emulator instance.
pub fn forward_pc98_inputs(
    pc98: &mut Pc98State,
    ctx: &egui::Context,
    _video_rect: egui::Rect,
    _target_res: (u32, u32),
) {
    if !pc98.is_active || !pc98.passthrough_enabled {
        return;
    }
    let Ok(mut state) = pc98.input_state.lock() else {
        return;
    };
    let config = RetroInputForwardConfig {
        mouse_sensitivity: pc98.config.mouse_sensitivity,
        numpad_arrow_keys: pc98.config.numpad_arrow_keys,
    };
    pc98.prev_modifiers = forward_retro_inputs(&mut state, ctx, config);
}

/// Forwards keyboard, modifier, and relative mouse inputs to the active PC-88 emulator instance.
pub fn forward_pc88_inputs(
    pc88: &mut crate::pc88::Pc88State,
    ctx: &egui::Context,
    _video_rect: egui::Rect,
    _target_res: (u32, u32),
) {
    if !pc88.is_active || !pc88.passthrough_enabled {
        return;
    }
    let Ok(mut state) = pc88.input_state.lock() else {
        return;
    };
    let config = RetroInputForwardConfig {
        mouse_sensitivity: pc88.config.mouse_sensitivity,
        numpad_arrow_keys: pc88.config.numpad_arrow_keys,
    };
    let _ = forward_retro_inputs(&mut state, ctx, config);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_egui_key_to_retrok_mapping() {
        assert_eq!(egui_key_to_retrok(egui::Key::Enter), Some(RETROK_RETURN));
        assert_eq!(egui_key_to_retrok(egui::Key::Escape), Some(RETROK_ESCAPE));
        assert_eq!(egui_key_to_retrok(egui::Key::F12), Some(RETROK_F12));
        assert_eq!(egui_key_to_retrok(egui::Key::Z), Some(RETROK_Z));
        assert_eq!(egui_key_to_retrok(egui::Key::X), Some(RETROK_X));
        assert_eq!(egui_key_to_retrok(egui::Key::ArrowUp), Some(RETROK_UP));
        assert_eq!(egui_key_to_retrok(egui::Key::Num8), Some(RETROK_KP8));
    }

    #[test]
    fn test_arrow_keys_map_to_numpad_by_default() {
        let mut keys = [false; 512];
        let mods = egui::Modifiers::default();

        apply_pc98_key_event(
            &mut keys,
            Pc98KeyEvent {
                key: egui::Key::ArrowUp,
                physical_key: Some(egui::Key::ArrowUp),
                pressed: true,
                modifiers: mods,
                numpad_arrow_keys: true,
            },
        );
        assert!(keys[RETROK_KP8 as usize]);
        assert!(!keys[RETROK_UP as usize]);

        apply_pc98_key_event(
            &mut keys,
            Pc98KeyEvent {
                key: egui::Key::ArrowDown,
                physical_key: Some(egui::Key::ArrowDown),
                pressed: true,
                modifiers: mods,
                numpad_arrow_keys: true,
            },
        );
        assert!(keys[RETROK_KP2 as usize]);

        apply_pc98_key_event(
            &mut keys,
            Pc98KeyEvent {
                key: egui::Key::ArrowLeft,
                physical_key: Some(egui::Key::ArrowLeft),
                pressed: true,
                modifiers: mods,
                numpad_arrow_keys: true,
            },
        );
        assert!(keys[RETROK_KP4 as usize]);

        apply_pc98_key_event(
            &mut keys,
            Pc98KeyEvent {
                key: egui::Key::ArrowRight,
                physical_key: Some(egui::Key::ArrowRight),
                pressed: true,
                modifiers: mods,
                numpad_arrow_keys: true,
            },
        );
        assert!(keys[RETROK_KP6 as usize]);

        // Releasing clears both KP and cursor arrow slots
        apply_pc98_key_event(
            &mut keys,
            Pc98KeyEvent {
                key: egui::Key::ArrowUp,
                physical_key: Some(egui::Key::ArrowUp),
                pressed: false,
                modifiers: mods,
                numpad_arrow_keys: false,
            },
        );
        assert!(!keys[RETROK_KP8 as usize]);
        assert!(!keys[RETROK_UP as usize]);
    }

    #[test]
    fn test_physical_numpad_with_numlock_off_maps_to_kp() {
        let mut keys = [false; 512];
        let mods = egui::Modifiers::default();

        // Even when numpad_arrow_keys is false, physical Numpad 7 (Home when NumLock off)
        // and Numpad 8 (ArrowUp when NumLock off) map to RETROK_KP7 and RETROK_KP8.
        apply_pc98_key_event(
            &mut keys,
            Pc98KeyEvent {
                key: egui::Key::Home,
                physical_key: Some(egui::Key::Num7),
                pressed: true,
                modifiers: mods,
                numpad_arrow_keys: false,
            },
        );
        assert!(keys[RETROK_KP7 as usize]);
        assert!(!keys[RETROK_HOME as usize]);

        apply_pc98_key_event(
            &mut keys,
            Pc98KeyEvent {
                key: egui::Key::ArrowUp,
                physical_key: Some(egui::Key::Num8),
                pressed: true,
                modifiers: mods,
                numpad_arrow_keys: false,
            },
        );
        assert!(keys[RETROK_KP8 as usize]);
        assert!(!keys[RETROK_UP as usize]);
    }
}
