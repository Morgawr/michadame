use super::*;
use anyhow::{Context, Result};
use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn session_matches_appid(path: &Path, appid: &str) -> bool {
    match fs::read_to_string(path.join("appid")) {
        Ok(id) => id.trim() == appid,
        // Compatibility with sessions created before explicit AppID metadata.
        Err(_) => fs::read_to_string(path.join("launch.log"))
            .ok()
            .is_some_and(|log| {
                log.lines().any(|line| {
                    line.trim()
                        .strip_prefix("steam app id:")
                        .is_some_and(|id| id.trim() == appid)
                })
            }),
    }
}

fn inspect_session_candidate(
    entry: fs::DirEntry,
    appid: &str,
    alive: &impl Fn(u32, &Path) -> bool,
) -> Option<(std::time::SystemTime, PathBuf)> {
    let is_deck_dir = entry
        .file_name()
        .to_string_lossy()
        .starts_with("michadame-deck-")
        && entry.file_type().ok().is_some_and(|t| t.is_dir());
    if !is_deck_dir {
        return None;
    }
    let path = entry.path();
    let pid = read_session_pid(&path)?;
    if !alive(pid, &path)
        || !path.join("endpoints").is_file()
        || !session_matches_appid(&path, appid)
    {
        return None;
    }
    let modified = entry
        .metadata()
        .and_then(|m| m.modified())
        .unwrap_or(std::time::UNIX_EPOCH);
    Some((modified, path))
}

/// Retain private runtime metadata while the external game is running, so a
/// restarted viewer can reconnect instead of asking Steam to launch it twice.
pub fn reusable_session(
    runtime: &Path,
    appid: &str,
    alive: impl Fn(u32, &Path) -> bool,
) -> Option<PathBuf> {
    fs::read_dir(runtime)
        .ok()?
        .flatten()
        .filter_map(|entry| inspect_session_candidate(entry, appid, &alive))
        .max_by_key(|(time, _)| *time)
        .map(|(_, path)| path)
}

fn live_compositor(pid: u32, session: &Path) -> bool {
    if session.join("compositor.lock").is_file() {
        return file_is_locked(&session.join("compositor.lock"));
    }
    fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|name| name.trim() == "gamescope")
        && fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|cmd| {
            String::from_utf8_lossy(&cmd).contains(session.to_string_lossy().as_ref())
        })
}

pub(crate) fn hold_lease(path: &Path) -> Result<fs::File> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(std::io::Error::last_os_error())
            .context("Another viewer already owns this launch session");
    }
    Ok(file)
}

pub(crate) fn file_is_locked(path: &Path) -> bool {
    let Ok(file) = fs::OpenOptions::new().read(true).write(true).open(path) else {
        return false;
    };
    (unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }) != 0
        && std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock
}

#[repr(C)]
struct MichadameDeckFocusCtx {
    _private: [u8; 0],
}

extern "C" {
    fn michadame_deck_focus_ctx_create() -> *mut MichadameDeckFocusCtx;
    fn michadame_deck_focus_ctx_sync(
        ctx: *mut MichadameDeckFocusCtx,
        viewer_display: *const std::ffi::c_char,
        control_display: *const std::ffi::c_char,
        pid: u32,
        shortcut: u32,
        game: u32,
        restore: i32,
        handoff: i32,
        menu_override: *mut u32,
    ) -> i32;
    fn michadame_deck_focus_ctx_destroy(ctx: *mut MichadameDeckFocusCtx);
    fn michadame_deck_sync_focus(
        viewer_display: *const std::ffi::c_char,
        control_display: *const std::ffi::c_char,
        pid: u32,
        shortcut: u32,
        game: u32,
        restore: i32,
        handoff: i32,
        menu_override: *mut u32,
    ) -> i32;
    fn michadame_deck_tag_window(
        display: *const std::ffi::c_char,
        pid: u32,
        appid: u32,
        previous: *mut u32,
    ) -> i32;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SyncMode {
    Active { video_ready: bool },
    Restore,
}

impl SyncMode {
    fn is_restore(self) -> bool {
        matches!(self, Self::Restore)
    }

    fn handoff_enabled(self, handoff_pending: bool) -> bool {
        matches!(self, Self::Active { video_ready: true }) && handoff_pending
    }
}

struct FocusCtxHandle(*mut MichadameDeckFocusCtx);

impl FocusCtxHandle {
    fn create() -> Self {
        Self(unsafe { michadame_deck_focus_ctx_create() })
    }
}

impl Drop for FocusCtxHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                michadame_deck_focus_ctx_destroy(self.0);
            }
        }
    }
}

