use crate::video::types::{checkout_frame_buffer, recycle_frame_buffer, ColorRange, RawFrame};
use anyhow::{Context, Result};
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const GAMESCOPE_WIDTH: u32 = 3840;
pub const GAMESCOPE_HEIGHT: u32 = 2160;
pub const GAMESCOPE_FPS: u32 = 60;
pub const GAMESCOPE_FRAME_SIZE: usize =
    (GAMESCOPE_WIDTH as usize) * (GAMESCOPE_HEIGHT as usize) * 4;
pub const PW_DUMP_TIMEOUT: Duration = Duration::from_millis(800);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameDimensions {
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GamescopeNodeInfo {
    pub node_id: u32,
    pub width: u32,
    pub height: u32,
}

impl GamescopeNodeInfo {
    pub fn dimensions(&self) -> FrameDimensions {
        FrameDimensions {
            width: self.width,
            height: self.height,
        }
    }
}

fn extract_format_dimensions(fmt: &serde_json::Value) -> Option<FrameDimensions> {
    let (w, h) = fmt["size"]["width"]
        .as_u64()
        .zip(fmt["size"]["height"].as_u64())
        .or_else(|| {
            fmt["size"]["default"]["width"]
                .as_u64()
                .zip(fmt["size"]["default"]["height"].as_u64())
        })?;
    if w > 0 && h > 0 && w <= 16384 && h <= 16384 {
        Some(FrameDimensions {
            width: w as u32,
            height: h as u32,
        })
    } else {
        None
    }
}

fn is_gamescope_video_node(node: &serde_json::Value) -> bool {
    let props = &node["info"]["props"];
    props["node.name"].as_str() == Some("gamescope")
        || (props["application.name"].as_str() == Some("gamescope")
            && props["media.class"]
                .as_str()
                .is_none_or(|c| c.contains("Video")))
}

fn node_info_from_dims(node_id: u32, dims: FrameDimensions) -> GamescopeNodeInfo {
    GamescopeNodeInfo {
        node_id,
        width: dims.width,
        height: dims.height,
    }
}

/// Parses `pw-dump` JSON output to locate the active Gamescope video node and its negotiated dimensions.
/// Returns `None` when the Gamescope node or its format is not yet present.
pub fn parse_gamescope_node_info(json_bytes: &[u8]) -> Option<GamescopeNodeInfo> {
    let val = serde_json::from_slice::<serde_json::Value>(json_bytes).ok()?;
    let nodes = val.as_array()?;

    let mut fallback_enum_match: Option<GamescopeNodeInfo> = None;
    let mut active_format_match: Option<GamescopeNodeInfo> = None;

    for node in nodes.iter().filter(|node| is_gamescope_video_node(node)) {
        let node_id = node["id"].as_u64().unwrap_or(0) as u32;
        let params = &node["info"]["params"];

        if let Some(dims) = params["Format"].as_array().and_then(|formats| {
            formats
                .iter()
                .filter_map(extract_format_dimensions)
                .next_back()
        }) {
            active_format_match = Some(node_info_from_dims(node_id, dims));
        }

        if let Some(dims) = params["EnumFormat"]
            .as_array()
            .and_then(|formats| formats.iter().find_map(extract_format_dimensions))
        {
            fallback_enum_match = Some(node_info_from_dims(node_id, dims));
        }
    }

    active_format_match.or(fallback_enum_match)
}

fn terminate_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn wait_for_pw_dump_output(
    child: &mut Child,
    rx: &crossbeam_channel::Receiver<std::io::Result<Vec<u8>>>,
    stop_signal: Option<&AtomicBool>,
    timeout: Duration,
) -> Option<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    loop {
        if stop_signal.is_some_and(|s| s.load(Ordering::Relaxed)) {
            terminate_child(child);
            return None;
        }
        let now = Instant::now();
        if now >= deadline {
            tracing::debug!("pw-dump timed out after {:?}", timeout);
            terminate_child(child);
            return None;
        }
        let wait_slice = (deadline - now).min(Duration::from_millis(20));
        match rx.recv_timeout(wait_slice) {
            Ok(Ok(bytes)) => {
                let _ = child.wait();
                return Some(bytes);
            }
            Ok(Err(_)) | Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                let _ = child.wait();
                return None;
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
        }
    }
}

