pub mod core_sync;
pub mod input;
pub mod kanji_table;
pub mod library;
pub mod libretro;
pub mod savestate;
pub mod search;

use eframe::egui;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::JoinHandle;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pc98MediaSlot {
    Fdd1,
    Fdd2,
    Hdd1,
    Hdd2,
    CdRom,
    GamesDir,
    DosHdd,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Pc98Config {
    pub games_dir: String,
    pub dos_hdd_path: String,
    pub selected_game: String,
    pub fdd1_path: String,
    pub fdd2_path: String,
    pub hdd1_path: String,
    pub hdd2_path: String,
    pub cdrom_path: String,
    pub model: String,
    pub cpu_feature: String,
    pub base_clock: String,
    pub clock_mult: u32,
    pub ram_mb: u32,
    pub sound_board: String,
    pub gdc_type: String,
    pub skipline_revisions: bool,
    pub fast_memcheck: bool,
    pub floppy_seek_sound: bool,
    pub floppy_seek_volume: u32,
    pub beep_volume: u32,
    #[serde(default = "default_pc98_mouse_sensitivity")]
    pub mouse_sensitivity: f32,
    #[serde(default = "default_pc98_numpad_arrow_keys")]
    pub numpad_arrow_keys: bool,
}

pub fn default_pc98_mouse_sensitivity() -> f32 {
    0.5
}

pub fn default_pc98_numpad_arrow_keys() -> bool {
    true
}

impl Default for Pc98Config {
    fn default() -> Self {
        Self {
            games_dir: String::new(),
            dos_hdd_path: String::new(),
            selected_game: String::new(),
            fdd1_path: String::new(),
            fdd2_path: String::new(),
            hdd1_path: String::new(),
            hdd2_path: String::new(),
            cdrom_path: String::new(),
            model: "PC-9801VX".to_string(),
            cpu_feature: "Intel 80386".to_string(),
            base_clock: "2.4576 MHz".to_string(),
            clock_mult: 16,
            ram_mb: 16,
            sound_board: "PC9801-26K + 86".to_string(),
            gdc_type: "uPD7220".to_string(),
            skipline_revisions: true,
            fast_memcheck: true,
            floppy_seek_sound: true,
            floppy_seek_volume: 80,
            beep_volume: 3,
            mouse_sensitivity: default_pc98_mouse_sensitivity(),
            numpad_arrow_keys: default_pc98_numpad_arrow_keys(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Pc98Command {
    Stop,
    Reset,
    SetVolume(f32),
    MountFdd { drive: u8, path: Option<PathBuf> },
    TriggerMenu,
    UpdateOptions(Box<Pc98Config>),
    SaveState { slot: u8 },
    LoadState { slot: u8 },
}

#[derive(Debug, Clone)]
pub enum Pc98Event {
    SyncProgress(String),
    Started {
        width: u32,
        height: u32,
        fps: f64,
    },
    ResolutionChanged {
        width: u32,
        height: u32,
    },
    StateSaved {
        slot: u8,
        meta: savestate::SaveStateMeta,
    },
    StateLoaded {
        slot: u8,
        meta: savestate::SaveStateMeta,
    },
    Info(String),
    Failed(String),
    Stopped,
}

pub struct Pc98InputState {
    pub joypad_buttons: u16,
    pub analog_axes: [[i16; 2]; 2],
    pub keys: [bool; 512],
    pub mouse_dx: i32,
    pub mouse_dy: i32,
    pub mouse_rem_x: f32,
    pub mouse_rem_y: f32,
    pub mouse_left: bool,
    pub mouse_right: bool,
    pub mouse_middle: bool,
    /// Keys pulsed for a small number of emulator frames `(retro_key, remaining_frames)`.
    pub pulse_keys: Vec<(u32, u8)>,
}

impl Default for Pc98InputState {
    fn default() -> Self {
        Self {
            joypad_buttons: 0,
            analog_axes: [[0; 2]; 2],
            keys: [false; 512],
            mouse_dx: 0,
            mouse_dy: 0,
            mouse_rem_x: 0.0,
            mouse_rem_y: 0.0,
            mouse_left: false,
            mouse_right: false,
            mouse_middle: false,
            pulse_keys: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControllerQuery {
    pub device: u32,
    pub index: u32,
    pub id: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyPulse {
    pub retro_key: u32,
    pub frames: u8,
}

impl Pc98InputState {
    pub fn controller_value(&self, query: ControllerQuery) -> i16 {
        match query.device & 0xff {
            input::RETRO_DEVICE_JOYPAD if query.id == 256 => self.joypad_buttons as i16,
            input::RETRO_DEVICE_JOYPAD if query.id < 16 => {
                i16::from(self.joypad_buttons & (1 << query.id) != 0)
            }
            input::RETRO_DEVICE_ANALOG => self
                .analog_axes
                .get(query.index as usize)
                .and_then(|axis| axis.get(query.id as usize))
                .copied()
                .unwrap_or(0),
            _ => 0,
        }
    }

    pub fn release_all(&mut self) {
        self.joypad_buttons = 0;
        self.analog_axes = [[0; 2]; 2];
        self.keys.fill(false);
        self.mouse_dx = 0;
        self.mouse_dy = 0;
        self.mouse_rem_x = 0.0;
        self.mouse_rem_y = 0.0;
        self.mouse_left = false;
        self.mouse_right = false;
        self.mouse_middle = false;
        self.pulse_keys.clear();
    }

    pub fn pulse_key(&mut self, pulse: KeyPulse) {
        if let Some(entry) = self
            .pulse_keys
            .iter_mut()
            .find(|(k, _)| *k == pulse.retro_key)
        {
            entry.1 = entry.1.max(pulse.frames);
        } else {
            self.pulse_keys.push((pulse.retro_key, pulse.frames));
        }
    }
}

pub struct Pc98LibraryScanResult {
    pub generation: u64,
    pub games_dir: String,
    pub detected_dos_hdd: Option<String>,
    pub games: Result<Vec<library::Pc98GameEntry>, String>,
}

type CachedPc98GameKey = ([String; 6], (String, String));

pub struct Pc98State {
    pub is_active: bool,
    pub is_starting: bool,
    pub status_message: Option<String>,
    pub passthrough_enabled: bool,
    pub config: Pc98Config,
    pub games_list: Vec<library::Pc98GameEntry>,
    pub library_revision: u64,
    pub is_scanning_library: bool,
    pub scan_generation: u64,
    pub library_scan_rx: Option<crossbeam_channel::Receiver<Pc98LibraryScanResult>>,
    pub game_filter: String,
    cached_filter_result: Option<(u64, usize, String, Arc<[usize]>)>,
    cached_game_key: Mutex<Option<CachedPc98GameKey>>,
    pub resolution: (u32, u32),
    pub input_state: Arc<Mutex<Pc98InputState>>,
    pub command_tx: Option<crossbeam_channel::Sender<Pc98Command>>,
    pub event_rx: Option<crossbeam_channel::Receiver<Pc98Event>>,
    pub stop_requested: Arc<AtomicBool>,
    pub worker_thread: Option<JoinHandle<()>>,
    pub prev_modifiers: egui::Modifiers,
    pub file_picker_rx: Option<crossbeam_channel::Receiver<(Pc98MediaSlot, PathBuf)>>,
    pub active_slot: u8,
    pub slots_cache: [Option<savestate::SaveStateMeta>; savestate::SAVE_SLOT_COUNT],
    pub slots_cache_game_key: String,
    pub slot_textures: HashMap<(String, u8), Option<egui::TextureHandle>>,
    pub pending_boot_load_slot: Option<u8>,
}

impl Default for Pc98State {
    fn default() -> Self {
        Self {
            is_active: false,
            is_starting: false,
            status_message: None,
            passthrough_enabled: true,
            config: Pc98Config::default(),
            games_list: Vec::new(),
            library_revision: 0,
            is_scanning_library: false,
            scan_generation: 0,
            library_scan_rx: None,
            game_filter: String::new(),
            cached_filter_result: None,
            cached_game_key: Mutex::new(None),
            resolution: (640, 400),
            input_state: Arc::new(Mutex::new(Pc98InputState::default())),
            command_tx: None,
            event_rx: None,
            stop_requested: Arc::new(AtomicBool::new(false)),
            worker_thread: None,
            prev_modifiers: egui::Modifiers::default(),
            file_picker_rx: None,
            active_slot: 1,
            slots_cache: Default::default(),
            slots_cache_game_key: String::new(),
            slot_textures: HashMap::new(),
            pending_boot_load_slot: None,
        }
    }
}

struct LibraryScanRequest {
    generation: u64,
    games_dir: String,
    dos_hdd_path: String,
    tx: crossbeam_channel::Sender<Pc98LibraryScanResult>,
    notify_ctx: Option<egui::Context>,
}

fn execute_background_library_scan(req: LibraryScanRequest) {
    let root_path = PathBuf::from(&req.games_dir);
    let detected_dos_hdd = if req.dos_hdd_path.trim().is_empty() {
        library::detect_default_dos_hdd(&root_path).map(|p| p.to_string_lossy().to_string())
    } else {
        None
    };
    let effective_dos = detected_dos_hdd
        .as_deref()
        .unwrap_or(req.dos_hdd_path.as_str());
    let games =
        library::scan_games_directory(&root_path, effective_dos).map_err(|e| format!("{e:#}"));
    let _ = req.tx.send(Pc98LibraryScanResult {
        generation: req.generation,
        games_dir: req.games_dir,
        detected_dos_hdd,
        games,
    });
    if let Some(ctx) = req.notify_ctx {
        ctx.request_repaint();
    }
}

impl Pc98State {
    pub fn refresh_games_list(&mut self) -> Result<usize, String> {
        self.is_scanning_library = false;
        self.library_scan_rx = None;
        let dir_str = self.config.games_dir.trim().to_string();
        if dir_str.is_empty() {
            self.games_list.clear();
            self.library_revision = self.library_revision.wrapping_add(1);
            return Err("Please specify a PC-98 root games directory first.".to_string());
        }
        let root_path = PathBuf::from(&dir_str);
        if self.config.dos_hdd_path.trim().is_empty() {
            if let Some(detected_dos) = library::detect_default_dos_hdd(&root_path) {
                self.config.dos_hdd_path = detected_dos.to_string_lossy().to_string();
            }
        }
        match library::scan_games_directory(&root_path, &self.config.dos_hdd_path) {
            Ok(list) => {
                let count = list.len();
                self.games_list = list;
                self.library_revision = self.library_revision.wrapping_add(1);
                Ok(count)
            }
            Err(e) => Err(format!("{e:#}")),
        }
    }

    /// Spawns a background `"pc98-library-scan"` thread to scan `config.games_dir` without
    /// blocking the UI thread. Poll completion via `poll_library_scan()`.
    pub fn start_background_library_scan(
        &mut self,
        notify_ctx: Option<egui::Context>,
    ) -> Result<(), String> {
        let dir_str = self.config.games_dir.trim().to_string();
        if dir_str.is_empty() {
            self.games_list.clear();
            self.library_revision = self.library_revision.wrapping_add(1);
            self.is_scanning_library = false;
            self.library_scan_rx = None;
            return Err("Please specify a PC-98 root games directory first.".to_string());
        }

        self.scan_generation = self.scan_generation.wrapping_add(1);
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.library_scan_rx = Some(rx);
        self.is_scanning_library = true;

        let req = LibraryScanRequest {
            generation: self.scan_generation,
            games_dir: dir_str,
            dos_hdd_path: self.config.dos_hdd_path.clone(),
            tx,
            notify_ctx,
        };
        let spawn_res = std::thread::Builder::new()
            .name("pc98-library-scan".to_string())
            .spawn(move || execute_background_library_scan(req));

        if let Err(e) = spawn_res {
            self.is_scanning_library = false;
            self.library_scan_rx = None;
            return Err(format!("Failed to spawn PC-98 library scanner: {e}"));
        }
        Ok(())
    }

    fn apply_library_scan_result(
        &mut self,
        result: Pc98LibraryScanResult,
    ) -> Option<Result<usize, String>> {
        if result.generation != self.scan_generation
            || self.config.games_dir.trim() != result.games_dir
        {
            return None;
        }
        self.is_scanning_library = false;
        if self.config.dos_hdd_path.trim().is_empty() {
            if let Some(dos) = result.detected_dos_hdd {
                self.config.dos_hdd_path = dos;
            }
        }
        match result.games {
            Ok(list) => {
                let count = list.len();
                self.games_list = list;
                self.library_revision = self.library_revision.wrapping_add(1);
                Some(Ok(count))
            }
            Err(e) => Some(Err(e)),
        }
    }

    /// Polls any in-flight background library scan and applies the discovered games if ready.
    pub fn poll_library_scan(&mut self) -> Option<Result<usize, String>> {
        let rx = self.library_scan_rx.as_ref()?;
        match rx.try_recv() {
            Ok(result) => {
                self.library_scan_rx = None;
                self.apply_library_scan_result(result)
            }
            Err(crossbeam_channel::TryRecvError::Empty) => None,
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                self.library_scan_rx = None;
                self.is_scanning_library = false;
                None
            }
        }
    }

    /// Returns the ranked game indices matching `self.game_filter`, cached by
    /// `(library_revision, games_list.len(), game_filter)` so unchanged search text
    /// does zero re-scoring across steady-state UI frames.
    pub fn filtered_game_indices(&mut self) -> Arc<[usize]> {
        if let Some((rev, len, ref q, ref indices)) = self.cached_filter_result {
            if rev == self.library_revision
                && len == self.games_list.len()
                && q == &self.game_filter
            {
                return Arc::clone(indices);
            }
        }
        let ranked: Arc<[usize]> =
            search::filter_and_rank_games(&self.games_list, &self.game_filter).into();
        self.cached_filter_result = Some((
            self.library_revision,
            self.games_list.len(),
            self.game_filter.clone(),
            Arc::clone(&ranked),
        ));
        ranked
    }

    pub fn select_game_by_index(&mut self, index: usize) -> Result<String, String> {
        let Some(mut game) = self.games_list.get(index).cloned() else {
            return Err("Invalid game selection index.".to_string());
        };
        library::apply_game_to_config(&mut game, &mut self.config).map_err(|e| format!("{e:#}"))?;
        let title = game.title.clone();
        self.games_list[index] = game;

        if self.is_active {
            let f1 = if self.config.fdd1_path.trim().is_empty() {
                None
            } else {
                Some(PathBuf::from(self.config.fdd1_path.trim()))
            };
            let f2 = if self.config.fdd2_path.trim().is_empty() {
                None
            } else {
                Some(PathBuf::from(self.config.fdd2_path.trim()))
            };
            self.send_command(Pc98Command::MountFdd { drive: 0, path: f1 });
            self.send_command(Pc98Command::MountFdd { drive: 1, path: f2 });
        }

        Ok(title)
    }

    pub fn toggle_passthrough(&mut self) -> bool {
        self.passthrough_enabled = !self.passthrough_enabled;
        if !self.passthrough_enabled {
            self.release_all_inputs();
        }
        self.passthrough_enabled
    }

    pub fn release_all_inputs(&mut self) {
        if let Ok(mut input) = self.input_state.lock() {
            input.release_all();
        }
        self.prev_modifiers = egui::Modifiers::default();
    }

    pub fn send_command(&self, cmd: Pc98Command) {
        if let Some(ref tx) = self.command_tx {
            let _ = tx.send(cmd);
        }
    }

    pub fn request_stop(&self) {
        self.stop_requested.store(true, Ordering::Relaxed);
    }

    fn game_key_inputs_match(&self, inputs: &[String; 6]) -> bool {
        inputs[0] == self.config.games_dir
            && inputs[1] == self.config.selected_game
            && inputs[2] == self.config.fdd1_path
            && inputs[3] == self.config.hdd1_path
            && inputs[4] == self.config.cdrom_path
            && inputs[5] == self.config.fdd2_path
    }

    fn snapshot_game_key_inputs(&self) -> [String; 6] {
        [
            self.config.games_dir.clone(),
            self.config.selected_game.clone(),
            self.config.fdd1_path.clone(),
            self.config.hdd1_path.clone(),
            self.config.cdrom_path.clone(),
            self.config.fdd2_path.clone(),
        ]
    }

    pub fn current_game_key(&self) -> (String, String) {
        let Ok(mut guard) = self.cached_game_key.lock() else {
            return savestate::derive_pc98_game_key(&self.config);
        };
        if let Some((ref inputs, ref cached)) = *guard {
            if self.game_key_inputs_match(inputs) {
                return cached.clone();
            }
        }
        let computed = savestate::derive_pc98_game_key(&self.config);
        *guard = Some((self.snapshot_game_key_inputs(), computed.clone()));
        computed
    }

    pub fn ensure_slots_cache(&mut self) -> (String, String) {
        let (key, title) = self.current_game_key();
        if self.slots_cache_game_key != key {
            self.slots_cache = savestate::list_game_slots(&savestate::pc98_states_root(), &key);
            self.slots_cache_game_key = key.clone();
        }
        (key, title)
    }

    pub fn refresh_slots_cache(&mut self) {
        let (key, _) = self.current_game_key();
        self.slots_cache = savestate::list_game_slots(&savestate::pc98_states_root(), &key);
        self.slots_cache_game_key = key;
    }

    pub fn cycle_slot(&mut self, delta: i8) -> u8 {
        let count = savestate::SAVE_SLOT_COUNT as i8;
        let zero_based = (self.active_slot.saturating_sub(1) as i8).clamp(0, count - 1);
        let next = (zero_based + delta).rem_euclid(count);
        self.active_slot = (next + 1) as u8;
        self.active_slot
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pc98_current_game_key_and_filtered_indices_caching() {
        let mut state = Pc98State::default();
        assert_eq!(state.current_game_key().0, "pc98_system");

        state.config.fdd1_path = "/tmp/touhou_01.hdi".to_string();
        let first_key = state.current_game_key();
        assert_eq!(state.current_game_key(), first_key);

        state.config.fdd1_path = "/tmp/touhou_02.hdi".to_string();
        let second_key = state.current_game_key();
        assert_ne!(first_key, second_key);

        let tmp = tempfile::tempdir().unwrap();
        let gdir = tmp.path().join("Touhou");
        std::fs::create_dir_all(&gdir).unwrap();
        std::fs::write(gdir.join("game.hdi"), vec![0u8; 8192]).unwrap();

        state.config.games_dir = tmp.path().to_string_lossy().to_string();
        state.start_background_library_scan(None).unwrap();
        assert!(state.is_scanning_library);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut completed = None;
        while std::time::Instant::now() < deadline {
            if let Some(res) = state.poll_library_scan() {
                completed = Some(res);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(completed, Some(Ok(1)));
        assert!(!state.is_scanning_library);
        assert_eq!(state.library_revision, 1);

        let idx1 = state.filtered_game_indices();
        let idx2 = state.filtered_game_indices();
        assert!(Arc::ptr_eq(&idx1, &idx2));

        state.game_filter = "touhou".to_string();
        let idx3 = state.filtered_game_indices();
        assert!(!Arc::ptr_eq(&idx1, &idx3));
        assert_eq!(&*idx3, &[0]);
    }
}