struct FocusSyncParams {
    viewer_display: std::ffi::CString,
    control_display: std::ffi::CString,
    pid: u32,
    shortcut: u32,
    game: u32,
}

impl FocusSyncParams {
    fn from_target(
        focus_display: Option<&str>,
        shortcut: Option<u32>,
        game: Option<u32>,
    ) -> Option<Self> {
        let (ctrl, shortcut, game) = (focus_display?, shortcut?, game?);
        let control_display = std::ffi::CString::new(ctrl).ok()?;
        let viewer_display =
            std::ffi::CString::new(std::env::var("DISPLAY").unwrap_or_default()).ok()?;
        Some(Self {
            viewer_display,
            control_display,
            pid: std::process::id(),
            shortcut,
            game,
        })
    }
}

enum FocusWorkerCmd {
    SetVideoReady(bool),
    AttachCursorMonitor(String),
    RestoreAndStop { restore_appid: Option<u32> },
}

enum BatchOutcome {
    Continue { cursor_display: Option<String> },
    Stop { restore_appid: Option<Option<u32>> },
}

struct DeckFocusShared {
    handoff_completed: AtomicBool,
    menu_focus_override: AtomicU32,
    cursor_ready: AtomicBool,
    cursor_in_flight: AtomicBool,
    pending_cursor: Mutex<Option<crate::gamescope::x11_cursor::GamescopeX11CursorMonitor>>,
}

impl DeckFocusShared {
    fn new() -> Self {
        Self {
            handoff_completed: AtomicBool::new(false),
            menu_focus_override: AtomicU32::new(0),
            cursor_ready: AtomicBool::new(false),
            cursor_in_flight: AtomicBool::new(false),
            pending_cursor: Mutex::new(None),
        }
    }
}

struct FocusWorkerLoop {
    focus_ctx: FocusCtxHandle,
    params: Option<FocusSyncParams>,
    shared: Arc<DeckFocusShared>,
    cmd_rx: crossbeam_channel::Receiver<FocusWorkerCmd>,
    video_ready: bool,
    handoff_pending: bool,
    menu_override: u32,
}

impl FocusWorkerLoop {
    fn run(mut self) {
        self.sync_step(SyncMode::Active {
            video_ready: self.video_ready,
        });
        loop {
            match self.poll_commands() {
                BatchOutcome::Continue { cursor_display } => {
                    if let Some(disp) = cursor_display {
                        self.attach_cursor_monitor(&disp);
                    }
                    self.sync_step(SyncMode::Active {
                        video_ready: self.video_ready,
                    });
                }
                BatchOutcome::Stop { restore_appid } => {
                    if let Some(appid) = restore_appid {
                        self.finish_restore(appid);
                    }
                    break;
                }
            }
        }
    }

