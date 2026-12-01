use std::ffi::{c_char, c_int, c_ulong, c_void, CString};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[repr(C)]
struct CGamescopeX11CursorMonitor {
    _unused: [u8; 0],
}

#[repr(C)]
pub struct CGamescopeX11CursorImage {
    pub width: u16,
    pub height: u16,
    pub xhot: u16,
    pub yhot: u16,
    pub cursor_serial: c_ulong,
    pub rgba_pixels: *const u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GameCursorImage {
    pub width: u32,
    pub height: u32,
    pub xhot: u32,
    pub yhot: u32,
    pub cursor_serial: u64,
    pub rgba_pixels: Vec<u8>,
}

type CGamescopeX11CursorCb = unsafe extern "C" fn(
    is_hidden: c_int,
    image: *const CGamescopeX11CursorImage,
    user_data: *mut c_void,
);

extern "C" {
    fn gamescope_x11_cursor_monitor_start(
        display_name: *const c_char,
        cb: CGamescopeX11CursorCb,
        user_data: *mut c_void,
    ) -> *mut CGamescopeX11CursorMonitor;

    fn gamescope_x11_cursor_monitor_stop(monitor: *mut CGamescopeX11CursorMonitor);
}

struct CursorMonitorShared {
    is_cursor_hidden: AtomicBool,
    is_disconnected: AtomicBool,
    cursor_image: Mutex<Option<Arc<GameCursorImage>>>,
}

struct CursorMonitorControl {
    monitor: *mut CGamescopeX11CursorMonitor,
    callback_raw: *mut Arc<CursorMonitorShared>,
    stopped: bool,
}

unsafe impl Send for CursorMonitorControl {}

pub struct GamescopeX11CursorMonitor {
    control: Arc<Mutex<CursorMonitorControl>>,
    shared: Arc<CursorMonitorShared>,
}

unsafe impl Send for GamescopeX11CursorMonitor {}
unsafe impl Sync for GamescopeX11CursorMonitor {}

unsafe fn decode_cursor_image(
    image: *const CGamescopeX11CursorImage,
) -> Option<Arc<GameCursorImage>> {
    if image.is_null() {
        return None;
    }
    let img = &*image;
    if img.width == 0 || img.height == 0 || img.rgba_pixels.is_null() {
        return None;
    }
    let count = (img.width as usize) * (img.height as usize) * 4;
    let slice = std::slice::from_raw_parts(img.rgba_pixels, count);
    Some(Arc::new(GameCursorImage {
        width: img.width as u32,
        height: img.height as u32,
        xhot: img.xhot as u32,
        yhot: img.yhot as u32,
        cursor_serial: img.cursor_serial,
        rgba_pixels: slice.to_vec(),
    }))
}

fn handle_cursor_disconnect(shared: &CursorMonitorShared) {
    shared.is_cursor_hidden.store(false, Ordering::Release);
    shared.is_disconnected.store(true, Ordering::Release);
    *shared.cursor_image.lock().unwrap() = None;
    tracing::info!("Gamescope X11 display disconnected; cursor monitor stopped");
}

fn apply_cursor_update(
    shared: &CursorMonitorShared,
    hidden: bool,
    image: Option<Arc<GameCursorImage>>,
) {
    shared.is_cursor_hidden.store(hidden, Ordering::Release);
    if hidden {
        *shared.cursor_image.lock().unwrap() = None;
        tracing::info!("Gamescope X11 cursor visibility: hidden=true");
        return;
    }
    if let Some(game_img) = image {
        tracing::info!(
            "Gamescope X11 cursor visibility: hidden=false, serial={}, size={}x{}, hotspot=({},{})",
            game_img.cursor_serial,
            game_img.width,
            game_img.height,
            game_img.xhot,
            game_img.yhot
        );
        *shared.cursor_image.lock().unwrap() = Some(game_img);
    }
}

unsafe extern "C" fn on_cursor_changed(
    is_hidden: c_int,
    image: *const CGamescopeX11CursorImage,
    user_data: *mut c_void,
) {
    if user_data.is_null() {
        return;
    }
    let shared = &*(user_data as *const Arc<CursorMonitorShared>);
    if is_hidden < 0 {
        handle_cursor_disconnect(shared);
        return;
    }
    let hidden = is_hidden != 0;
    let decoded = if hidden {
        None
    } else {
        decode_cursor_image(image)
    };
    apply_cursor_update(shared, hidden, decoded);
}

impl Drop for GamescopeX11CursorMonitor {
    fn drop(&mut self) {
        let (monitor, callback_raw) = {
            let mut guard = self
                .control
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.stopped = true;
            let mon = guard.monitor;
            let cb_raw = guard.callback_raw;
            guard.monitor = std::ptr::null_mut();
            guard.callback_raw = std::ptr::null_mut();
            (mon, cb_raw)
        };
        if !monitor.is_null() {
            unsafe {
                gamescope_x11_cursor_monitor_stop(monitor);
            }
        }
        if !callback_raw.is_null() {
            unsafe {
                drop(Box::from_raw(callback_raw));
            }
        }
    }
}

impl GamescopeX11CursorMonitor {
    pub fn start(display_name: &str) -> Option<Self> {
        let shared = Arc::new(CursorMonitorShared {
            is_cursor_hidden: AtomicBool::new(false),
            is_disconnected: AtomicBool::new(false),
            cursor_image: Mutex::new(None),
        });
        let c_display = CString::new(display_name).ok()?;
        let callback_raw = Box::into_raw(Box::new(Arc::clone(&shared)));
        let monitor = unsafe {
            gamescope_x11_cursor_monitor_start(
                c_display.as_ptr(),
                on_cursor_changed,
                callback_raw as *mut c_void,
            )
        };

        if monitor.is_null() {
            unsafe {
                drop(Box::from_raw(callback_raw));
            }
            None
        } else {
            Some(Self {
                control: Arc::new(Mutex::new(CursorMonitorControl {
                    monitor,
                    callback_raw,
                    stopped: false,
                })),
                shared,
            })
        }
    }