/// Runs `pw-dump` with a bounded timeout and cancellation check so a hung PipeWire daemon
/// cannot stall the worker thread or block shutdown.
pub fn run_pw_dump_with_timeout(
    stop_signal: Option<&AtomicBool>,
    timeout: Duration,
) -> Option<Vec<u8>> {
    if stop_signal.is_some_and(|s| s.load(Ordering::Relaxed)) {
        return None;
    }

    let mut child = crate::portable::helper_command("pw-dump")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let mut stdout = child.stdout.take()?;
    let (tx, rx) = crossbeam_channel::bounded(1);
    thread::spawn(move || {
        let mut buf = Vec::new();
        let res = stdout.read_to_end(&mut buf).map(|_| buf);
        let _ = tx.send(res);
    });

    wait_for_pw_dump_output(&mut child, &rx, stop_signal, timeout)
}

pub fn get_gamescope_node_info_with_timeout(
    stop_signal: Option<&AtomicBool>,
    timeout: Duration,
) -> Option<GamescopeNodeInfo> {
    let stdout = run_pw_dump_with_timeout(stop_signal, timeout)?;
    let info = parse_gamescope_node_info(&stdout)?;
    tracing::info!(
        "Discovered Gamescope PipeWire node {} ({}x{})",
        info.node_id,
        info.width,
        info.height
    );
    Some(info)
}

pub fn get_gamescope_node_info() -> Option<GamescopeNodeInfo> {
    get_gamescope_node_info_with_timeout(None, PW_DUMP_TIMEOUT)
}

pub fn detect_gamescope_resolution() -> (u32, u32) {
    get_gamescope_node_info_with_timeout(None, Duration::from_millis(250))
        .map(|info| (info.width, info.height))
        .unwrap_or((GAMESCOPE_WIDTH, GAMESCOPE_HEIGHT))
}

pub fn rgba_frame_byte_size(dimensions: FrameDimensions) -> Option<usize> {
    (dimensions.width as usize)
        .checked_mul(dimensions.height as usize)?
        .checked_mul(4)
        .filter(|&sz| sz > 0)
}

pub fn build_gst_pipeline_args(info: &GamescopeNodeInfo) -> Vec<String> {
    vec![
        "-q".to_string(),
        "pipewiresrc".to_string(),
        "target-object=gamescope".to_string(),
        "keepalive-time=1000".to_string(),
        "!".to_string(),
        "video/x-raw".to_string(),
        "!".to_string(),
        "queue".to_string(),
        "max-size-buffers=3".to_string(),
        "!".to_string(),
        "videoconvert".to_string(),
        "n-threads=4".to_string(),
        "!".to_string(),
        "videoscale".to_string(),
        "!".to_string(),
        format!(
            "video/x-raw,format=RGBA,width={},height={}",
            info.width, info.height
        ),
        "!".to_string(),
        "fdsink".to_string(),
        "fd=1".to_string(),
    ]
}

fn sleep_cancelable(stop_signal: &AtomicBool, duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if stop_signal.load(Ordering::Relaxed) {
            return false;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        thread::sleep(rem.min(Duration::from_millis(25)));
    }
    !stop_signal.load(Ordering::Relaxed)
}

pub struct GamescopeVideoHandle {
    pub stop_requested: Arc<AtomicBool>,
    pub width: u32,
    pub height: u32,
    current_width: Arc<AtomicU32>,
    current_height: Arc<AtomicU32>,
    child_process: Arc<Mutex<Option<Child>>>,
    thread_handle: Option<JoinHandle<()>>,
}

impl Drop for GamescopeVideoHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

impl GamescopeVideoHandle {
    pub fn current_resolution(&self) -> (u32, u32) {
        (
            self.current_width.load(Ordering::Acquire),
            self.current_height.load(Ordering::Acquire),
        )
    }

    pub fn stop(&mut self) {
        self.stop_requested.store(true, Ordering::Relaxed);
        kill_stored_child(&self.child_process);
        if let Some(handle) = self.thread_handle.take() {
            let _ = handle.join();
        }
    }
}

struct VideoWorkerContext {
    stop_requested: Arc<AtomicBool>,
    child_process: Arc<Mutex<Option<Child>>>,
    current_width: Arc<AtomicU32>,
    current_height: Arc<AtomicU32>,
    frame_sender: crossbeam_channel::Sender<Arc<RawFrame>>,
    request_repaint: Arc<dyn Fn() + Send + Sync>,
    color_range: Arc<std::sync::atomic::AtomicU8>,
}

struct ResolutionWatcherConfig {
    stop_global: Arc<AtomicBool>,
    pipe_stop: Arc<AtomicBool>,
    resolution_changed: Arc<AtomicBool>,
    child_process: Arc<Mutex<Option<Child>>>,
    expected: FrameDimensions,
}

