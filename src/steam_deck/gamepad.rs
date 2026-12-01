//! Read a controller for embedded Libretro cores without grabbing it. External
//! Steam games read their controllers directly; this module is never loaded there.
use anyhow::{Context, Result};
use libloading::Library;
use std::ffi::{c_char, c_int, c_void, CStr};

type Controller = *mut c_void;

const SDL_INIT_GAMECONTROLLER: u32 = 0x2000;
const AXIS_DEADZONE: i16 = 16_000;

/// SDL's Xbox button indices -> Libretro's Nintendo bit positions, preserving physical controls.
const SDL_TO_RETRO_BUTTONS: [(usize, u16); 14] = [
    (0, 0),
    (1, 8),
    (2, 1),
    (3, 9),
    (4, 2),
    (6, 3),
    (7, 14),
    (8, 15),
    (9, 10),
    (10, 11),
    (11, 4),
    (12, 5),
    (13, 6),
    (14, 7),
];

struct SdlSymbols {
    num: unsafe extern "C" fn() -> c_int,
    is_controller: unsafe extern "C" fn(c_int) -> c_int,
    name: unsafe extern "C" fn(c_int) -> *const c_char,
    open: unsafe extern "C" fn(c_int) -> Controller,
    close: unsafe extern "C" fn(Controller),
    attached: unsafe extern "C" fn(Controller) -> c_int,
    update: unsafe extern "C" fn(),
    button: unsafe extern "C" fn(Controller, c_int) -> u8,
    axis: unsafe extern "C" fn(Controller, c_int) -> i16,
    quit: unsafe extern "C" fn(u32),
}

struct SdlInitSymbols {
    init: unsafe extern "C" fn(u32) -> c_int,
    hint: unsafe extern "C" fn(*const c_char, *const c_char) -> c_int,
    event_state: unsafe extern "C" fn(c_int) -> c_int,
}

impl SdlSymbols {
    unsafe fn load(library: &Library) -> Result<(Self, SdlInitSymbols)> {
        let init_syms = SdlInitSymbols {
            init: *library.get(b"SDL_InitSubSystem\0")?,
            hint: *library.get(b"SDL_SetHint\0")?,
            event_state: *library.get(b"SDL_JoystickEventState\0")?,
        };
        let syms = Self {
            num: *library.get(b"SDL_NumJoysticks\0")?,
            is_controller: *library.get(b"SDL_IsGameController\0")?,
            name: *library.get(b"SDL_GameControllerNameForIndex\0")?,
            open: *library.get(b"SDL_GameControllerOpen\0")?,
            close: *library.get(b"SDL_GameControllerClose\0")?,
            attached: *library.get(b"SDL_GameControllerGetAttached\0")?,
            update: *library.get(b"SDL_GameControllerUpdate\0")?,
            button: *library.get(b"SDL_GameControllerGetButton\0")?,
            axis: *library.get(b"SDL_GameControllerGetAxis\0")?,
            quit: *library.get(b"SDL_QuitSubSystem\0")?,
        };
        Ok((syms, init_syms))
    }
}

pub struct Gamepad {
    _library: Library,
    controller: Controller,
    initialized: bool,
    sdl: SdlSymbols,
}

impl Gamepad {
    pub fn new() -> Result<Self> {
        // Loading SDL2 only here keeps desktop startup
        // and the build-time dependency set unchanged.
        unsafe {
            let library = Library::new("libSDL2-2.0.so.0")
                .or_else(|_| Library::new("libSDL2.so"))
                .context("SDL2 is required for PC-88/PC-98 gamepad input")?;
            let (sdl, init_syms) = SdlSymbols::load(&library)?;
            let mut pad = Self {
                controller: std::ptr::null_mut(),
                initialized: false,
                sdl,
                _library: library,
            };
            (init_syms.hint)(
                c"SDL_JOYSTICK_ALLOW_BACKGROUND_EVENTS".as_ptr(),
                c"1".as_ptr(),
            );
            // Resolve every symbol before initialization; partial loads need no cleanup.
            if (init_syms.init)(SDL_INIT_GAMECONTROLLER) != 0 {
                anyhow::bail!("Could not initialize SDL2 controller input");
            }
            pad.initialized = true;
            // We poll state ourselves; do not accumulate unconsumed SDL events.
            (init_syms.event_state)(0);
            Ok(pad)
        }
    }

    unsafe fn is_steam_virtual_pad(&self, index: c_int) -> bool {
        let name = (self.sdl.name)(index);
        !name.is_null()
            && CStr::from_ptr(name)
                .to_string_lossy()
                .contains("Steam Virtual")
    }

    unsafe fn open_preferred_controller(&mut self) {
        let mut candidates: Vec<_> = (0..(self.sdl.num)())
            .filter(|&index| (self.sdl.is_controller)(index) != 0)
            .collect();
        candidates.sort_by_key(|&index| !self.is_steam_virtual_pad(index));
        self.controller = candidates
            .into_iter()
            .map(|index| (self.sdl.open)(index))
            .find(|handle| !handle.is_null())
            .unwrap_or_else(std::ptr::null_mut);
    }

    pub fn snapshot(&mut self) -> (u16, [[i16; 2]; 2]) {
        unsafe {
            (self.sdl.update)();
            if !self.controller.is_null() && (self.sdl.attached)(self.controller) == 0 {
                (self.sdl.close)(self.controller);
                self.controller = std::ptr::null_mut();
            }
            if self.controller.is_null() {
                self.open_preferred_controller();
            }
            if self.controller.is_null() {
                return (0, [[0; 2]; 2]);
            }
            let buttons =
                std::array::from_fn(|i| (self.sdl.button)(self.controller, i as c_int) != 0);
            let axes = std::array::from_fn(|i| (self.sdl.axis)(self.controller, i as c_int));
            map_snapshot(buttons, axes)
        }
    }
}

fn button_mask(buttons: &[bool; 15]) -> u16 {
    SDL_TO_RETRO_BUTTONS
        .iter()
        .filter(|&&(sdl, _)| buttons[sdl])
        .fold(0u16, |mask, &(_, retro)| mask | (1 << retro))
}

fn axis_direction_mask(axes: &[i16; 6]) -> u16 {
    // Triggers + left-stick D-pad fallback for cores without analogue support.
    let active_bits = [
        (axes[4] > AXIS_DEADZONE, 12u16),
        (axes[5] > AXIS_DEADZONE, 13),
        (axes[0] < -AXIS_DEADZONE, 6),
        (axes[0] > AXIS_DEADZONE, 7),
        (axes[1] < -AXIS_DEADZONE, 4),
        (axes[1] > AXIS_DEADZONE, 5),
    ];
    active_bits
        .into_iter()
        .filter(|&(active, _)| active)
        .fold(0u16, |mask, (_, bit)| mask | (1 << bit))
}

pub fn map_snapshot(buttons: [bool; 15], axes: [i16; 6]) -> (u16, [[i16; 2]; 2]) {
    let mask = button_mask(&buttons) | axis_direction_mask(&axes);
    (mask, [[axes[0], axes[1]], [axes[2], axes[3]]])
}

impl Drop for Gamepad {
    fn drop(&mut self) {
        unsafe {
            if !self.controller.is_null() {
                (self.sdl.close)(self.controller);
            }
            if self.initialized {
                (self.sdl.quit)(SDL_INIT_GAMECONTROLLER);
            }
        }
    }
}