    /// Returns immediately on the UI thread and runs `/proc` Gamescope Xwayland discovery +
    /// `gamescope_x11_cursor_monitor_start` on a background thread.
    pub fn start_auto() -> Self {
        let shared = Arc::new(CursorMonitorShared {
            is_cursor_hidden: AtomicBool::new(false),
            is_disconnected: AtomicBool::new(false),
            cursor_image: Mutex::new(None),
        });
        let control = Arc::new(Mutex::new(CursorMonitorControl {
            monitor: std::ptr::null_mut(),
            callback_raw: std::ptr::null_mut(),
            stopped: false,
        }));

        let shared_bg = Arc::clone(&shared);
        let control_bg = Arc::clone(&control);
        let spawn_res = std::thread::Builder::new()
            .name("gamescope-x11-cursor-auto".to_string())
            .spawn(move || run_auto_discovery(shared_bg, control_bg));

        if spawn_res.is_err() {
            shared.is_disconnected.store(true, Ordering::Release);
        }

        Self { control, shared }
    }

    pub fn is_cursor_hidden(&self) -> bool {
        self.shared.is_cursor_hidden.load(Ordering::Acquire)
    }

    pub fn is_disconnected(&self) -> bool {
        self.shared.is_disconnected.load(Ordering::Acquire)
    }

    pub fn cursor_image(&self) -> Option<Arc<GameCursorImage>> {
        self.shared.cursor_image.lock().unwrap().clone()
    }

    #[cfg(test)]
    pub fn dummy_for_test(hidden: bool, image: Option<GameCursorImage>) -> Self {
        let shared = Arc::new(CursorMonitorShared {
            is_cursor_hidden: AtomicBool::new(hidden),
            is_disconnected: AtomicBool::new(false),
            cursor_image: Mutex::new(image.map(Arc::new)),
        });
        Self {
            control: Arc::new(Mutex::new(CursorMonitorControl {
                monitor: std::ptr::null_mut(),
                callback_raw: std::ptr::null_mut(),
                stopped: false,
            })),
            shared,
        }
    }