struct FramePumpSession {
    dimensions: FrameDimensions,
    frame_size: usize,
    resolution_changed: Arc<AtomicBool>,
}

enum PipeStep {
    Continue,
    RetryWithBackoff,
    Stop,
}

fn kill_stored_child(child_process: &Mutex<Option<Child>>) {
    let Ok(mut lock) = child_process.lock() else {
        return;
    };
    if let Some(mut child) = lock.take() {
        terminate_child(&mut child);
    }
}

fn kill_active_child_only(child_process: &Mutex<Option<Child>>) {
    let Ok(mut lock) = child_process.lock() else {
        return;
    };
    if let Some(ref mut child) = *lock {
        let _ = child.kill();
    }
}

fn spawn_gst_pipeline(
    node_info: &GamescopeNodeInfo,
) -> std::io::Result<Option<(Child, std::process::ChildStdout)>> {
    let args = build_gst_pipeline_args(node_info);
    let mut cmd = Command::new("gst-launch-1.0");
    cmd.args(&args);
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::inherit());

    let mut child = cmd.spawn()?;
    match child.stdout.take() {
        Some(stdout) => Ok(Some((child, stdout))),
        None => {
            terminate_child(&mut child);
            Ok(None)
        }
    }
}

fn check_resolution_change(config: &ResolutionWatcherConfig) -> bool {
    let Some(new_info) =
        get_gamescope_node_info_with_timeout(Some(&config.pipe_stop), Duration::from_millis(250))
    else {
        return false;
    };
    if new_info.dimensions() == config.expected {
        return false;
    }
    tracing::info!(
        "Gamescope resolution changed from {}x{} to {}x{}; reconnecting pipeline",
        config.expected.width,
        config.expected.height,
        new_info.width,
        new_info.height
    );
    config.resolution_changed.store(true, Ordering::Release);
    kill_active_child_only(&config.child_process);
    true
}

fn spawn_resolution_watcher(config: ResolutionWatcherConfig) -> Option<JoinHandle<()>> {
    thread::Builder::new()
        .name("gamescope-res-check".to_string())
        .spawn(move || {
            while !config.stop_global.load(Ordering::Relaxed)
                && !config.pipe_stop.load(Ordering::Relaxed)
            {
                if !sleep_cancelable(&config.pipe_stop, Duration::from_secs(2))
                    || config.stop_global.load(Ordering::Relaxed)
                {
                    break;
                }
                if check_resolution_change(&config) {
                    break;
                }
            }
        })
        .ok()
}

fn build_raw_frame(
    dimensions: FrameDimensions,
    data: Vec<u8>,
    color_range: ColorRange,
) -> Arc<RawFrame> {
    Arc::new(RawFrame {
        captured_at: crate::replay::now_us(),
        rate: crate::replay::config::Rate {
            num: GAMESCOPE_FPS,
            den: 1,
        },
        width: dimensions.width,
        height: dimensions.height,
        data,
        format: ffmpeg_next::format::Pixel::RGBA,
        color_range,
    })
}

fn read_and_dispatch_frame(
    ctx: &VideoWorkerContext,
    stdout: &mut std::process::ChildStdout,
    session: &FramePumpSession,
) -> bool {
    let mut frame_data = checkout_frame_buffer(session.frame_size);
    if let Err(e) = stdout.read_exact(&mut frame_data) {
        recycle_frame_buffer(frame_data);
        tracing::debug!("Gamescope video stream ended or read failed: {e}");
        return false;
    }
    if session.resolution_changed.load(Ordering::Acquire) {
        recycle_frame_buffer(frame_data);
        return false;
    }
    let color_range = ColorRange::from_u8(ctx.color_range.load(Ordering::Relaxed));
    let raw_frame = build_raw_frame(session.dimensions, frame_data, color_range);
    if ctx.frame_sender.send(raw_frame).is_err() {
        return false;
    }
    (ctx.request_repaint)();
    true
}

fn finish_video_session(
    ctx: &VideoWorkerContext,
    pipe_stop: &AtomicBool,
    resolution_changed: &AtomicBool,
    watcher_handle: Option<JoinHandle<()>>,
) -> PipeStep {
    pipe_stop.store(true, Ordering::Relaxed);
    kill_stored_child(&ctx.child_process);
    if let Some(handle) = watcher_handle {
        let _ = handle.join();
    }
    if ctx.stop_requested.load(Ordering::Relaxed) {
        return PipeStep::Stop;
    }
    if !resolution_changed.load(Ordering::Acquire)
        && !sleep_cancelable(&ctx.stop_requested, Duration::from_millis(300))
    {
        return PipeStep::Stop;
    }
    PipeStep::Continue
}