    fn poll_commands(&mut self) -> BatchOutcome {
        let first_cmd = match self.cmd_rx.recv_timeout(Duration::from_millis(200)) {
            Ok(cmd) => cmd,
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                return BatchOutcome::Continue {
                    cursor_display: None,
                };
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                return BatchOutcome::Stop {
                    restore_appid: None,
                };
            }
        };
        let mut cursor_display = None;
        let mut restore_on_exit = None;
        for cmd in std::iter::once(first_cmd).chain(self.cmd_rx.try_iter()) {
            match cmd {
                FocusWorkerCmd::SetVideoReady(ready) => self.video_ready = ready,
                FocusWorkerCmd::AttachCursorMonitor(disp) => cursor_display = Some(disp),
                FocusWorkerCmd::RestoreAndStop { restore_appid } => {
                    restore_on_exit = Some(restore_appid);
                }
            }
        }
        if restore_on_exit.is_some() {
            BatchOutcome::Stop {
                restore_appid: restore_on_exit,
            }
        } else {
            BatchOutcome::Continue { cursor_display }
        }
    }

    fn attach_cursor_monitor(&self, display: &str) {
        if let Some(mon) = crate::gamescope::x11_cursor::GamescopeX11CursorMonitor::start(display) {
            if let Ok(mut slot) = self.shared.pending_cursor.lock() {
                *slot = Some(mon);
                self.shared.cursor_ready.store(true, Ordering::Release);
            }
        }
        self.shared.cursor_in_flight.store(false, Ordering::Release);
    }

    fn finish_restore(&mut self, restore_appid: Option<u32>) {
        self.sync_step(SyncMode::Restore);
        if let Some(appid) = restore_appid {
            let _ = tag_viewer(appid);
        }
    }

    fn sync_step(&mut self, mode: SyncMode) {
        let Some(p) = self.params.as_ref() else {
            return;
        };
        if self.focus_ctx.0.is_null() {
            return;
        }
        let prev_menu = self.menu_override;
        let rc = unsafe {
            michadame_deck_focus_ctx_sync(
                self.focus_ctx.0,
                p.viewer_display.as_ptr(),
                p.control_display.as_ptr(),
                p.pid,
                p.shortcut,
                p.game,
                mode.is_restore().into(),
                mode.handoff_enabled(self.handoff_pending).into(),
                &mut self.menu_override,
            )
        };
        if rc == 2 {
            self.handoff_pending = false;
            self.shared.handoff_completed.store(true, Ordering::Release);
            tracing::info!(
                "Steam Deck launch handed back to viewer AppId={}",
                p.shortcut
            );
        }
        self.shared
            .menu_focus_override
            .store(self.menu_override, Ordering::Release);
        log_menu_focus_transition(MenuFocusTransition {
            previous: prev_menu,
            current: self.menu_override,
        });
    }
}

struct MenuFocusTransition {
    previous: u32,
    current: u32,
}

fn log_menu_focus_transition(transition: MenuFocusTransition) {
    if transition.previous == 0 && transition.current != 0 {
        tracing::info!("Steam Deck yielded focus to Steam's system menu");
    } else if transition.previous != 0 && transition.current == 0 {
        tracing::info!("Steam Deck released its system-menu focus override");
    }
}