    #[cfg(test)]
    pub fn set_hidden_for_test(&self, hidden: bool) {
        self.shared
            .is_cursor_hidden
            .store(hidden, Ordering::Release);
    }

    #[cfg(test)]
    pub fn set_image_for_test(&self, image: Option<GameCursorImage>) {
        *self.shared.cursor_image.lock().unwrap() = image.map(Arc::new);
    }
}

fn is_monitor_stopped(control: &Mutex<CursorMonitorControl>) -> bool {
    control
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .stopped
}

fn attach_auto_monitor(
    shared: &Arc<CursorMonitorShared>,
    control: &Mutex<CursorMonitorControl>,
    display_name: &str,
) -> bool {
    let Ok(c_display) = CString::new(display_name) else {
        return false;
    };
    let callback_raw = Box::into_raw(Box::new(Arc::clone(shared)));
    let monitor = unsafe {
        gamescope_x11_cursor_monitor_start(
            c_display.as_ptr(),
            on_cursor_changed,
            callback_raw as *mut c_void,
        )
    };
    if monitor.is_null() {
        unsafe { drop(Box::from_raw(callback_raw)) };
        return false;
    }
    let mut guard = control.lock().unwrap_or_else(|e| e.into_inner());
    if guard.stopped {
        drop(guard);
        unsafe {
            gamescope_x11_cursor_monitor_stop(monitor);
            drop(Box::from_raw(callback_raw));
        }
        return true;
    }
    tracing::info!("Found Gamescope X11 display: {display_name}, started cursor monitor");
    guard.monitor = monitor;
    guard.callback_raw = callback_raw;
    true
}

fn run_auto_discovery(shared: Arc<CursorMonitorShared>, control: Arc<Mutex<CursorMonitorControl>>) {
    if is_monitor_stopped(&control) {
        return;
    }
    if let Some(disp) = find_gamescope_x_display() {
        if is_monitor_stopped(&control) || attach_auto_monitor(&shared, &control, &disp) {
            return;
        }
    }
    // Back off briefly before marking disconnected so callers never spin-spawn threads.
    for _ in 0..4 {
        if is_monitor_stopped(&control) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if !is_monitor_stopped(&control) {
        shared.is_disconnected.store(true, Ordering::Release);
    }
}

fn env_display_override() -> Option<String> {
    ["MICHADAME_GAMESCOPE_DISPLAY", "GAMESCOPE_DISPLAY"]
        .into_iter()
        .find_map(|key| {
            let value = std::env::var(key).ok()?;
            let trimmed = value.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })
}

fn parent_pid(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(PathBuf::from(format!("/proc/{pid}/stat"))).ok()?;
    let rparen = stat.rfind(')')?;
    let ppid_field = stat[rparen + 1..].split_whitespace().nth(1)?;
    let ppid = ppid_field.parse::<u32>().ok()?;
    (ppid > 1).then_some(ppid)
}

fn is_process_gamescope(pid: u32) -> bool {
    let comm_matches = std::fs::read_to_string(PathBuf::from(format!("/proc/{pid}/comm")))
        .is_ok_and(|pcomm| pcomm.trim().contains("gamescope"));
    if comm_matches {
        return true;
    }
    std::fs::read(PathBuf::from(format!("/proc/{pid}/cmdline")))
        .is_ok_and(|bytes| String::from_utf8_lossy(&bytes).contains("gamescope"))
}

fn has_gamescope_ancestor(start_pid: u32) -> bool {
    let mut curr_pid = start_pid;
    for _ in 0..4 {
        let Some(ppid) = parent_pid(curr_pid) else {
            return false;
        };
        if is_process_gamescope(ppid) {
            return true;
        }
        curr_pid = ppid;
    }
    false
}

fn has_gamescope_environ(proc_path: &std::path::Path) -> bool {
    let Ok(environ_bytes) = std::fs::read(proc_path.join("environ")) else {
        return false;
    };
    let environ_lossy = String::from_utf8_lossy(&environ_bytes);
    environ_lossy.contains("GAMESCOPE_")
        || environ_lossy.contains("LIBEI_SOCKET=gamescope")
        || environ_lossy.contains("michadame_gamescope")
}

fn is_gamescope_xwayland(proc_path: &std::path::Path, pid: u32, cmdline_lossy: &str) -> bool {
    if has_gamescope_ancestor(pid) {
        return true;
    }
    if cmdline_lossy.contains("-force-xrandr-emulation") || cmdline_lossy.contains("gamescope") {
        return true;
    }
    has_gamescope_environ(proc_path)
}

fn parse_display_arg(part: &[u8], host_disp: Option<&str>) -> Option<(u32, String)> {
    let s = String::from_utf8_lossy(part);
    let num_str = s.strip_prefix(':')?;
    if num_str.is_empty() || !num_str.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if host_disp == Some(s.as_ref()) {
        return None;
    }
    let num = num_str.parse::<u32>().ok()?;
    Some((num, s.to_string()))
}

fn collect_proc_display_candidates(
    entry: &std::fs::DirEntry,
    host_disp: Option<&str>,
) -> Vec<(u32, String)> {
    let file_name = entry.file_name();
    let pid_str = file_name.to_string_lossy();
    let Ok(pid) = pid_str.parse::<u32>() else {
        return Vec::new();
    };
    let proc_path = entry.path();
    let Ok(comm) = std::fs::read_to_string(proc_path.join("comm")) else {
        return Vec::new();
    };
    if comm.trim() != "Xwayland" {
        return Vec::new();
    }
    let cmdline_bytes = std::fs::read(proc_path.join("cmdline")).unwrap_or_default();
    let cmdline_lossy = String::from_utf8_lossy(&cmdline_bytes);
    if !is_gamescope_xwayland(&proc_path, pid, &cmdline_lossy) {
        return Vec::new();
    }
    cmdline_bytes
        .split(|&b| b == 0)
        .filter_map(|part| parse_display_arg(part, host_disp))
        .collect()
}

/// Discovers the X11 display number allocated by Gamescope for its nested Xwayland instance.
pub fn find_gamescope_x_display() -> Option<String> {
    if let Some(override_disp) = env_display_override() {
        return Some(override_disp);
    }
    let host_disp = std::env::var("DISPLAY").ok();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return None;
    };
    let mut candidates: Vec<(u32, String)> = entries
        .flatten()
        .flat_map(|entry| collect_proc_display_candidates(&entry, host_disp.as_deref()))
        .collect();
    candidates.sort_by_key(|(num, _)| std::cmp::Reverse(*num));
    candidates.into_iter().next().map(|(_, disp)| disp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_find_gamescope_x_display_override() {
        std::env::set_var("MICHADAME_GAMESCOPE_DISPLAY", ":99");
        assert_eq!(find_gamescope_x_display(), Some(":99".to_string()));
        std::env::remove_var("MICHADAME_GAMESCOPE_DISPLAY");
    }

    #[test]
    fn test_c_cursor_image_layout() {
        assert_eq!(std::mem::size_of::<CGamescopeX11CursorImage>(), 24);
        assert_eq!(std::mem::align_of::<CGamescopeX11CursorImage>(), 8);
    }

    #[test]
    fn test_on_cursor_changed_callback() {
        let shared = Arc::new(CursorMonitorShared {
            is_cursor_hidden: AtomicBool::new(true),
            is_disconnected: AtomicBool::new(false),
            cursor_image: Mutex::new(None),
        });
        let user_data = &shared as *const Arc<CursorMonitorShared> as *mut c_void;

        let dummy_pixels = [255u8, 0, 0, 255, 0, 255, 0, 255]; // 2x1 pixels
        let c_img = CGamescopeX11CursorImage {
            width: 2,
            height: 1,
            xhot: 1,
            yhot: 0,
            cursor_serial: 42,
            rgba_pixels: dummy_pixels.as_ptr(),
        };

        // Notify visible
        unsafe {
            on_cursor_changed(0, &c_img, user_data);
        }

        assert!(!shared.is_cursor_hidden.load(Ordering::Acquire));
        assert!(!shared.is_disconnected.load(Ordering::Acquire));
        let img = shared
            .cursor_image
            .lock()
            .unwrap()
            .clone()
            .expect("cursor image");
        assert_eq!(img.width, 2);
        assert_eq!(img.height, 1);
        assert_eq!(img.xhot, 1);
        assert_eq!(img.yhot, 0);
        assert_eq!(img.cursor_serial, 42);
        assert_eq!(img.rgba_pixels, dummy_pixels.to_vec());

        // Notify hidden
        unsafe {
            on_cursor_changed(1, std::ptr::null(), user_data);
        }
        assert!(shared.is_cursor_hidden.load(Ordering::Acquire));
        assert!(shared.cursor_image.lock().unwrap().is_none());

        // Notify disconnected (-1) -> must reset cursor hidden state so cursor isn't left locked
        unsafe {
            on_cursor_changed(-1, std::ptr::null(), user_data);
        }
        assert!(!shared.is_cursor_hidden.load(Ordering::Acquire));
        assert!(shared.is_disconnected.load(Ordering::Acquire));
        assert!(shared.cursor_image.lock().unwrap().is_none());
    }

    #[test]
    fn test_cursor_monitor_survives_x_server_shutdown() {
        use std::io::Read;
        use std::os::unix::io::{FromRawFd, IntoRawFd};
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let mut pipe_fds = [0i32; 2];
        if unsafe { libc::pipe(pipe_fds.as_mut_ptr()) } != 0 {
            return;
        }
        let read_fd = pipe_fds[0];
        let write_fd = pipe_fds[1];

        // Clear FD_CLOEXEC on write_fd so Xvfb -displayfd can write to it
        unsafe {
            let flags = libc::fcntl(write_fd, libc::F_GETFD);
            if flags >= 0 {
                libc::fcntl(write_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
            }
        }

        let child = Command::new("Xvfb")
            .args([
                "-displayfd",
                &write_fd.to_string(),
                "-screen",
                "0",
                "640x480x24",
                "-nolisten",
                "tcp",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        unsafe {
            libc::close(write_fd);
        }

        let Ok(mut xvfb) = child else {
            unsafe {
                libc::close(read_fd);
            }
            return;
        };

        let mut file = unsafe { std::fs::File::from_raw_fd(read_fd) };
        let mut disp_num = String::new();
        let mut buf = [0u8; 32];
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    disp_num.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if disp_num.contains('\n') {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = file.into_raw_fd();
        unsafe {
            libc::close(read_fd);
        }

        let disp_num = disp_num.trim();
        if disp_num.is_empty() {
            let _ = xvfb.kill();
            let _ = xvfb.wait();
            return;
        }
        let display = format!(":{disp_num}");

        let monitor = GamescopeX11CursorMonitor::start(&display).expect("start cursor monitor");

        // Wait until the monitor connects and performs its initial cursor query
        let connect_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < connect_deadline {
            if monitor.is_cursor_hidden() || monitor.cursor_image().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!monitor.is_disconnected());

        // Simulate cursor hidden right before the game/Xwayland server exits
        monitor.set_hidden_for_test(true);
        assert!(monitor.is_cursor_hidden());

        // Abruptly terminate the X server (simulating Gamescope shutting down :3)
        let _ = xvfb.kill();
        let _ = xvfb.wait();

        // Wait for the monitor thread to detect the broken X connection without calling exit(1)
        let disconnect_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < disconnect_deadline && !monitor.is_disconnected() {
            std::thread::sleep(Duration::from_millis(20));
        }

        assert!(
            monitor.is_disconnected(),
            "Cursor monitor should detect X server shutdown cleanly"
        );
        assert!(
            !monitor.is_cursor_hidden(),
            "Cursor hidden state must be reset to false when X server shuts down"
        );
        assert!(monitor.cursor_image().is_none());

        drop(monitor);
    }

    #[test]
    fn test_start_auto_immediate_drop_and_disconnect_backoff() {
        // Immediate drop while background discovery is in flight must be race-free.
        let m_fast = GamescopeX11CursorMonitor::start_auto();
        drop(m_fast);

        let m_wait = GamescopeX11CursorMonitor::start_auto();
        assert!(!m_wait.is_cursor_hidden());
        drop(m_wait);
    }
}