fn launch_gst_session_stdout(
    ctx: &VideoWorkerContext,
    node_info: &GamescopeNodeInfo,
) -> std::result::Result<std::process::ChildStdout, PipeStep> {
    let dimensions = node_info.dimensions();
    ctx.current_width.store(dimensions.width, Ordering::Release);
    ctx.current_height
        .store(dimensions.height, Ordering::Release);
    tracing::info!(
        "Launching GStreamer pipewiresrc for gamescope node {} ({}x{} RGBA @ {GAMESCOPE_FPS}fps)...",
        node_info.node_id,
        dimensions.width,
        dimensions.height
    );
    let (child, stdout) = match spawn_gst_pipeline(node_info) {
        Ok(Some(pair)) => pair,
        Ok(None) => return Err(PipeStep::Continue),
        Err(e) => {
            tracing::warn!("Failed to spawn gst-launch-1.0 for gamescope: {e}");
            return Err(PipeStep::RetryWithBackoff);
        }
    };
    if let Ok(mut lock) = ctx.child_process.lock() {
        *lock = Some(child);
    }
    Ok(stdout)
}

fn run_video_session(
    ctx: &VideoWorkerContext,
    node_info: GamescopeNodeInfo,
    frame_size: usize,
) -> PipeStep {
    let mut stdout = match launch_gst_session_stdout(ctx, &node_info) {
        Ok(stdout) => stdout,
        Err(step) => return step,
    };
    let dimensions = node_info.dimensions();
    let pipe_stop = Arc::new(AtomicBool::new(false));
    let resolution_changed = Arc::new(AtomicBool::new(false));
    let watcher_handle = spawn_resolution_watcher(ResolutionWatcherConfig {
        stop_global: Arc::clone(&ctx.stop_requested),
        pipe_stop: Arc::clone(&pipe_stop),
        resolution_changed: Arc::clone(&resolution_changed),
        child_process: Arc::clone(&ctx.child_process),
        expected: dimensions,
    });
    let session = FramePumpSession {
        dimensions,
        frame_size,
        resolution_changed: Arc::clone(&resolution_changed),
    };
    while !ctx.stop_requested.load(Ordering::Relaxed)
        && !resolution_changed.load(Ordering::Acquire)
        && read_and_dispatch_frame(ctx, &mut stdout, &session)
    {}
    finish_video_session(ctx, &pipe_stop, &resolution_changed, watcher_handle)
}

fn run_video_worker_loop(ctx: VideoWorkerContext) {
    let mut backoff = Duration::from_millis(200);
    while !ctx.stop_requested.load(Ordering::Relaxed) {
        let Some(node_info) =
            get_gamescope_node_info_with_timeout(Some(&ctx.stop_requested), PW_DUMP_TIMEOUT)
        else {
            if !sleep_cancelable(&ctx.stop_requested, backoff) {
                break;
            }
            backoff = (backoff * 2).min(Duration::from_secs(1));
            continue;
        };

        let Some(frame_size) = rgba_frame_byte_size(node_info.dimensions()) else {
            if !sleep_cancelable(&ctx.stop_requested, backoff) {
                break;
            }
            continue;
        };

        match run_video_session(&ctx, node_info, frame_size) {
            PipeStep::Continue => backoff = Duration::from_millis(200),
            PipeStep::RetryWithBackoff => {
                if !sleep_cancelable(&ctx.stop_requested, backoff) {
                    break;
                }
                backoff = (backoff * 2).min(Duration::from_secs(2));
            }
            PipeStep::Stop => break,
        }
    }
}

pub fn start_gamescope_video(
    frame_sender: crossbeam_channel::Sender<Arc<RawFrame>>,
    request_repaint: Arc<dyn Fn() + Send + Sync>,
    color_range: Arc<std::sync::atomic::AtomicU8>,
) -> Result<GamescopeVideoHandle> {
    let stop_requested = Arc::new(AtomicBool::new(false));
    let child_process = Arc::new(Mutex::new(None));
    let current_width = Arc::new(AtomicU32::new(GAMESCOPE_WIDTH));
    let current_height = Arc::new(AtomicU32::new(GAMESCOPE_HEIGHT));

    let worker_ctx = VideoWorkerContext {
        stop_requested: Arc::clone(&stop_requested),
        child_process: Arc::clone(&child_process),
        current_width: Arc::clone(&current_width),
        current_height: Arc::clone(&current_height),
        frame_sender,
        request_repaint,
        color_range,
    };

    let thread_handle = thread::Builder::new()
        .name("gamescope-video-pipe".to_string())
        .spawn(move || run_video_worker_loop(worker_ctx))
        .context("Failed to spawn gamescope video worker thread")?;

    Ok(GamescopeVideoHandle {
        stop_requested,
        width: GAMESCOPE_WIDTH,
        height: GAMESCOPE_HEIGHT,
        current_width,
        current_height,
        child_process,
        thread_handle: Some(thread_handle),
    })
}