/// Persistent background X11 focus & cursor-attach worker (`"deck-focus-sync"`).
/// Keeps persistent X11 `Display*` handles off the 60 FPS UI thread and publishes
/// focus status and cursor monitors back via atomics / `try_lock`.
pub struct DeckFocusWorker {
    cmd_tx: Option<crossbeam_channel::Sender<FocusWorkerCmd>>,
    shared: Arc<DeckFocusShared>,
    last_video_ready: bool,
    last_cursor_display: Option<String>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl DeckFocusWorker {
    pub fn start(focus_display: Option<&str>, shortcut: Option<u32>, game: Option<u32>) -> Self {
        let params = FocusSyncParams::from_target(focus_display, shortcut, game);
        let shared = Arc::new(DeckFocusShared::new());
        let worker_shared = Arc::clone(&shared);
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded::<FocusWorkerCmd>();

        let handle = std::thread::Builder::new()
            .name("deck-focus-sync".to_string())
            .spawn(move || {
                FocusWorkerLoop {
                    focus_ctx: FocusCtxHandle::create(),
                    params,
                    shared: worker_shared,
                    cmd_rx,
                    video_ready: false,
                    handoff_pending: true,
                    menu_override: 0,
                }
                .run();
            })
            .ok();

        Self {
            cmd_tx: handle.is_some().then_some(cmd_tx),
            shared,
            last_video_ready: false,
            last_cursor_display: None,
            handle,
        }
    }

    pub fn request_cursor_monitor(&mut self, display: &str) {
        if self.shared.cursor_in_flight.load(Ordering::Acquire) {
            return;
        }
        if self.last_cursor_display.as_deref() == Some(display)
            && self.shared.cursor_ready.load(Ordering::Acquire)
        {
            return;
        }
        if let Some(ref tx) = self.cmd_tx {
            self.last_cursor_display = Some(display.to_owned());
            self.shared.cursor_in_flight.store(true, Ordering::Release);
            if tx
                .send(FocusWorkerCmd::AttachCursorMonitor(display.to_owned()))
                .is_err()
            {
                self.shared.cursor_in_flight.store(false, Ordering::Release);
            }
        }
    }

    pub fn restore_and_stop(mut self, restore_appid: Option<u32>) -> (bool, u32) {
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(FocusWorkerCmd::RestoreAndStop { restore_appid });
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        (
            self.shared.handoff_completed.load(Ordering::Acquire),
            self.shared.menu_focus_override.load(Ordering::Acquire),
        )
    }
}

impl Drop for DeckFocusWorker {
    fn drop(&mut self) {
        drop(self.cmd_tx.take());
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn take_pending_cursor(worker: &DeckFocusWorker, hook: &mut crate::gamescope::GamescopeHookState) {
    if !worker.shared.cursor_ready.load(Ordering::Acquire) {
        return;
    }
    let Ok(mut slot) = worker.shared.pending_cursor.try_lock() else {
        return;
    };
    worker.shared.cursor_ready.store(false, Ordering::Release);
    let pending = slot.take();
    if hook.x11_cursor_monitor.is_none() {
        hook.x11_cursor_monitor = pending;
    }
}

/// Non-blocking (< 1 µs) UI-thread focus state & cursor-monitor synchronization.
pub fn poll_focus_management(
    deck: &mut super::SteamDeckState,
    hook: Option<&mut crate::gamescope::GamescopeHookState>,
    video_ready: bool,
) {
    let Some(worker) = deck.focus_worker.as_mut() else {
        return;
    };
    if worker.last_video_ready != video_ready {
        worker.last_video_ready = video_ready;
        if let Some(ref tx) = worker.cmd_tx {
            let _ = tx.send(FocusWorkerCmd::SetVideoReady(video_ready));
        }
    }
    if worker.shared.handoff_completed.load(Ordering::Acquire) {
        deck.focus_handoff_pending = false;
    }
    deck.menu_focus_override = worker.shared.menu_focus_override.load(Ordering::Acquire);
    if let Some(hook) = hook {
        take_pending_cursor(worker, hook);
    }
}

pub fn tag_viewer(appid: u32) -> Option<u32> {
    let display = std::ffi::CString::new(std::env::var("DISPLAY").ok()?).ok()?;
    let mut previous = 0;
    (unsafe {
        michadame_deck_tag_window(display.as_ptr(), std::process::id(), appid, &mut previous)
    } != 0)
        .then_some(previous)
}

pub fn restore_viewer(state: &mut AppState) {
    let Some(deck) = &mut state.steam_deck else {
        return;
    };
    let restore_appid = deck.original_appid.take();
    if let Some(worker) = deck.focus_worker.take() {
        let (handed_off, menu_override) = worker.restore_and_stop(restore_appid);
        if handed_off {
            deck.focus_handoff_pending = false;
        }
        deck.menu_focus_override = menu_override;
    } else {
        sync_viewer(deck, SyncMode::Restore);
        if let Some(appid) = restore_appid {
            tag_viewer(appid);
        }
    }
}

fn session_focus_display(runtime: &Path) -> Option<String> {
    // This file belongs to the outer Game Mode session. DISPLAY in the
    // viewer's environment instead names Steam's secondary Xwayland server.
    fs::read_to_string(runtime.join("gamescope-environment"))
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("DISPLAY=").map(str::to_owned))
        .filter(|display| !display.is_empty())
}

fn sync_viewer(deck: &mut super::SteamDeckState, mode: SyncMode) {
    let (Some(display), Some(shortcut), Some(game)) =
        (&deck.focus_display, deck.original_appid, deck.game_appid)
    else {
        return;
    };
    let Ok(display) = std::ffi::CString::new(display.as_str()) else {
        return;
    };
    let Ok(viewer_display) = std::ffi::CString::new(std::env::var("DISPLAY").unwrap_or_default())
    else {
        return;
    };
    let previous_menu = deck.menu_focus_override;
    let result = unsafe {
        michadame_deck_sync_focus(
            viewer_display.as_ptr(),
            display.as_ptr(),
            std::process::id(),
            shortcut,
            game,
            mode.is_restore().into(),
            mode.handoff_enabled(deck.focus_handoff_pending).into(),
            &mut deck.menu_focus_override,
        )
    };
    if result == 2 {
        deck.focus_handoff_pending = false;
        tracing::info!("Steam Deck launch handed back to viewer AppId={shortcut}");
    }
    log_menu_focus_transition(MenuFocusTransition {
        previous: previous_menu,
        current: deck.menu_focus_override,
    });
}

fn write_helper_path(session: &Path, helper: &str) -> Result<()> {
    let path = crate::portable::helper_path(helper);
    if path.is_absolute() {
        fs::write(
            session.join(format!("{helper}.path")),
            path.as_os_str().as_encoded_bytes(),
        )?;
    }
    Ok(())
}

fn write_session_files(
    session: &Path,
    game: &crate::gamescope::steam::SteamGame,
) -> Result<PathBuf> {
    fs::write(
        session.join("capture-tag"),
        session.file_name().unwrap().as_encoded_bytes(),
    )?;
    fs::write(
        session.join("launch.log"),
        format!("Preparing Steam AppId={} ({})\n", game.appid, game.name),
    )?;
    let launcher = session.join("launcher.sh");
    fs::write(
        &launcher,
        include_str!("../../scripts/michadame-steam-deck.sh"),
    )?;
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700))?;
    // Steam is already running outside the portable viewer's environment.
    // Publish the stable helper path rather than changing Steam's library path.
    write_helper_path(session, "pactl")?;
    write_helper_path(session, "flock")?;
    // The endpoint is published from *inside* the launched Gamescope, so input
    // never guesses between the outer SteamOS compositor and the game compositor.
    fs::write(
        session.join("game.sh"),
        include_str!("../../scripts/michadame-steam-deck-game.sh"),
    )?;
    fs::write(session.join("appid"), &game.appid)?;
    Ok(launcher)
}

