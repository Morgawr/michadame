//! Dedicated DualSense / DualSense Edge 1:1 controller monitor and feedback bridge.
//!
//! Strictly accepts ONLY Sony PS5 DualSense (`054c:0ce6`) and DualSense Edge (`054c:0df2`)
//! controllers over USB or Bluetooth. All SDL2 controller & USB-haptics calls are isolated
//! on a single worker thread for thread safety.

use crossbeam_channel::{Receiver, Sender};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[cfg(feature = "ps5-remote-play")]
use super::ffi;

pub const PS5_CONTROLLER_REQUIRED_ERROR: &str = "connect a PS5 controller";

pub const SONY_VENDOR_ID: u16 = 0x054c;
pub const DUALSENSE_PRODUCT_ID: u16 = 0x0ce6;
pub const DUALSENSE_EDGE_PRODUCT_ID: u16 = 0x0df2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UsbDeviceId {
    pub vendor_id: u16,
    pub product_id: u16,
}

pub fn is_supported_ps5_controller_vid_pid(device: UsbDeviceId) -> bool {
    device.vendor_id == SONY_VENDOR_ID
        && matches!(
            device.product_id,
            DUALSENSE_PRODUCT_ID | DUALSENSE_EDGE_PRODUCT_ID
        )
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ps5DualSenseStatus {
    pub connected: bool,
    pub is_edge: bool,
    pub is_wireless: bool,
    pub haptics_audio_connected: bool,
    pub vendor_id: u16,
    pub product_id: u16,
    pub name: String,
}

impl Ps5DualSenseStatus {
    pub fn usb_id(&self) -> UsbDeviceId {
        UsbDeviceId {
            vendor_id: self.vendor_id,
            product_id: self.product_id,
        }
    }

    pub fn short_label(&self) -> String {
        if !self.connected {
            return "No PS5 Controller".to_string();
        }
        let model = if self.is_edge {
            "DualSense Edge"
        } else {
            "DualSense"
        };
        let transport = if self.is_wireless { "Bluetooth" } else { "USB" };
        if self.haptics_audio_connected {
            format!("{model} ({transport} + Haptics)")
        } else {
            format!("{model} ({transport})")
        }
    }
}

pub enum ControllerCommand {
    AttachSession {
        session_ptr: usize,
        enable_haptics: bool,
        ack: Sender<()>,
    },
    DetachSession {
        ack: Sender<()>,
    },
    SetRumble {
        left: u8,
        right: u8,
    },
    SetTriggerEffects {
        type_left: u8,
        left: [u8; 10],
        type_right: u8,
        right: [u8; 10],
    },
    SetLed {
        r: u8,
        g: u8,
        b: u8,
    },
    SetPlayerIndex(u8),
    SetHapticIntensity(i32),
    SetTriggerIntensity(i32),
    ResetMotion,
    PushHaptics(Vec<u8>),
    Shutdown,
}

#[derive(Clone)]
pub struct DualSenseBridgeHandle {
    tx: Sender<ControllerCommand>,
    connected: Arc<AtomicBool>,
    status: Arc<Mutex<Ps5DualSenseStatus>>,
}

impl DualSenseBridgeHandle {
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    pub fn status(&self) -> Ps5DualSenseStatus {
        self.status.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn attach_session(&self, session_ptr: usize, enable_haptics: bool) {
        let (ack_tx, ack_rx) = crossbeam_channel::bounded(1);
        if self
            .tx
            .send(ControllerCommand::AttachSession {
                session_ptr,
                enable_haptics,
                ack: ack_tx,
            })
            .is_ok()
        {
            let _ = ack_rx.recv_timeout(Duration::from_secs(2));
        }
    }

    pub fn detach_session(&self) {
        let (ack_tx, ack_rx) = crossbeam_channel::bounded(1);
        if self
            .tx
            .send(ControllerCommand::DetachSession { ack: ack_tx })
            .is_ok()
        {
            let _ = ack_rx.recv_timeout(Duration::from_secs(2));
        }
    }

    pub fn send_effect(&self, cmd: ControllerCommand) {
        let _ = self.tx.try_send(cmd);
    }
}

pub struct DualSenseMonitor {
    handle: DualSenseBridgeHandle,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

struct DualSenseWorkerContext {
    rx: Receiver<ControllerCommand>,
    stop_flag: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    #[cfg(feature = "ps5-remote-play")]
    status: Arc<Mutex<Ps5DualSenseStatus>>,
    #[cfg(feature = "ps5-remote-play")]
    request_repaint: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl DualSenseMonitor {
    pub fn start(request_repaint: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        // Bounded queue prevents unbounded memory growth if haptics audio arrives faster than consumed.
        let (tx, rx) = crossbeam_channel::bounded::<ControllerCommand>(128);
        let connected = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(Ps5DualSenseStatus::default()));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let handle = DualSenseBridgeHandle {
            tx,
            connected: Arc::clone(&connected),
            status: Arc::clone(&status),
        };

        #[cfg(not(feature = "ps5-remote-play"))]
        let _ = request_repaint;

        let worker_ctx = DualSenseWorkerContext {
            rx,
            stop_flag: Arc::clone(&stop_flag),
            connected: Arc::clone(&connected),
            #[cfg(feature = "ps5-remote-play")]
            status: Arc::clone(&status),
            #[cfg(feature = "ps5-remote-play")]
            request_repaint,
        };

        let worker = thread::Builder::new()
            .name("ps5-dualsense-monitor".to_string())
            .spawn(move || run_dualsense_thread(worker_ctx))
            .ok();

        Self {
            handle,
            stop_flag,
            worker,
        }
    }

    pub fn handle(&self) -> DualSenseBridgeHandle {
        self.handle.clone()
    }

    pub fn is_connected(&self) -> bool {
        self.handle.is_connected()
    }

    pub fn status(&self) -> Ps5DualSenseStatus {
        self.handle.status()
    }
}

impl Drop for DualSenseMonitor {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        let _ = self.handle.tx.try_send(ControllerCommand::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(feature = "ps5-remote-play")]
fn status_from_raw(raw: &ffi::RawDualSenseInfo) -> Ps5DualSenseStatus {
    Ps5DualSenseStatus {
        connected: raw.connected,
        is_edge: raw.is_edge,
        is_wireless: raw.is_wireless,
        haptics_audio_connected: raw.haptics_audio_connected,
        vendor_id: raw.vendor_id,
        product_id: raw.product_id,
        name: ffi::c_char_buf_to_string(&raw.name),
    }
}

#[cfg(feature = "ps5-remote-play")]
fn drain_pending_commands(
    ds: *mut ffi::MichadameDualSense,
    ctx: &DualSenseWorkerContext,
    active_session_ptr: &mut usize,
) -> bool {
    let wait = if *active_session_ptr != 0 {
        Duration::from_millis(4)
    } else {
        Duration::from_millis(200)
    };

    let first = match ctx.rx.recv_timeout(wait) {
        Ok(cmd) => cmd,
        Err(crossbeam_channel::RecvTimeoutError::Timeout) => return false,
        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return true,
    };

    if handle_cmd(ds, first, active_session_ptr) {
        return true;
    }
    while let Ok(cmd) = ctx.rx.try_recv() {
        if handle_cmd(ds, cmd, active_session_ptr) {
            ctx.stop_flag.store(true, Ordering::Release);
            return true;
        }
    }
    false
}

#[cfg(feature = "ps5-remote-play")]
fn poll_and_publish_status(
    ds: *mut ffi::MichadameDualSense,
    active_session_ptr: usize,
    ctx: &DualSenseWorkerContext,
    prev_status: &mut Ps5DualSenseStatus,
) {
    let mut raw_info = ffi::RawDualSenseInfo::default();
    unsafe {
        ffi::michadame_ds_poll(
            ds,
            active_session_ptr as *mut ffi::MichadamePs5Session,
            &mut raw_info,
        );
    }

    let new_status = status_from_raw(&raw_info);
    ctx.connected.store(new_status.connected, Ordering::Release);
    if new_status == *prev_status {
        return;
    }

    *prev_status = new_status.clone();
    if let Ok(mut guard) = ctx.status.lock() {
        *guard = new_status;
    }
    if let Some(ref repaint) = ctx.request_repaint {
        repaint();
    }
}

#[cfg(feature = "ps5-remote-play")]
fn run_dualsense_thread(ctx: DualSenseWorkerContext) {
    let ds = unsafe { ffi::michadame_ds_create() };
    if ds.is_null() {
        tracing::warn!("Failed to initialize DualSense SDL monitor");
        return;
    }

    let mut active_session_ptr: usize = 0;
    let mut prev_status = Ps5DualSenseStatus::default();

    while !ctx.stop_flag.load(Ordering::Acquire) {
        if drain_pending_commands(ds, &ctx, &mut active_session_ptr) {
            break;
        }
        if ctx.stop_flag.load(Ordering::Acquire) {
            break;
        }
        poll_and_publish_status(ds, active_session_ptr, &ctx, &mut prev_status);
    }

    unsafe {
        ffi::michadame_ds_stop_haptics(ds);
        ffi::michadame_ds_destroy(ds);
    }
    ctx.connected.store(false, Ordering::Release);
}

#[cfg(feature = "ps5-remote-play")]
fn handle_cmd(
    ds: *mut ffi::MichadameDualSense,
    cmd: ControllerCommand,
    active_session_ptr: &mut usize,
) -> bool {
    match cmd {
        ControllerCommand::AttachSession {
            session_ptr,
            enable_haptics,
            ack,
        } => {
            *active_session_ptr = session_ptr;
            unsafe {
                if enable_haptics {
                    ffi::michadame_ds_start_haptics(ds);
                } else {
                    ffi::michadame_ds_stop_haptics(ds);
                }
            }
            let _ = ack.send(());
            false
        }
        ControllerCommand::DetachSession { ack } => {
            *active_session_ptr = 0;
            unsafe { ffi::michadame_ds_stop_haptics(ds) };
            let _ = ack.send(());
            false
        }
        ControllerCommand::Shutdown => true,
        other => {
            apply_controller_effect(ds, other);
            false
        }
    }
}

#[cfg(feature = "ps5-remote-play")]
fn apply_controller_effect(ds: *mut ffi::MichadameDualSense, cmd: ControllerCommand) {
    unsafe {
        match cmd {
            ControllerCommand::SetRumble { left, right } => {
                ffi::michadame_ds_set_rumble(ds, left, right);
            }
            ControllerCommand::SetTriggerEffects {
                type_left,
                left,
                type_right,
                right,
            } => ffi::michadame_ds_set_trigger_effects(
                ds,
                type_left,
                left.as_ptr(),
                type_right,
                right.as_ptr(),
            ),
            ControllerCommand::SetLed { r, g, b } => ffi::michadame_ds_set_led(ds, r, g, b),
            ControllerCommand::SetPlayerIndex(idx) => ffi::michadame_ds_set_player_index(ds, idx),
            ControllerCommand::SetHapticIntensity(v) => {
                ffi::michadame_ds_set_haptic_intensity(ds, v);
            }
            ControllerCommand::SetTriggerIntensity(v) => {
                ffi::michadame_ds_set_trigger_intensity(ds, v);
            }
            ControllerCommand::ResetMotion => ffi::michadame_ds_reset_motion(ds),
            ControllerCommand::PushHaptics(bytes) => {
                ffi::michadame_ds_push_haptics(ds, bytes.as_ptr(), bytes.len());
            }
            ControllerCommand::AttachSession { .. }
            | ControllerCommand::DetachSession { .. }
            | ControllerCommand::Shutdown => {}
        }
    }
}

#[cfg(not(feature = "ps5-remote-play"))]
fn run_dualsense_thread(ctx: DualSenseWorkerContext) {
    ctx.connected.store(false, Ordering::Release);
    while !ctx.stop_flag.load(Ordering::Acquire) {
        match ctx.rx.recv_timeout(Duration::from_millis(250)) {
            Ok(ControllerCommand::AttachSession { ack, .. })
            | Ok(ControllerCommand::DetachSession { ack }) => {
                let _ = ack.send(());
            }
            Ok(ControllerCommand::Shutdown) => break,
            Ok(_) => {}
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }
    }
}