pub fn start_video_capture(
    frame_sender: crossbeam_channel::Sender<Arc<RawFrame>>,
    request_repaint: Arc<dyn Fn() + Send + Sync>,
    color_range: Arc<std::sync::atomic::AtomicU8>,
) -> Result<GamescopeVideoHandle> {
    start_gamescope_video(frame_sender, request_repaint, color_range)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_gamescope_node_info_missing_node_returns_none() {
        // Empty array or non-gamescope nodes must return None instead of a fake 3840x2160 guess
        assert_eq!(parse_gamescope_node_info(b"[]"), None);

        let unrelated_json = br#"[
            {
                "id": 42,
                "info": {
                    "props": {
                        "node.name": "alsa_output.pci-0000_00_1f.3"
                    },
                    "params": {
                        "EnumFormat": [
                            { "size": { "width": 1920, "height": 1080 } }
                        ]
                    }
                }
            }
        ]"#;
        assert_eq!(parse_gamescope_node_info(unrelated_json), None);

        // Gamescope node present before format negotiation completes (empty EnumFormat/Format)
        let unnegotiated_gamescope = br#"[
            {
                "id": 77,
                "info": {
                    "props": {
                        "node.name": "gamescope"
                    },
                    "params": {
                        "EnumFormat": []
                    }
                }
            }
        ]"#;
        assert_eq!(parse_gamescope_node_info(unnegotiated_gamescope), None);
    }

    #[test]
    fn test_parse_gamescope_node_info_late_720p_and_resolution_change() {
        // 1. Initially node is absent -> None
        let snapshot_0 = b"[]";
        assert_eq!(parse_gamescope_node_info(snapshot_0), None);

        // 2. Game launches at 1280x720
        let snapshot_720p = br#"[
            {
                "id": 88,
                "info": {
                    "props": {
                        "node.name": "gamescope"
                    },
                    "params": {
                        "EnumFormat": [
                            {
                                "size": { "width": 1280, "height": 720 }
                            }
                        ]
                    }
                }
            }
        ]"#;
        let info_720p = parse_gamescope_node_info(snapshot_720p).expect("expected 720p node");
        assert_eq!(
            info_720p,
            GamescopeNodeInfo {
                node_id: 88,
                width: 1280,
                height: 720
            }
        );
        assert_eq!(
            rgba_frame_byte_size(info_720p.dimensions()),
            Some(1280 * 720 * 4)
        );

        // 3. Game changes resolution to 1920x1080 on reconnect (with active Format overriding default EnumFormat)
        let snapshot_1080p = br#"[
            {
                "id": 91,
                "info": {
                    "props": {
                        "node.name": "gamescope"
                    },
                    "params": {
                        "EnumFormat": [
                            {
                                "size": {
                                    "default": { "width": 1280, "height": 720 }
                                }
                            }
                        ],
                        "Format": [
                            {
                                "size": { "width": 1920, "height": 1080 }
                            }
                        ]
                    }
                }
            }
        ]"#;
        let info_1080p = parse_gamescope_node_info(snapshot_1080p).expect("expected 1080p node");
        assert_eq!(
            info_1080p,
            GamescopeNodeInfo {
                node_id: 91,
                width: 1920,
                height: 1080
            }
        );
        assert_eq!(
            rgba_frame_byte_size(info_1080p.dimensions()),
            Some(1920 * 1080 * 4)
        );
    }

    #[test]
    fn test_build_gst_pipeline_includes_videoscale_and_rgba_caps() {
        let info = GamescopeNodeInfo {
            node_id: 88,
            width: 1280,
            height: 720,
        };
        let args = build_gst_pipeline_args(&info);
        assert!(args.iter().any(|a| a == "videoscale"));
        assert!(args
            .iter()
            .any(|a| a == "video/x-raw,format=RGBA,width=1280,height=720"));
    }

    #[test]
    fn test_sleep_cancelable_stops_immediately_on_signal() {
        let stop = AtomicBool::new(true);
        let start = Instant::now();
        assert!(!sleep_cancelable(&stop, Duration::from_secs(5)));
        assert!(start.elapsed() < Duration::from_millis(50));
    }
}