fn find_reusable_session(sessions: &Path, appid: &str) -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    reusable_session(sessions, appid, live_compositor)
        .or_else(|| reusable_session(&runtime, appid, live_compositor))
}

pub fn prepare(state: &mut AppState, game: &crate::gamescope::steam::SteamGame) -> Result<()> {
    let sessions = super::logging::state_dir().join("sessions");
    fs::create_dir_all(&sessions)?;
    fs::set_permissions(&sessions, fs::Permissions::from_mode(0o700))?;
    if let Some(session) = find_reusable_session(&sessions, &game.appid) {
        tracing::info!(
            "Reconnecting to running Steam game '{}' using {}",
            game.name,
            session.display()
        );
        let lease = hold_lease(&session.join("viewer.lock"))?;
        attach_session(state, game, session, lease);
        return Ok(());
    }
    let session = tempfile::Builder::new()
        .prefix("michadame-deck-")
        .tempdir_in(sessions)?;
    let lease = hold_lease(&session.path().join("viewer.lock"))?;
    let launcher = write_session_files(session.path(), game)?;
    crate::gamescope::steam::launch_steam_deck_game(game, &launcher.to_string_lossy())
        .context("Could not launch Steam game")?;
    attach_session(state, game, session.keep(), lease);
    Ok(())
}

fn configure_focus_tracking(deck: &mut super::SteamDeckState, game_appid: Option<u32>) {
    // STEAM_GAME is normally absent on the original window: Gamescope derives
    // its AppID from the process. Saving that missing property as zero cannot
    // restore the shortcut's identity after the game exits.
    deck.original_appid = std::env::var("SteamAppId")
        .ok()
        .and_then(|appid| appid.parse().ok())
        .filter(|appid| *appid != 0);
    deck.game_appid = game_appid;
    deck.focus_display = std::env::var_os("XDG_RUNTIME_DIR")
        .and_then(|runtime| session_focus_display(Path::new(&runtime)));
    if let Some(shortcut) = deck.original_appid {
        tag_viewer(shortcut);
        tracing::info!(
            "Steam Deck viewer retains Steam AppId={shortcut} and its controller layout"
        );
    }
    deck.focus_handoff_pending = true;
    deck.menu_focus_override = 0;
    deck.focus_worker = Some(DeckFocusWorker::start(
        deck.focus_display.as_deref(),
        deck.original_appid,
        deck.game_appid,
    ));
}

fn attach_session(
    state: &mut AppState,
    game: &crate::gamescope::steam::SteamGame,
    session: PathBuf,
    lease: fs::File,
) {
    let deck = state.steam_deck.as_mut().unwrap();
    deck.session = Some(session);
    deck.viewer_lease = Some(lease);
    deck.capture_target = None;
    deck.game_display = None;
    deck.launch_started = Some(Instant::now());
    deck.last_launch_poll = None;
    deck.capture_scan = None;
    deck.video_capture = None;
    deck.capture_error = None;
    deck.capture_failures = 0;
    deck.gamepad = None;
    deck.forwarded_modifiers_mask = 0;
    deck.focus_worker = None;
    configure_focus_tracking(deck, game.appid.parse().ok());
}

fn prop_u64(value: &serde_json::Value) -> Option<u64> {
    value.as_u64().or_else(|| value.as_str()?.parse().ok())
}

/// Resolve the video source by its owning compositor PID, following client.id
/// when PipeWire puts process properties on the client instead of the node.
#[cfg(test)]
pub fn capture_target(bytes: &[u8], pid: u32) -> Option<String> {
    capture_target_for_session(bytes, Some(pid), None)
}

pub(crate) fn capture_target_for_session(
    bytes: &[u8],
    pid: Option<u32>,
    tag: Option<&str>,
) -> Option<String> {
    let objects: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let objects = objects.as_array()?;
    objects.iter().find_map(|node| {
        let props = &node["info"]["props"];
        if props["node.name"].as_str() != Some("gamescope")
            || props["media.class"].as_str() != Some("Video/Source")
        {
            return None;
        }
        let client = prop_u64(&props["client.id"])
            .and_then(|id| objects.iter().find(|o| prop_u64(&o["id"]) == Some(id)));
        let owner = prop_u64(&props["application.process.id"]).or_else(|| {
            client.and_then(|c| prop_u64(&c["info"]["props"]["application.process.id"]))
        });
        let matches = if let Some(tag) = tag {
            props["michadame.deck.session"].as_str().or_else(|| {
                client.and_then(|c| c["info"]["props"]["michadame.deck.session"].as_str())
            }) == Some(tag)
        } else {
            pid.is_some_and(|pid| owner == Some(pid as u64))
        };
        if !matches {
            return None;
        }
        prop_u64(&props["object.serial"]).map(|serial| serial.to_string())
    })
}

fn read_session_pid(session: &Path) -> Option<u32> {
    fs::read_to_string(session.join("gamescope.pid"))
        .ok()
        .and_then(|pid| pid.trim().parse().ok())
}

struct SessionEndpoints {
    wayland: String,
    display: String,
    private_socket: bool,
}

fn read_session_endpoints(session: &Path) -> Option<SessionEndpoints> {
    let endpoints = fs::read_to_string(session.join("endpoints")).ok()?;
    let mut lines = endpoints.lines();
    let (wayland, display) = (lines.next()?, lines.next()?);
    let wayland_path = Path::new(wayland);
    let private_socket =
        wayland_path.is_absolute() && wayland_path.starts_with(session.join("runtime"));
    if !private_socket && !wayland.starts_with("gamescope-") {
        return None;
    }
    Some(SessionEndpoints {
        wayland: wayland.to_owned(),
        display: display.to_owned(),
        private_socket,
    })
}

fn resolve_ei_socket(endpoints: &SessionEndpoints) -> Option<PathBuf> {
    let ei_name = format!("{}-ei", endpoints.wayland);
    if endpoints.private_socket {
        return Some(PathBuf::from(ei_name));
    }
    std::env::var_os("XDG_RUNTIME_DIR").map(|runtime| PathBuf::from(runtime).join(ei_name))
}

fn ensure_cursor_monitor(
    deck: &mut super::SteamDeckState,
    hook: &crate::gamescope::GamescopeHookState,
    display: &str,
) {
    if hook.x11_cursor_monitor.is_some() {
        return;
    }
    let worker = deck.focus_worker.get_or_insert_with(|| {
        DeckFocusWorker::start(
            deck.focus_display.as_deref(),
            deck.original_appid,
            deck.game_appid,
        )
    });
    worker.request_cursor_monitor(display);
}

fn connect_session_endpoints(
    deck: &mut super::SteamDeckState,
    hook: &mut crate::gamescope::GamescopeHookState,
    session: &Path,
) {
    // Wait for the launched game, never connect to SteamOS's EIS socket.
    let Some(endpoints) = read_session_endpoints(session) else {
        return;
    };
    if hook.input_client.is_none() {
        deck.forwarded_modifiers_mask = 0;
        hook.input_client = resolve_ei_socket(&endpoints).and_then(|socket| {
            crate::gamescope::input::GamescopeInputClient::connect_to(&socket).ok()
        });
    }
    ensure_cursor_monitor(deck, hook, &endpoints.display);
    deck.game_display = Some(endpoints.display);
}

fn poll_capture_scan(deck: &mut super::SteamDeckState) {
    let Some(rx) = &deck.capture_scan else {
        return;
    };
    if let Ok(target) = rx.try_recv() {
        deck.capture_target = target;
        deck.capture_scan = None;
    }
}

fn maybe_spawn_capture_scan(
    deck: &mut super::SteamDeckState,
    ctx: &egui::Context,
    session: &Path,
    pid: u32,
) {
    if deck.capture_target.is_some() || deck.capture_scan.is_some() {
        return;
    }
    let tag = fs::read_to_string(session.join("capture-tag")).ok();
    let (tx, rx) = crossbeam_channel::bounded(1);
    deck.capture_scan = Some(rx);
    let repaint = ctx.clone();
    std::thread::spawn(move || {
        let target =
            crate::gamescope::video::run_pw_dump_with_timeout(None, Duration::from_secs(1))
                .and_then(|bytes| capture_target_for_session(&bytes, Some(pid), tag.as_deref()));
        let _ = tx.send(target);
        repaint.request_repaint();
    });
}

fn handle_dead_compositor(
    state: &mut AppState,
    ctx: &egui::Context,
    had_capture: bool,
    log: &Path,
) {
    state.stop_stream(ctx);
    state.steam_deck.as_mut().unwrap().tab = Tab::Game;
    if had_capture {
        state.info("Steam game closed.");
    } else {
        state.error(format!(
            "Gamescope exited before capture started. Launch log: {}",
            log.display()
        ));
    }
}

pub fn poll(state: &mut AppState, ctx: &egui::Context) {
    let video_ready = state.latest_frame.is_some();
    let Some(deck) = &mut state.steam_deck else {
        return;
    };
    let Some(session) = deck.session.clone() else {
        return;
    };
    poll_capture_scan(deck);
    let Some(hook) = &mut state.gamescope_hook else {
        poll_focus_management(deck, None, video_ready);
        return;
    };
    poll_focus_management(deck, Some(hook), video_ready);
    if deck
        .last_launch_poll
        .is_some_and(|last| last.elapsed() < Duration::from_millis(500))
    {
        return;
    }
    deck.last_launch_poll = Some(Instant::now());
    let pid = read_session_pid(&session);
    if pid.is_some_and(|pid| !live_compositor(pid, &session)) {
        handle_dead_compositor(state, ctx, video_ready, &session.join("launch.log"));
        return;
    }
    connect_session_endpoints(deck, hook, &session);
    if let Some(pid) = pid {
        maybe_spawn_capture_scan(deck, ctx, &session, pid);
    }
    ctx.request_repaint_after(Duration::from_millis(250));
}
