use crate::app::models::{
    AppState, AsyncFileDialogResult, PendingAudioStream, V4l2FormatProbeResult,
    V4l2FormatProbeTarget, VideoPlayerState,
};
use crate::config::{MichadameConfig, VtuberBackgroundKind, WebcamSourceMode};
use crate::gamescope::GamescopeHookState;
use crate::pc88::{Pc88Command, Pc88Event, Pc88MediaSlot};
use crate::pc98::{Pc98Command, Pc98Event, Pc98MediaSlot};
use crate::ps5::{
    ConsoleRegistrationMeta, DualSenseBridgeHandle, Ps5Command, Ps5ConnectionMode, Ps5ConsoleEntry,
    Ps5SessionEvent, Ps5SessionParams, RegisteredConsoleData,
};
use crate::video::decoder::VideoThreadEvent;
use crate::video::player::{PlayerCommand, PlayerEvent, VideoFileConfig, VideoFilePlaybackHandles};
use crate::video::types::{RawFrame, VideoFormat};
use crate::{devices, video};
use eframe::egui;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
    Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CameraFormatProbeOptions {
    pub select_first_defaults: bool,
    pub announce_errors: bool,
}

struct StreamStartParams {
    audio_source: String,
    format: VideoFormat,
    resolution: (u32, u32),
    framerate: u32,
}

struct CaptureFormatProbeRequest {
    saved_fourcc: Option<String>,
    saved_res: Option<(u32, u32)>,
    saved_fps: Option<u32>,
    notify_ctx: Option<egui::Context>,
    announce: bool,
}

struct V4l2FormatProbeJob {
    thread_name: &'static str,
    generation: u64,
    device: String,
    target: V4l2FormatProbeTarget,
    notify_ctx: Option<egui::Context>,
}

struct SavedCaptureFormatHint {
    fourcc: Option<String>,
    resolution: Option<(u32, u32)>,
    framerate: Option<u32>,
}

struct V4l2ProbeEnvelope {
    generation: u64,
    device: String,
    formats: Result<Vec<VideoFormat>, String>,
}

struct GamescopeDmaPipeline {
    dma_handle: Option<crate::gamescope::pipewire_dma::GamescopeDmaBufHandle>,
    egl_importer: Option<Arc<Mutex<crate::gamescope::egl::EglDmaBufImporter>>>,
}

impl GamescopeDmaPipeline {
    fn empty() -> Self {
        Self {
            dma_handle: None,
            egl_importer: None,
        }
    }
}

enum DmaPollStatus {
    ActiveOrPending,
    NeedsRetry,
}

enum DmaRetryDecision {
    Wait,
    Exhausted(String),
    Attempt(u32),
}

struct ResolvedWebcamTarget {
    device_name: String,
    format: VideoFormat,
    resolution: (u32, u32),
    framerate: u32,
}

impl ResolvedWebcamTarget {
    fn into_stream_config(self) -> crate::devices::webcam::WebcamStreamConfig {
        crate::devices::webcam::WebcamStreamConfig {
            device: self.device_name,
            format: self.format,
            resolution: self.resolution,
            framerate: self.framerate,
        }
    }
}

enum WebcamTargetResolution {
    Ready(ResolvedWebcamTarget),
    WaitingForProbe,
    MissingDevice,
}

struct VideoFileStartedInfo {
    width: u32,
    height: u32,
    duration_secs: f64,
    framerate: f64,
}

struct VideoFileSharedState {
    position_us: Arc<AtomicI64>,
    is_paused: Arc<AtomicBool>,
    is_eof: Arc<AtomicBool>,
    stop_requested: Arc<AtomicBool>,
}

impl VideoFileSharedState {
    fn new() -> Self {
        Self {
            position_us: Arc::new(AtomicI64::new(0)),
            is_paused: Arc::new(AtomicBool::new(false)),
            is_eof: Arc::new(AtomicBool::new(false)),
            stop_requested: Arc::new(AtomicBool::new(false)),
        }
    }
}

struct Ps5CredentialsAvailability {
    has_local: bool,
    has_psn: bool,
}

struct Ps5SessionVideoSpec {
    resolution: (u32, u32),
    max_fps: u32,
}

struct Ps5WorkerLaunch {
    console: Ps5ConsoleEntry,
    video: Ps5SessionVideoSpec,
    frame_tx: crossbeam_channel::Sender<Arc<RawFrame>>,
    command_rx: crossbeam_channel::Receiver<Ps5Command>,
    event_tx: crossbeam_channel::Sender<Ps5SessionEvent>,
    stop_requested: Arc<AtomicBool>,
    request_repaint: Arc<dyn Fn() + Send + Sync>,
    controller_handle: Option<DualSenseBridgeHandle>,
}

struct ResetInFlight(Arc<AtomicBool>);

impl Drop for ResetInFlight {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl AppState {
    fn reset_stream_frame_stats(&mut self) {
        self.latest_frame = None;
        self.gui_fps = 0.0;
        self.video_fps = 0.0;
        self.frames_since_last_check = 0;
        self.video_frames_since_last_check = 0;
        self.last_fps_check = Instant::now();
        self.last_video_fps_check = self.last_fps_check;
    }

    fn open_video_window_for_stream(&mut self) {
        self.ui.video_window_open = true;
        self.ui.control_window_open = false;
        self.fullscreen_toggle_frame_count = Some(0);
    }

    fn exit_video_window_to_controls(&mut self, ctx: &egui::Context) {
        self.fullscreen_toggle_frame_count = None;
        if self.steam_deck.is_none() {
            self.ui.is_fullscreen = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        self.ui.video_window_open = false;
        self.ui.control_window_open = true;
    }

    fn release_cursor_capture(&mut self, ctx: &egui::Context) {
        self.ui.reset_cursor_state_cache();
        self.ui.set_cursor_grab(ctx, egui::CursorGrab::None);
        ctx.set_cursor_icon(egui::CursorIcon::Default);
    }

    fn save_and_flush_config(&mut self) {
        crate::config::save_config(self);
        crate::config::flush_pending_config(self);
    }

    fn stash_normal_profile(&mut self) -> String {
        let current_normal = crate::config::build_profile_from_state(self);
        self.profiles
            .insert(self.active_profile.clone(), current_normal);
        self.active_profile.clone()
    }

    fn stash_capture_video_params(&mut self) {
        self.previous_capture_resolution = self.hardware.selected_resolution;
        self.previous_capture_framerate = self.hardware.selected_framerate;
    }

    fn restore_capture_resolution_and_framerate(&mut self) {
        if self.previous_capture_resolution.0 > 0 {
            self.hardware.selected_resolution = self.previous_capture_resolution;
            self.hardware.selected_framerate = self.previous_capture_framerate;
        }
    }

    fn restore_normal_profile(&mut self, previous_profile: Option<String>) {
        if let Some(prev_name) = previous_profile {
            self.active_profile = prev_name;
        }
        let profile_to_apply = self
            .steam_deck
            .is_none()
            .then(|| self.profiles.get(&self.active_profile).cloned())
            .flatten();
        if let Some(profile) = profile_to_apply {
            crate::config::apply_profile_to_state(self, &profile);
        }
    }

    fn validate_stream_start(&self) -> Result<StreamStartParams, &'static str> {
        let audio_source = self
            .hardware
            .selected_audio_source_name
            .clone()
            .ok_or("Cannot start: Missing audio input device.")?;
        let format = self
            .hardware
            .supported_formats
            .get(self.hardware.selected_format_index)
            .cloned()
            .ok_or("Cannot start: No video format selected.")?;
        let resolution = self.hardware.selected_resolution;
        if resolution.0 == 0 || resolution.1 == 0 {
            return Err("Cannot start: No video resolution selected.");
        }
        let framerate = self.hardware.selected_framerate;
        if framerate == 0 {
            return Err("Cannot start: No video framerate selected.");
        }
        Ok(StreamStartParams {
            audio_source,
            format,
            resolution,
            framerate,
        })
    }

    fn spawn_capture_video_thread(&mut self, params: StreamStartParams, ctx: &egui::Context) {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let (status_tx, status_rx) = crossbeam_channel::unbounded();
        self.frame_receiver = Some(rx);
        self.video_status_receiver = Some(status_rx);

        let stop_requested = Arc::new(AtomicBool::new(false));
        self.video_stop_requested = Some(Arc::clone(&stop_requested));
        let request_repaint = repaint_request(ctx);
        let notify_video_event = Arc::clone(&request_repaint);

        let allow_hwdec = self.hardware.video_hwdec;
        crate::video::player::set_default_video_hwdec(allow_hwdec);

        let video_config = video::decoder::VideoThreadConfig {
            queue_drops: self.hardware.video_queue_drops.clone(),
            device: self.hardware.selected_video_device.clone(),
            format: params.format,
            resolution: params.resolution,
            framerate: params.framerate,
            scaler_filter: self.scaler_filter.clone(),
            color_range: self.color_range.clone(),
            allow_hwdec,
            stop_requested,
            request_repaint,
        };
        let handle = spawn_video_decoder_thread(tx, status_tx, video_config, notify_video_event);
        self.video_thread = Some(handle);
    }

    pub fn start_stream(&mut self, ctx: &egui::Context) {
        if self.steam_deck.is_some() {
            return;
        }
        if self.hardware.active_audio_stream.is_some() || self.video_thread.is_some() {
            tracing::warn!("Stream already active, ignoring start request.");
            return;
        }
        let params = match self.validate_stream_start() {
            Ok(params) => params,
            Err(msg) => {
                self.error(msg);
                return;
            }
        };

        self.pending_audio_stream = Some(PendingAudioStream {
            source_name: params.audio_source.clone(),
            buffer_size: self.hardware.audio_buffer_size,
            sample_rate: self.hardware.audio_sample_rate,
            sample_format: self.hardware.audio_sample_format.clone(),
        });
        // Give each stream its own counter: a retired worker may still be exiting.
        self.hardware.video_queue_drops = Arc::new(AtomicU64::new(0));
        self.reset_stream_frame_stats();

        let new_size = egui::vec2(params.resolution.0 as f32, params.resolution.1 as f32);
        resize_root_viewport(ctx, new_size);
        ctx.request_repaint();

        self.spawn_capture_video_thread(params, ctx);
        self.ui.video_window_open = true;
        self.ui.control_window_open = false;
    }

    pub fn handle_video_thread_events(&mut self, ctx: &egui::Context) -> bool {
        let mut handled_event = false;

        while let Some(rx) = self.video_status_receiver.as_ref() {
            let event = match rx.try_recv() {
                Ok(event) => event,
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    self.fail_stream_start(
                        ctx,
                        "Video thread ended without reporting its status.".to_string(),
                    );
                    handled_event = true;
                    break;
                }
            };

            handled_event = true;
            match event {
                VideoThreadEvent::Started => self.finish_stream_start(ctx),
                VideoThreadEvent::Failed(error) => {
                    self.fail_stream_start(ctx, format!("Video stream failed: {error}"));
                }
                VideoThreadEvent::Stopped => {
                    self.fail_stream_start(ctx, "Video stream stopped unexpectedly.".to_string());
                }
            }

            if self.video_status_receiver.is_none() {
                break;
            }
        }

        handled_event
    }

    fn finish_stream_start(&mut self, ctx: &egui::Context) {
        self.replay.sync_audio_filter();
        let Some(audio) = self.pending_audio_stream.take() else {
            return;
        };

        match devices::audio::start_audio_stream(devices::audio::AudioStreamParams {
            source_name: audio.source_name,
            format: devices::audio::AudioCaptureFormat {
                buffer_size: audio.buffer_size,
                sample_rate: audio.sample_rate,
                sample_format: audio.sample_format,
            },
            peak_amplitude_shared: Arc::clone(&self.hardware.audio_peak_amplitude),
            audio_latency_ms: Arc::clone(&self.hardware.audio_latency_ms),
            request_repaint: repaint_request(ctx),
            replay: self.replay.audio.clone(),
        }) {
            Ok(handle) => {
                handle.set_volume(self.effective_local_volume());
                self.replay.set_game_volume(self.hardware.master_volume);
                self.hardware.active_audio_stream = Some(handle);
                self.info("Stream started.");
                self.fullscreen_toggle_frame_count = Some(0);
            }
            Err(e) => {
                self.fail_stream_start(ctx, format!("Failed to start audio stream: {e}"));
            }
        }
    }

    pub fn handle_audio_thread_events(&mut self, ctx: &egui::Context) -> bool {
        let failure = self
            .hardware
            .active_audio_stream
            .as_ref()
            .and_then(devices::audio::AudioStreamHandle::take_capture_failure);

        if let Some(error) = failure {
            self.fail_stream_start(ctx, format!("Audio stream stopped: {error}"));
            true
        } else {
            false
        }
    }

    fn fail_stream_start(&mut self, ctx: &egui::Context, error: String) {
        self.replay.disable();
        if let Some(stop_requested) = self.video_stop_requested.take() {
            stop_requested.store(true, Ordering::Relaxed);
        }
        self.frame_receiver = None;
        self.video_status_receiver = None;
        self.pending_audio_stream = None;
        self.hardware.active_audio_stream = None;

        if let Some(handle) = self.video_thread.take() {
            reap_video_thread(handle);
        }

        self.latest_frame = None;
        self.fullscreen_toggle_frame_count = None;
        self.ui.video_window_open = false;
        self.ui.control_window_open = true;
        ctx.send_viewport_cmd_to(
            egui::ViewportId::ROOT,
            egui::ViewportCommand::Fullscreen(false),
        );
        self.error(error);
    }

    pub fn stop_stream(&mut self, ctx: &egui::Context) {
        self.release_cursor_capture(ctx);
        if self.steam_deck.is_none() && self.ui.is_fullscreen {
            self.ui.is_fullscreen = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(false));
        }
        self.stop_stream_resources();
        if let Some(texture) = &mut self.video_texture {
            texture.set(
                egui::ImageData::Color(egui::ColorImage::new([1, 1], egui::Color32::BLACK).into()),
                egui::TextureOptions::LINEAR,
            );
        }
        self.ui.video_window_open = false;
        self.ui.control_window_open = true;
        self.ui.show_stop_stream_dialog = false;
        ctx.request_repaint();
    }

    pub fn stop_stream_resources(&mut self) {
        self.replay.disable();
        if let Some(stop_requested) = self.video_stop_requested.take() {
            stop_requested.store(true, Ordering::Relaxed);
        }
        self.frame_receiver = None;
        self.video_status_receiver = None;
        self.pending_audio_stream = None;

        let audio_was_active = self.hardware.active_audio_stream.take().is_some();

        if let Some(handle) = self.video_thread.take() {
            reap_video_thread(handle);
        }

        self.stop_video_file();
        self.stop_gamescope_hook();
        self.stop_pc98_mode();
        self.stop_pc88_mode();
        self.stop_ps5_mode();

        if audio_was_active {
            self.info("Stream stopped and audio stream dropped.");
        } else {
            self.info("Stream stopped.");
        }

        self.frame_receiver = None;
        self.latest_frame = None;
        self.video_fps = 0.0;
        self.video_frames_since_last_check = 0;
        self.fullscreen_toggle_frame_count = None;
        self.ui.video_window_open = false;
        self.clear_ocr();
    }

    pub fn stop_video_file(&mut self) {
        if self.video_player.is_some() {
            // Save video profile changes while video_player is still active
            self.video_profile = crate::config::build_profile_from_state(self);
            self.save_and_flush_config();
        }

        if let Some(mut player) = self.video_player.take() {
            stop_video_player_thread(&mut player);
            self.restore_capture_resolution_and_framerate();
            let prev_profile = self.previous_normal_profile.take();
            self.restore_normal_profile(prev_profile);
        }
        self.video_player_event_receiver = None;
        self.frame_receiver = None;
        self.latest_frame = None;
    }

    pub fn stop_gamescope_hook(&mut self) {
        if let Some(deck) = &mut self.steam_deck {
            deck.video_capture = None;
            deck.viewer_lease = None;
            deck.launch_started = None;
        }
        if self.gamescope_hook.as_ref().is_some_and(|g| g.is_active) {
            // Save gamescope profile changes while gamescope_hook is still active
            self.gamescope_profile = crate::config::build_profile_from_state(self);
            self.save_and_flush_config();
        }

        if let Some(mut hook) = self.gamescope_hook.take() {
            if let Some(deck) = &mut self.steam_deck {
                release_deck_gamescope_inputs(deck, &mut hook);
            }
            crate::steam_deck::launch::restore_viewer(self);
            teardown_gamescope_hook_handles(&mut hook);

            let prev_profile = self.previous_gamescope_normal_profile.take();
            self.restore_normal_profile(prev_profile);
            crate::gamescope::steam::restore_steam_launch_wrappers();
        }
        self.frame_receiver = None;
        self.latest_frame = None;
        self.ui.video_window_open = false;
    }

    pub fn refresh_steam_games(&mut self) {
        self.steam_games = crate::gamescope::steam::scan_steam_games();
        let selection_missing = self
            .selected_steam_game
            .as_ref()
            .is_some_and(|selected| !self.steam_games.iter().any(|g| &g.appid == selected));
        if selection_missing {
            self.selected_steam_game = None;
        }
        self.info(format!(
            "Found {} installed Steam games.",
            self.steam_games.len()
        ));
    }

    fn spawn_file_dialog<F>(&mut self, ctx: &egui::Context, picker: F)
    where
        F: FnOnce() -> Option<AsyncFileDialogResult> + Send + 'static,
    {
        if self
            .ui
            .file_dialog_in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let in_flight = Arc::clone(&self.ui.file_dialog_in_flight);
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.file_dialog_receiver = Some(rx);
        let ctx_clone = ctx.clone();
        let spawned = thread::Builder::new()
            .name("file-dialog".to_string())
            .spawn(move || {
                let _guard = ResetInFlight(in_flight);
                if let Some(res) = picker() {
                    let _ = tx.send(res);
                }
                ctx_clone.request_repaint();
            });
        if spawned.is_err() {
            self.ui
                .file_dialog_in_flight
                .store(false, Ordering::Release);
            self.file_dialog_receiver = None;
        }
    }

    pub fn open_gamescope_script_dialog(&mut self, ctx: &egui::Context) {
        self.spawn_file_dialog(ctx, || {
            rfd::FileDialog::new()
                .add_filter("Shell scripts", &["sh"])
                .add_filter("All files", &["*"])
                .set_title("Select Gamescope Launcher Script")
                .pick_file()
                .map(AsyncFileDialogResult::GamescopeScript)
        });
    }

    pub fn open_pitch_dict_dialog(&mut self, ctx: &egui::Context) {
        self.spawn_file_dialog(ctx, || {
            rfd::FileDialog::new()
                .add_filter("Yomitan Dictionary (.zip)", &["zip"])
                .set_title("Import Pitch Accent Dictionary")
                .pick_file()
                .map(AsyncFileDialogResult::PitchDictZip)
        });
    }

    pub fn open_vtuber_model_dialog(&mut self, ctx: &egui::Context) {
        if self.steam_deck.is_some() {
            return;
        }
        self.spawn_file_dialog(ctx, || {
            rfd::FileDialog::new()
                .add_filter("VRM 3D Avatar (.vrm)", &["vrm", "glb"])
                .add_filter("All files", &["*"])
                .set_title("Select VRM VTuber Model")
                .pick_file()
                .map(AsyncFileDialogResult::VtuberModelFile)
        });
    }

    pub fn open_vtuber_background_dialog(&mut self, ctx: &egui::Context) {
        if self.steam_deck.is_some() {
            return;
        }
        self.spawn_file_dialog(ctx, || {
            rfd::FileDialog::new()
                .add_filter(
                    "Background Image (.png/.jpg/.webp)",
                    &["png", "jpg", "jpeg", "webp"],
                )
                .add_filter("All files", &["*"])
                .set_title("Select VTuber Background Image")
                .pick_file()
                .map(AsyncFileDialogResult::VtuberBackgroundImage)
        });
    }

    fn apply_picked_vtuber_model(&mut self, path: &Path, ctx: &egui::Context) {
        self.webcam
            .config
            .vtuber
            .propagate_initial_model_path(&path.to_string_lossy());
        self.webcam
            .vtuber
            .sync_assets_with_config(&self.webcam.config.vtuber, Some(ctx.clone()));
        crate::config::save_config(self);
        crate::config::save_global_hardware_config(self);
    }

    fn apply_picked_vtuber_background(&mut self, path: &Path, ctx: &egui::Context) {
        self.webcam.config.vtuber.background_image_path = Some(path.to_string_lossy().to_string());
        self.webcam.config.vtuber.background_kind = VtuberBackgroundKind::StaticImage;
        self.webcam.config.vtuber.sync_active_profile();
        self.webcam
            .vtuber
            .sync_assets_with_config(&self.webcam.config.vtuber, Some(ctx.clone()));
        crate::config::save_config(self);
        crate::config::save_global_hardware_config(self);
    }

    pub fn poll_async_file_dialogs(&mut self, ctx: &egui::Context) -> bool {
        let Some(picked) = self
            .file_dialog_receiver
            .as_ref()
            .and_then(|rx| rx.try_recv().ok())
        else {
            return false;
        };
        self.file_dialog_receiver = None;
        match picked {
            AsyncFileDialogResult::VideoFile(path) => self.start_video_file(&path, ctx),
            AsyncFileDialogResult::GamescopeScript(path) => {
                self.gamescope_launcher_script = path.to_string_lossy().to_string();
                crate::config::save_config(self);
                crate::config::save_global_hardware_config(self);
            }
            AsyncFileDialogResult::PitchDictZip(path) => self.dict.trigger_pitch_import(path),
            AsyncFileDialogResult::Pc98Media(slot, path) => {
                self.apply_picked_pc98_media(slot, path, Some(ctx.clone()));
            }
            AsyncFileDialogResult::Pc88Media(slot, path) => {
                self.apply_picked_pc88_media(slot, path, Some(ctx.clone()));
            }
            AsyncFileDialogResult::VtuberModelFile(path) => {
                self.apply_picked_vtuber_model(&path, ctx);
            }
            AsyncFileDialogResult::VtuberBackgroundImage(path) => {
                self.apply_picked_vtuber_background(&path, ctx);
            }
        }
        true
    }

    pub fn start_async_usb_reset(&mut self, notify_ctx: Option<egui::Context>, is_startup: bool) {
        if self.usb_reset_in_progress {
            return;
        }
        let Some(device_id) = self.hardware.selected_usb_device.clone() else {
            return;
        };
        self.usb_reset_in_progress = true;
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.usb_reset_receiver = Some(rx);
        let spawned = thread::Builder::new()
            .name("usb-reset".to_string())
            .spawn(move || {
                let res = devices::usb::reset_usb_device(&device_id).map_err(|e| e.to_string());
                let _ = tx.send((is_startup, res));
                if let Some(ctx) = notify_ctx {
                    ctx.request_repaint();
                }
            });
        if let Err(e) = spawned {
            self.usb_reset_in_progress = false;
            self.usb_reset_receiver = None;
            self.error(format!("Failed to spawn USB reset worker: {e}"));
        }
    }

    pub fn request_capture_formats_probe(
        &mut self,
        notify_ctx: Option<egui::Context>,
        announce: bool,
    ) {
        let active_prof = self.profiles.get(&self.active_profile).cloned();
        let base_cfg = self.loaded_config_base.clone();
        let saved_fourcc = active_prof
            .as_ref()
            .and_then(|p| p.video_format_fourcc.clone())
            .or_else(|| {
                base_cfg
                    .as_ref()
                    .and_then(|c| c.profiles.get(&c.active_profile))
                    .and_then(|p| p.video_format_fourcc.clone())
            });
        let saved_res = active_prof
            .as_ref()
            .and_then(|p| p.video_resolution)
            .or_else(|| base_cfg.as_ref().and_then(|c| c.video_resolution));
        let saved_fps = active_prof
            .as_ref()
            .and_then(|p| p.video_framerate)
            .or_else(|| base_cfg.as_ref().and_then(|c| c.video_framerate));
        self.spawn_capture_formats_probe(CaptureFormatProbeRequest {
            saved_fourcc,
            saved_res,
            saved_fps,
            notify_ctx,
            announce,
        });
    }

    pub fn request_capture_formats_probe_with_cfg(
        &mut self,
        cfg: &MichadameConfig,
        notify_ctx: Option<egui::Context>,
        announce: bool,
    ) {
        let active_prof = cfg.profiles.get(&cfg.active_profile);
        let saved_fourcc = active_prof.and_then(|p| p.video_format_fourcc.clone());
        let saved_res = active_prof
            .and_then(|p| p.video_resolution)
            .or(cfg.video_resolution);
        let saved_fps = active_prof
            .and_then(|p| p.video_framerate)
            .or(cfg.video_framerate);
        self.spawn_capture_formats_probe(CaptureFormatProbeRequest {
            saved_fourcc,
            saved_res,
            saved_fps,
            notify_ctx,
            announce,
        });
    }

    fn spawn_capture_formats_probe(&mut self, req: CaptureFormatProbeRequest) {
        self.hardware.supported_formats.clear();
        self.hardware.selected_format_index = 0;
        self.hardware.selected_resolution = (0, 0);
        let device = self.hardware.selected_video_device.clone();
        if device.is_empty() {
            self.capture_format_probing = false;
            return;
        }
        self.capture_format_probe_gen = self.capture_format_probe_gen.wrapping_add(1);
        self.capture_format_probing = true;
        let announce = req.announce;
        let job = V4l2FormatProbeJob {
            thread_name: "v4l2-format-probe",
            generation: self.capture_format_probe_gen,
            device,
            target: V4l2FormatProbeTarget::Capture {
                saved_fourcc: req.saved_fourcc,
                saved_res: req.saved_res,
                saved_fps: req.saved_fps,
                announce,
            },
            notify_ctx: req.notify_ctx,
        };
        if let Err(e) = spawn_v4l2_format_probe_worker(self.v4l2_format_probe_tx.clone(), job) {
            self.capture_format_probing = false;
            if announce {
                self.error(format!("Failed to spawn format scanner: {e}"));
            }
        }
    }

    pub fn request_webcam_formats_probe(
        &mut self,
        notify_ctx: Option<egui::Context>,
        options: CameraFormatProbeOptions,
    ) {
        let Some(device) = self.webcam.config.device.clone() else {
            self.webcam_format_probing = false;
            return;
        };
        self.webcam.formats_probed_for_device = Some(device.clone());
        self.webcam_format_probe_gen = self.webcam_format_probe_gen.wrapping_add(1);
        self.webcam_format_probing = true;
        let job = V4l2FormatProbeJob {
            thread_name: "webcam-format-probe",
            generation: self.webcam_format_probe_gen,
            device,
            target: V4l2FormatProbeTarget::Webcam {
                select_first_defaults: options.select_first_defaults,
                announce_err: options.announce_errors,
            },
            notify_ctx,
        };
        if let Err(e) = spawn_v4l2_format_probe_worker(self.v4l2_format_probe_tx.clone(), job) {
            self.webcam_format_probing = false;
            if options.announce_errors {
                self.error(format!("Failed to spawn webcam format scanner: {e}"));
            }
        }
    }

    pub fn request_vtuber_formats_probe(
        &mut self,
        notify_ctx: Option<egui::Context>,
        options: CameraFormatProbeOptions,
    ) {
        let Some(device) = self.webcam.config.vtuber.tracking_device.clone() else {
            self.webcam.vtuber_format_probing = false;
            return;
        };
        self.webcam.vtuber_formats_probed_for_device = Some(device.clone());
        self.webcam.vtuber_format_probe_gen = self.webcam.vtuber_format_probe_gen.wrapping_add(1);
        self.webcam.vtuber_format_probing = true;
        let job = V4l2FormatProbeJob {
            thread_name: "vtuber-format-probe",
            generation: self.webcam.vtuber_format_probe_gen,
            device,
            target: V4l2FormatProbeTarget::VtuberTracker {
                select_first_defaults: options.select_first_defaults,
                announce_err: options.announce_errors,
            },
            notify_ctx,
        };
        if let Err(e) = spawn_v4l2_format_probe_worker(self.v4l2_format_probe_tx.clone(), job) {
            self.webcam.vtuber_format_probing = false;
            if options.announce_errors {
                self.error(format!(
                    "Failed to spawn tracking camera format scanner: {e}"
                ));
            }
        }
    }

    fn poll_usb_reset_result(&mut self) -> bool {
        let Some(rx) = &self.usb_reset_receiver else {
            return false;
        };
        match rx.try_recv() {
            Ok((is_startup, res)) => {
                self.usb_reset_in_progress = false;
                self.usb_reset_receiver = None;
                if is_startup && res.is_ok() {
                    tracing::info!("USB device reset on startup as requested.");
                }
                self.info(format_usb_reset_message(is_startup, &res));
                true
            }
            Err(crossbeam_channel::TryRecvError::Empty) => false,
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                self.usb_reset_in_progress = false;
                self.usb_reset_receiver = None;
                false
            }
        }
    }

    fn apply_capture_formats_selection(&mut self, saved_hint: &SavedCaptureFormatHint) {
        if let Some((res, fps)) = self
            .hardware
            .supported_formats
            .first()
            .and_then(|f| resolve_format_res_and_fps(f, None, None))
        {
            self.hardware.selected_resolution = res;
            self.hardware.selected_framerate = fps;
        }
        let prof = self.profiles.get(&self.active_profile);
        let eff_fourcc = prof
            .and_then(|p| p.video_format_fourcc.as_deref())
            .or(saved_hint.fourcc.as_deref());
        let eff_res = prof
            .and_then(|p| p.video_resolution)
            .or(saved_hint.resolution);
        let eff_fps = prof
            .and_then(|p| p.video_framerate)
            .or(saved_hint.framerate);
        let Some(idx) = find_format_index(&self.hardware.supported_formats, eff_fourcc) else {
            return;
        };
        self.hardware.selected_format_index = idx;
        if let Some((res, fps)) =
            resolve_format_res_and_fps(&self.hardware.supported_formats[idx], eff_res, eff_fps)
        {
            self.hardware.selected_resolution = res;
            self.hardware.selected_framerate = fps;
        }
    }

    fn apply_capture_format_probe_result(
        &mut self,
        env: V4l2ProbeEnvelope,
        hint: SavedCaptureFormatHint,
        announce: bool,
    ) -> bool {
        if env.generation != self.capture_format_probe_gen
            || env.device != self.hardware.selected_video_device
        {
            return false;
        }
        self.capture_format_probing = false;
        match env.formats {
            Ok(formats) => {
                if announce {
                    self.info(format!(
                        "Found {} formats for {}.",
                        formats.len(),
                        env.device
                    ));
                }
                self.hardware.supported_formats = formats;
                self.apply_capture_formats_selection(&hint);
            }
            Err(e) => {
                if announce {
                    self.error(format!("Failed to scan formats: {e}"));
                }
            }
        }
        true
    }

    fn apply_webcam_first_format_defaults(&mut self) {
        if let Some(defaults) = first_format_defaults(&self.webcam.supported_formats) {
            self.webcam.config.format_fourcc = Some(defaults.fourcc);
            if defaults.resolution.is_some() {
                self.webcam.config.resolution = defaults.resolution;
                self.webcam.config.framerate = defaults.framerate;
            }
        }
        self.webcam.config.sync_active_local_profile();
        crate::config::save_config(self);
        crate::config::save_global_hardware_config(self);
    }

    fn apply_webcam_formats_ok(
        &mut self,
        formats: Vec<VideoFormat>,
        select_first_defaults: bool,
        ctx: &egui::Context,
    ) {
        self.webcam.supported_formats = formats;
        let is_local_enabled = self.webcam.config.enabled
            && self.webcam.config.source_mode == WebcamSourceMode::LocalCamera;
        if select_first_defaults {
            self.apply_webcam_first_format_defaults();
            if is_local_enabled {
                self.sync_webcam_stream(Some(ctx));
            }
            return;
        }
        if let Some(idx) = find_format_index(
            &self.webcam.supported_formats,
            self.webcam.config.format_fourcc.as_deref(),
        ) {
            self.webcam.selected_format_index = idx;
        }
        if is_local_enabled && self.webcam.active_stream.is_none() {
            self.sync_webcam_stream(Some(ctx));
        }
    }

    fn apply_webcam_format_probe_result(
        &mut self,
        env: V4l2ProbeEnvelope,
        options: CameraFormatProbeOptions,
        ctx: &egui::Context,
    ) -> bool {
        if env.generation != self.webcam_format_probe_gen
            || self.webcam.config.device.as_deref() != Some(env.device.as_str())
        {
            return false;
        }
        self.webcam_format_probing = false;
        match env.formats {
            Ok(formats) => {
                self.apply_webcam_formats_ok(formats, options.select_first_defaults, ctx)
            }
            Err(e) => {
                if options.announce_errors {
                    self.error(format!("Failed to scan webcam formats: {e}"));
                }
            }
        }
        true
    }

    fn apply_vtuber_first_format_defaults(&mut self) {
        if let Some(defaults) = first_format_defaults(&self.webcam.vtuber_supported_formats) {
            self.webcam.config.vtuber.tracking_format_fourcc = Some(defaults.fourcc);
            if defaults.resolution.is_some() {
                self.webcam.config.vtuber.tracking_resolution = defaults.resolution;
                self.webcam.config.vtuber.tracking_framerate = defaults.framerate;
            }
        }
        self.webcam.config.vtuber.sync_active_profile();
        crate::config::save_config(self);
        crate::config::save_global_hardware_config(self);
    }

    fn apply_vtuber_formats_ok(
        &mut self,
        formats: Vec<VideoFormat>,
        select_first_defaults: bool,
        ctx: &egui::Context,
    ) {
        self.webcam.vtuber_supported_formats = formats;
        let is_vtuber_enabled = self.webcam.config.enabled
            && self.webcam.config.source_mode == WebcamSourceMode::VtuberAvatar;
        if select_first_defaults {
            self.apply_vtuber_first_format_defaults();
            if is_vtuber_enabled {
                self.sync_webcam_stream(Some(ctx));
            }
            return;
        }
        if let Some(idx) = find_format_index(
            &self.webcam.vtuber_supported_formats,
            self.webcam.config.vtuber.tracking_format_fourcc.as_deref(),
        ) {
            self.webcam.vtuber_selected_format_index = idx;
        }
        if is_vtuber_enabled && self.webcam.active_stream.is_none() {
            self.sync_webcam_stream(Some(ctx));
        }
    }

    fn apply_vtuber_format_probe_result(
        &mut self,
        env: V4l2ProbeEnvelope,
        options: CameraFormatProbeOptions,
        ctx: &egui::Context,
    ) -> bool {
        if env.generation != self.webcam.vtuber_format_probe_gen
            || self.webcam.config.vtuber.tracking_device.as_deref() != Some(env.device.as_str())
        {
            return false;
        }
        self.webcam.vtuber_format_probing = false;
        match env.formats {
            Ok(formats) => {
                self.apply_vtuber_formats_ok(formats, options.select_first_defaults, ctx)
            }
            Err(e) => {
                if options.announce_errors {
                    self.error(format!("Failed to scan tracking camera formats: {e}"));
                }
            }
        }
        true
    }

    fn apply_camera_format_probe_target(
        &mut self,
        env: V4l2ProbeEnvelope,
        target: V4l2FormatProbeTarget,
        ctx: &egui::Context,
    ) -> bool {
        match target {
            V4l2FormatProbeTarget::Webcam {
                select_first_defaults,
                announce_err,
            } => self.apply_webcam_format_probe_result(
                env,
                CameraFormatProbeOptions {
                    select_first_defaults,
                    announce_errors: announce_err,
                },
                ctx,
            ),
            V4l2FormatProbeTarget::VtuberTracker {
                select_first_defaults,
                announce_err,
            } => self.apply_vtuber_format_probe_result(
                env,
                CameraFormatProbeOptions {
                    select_first_defaults,
                    announce_errors: announce_err,
                },
                ctx,
            ),
            V4l2FormatProbeTarget::Capture { .. } => false,
        }
    }

    fn handle_v4l2_format_probe_result(
        &mut self,
        res: V4l2FormatProbeResult,
        ctx: &egui::Context,
    ) -> bool {
        let env = V4l2ProbeEnvelope {
            generation: res.generation,
            device: res.device,
            formats: res.formats,
        };
        match res.target {
            V4l2FormatProbeTarget::Capture {
                saved_fourcc,
                saved_res,
                saved_fps,
                announce,
            } => {
                let hint = SavedCaptureFormatHint {
                    fourcc: saved_fourcc,
                    resolution: saved_res,
                    framerate: saved_fps,
                };
                self.apply_capture_format_probe_result(env, hint, announce)
            }
            target => self.apply_camera_format_probe_target(env, target, ctx),
        }
    }

    pub fn poll_async_hardware_tasks(&mut self, ctx: &egui::Context) -> bool {
        let mut handled = self.poll_usb_reset_result();
        let probe_results: Vec<_> = self.v4l2_format_probe_rx.try_iter().collect();
        for res in probe_results {
            if self.handle_v4l2_format_probe_result(res, ctx) {
                handled = true;
            }
        }
        handled
    }

    fn launch_selected_steam_game_if_any(&mut self) -> bool {
        let Some(game) = self
            .selected_steam_game
            .as_ref()
            .and_then(|appid| self.steam_games.iter().find(|g| &g.appid == appid).cloned())
        else {
            return true;
        };
        let script = self.gamescope_launcher_script.clone();
        let launched = if self.steam_deck.is_some() {
            crate::steam_deck::launch::prepare(self, &game)
        } else {
            crate::gamescope::steam::launch_steam_game(&game, &script)
        };
        if let Err(e) = launched {
            self.error(format!("Failed to launch Steam game '{}': {e}", game.name));
            return false;
        }
        self.info(format!("Launching '{}' via Steam...", game.name));
        true
    }

    fn try_connect_gamescope_dma_pipeline(
        &self,
        capture_target: Option<&str>,
        request_repaint: Arc<dyn Fn() + Send + Sync>,
    ) -> GamescopeDmaPipeline {
        let mut dma_handle = crate::gamescope::pipewire_dma::start_gamescope_dma_stream(
            capture_target,
            request_repaint,
            self.hardware.video_queue_drops.clone(),
        );
        let egl_importer = dma_handle
            .as_ref()
            .and_then(|_| crate::gamescope::egl::EglDmaBufImporter::new())
            .map(|imp| Arc::new(Mutex::new(imp)));
        if egl_importer.is_none() {
            // Release native PipeWire DMA stream immediately if EGL importer construction failed
            dma_handle = None;
        }
        GamescopeDmaPipeline {
            dma_handle,
            egl_importer,
        }
    }

    fn start_gamescope_audio_capture(
        &mut self,
        request_repaint: Arc<dyn Fn() + Send + Sync>,
    ) -> Option<crate::gamescope::audio::GamescopeAudioHandle> {
        let config = crate::gamescope::audio::GamescopeAudioConfig {
            peak_amplitude_shared: self.hardware.audio_peak_amplitude.clone(),
            audio_latency_ms: self.hardware.audio_latency_ms.clone(),
            buffer_size: self.hardware.audio_buffer_size,
            sample_rate: self.hardware.audio_sample_rate,
            sample_format: self.hardware.audio_sample_format.clone(),
            request_repaint,
            replay: self.replay.audio.clone(),
        };
        match crate::gamescope::audio::start_gamescope_audio(config) {
            Ok(handle) => {
                handle.stream.set_volume(self.effective_local_volume());
                self.replay.set_game_volume(self.hardware.master_volume);
                self.info("Gamescope audio hooked successfully.");
                Some(handle)
            }
            Err(e) => {
                self.error(format!("Failed to hook Gamescope audio: {e}"));
                None
            }
        }
    }

    fn init_desktop_gamescope_dma(
        &self,
        request_repaint: Arc<dyn Fn() + Send + Sync>,
    ) -> GamescopeDmaPipeline {
        let pipeline = self.try_connect_gamescope_dma_pipeline(None, request_repaint);
        if pipeline.dma_handle.is_some() {
            tracing::info!(
                "Native PipeWire DMA-BUF zero-copy pipeline initialized for Gamescope video"
            );
        } else {
            tracing::warn!("Gamescope DMA-BUF pipeline not ready yet; will retry until ready");
        }
        pipeline
    }

    fn build_gamescope_hook_state(
        &mut self,
        request_repaint: Arc<dyn Fn() + Send + Sync>,
    ) -> GamescopeHookState {
        let is_deck = self.steam_deck.is_some();
        let pipeline = if is_deck {
            GamescopeDmaPipeline::empty()
        } else {
            self.init_desktop_gamescope_dma(Arc::clone(&request_repaint))
        };
        let audio_handle = self.start_gamescope_audio_capture(request_repaint);
        let input_client = connect_gamescope_input_if_desktop(is_deck);
        let x11_cursor_monitor =
            (!is_deck).then(crate::gamescope::x11_cursor::GamescopeX11CursorMonitor::start_auto);
        let initial_resolution = if is_deck {
            (1280, 800)
        } else {
            crate::gamescope::video::detect_gamescope_resolution()
        };
        let now = Instant::now();
        GamescopeHookState {
            is_active: true,
            passthrough_enabled: true,
            dma_handle: pipeline.dma_handle,
            egl_importer: pipeline.egl_importer,
            current_dmabuf_frame: None,
            video_handle: None,
            audio_handle,
            input_client,
            x11_cursor_monitor,
            cursor_texture: None,
            prev_modifiers: egui::Modifiers::default(),
            initial_resolution,
            last_cursor_retry: Some(now),
            dma_retry_count: 0,
            last_dma_retry: Some(now),
        }
    }

    pub fn start_gamescope_hook(&mut self, ctx: &egui::Context) {
        self.stop_stream_resources();
        if !self.launch_selected_steam_game_if_any() {
            return;
        }

        // Stash current normal profile and capture card parameters
        self.previous_gamescope_normal_profile = Some(self.stash_normal_profile());
        if let Some(deck) = &mut self.steam_deck {
            deck.source = crate::steam_deck::Source::Steam;
            deck.tab = crate::steam_deck::Tab::Game;
        }
        // Apply dedicated gamescope profile
        crate::config::apply_profile_to_state(self, &self.gamescope_profile.clone());

        let (_frame_tx, frame_rx) = crossbeam_channel::bounded(2);
        self.frame_receiver = Some(frame_rx);
        self.hardware.video_queue_drops = Arc::new(AtomicU64::new(0));
        self.reset_stream_frame_stats();
        self.open_video_window_for_stream();

        let hook_state = self.build_gamescope_hook_state(repaint_request(ctx));
        self.gamescope_hook = Some(hook_state);

        let message = if self.steam_deck.is_some() {
            "Waiting for Steam game capture. L5 hooks/unhooks the cursor."
        } else {
            "Gamescope hook started (4K 60Hz). Mouse/keyboard passthrough active (Shift+Tab to release)."
        };
        self.info(message);
        ctx.request_repaint();
    }

    fn poll_steam_deck_gamescope_launch(&mut self, ctx: &egui::Context) {
        crate::steam_deck::launch::poll(self, ctx);
        crate::steam_deck::capture::poll(self, ctx);
        let timed_out = self.latest_frame.is_none()
            && self.gamescope_hook.is_some()
            && self
                .steam_deck
                .as_ref()
                .and_then(|d| d.launch_started)
                .is_some_and(|t| t.elapsed() > Duration::from_secs(300));
        if timed_out {
            self.error("Steam game capture did not become available within five minutes. Check the Deck launch log and Steam dialogs.");
            self.stop_stream(ctx);
        }
    }

    fn next_gamescope_dma_retry_attempt(&mut self, ctx: &egui::Context) -> DmaRetryDecision {
        const MAX_DMA_RETRIES: u32 = 15;
        const DMA_RETRY_INTERVAL: Duration = Duration::from_secs(1);

        let Some(hook) = self.gamescope_hook.as_mut() else {
            return DmaRetryDecision::Wait;
        };
        let now = Instant::now();
        if let Some(remaining) = hook
            .last_dma_retry
            .and_then(|last| DMA_RETRY_INTERVAL.checked_sub(now.duration_since(last)))
            .filter(|d| !d.is_zero())
        {
            ctx.request_repaint_after(remaining);
            return DmaRetryDecision::Wait;
        }
        hook.last_dma_retry = Some(now);
        if hook.dma_retry_count >= MAX_DMA_RETRIES {
            return DmaRetryDecision::Exhausted(format!(
                "Gamescope DMA-BUF failed after {MAX_DMA_RETRIES} retries; giving up."
            ));
        }
        hook.dma_retry_count += 1;
        DmaRetryDecision::Attempt(hook.dma_retry_count)
    }

    fn attempt_gamescope_dma_retry(&mut self, ctx: &egui::Context) -> Option<String> {
        const MAX_DMA_RETRIES: u32 = 15;
        const DMA_RETRY_INTERVAL: Duration = Duration::from_secs(1);

        let next_retry = match self.next_gamescope_dma_retry_attempt(ctx) {
            DmaRetryDecision::Wait => return None,
            DmaRetryDecision::Exhausted(msg) => return Some(msg),
            DmaRetryDecision::Attempt(count) => count,
        };
        let capture_target = self
            .steam_deck
            .as_ref()
            .and_then(|d| d.capture_target.as_deref());
        let pipeline =
            self.try_connect_gamescope_dma_pipeline(capture_target, repaint_request(ctx));
        if pipeline.dma_handle.is_some() {
            tracing::info!(
                "Gamescope DMA-BUF pipeline connected on retry {next_retry}/{MAX_DMA_RETRIES}"
            );
            if let Some(hook) = &mut self.gamescope_hook {
                hook.dma_handle = pipeline.dma_handle;
                hook.egl_importer = pipeline.egl_importer;
            }
        } else {
            ctx.request_repaint_after(DMA_RETRY_INTERVAL);
        }
        None
    }

    pub fn poll_gamescope_dma_retry(&mut self, ctx: &egui::Context) {
        if self.steam_deck.is_some() {
            self.poll_steam_deck_gamescope_launch(ctx);
            return;
        }
        let needs_retry = match self.gamescope_hook.as_mut() {
            Some(hook) if hook.is_active => {
                refresh_gamescope_cursor_monitor(hook);
                matches!(
                    check_existing_gamescope_dma(hook),
                    DmaPollStatus::NeedsRetry
                )
            }
            _ => false,
        };
        if !needs_retry {
            return;
        }
        if let Some(msg) = self.attempt_gamescope_dma_retry(ctx) {
            self.error(msg);
            self.stop_gamescope_hook();
            self.ui.control_window_open = true;
        }
    }

    pub fn restart_audio_stream(&mut self, ctx: &egui::Context) {
        self.replay.disable();
        self.replay.sync_audio_filter();
        self.hardware.active_audio_stream = None;

        if let Some(mic) = &self.hardware.selected_audio_source_name {
            match devices::audio::start_audio_stream(devices::audio::AudioStreamParams {
                source_name: mic.clone(),
                format: devices::audio::AudioCaptureFormat {
                    buffer_size: self.hardware.audio_buffer_size,
                    sample_rate: self.hardware.audio_sample_rate,
                    sample_format: self.hardware.audio_sample_format.clone(),
                },
                peak_amplitude_shared: Arc::clone(&self.hardware.audio_peak_amplitude),
                audio_latency_ms: Arc::clone(&self.hardware.audio_latency_ms),
                request_repaint: repaint_request(ctx),
                replay: self.replay.audio.clone(),
            }) {
                Ok(handle) => {
                    handle.set_volume(self.effective_local_volume());
                    self.replay.set_game_volume(self.hardware.master_volume);
                    self.hardware.active_audio_stream = Some(handle);
                    self.info("Audio stream restarted with new buffer size.");
                }
                Err(e) => {
                    self.error(format!("Failed to restart audio: {e}"));
                }
            }
        }
    }

    fn update_active_mic_if_same_device(&self, device_name: &str) -> bool {
        let Some(stream) = &self.mic.active_stream else {
            return false;
        };
        if stream.device_name != device_name {
            return false;
        }
        if let Ok(mut cfg) = stream.config.write() {
            *cfg = self.mic.config.clone();
        }
        true
    }

    fn start_mic_capture(&mut self, device_name: String) {
        let params = crate::devices::mic::MicStreamParams {
            device_name: device_name.clone(),
            initial_config: self.mic.config.clone(),
            meter: crate::devices::mic::MicLevelMeterHandles {
                current_level_db: self.mic.current_level_db.clone(),
                peak_level_db: self.mic.peak_level_db.clone(),
                is_clipping: self.mic.is_clipping.clone(),
            },
            vc_telemetry: self.mic.vc_telemetry.clone(),
            replay: self.replay.audio.clone(),
        };
        match crate::devices::mic::start_mic_stream(params) {
            Ok(handle) => {
                self.info(format!("Microphone capture started for {device_name}."));
                self.mic.active_stream = Some(handle);
            }
            Err(e) => {
                self.error(format!("Failed to start microphone ({device_name}): {e}"));
            }
        }
    }

    pub fn sync_mic_stream(&mut self) {
        if self.steam_deck.is_some() || !self.mic.config.enabled {
            if self.mic.active_stream.is_some() {
                self.info("Microphone stream stopped.");
                self.mic.active_stream = None;
            }
            return;
        }

        let Some(device_name) = self
            .mic
            .config
            .device_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .map(ToOwned::to_owned)
        else {
            self.mic.active_stream = None;
            return;
        };

        if self.update_active_mic_if_same_device(&device_name) {
            return;
        }
        self.mic.active_stream = None;
        self.start_mic_capture(device_name);
    }

    fn clear_webcam_stream_state(&mut self, stop_tracker: bool) {
        self.webcam.active_stream = None;
        self.webcam.frame_receiver = None;
        self.webcam.latest_frame = None;
        self.webcam.stream_routed_to_vtuber = false;
        if stop_tracker {
            self.webcam.vtuber.stop_tracker();
        }
    }

    fn resolve_vtuber_camera_target(&mut self) -> WebcamTargetResolution {
        let Some(device_name) = self
            .webcam
            .config
            .vtuber
            .tracking_device
            .as_deref()
            .filter(|d| !d.is_empty())
            .map(ToOwned::to_owned)
        else {
            return WebcamTargetResolution::MissingDevice;
        };
        if self.webcam.vtuber_format_probing
            && self.webcam.vtuber_supported_formats.is_empty()
            && self.webcam.config.vtuber.tracking_format_fourcc.is_none()
        {
            return WebcamTargetResolution::WaitingForProbe;
        }
        let format = resolve_video_format_for_camera(
            &self.webcam.vtuber_supported_formats,
            &mut self.webcam.vtuber_selected_format_index,
            self.webcam.config.vtuber.tracking_format_fourcc.as_deref(),
        );
        WebcamTargetResolution::Ready(ResolvedWebcamTarget {
            device_name,
            format,
            resolution: self
                .webcam
                .config
                .vtuber
                .tracking_resolution
                .unwrap_or((640, 480)),
            framerate: self.webcam.config.vtuber.tracking_framerate.unwrap_or(30),
        })
    }

    fn resolve_local_webcam_target(&mut self) -> WebcamTargetResolution {
        let Some(device_name) = self
            .webcam
            .config
            .device
            .as_deref()
            .filter(|d| !d.is_empty())
            .map(ToOwned::to_owned)
        else {
            return WebcamTargetResolution::MissingDevice;
        };
        if self.webcam_format_probing
            && self.webcam.supported_formats.is_empty()
            && self.webcam.config.format_fourcc.is_none()
        {
            return WebcamTargetResolution::WaitingForProbe;
        }
        let format = resolve_video_format_for_camera(
            &self.webcam.supported_formats,
            &mut self.webcam.selected_format_index,
            self.webcam.config.format_fourcc.as_deref(),
        );
        WebcamTargetResolution::Ready(ResolvedWebcamTarget {
            device_name,
            format,
            resolution: self.webcam.config.resolution.unwrap_or((640, 480)),
            framerate: self.webcam.config.framerate.unwrap_or(30),
        })
    }

    fn is_webcam_stream_matching(&self, target: &ResolvedWebcamTarget, want_vtuber: bool) -> bool {
        self.webcam.active_stream.as_ref().is_some_and(|stream| {
            stream.device == target.device_name
                && stream.format_fourcc == target.format.fourcc
                && stream.resolution == target.resolution
                && stream.framerate == target.framerate
                && self.webcam.stream_routed_to_vtuber == want_vtuber
        })
    }

    fn build_webcam_frame_channels(
        &mut self,
        want_vtuber: bool,
    ) -> Option<crate::devices::webcam::WebcamFrameChannels> {
        if want_vtuber {
            let tracker = self.webcam.vtuber.tracker_handle.as_ref()?;
            return Some(crate::devices::webcam::WebcamFrameChannels {
                sender: tracker.frame_tx.clone(),
                drop_rx: tracker.frame_drop_rx.clone(),
            });
        }
        let (tx, rx) = crossbeam_channel::bounded(1);
        let drop_rx = rx.clone();
        self.webcam.frame_receiver = Some(rx);
        Some(crate::devices::webcam::WebcamFrameChannels {
            sender: tx,
            drop_rx,
        })
    }

    fn prepare_webcam_source_mode(&mut self, want_vtuber: bool, ctx: Option<&egui::Context>) {
        if want_vtuber {
            self.webcam
                .vtuber
                .sync_assets_with_config(&self.webcam.config.vtuber, ctx.cloned());
            crate::devices::webcam::set_webcam_target_dimensions(
                crate::devices::webcam::WebcamDimensions {
                    width: 640,
                    height: 480,
                },
            );
        } else {
            self.webcam.vtuber.stop_tracker();
        }
    }

    fn spawn_webcam_capture(
        &mut self,
        target: ResolvedWebcamTarget,
        want_vtuber: bool,
        ctx: Option<&egui::Context>,
    ) {
        let prev_thread = self
            .webcam
            .active_stream
            .as_mut()
            .and_then(|s| s.take_stop_handle());
        self.clear_webcam_stream_state(false);
        let Some(channels) = self.build_webcam_frame_channels(want_vtuber) else {
            return;
        };
        let device_name = target.device_name.clone();
        let params = crate::devices::webcam::WebcamStreamParams {
            config: target.into_stream_config(),
            channels,
            request_repaint: optional_repaint_request(ctx),
            prev_thread,
        };
        match crate::devices::webcam::start_webcam_stream(params) {
            Ok(handle) => {
                let msg = if want_vtuber {
                    format!("VTuber face tracking camera started ({device_name}).")
                } else {
                    format!("Webcam capture started for {device_name}.")
                };
                self.info(msg);
                self.webcam.active_stream = Some(handle);
                self.webcam.stream_routed_to_vtuber = want_vtuber;
            }
            Err(e) => self.error(format!("Failed to start webcam ({device_name}): {e}")),
        }
    }

    pub fn sync_webcam_stream(&mut self, ctx: Option<&egui::Context>) {
        if self.steam_deck.is_some() || !self.webcam.config.enabled {
            if self.webcam.active_stream.is_some() {
                self.info("Webcam stream stopped.");
            }
            self.clear_webcam_stream_state(true);
            return;
        }

        let want_vtuber = self.webcam.config.source_mode == WebcamSourceMode::VtuberAvatar;
        self.prepare_webcam_source_mode(want_vtuber, ctx);

        let resolved = if want_vtuber {
            self.resolve_vtuber_camera_target()
        } else {
            self.resolve_local_webcam_target()
        };
        let target = match resolved {
            WebcamTargetResolution::Ready(target) => target,
            WebcamTargetResolution::WaitingForProbe => return,
            WebcamTargetResolution::MissingDevice => {
                self.clear_webcam_stream_state(true);
                return;
            }
        };

        if want_vtuber {
            if let Err(e) = self.webcam.vtuber.ensure_tracker_running(ctx.cloned()) {
                self.error(format!("Failed to start VTuber face tracker: {e}"));
                return;
            }
        }
        if self.is_webcam_stream_matching(&target, want_vtuber) {
            return;
        }
        self.spawn_webcam_capture(target, want_vtuber, ctx);
    }

    fn prepare_video_file_profile_and_state(&mut self) {
        // Stash current normal profile and capture card parameters.
        // Container metadata (dimensions, duration, framerate) is probed asynchronously
        // on the video player worker thread and delivered via `PlayerEvent::Started`.
        self.previous_normal_profile = Some(self.stash_normal_profile());
        self.stash_capture_video_params();

        // Apply dedicated video profile (starts with default settings or previously saved video profile)
        crate::config::apply_profile_to_state(self, &self.video_profile.clone());

        if self.hardware.selected_resolution.0 == 0 || self.hardware.selected_resolution.1 == 0 {
            self.hardware.selected_resolution = (640, 480);
            self.hardware.selected_framerate = 30;
        }
        self.reset_stream_frame_stats();
        self.replay.set_game_volume(self.hardware.master_volume);
    }

    fn build_video_file_config(
        &self,
        path: &Path,
        stop_requested: Arc<AtomicBool>,
        request_repaint: Arc<dyn Fn() + Send + Sync>,
    ) -> VideoFileConfig {
        VideoFileConfig {
            file_path: path.to_path_buf(),
            scaler_filter: self.scaler_filter.clone(),
            color_range: self.color_range.clone(),
            stop_requested,
            request_repaint,
            peak_amplitude: Arc::clone(&self.hardware.audio_peak_amplitude),
            audio_latency_ms: Arc::clone(&self.hardware.audio_latency_ms),
            replay_audio: self.replay.audio.clone(),
            master_volume: self.effective_local_volume(),
        }
    }

    fn spawn_video_file_player(&mut self, path: &Path, ctx: &egui::Context) -> VideoPlayerState {
        let (frame_tx, frame_rx) = crossbeam_channel::bounded(2);
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        self.frame_receiver = Some(frame_rx);
        self.video_player_event_receiver = Some(event_rx);

        let shared = VideoFileSharedState::new();
        let config = self.build_video_file_config(
            path,
            Arc::clone(&shared.stop_requested),
            repaint_request(ctx),
        );
        let allow_hwdec = self.hardware.video_hwdec;
        crate::video::player::set_default_video_hwdec(allow_hwdec);

        let handles = VideoFilePlaybackHandles {
            frame_sender: frame_tx,
            status_sender: event_tx,
            command_receiver: cmd_rx,
            position_us: Arc::clone(&shared.position_us),
            is_paused_shared: Arc::clone(&shared.is_paused),
            is_eof_shared: Arc::clone(&shared.is_eof),
        };
        let handle = spawn_video_file_worker(handles, config, allow_hwdec, repaint_request(ctx));
        build_initial_video_player_state(path.to_path_buf(), cmd_tx, shared, handle)
    }

    pub fn start_video_file(&mut self, path: &Path, ctx: &egui::Context) {
        if self.steam_deck.is_some() {
            return;
        }
        self.stop_stream_resources();
        self.prepare_video_file_profile_and_state();
        self.video_player = Some(self.spawn_video_file_player(path, ctx));
        self.replay.sync_audio_filter();
        self.open_video_window_for_stream();
    }

    pub fn open_video_file_dialog(&mut self, ctx: &egui::Context) {
        if self.steam_deck.is_some() {
            return;
        }
        self.spawn_file_dialog(ctx, || {
            rfd::FileDialog::new()
                .add_filter(
                    "Video files",
                    &[
                        "mp4", "mkv", "avi", "mov", "webm", "flv", "wmv", "m4v", "ts", "mpg",
                        "mpeg", "vob", "ogv", "3gp",
                    ],
                )
                .add_filter("All files", &["*"])
                .set_title("Open Video File")
                .pick_file()
                .map(AsyncFileDialogResult::VideoFile)
        });
    }

    fn handle_video_file_started(&mut self, started: VideoFileStartedInfo, ctx: &egui::Context) {
        let valid_dims = started.width > 0 && started.height > 0;
        if let Some(ref mut player) = self.video_player {
            player.duration_secs = started.duration_secs;
            if valid_dims {
                player.file_width = started.width;
                player.file_height = started.height;
            }
        }
        if valid_dims {
            self.hardware.selected_resolution = (started.width, started.height);
            self.hardware.selected_framerate = (started.framerate.round() as u32).max(1);
            resize_root_viewport(ctx, egui::vec2(started.width as f32, started.height as f32));
        }
        self.fullscreen_toggle_frame_count = Some(0);
        self.info("Video file playback started.");
    }

    fn dispatch_video_file_player_event(&mut self, event: PlayerEvent, ctx: &egui::Context) {
        match event {
            PlayerEvent::Started {
                width,
                height,
                duration_secs,
                framerate,
            } => self.handle_video_file_started(
                VideoFileStartedInfo {
                    width,
                    height,
                    duration_secs,
                    framerate,
                },
                ctx,
            ),
            PlayerEvent::Failed(err) => {
                self.error(format!("Video file playback failed: {err}"));
                self.stop_video_file();
                self.exit_video_window_to_controls(ctx);
            }
            PlayerEvent::Eof => {
                if let Some(ref mut p) = self.video_player {
                    p.is_eof = true;
                    p.is_paused = true;
                }
            }
            PlayerEvent::Stopped => {}
        }
    }

    pub fn handle_video_file_player_events(&mut self, ctx: &egui::Context) -> bool {
        let mut handled = false;
        while let Some(rx) = self.video_player_event_receiver.as_ref() {
            let Ok(event) = rx.try_recv() else {
                break;
            };
            handled = true;
            self.dispatch_video_file_player_event(event, ctx);
        }
        handled
    }

    /// Effective volume for local speaker output sinks. When the Replay Buffer Scrub Player
    /// window is open, local game/stream audio is muted (`0.0`) so it does not interfere with
    /// the scrub player, while the background replay buffer and Twitch stream continue at
    /// `self.hardware.master_volume`.
    pub fn effective_local_volume(&self) -> f32 {
        if self.replay_scrub.is_open() {
            0.0
        } else {
            self.hardware.master_volume.clamp(0.0, 1.0)
        }
    }

    pub fn sync_local_audio_volume(&self) {
        let local_vol = self.effective_local_volume();
        if let Some(ref audio_stream) = self.hardware.active_audio_stream {
            audio_stream.set_volume(local_vol);
        }
        if let Some(ah) = self
            .gamescope_hook
            .as_ref()
            .and_then(|gs| gs.audio_handle.as_ref())
        {
            ah.stream.set_volume(local_vol);
        }
        if let Some(ref player) = self.video_player {
            let _ = player
                .command_sender
                .send(PlayerCommand::SetVolume(local_vol));
        }
        if let Some(ref tx) = self.pc98.command_tx {
            let _ = tx.send(Pc98Command::SetVolume(local_vol));
        }
        if let Some(ref tx) = self.pc88.command_tx {
            let _ = tx.send(Pc88Command::SetVolume(local_vol));
        }
        if let Some(ref tx) = self.ps5.command_tx {
            let _ = tx.send(Ps5Command::SetVolume(local_vol));
        }
        self.twitch.alert_player.set_volume(local_vol);
    }

    pub fn set_master_volume(&mut self, volume: f32) {
        let volume = volume.clamp(0.0, 1.0);
        self.hardware.master_volume = volume;
        self.replay.set_game_volume(volume);
        if let Some(ref tap) = self.twitch.audio_tap {
            tap.set_game_volume(volume);
        }
        self.sync_local_audio_volume();
        if let Some(ref scrub_player) = self.replay_scrub.player {
            let _ = scrub_player
                .command_sender
                .send(PlayerCommand::SetVolume(volume));
        }
    }

    fn prepare_pc98_session_state(&mut self, ctx: &egui::Context) {
        if let Some(deck) = &mut self.steam_deck {
            deck.source = crate::steam_deck::Source::Pc98;
            deck.tab = crate::steam_deck::Tab::Game;
        }
        self.previous_pc98_normal_profile = Some(self.stash_normal_profile());
        self.stash_capture_video_params();

        // Apply dedicated PC-98 profile (defaults to Halo CRT + Retro PC Bezel)
        crate::config::apply_profile_to_state(self, &self.pc98_profile.clone());

        self.hardware.selected_resolution = (640, 400);
        self.hardware.selected_framerate = 56;
        if self.steam_deck.is_none() {
            resize_root_viewport(ctx, egui::vec2(800.0, 600.0));
        }
        self.reset_stream_frame_stats();
        self.replay.set_game_volume(self.hardware.master_volume);
        self.replay.sync_audio_filter();
    }

    fn spawn_pc98_worker_thread(&mut self, ctx: &egui::Context) -> Option<thread::JoinHandle<()>> {
        let (frame_tx, frame_rx) = crossbeam_channel::bounded(2);
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let stop_requested = Arc::new(AtomicBool::new(false));
        let input_state = Arc::new(Mutex::new(crate::pc98::Pc98InputState::default()));

        self.frame_receiver = Some(frame_rx);
        self.pc98.event_rx = Some(event_rx);
        self.pc98.command_tx = Some(cmd_tx);
        self.pc98.stop_requested = Arc::clone(&stop_requested);
        self.pc98.input_state = Arc::clone(&input_state);
        self.pc98.is_active = true;
        self.pc98.passthrough_enabled = true;
        self.pc98.status_message = Some("Starting NEC PC-98 emulator...".to_string());
        self.pc98.resolution = (640, 400);

        let request_repaint = repaint_request(ctx);
        let worker_params = crate::pc98::libretro::Pc98WorkerParams {
            config: self.pc98.config.clone(),
            frame_tx,
            event_tx: event_tx.clone(),
            command_rx: cmd_rx,
            input_state,
            stop_requested,
            request_repaint: Arc::clone(&request_repaint),
            peak_amplitude: Arc::clone(&self.hardware.audio_peak_amplitude),
            audio_latency_ms: Arc::clone(&self.hardware.audio_latency_ms),
            replay_audio: self.replay.audio.clone(),
            master_volume: self.effective_local_volume(),
        };
        spawn_pc98_libretro_thread(worker_params, event_tx, request_repaint)
    }

    pub fn start_pc98_mode(&mut self, ctx: &egui::Context) {
        self.stop_stream_resources();
        self.prepare_pc98_session_state(ctx);
        self.pc98.worker_thread = self.spawn_pc98_worker_thread(ctx);
        self.open_video_window_for_stream();
        ctx.request_repaint();
    }

    pub fn stop_pc98_mode(&mut self) {
        if self.pc98.is_active {
            // Save PC-98 profile changes while PC-98 mode is still active
            self.pc98_profile = crate::config::build_profile_from_state(self);
            self.save_and_flush_config();
        }

        self.pc98.request_stop();
        if let Some(tx) = self.pc98.command_tx.take() {
            let _ = tx.send(Pc98Command::Stop);
        }
        if let Some(handle) = self.pc98.worker_thread.take() {
            reap_video_thread(handle);
        }

        if self.pc98.is_active {
            self.pc98.is_active = false;
            self.pc98.status_message = None;
            self.restore_capture_resolution_and_framerate();
            let prev_profile = self.previous_pc98_normal_profile.take();
            self.restore_normal_profile(prev_profile);
        }

        self.pc98.event_rx = None;
        self.frame_receiver = None;
        self.latest_frame = None;
    }

    fn apply_picked_pc98_dos_hdd(&mut self, path_str: String) {
        self.pc98.config.dos_hdd_path = path_str.clone();
        let requires_dos_hdd = self
            .pc98
            .games_list
            .iter()
            .find(|g| g.id == self.pc98.config.selected_game)
            .is_some_and(|g| g.boot_mode.requires_dos_hdd());
        if requires_dos_hdd {
            self.pc98.config.hdd1_path = path_str;
        }
        self.info("Updated base bootable MS-DOS hard disk image.");
    }

    fn apply_picked_pc98_drive_media(&mut self, slot: Pc98MediaSlot, path: PathBuf) {
        let path_str = path.to_string_lossy().to_string();
        match slot {
            Pc98MediaSlot::Fdd1 => {
                self.pc98.config.fdd1_path = path_str;
                self.pc98.send_command(Pc98Command::MountFdd {
                    drive: 0,
                    path: Some(path),
                });
            }
            Pc98MediaSlot::Fdd2 => {
                self.pc98.config.fdd2_path = path_str;
                self.pc98.send_command(Pc98Command::MountFdd {
                    drive: 1,
                    path: Some(path),
                });
            }
            Pc98MediaSlot::Hdd1 => {
                self.pc98.config.hdd1_path = path_str;
                if self.pc98.is_active {
                    self.info("HDD1 updated. Reboot PC-98 mode to apply HDD changes.");
                }
            }
            Pc98MediaSlot::Hdd2 => {
                self.pc98.config.hdd2_path = path_str;
                if self.pc98.is_active {
                    self.info("HDD2 updated. Reboot PC-98 mode to apply HDD changes.");
                }
            }
            Pc98MediaSlot::CdRom => {
                self.pc98.config.cdrom_path = path_str;
                if self.pc98.is_active {
                    self.info("CD-ROM updated. Reboot PC-98 mode to apply CD-ROM changes.");
                }
            }
            Pc98MediaSlot::DosHdd => self.apply_picked_pc98_dos_hdd(path_str),
            Pc98MediaSlot::GamesDir => {}
        }
    }

    fn apply_picked_pc98_media(
        &mut self,
        slot: Pc98MediaSlot,
        raw_path: PathBuf,
        notify_ctx: Option<egui::Context>,
    ) {
        if slot == Pc98MediaSlot::GamesDir {
            self.pc98.config.games_dir = raw_path.to_string_lossy().to_string();
            if let Err(e) = self.pc98.start_background_library_scan(notify_ctx) {
                self.error(format!("Failed to scan PC-98 games folder: {e}"));
            }
        } else {
            self.apply_picked_pc98_drive_media(slot, raw_path);
        }
        crate::config::save_config(self);
    }

    fn poll_pc98_library_and_picker(&mut self, ctx: &egui::Context) -> bool {
        let mut handled = false;
        if let Some(scan_res) = self.pc98.poll_library_scan() {
            match scan_res {
                Ok(count) => {
                    self.info(format!("Scanned PC-98 games folder: found {count} games."));
                }
                Err(e) => {
                    self.error(format!("Failed to scan PC-98 games folder: {e}"));
                }
            }
            handled = true;
        }
        if let Some((slot, path)) = self
            .pc98
            .file_picker_rx
            .as_ref()
            .and_then(|rx| rx.try_recv().ok())
        {
            self.apply_picked_pc98_media(slot, path, Some(ctx.clone()));
            handled = true;
        }
        handled
    }

    fn handle_pc98_started(&mut self, resolution: (u32, u32), fps: f64) {
        self.pc98.status_message = None;
        self.pc98.resolution = resolution;
        self.hardware.selected_resolution = resolution;
        self.hardware.selected_framerate = (fps.round() as u32).max(1);
        if let Some(slot) = self.pc98.pending_boot_load_slot.take() {
            self.pc98.send_command(Pc98Command::LoadState { slot });
        } else {
            self.info(
                "NEC PC-98 booted! Keyboard/mouse passthrough active (Shift+Tab to release, F12 for NP2 menu).",
            );
        }
    }

    fn handle_pc98_failed(&mut self, err: String, ctx: &egui::Context) {
        self.release_cursor_capture(ctx);
        self.error(format!("PC-98 emulator error: {err}"));
        self.stop_pc98_mode();
        self.exit_video_window_to_controls(ctx);
    }

    fn dispatch_pc98_event(&mut self, event: Pc98Event, ctx: &egui::Context) {
        match event {
            Pc98Event::SyncProgress(msg) => {
                self.pc98.status_message = Some(msg.clone());
                self.info(msg);
            }
            Pc98Event::Started { width, height, fps } => {
                self.handle_pc98_started((width, height), fps);
            }
            Pc98Event::ResolutionChanged { width, height } => {
                self.pc98.resolution = (width, height);
                self.hardware.selected_resolution = (width, height);
            }
            Pc98Event::StateSaved { slot, meta } => {
                self.pc98.slot_textures.remove(&(meta.game_key, slot));
                self.pc98.refresh_slots_cache();
                self.info(format!(
                    "💾 Saved PC-98 state to Slot {slot} ({})",
                    meta.game_title
                ));
            }
            Pc98Event::StateLoaded { slot, meta } => {
                if !meta.fdd1_path.is_empty() {
                    self.pc98.config.fdd1_path = meta.fdd1_path;
                }
                if !meta.fdd2_path.is_empty() {
                    self.pc98.config.fdd2_path = meta.fdd2_path;
                }
                self.info(format!(
                    "📂 Loaded PC-98 state from Slot {slot} ({})",
                    meta.game_title
                ));
            }
            Pc98Event::Info(msg) => self.info(msg),
            Pc98Event::Failed(err) => self.handle_pc98_failed(err, ctx),
            Pc98Event::Stopped => {}
        }
    }

    pub fn handle_pc98_events(&mut self, ctx: &egui::Context) -> bool {
        let mut handled = self.poll_pc98_library_and_picker(ctx);
        while let Some(rx) = self.pc98.event_rx.as_ref() {
            let Ok(event) = rx.try_recv() else {
                break;
            };
            handled = true;
            self.dispatch_pc98_event(event, ctx);
        }
        if handled {
            ctx.request_repaint();
        }
        handled
    }

    pub fn open_pc98_media_dialog(&mut self, slot: Pc98MediaSlot, ctx: &egui::Context) {
        if let Some(deck) = &mut self.steam_deck {
            let (tx, rx) = crossbeam_channel::bounded(1);
            self.pc98.file_picker_rx = Some(rx);
            let mode = if slot == Pc98MediaSlot::GamesDir {
                crate::ui::file_picker::FilePickerMode::Folder
            } else {
                crate::ui::file_picker::FilePickerMode::File { extension: None }
            };
            deck.file_picker = Some(crate::ui::file_picker::FilePicker::new(
                crate::ui::file_picker::FilePickerConfig {
                    title: "Select PC-98 media or games folder".to_string(),
                    initial: PathBuf::from(&self.pc98.config.games_dir),
                    mode,
                },
                move |path| {
                    let _ = tx.send((slot, path));
                },
            ));
            return;
        }
        self.spawn_file_dialog(ctx, move || {
            pick_pc98_media_with_rfd(slot).map(|path| AsyncFileDialogResult::Pc98Media(slot, path))
        });
    }

    fn prepare_pc88_session_state(&mut self, ctx: &egui::Context) {
        if let Some(deck) = &mut self.steam_deck {
            deck.source = crate::steam_deck::Source::Pc88;
            deck.tab = crate::steam_deck::Tab::Game;
        }
        self.previous_pc88_normal_profile = Some(self.stash_normal_profile());
        self.stash_capture_video_params();

        // Apply dedicated PC-88 profile (defaults to Halo CRT + Retro PC Bezel)
        crate::config::apply_profile_to_state(self, &self.pc88_profile.clone());

        self.hardware.selected_resolution = (640, 400);
        self.hardware.selected_framerate = 56;
        if self.steam_deck.is_none() {
            resize_root_viewport(ctx, egui::vec2(800.0, 600.0));
        }
        self.reset_stream_frame_stats();
        self.replay.set_game_volume(self.hardware.master_volume);
        self.replay.sync_audio_filter();
    }

    fn spawn_pc88_worker_thread(&mut self, ctx: &egui::Context) -> Option<thread::JoinHandle<()>> {
        let (frame_tx, frame_rx) = crossbeam_channel::bounded(2);
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let stop_requested = Arc::new(AtomicBool::new(false));
        let input_state = Arc::new(Mutex::new(crate::pc98::Pc98InputState::default()));

        self.frame_receiver = Some(frame_rx);
        self.pc88.event_rx = Some(event_rx);
        self.pc88.command_tx = Some(cmd_tx);
        self.pc88.stop_requested = Arc::clone(&stop_requested);
        self.pc88.input_state = Arc::clone(&input_state);
        self.pc88.is_active = true;
        self.pc88.passthrough_enabled = true;
        self.pc88.status_message = Some("Starting NEC PC-88 emulator...".to_string());
        self.pc88.resolution = (640, 400);

        let request_repaint = repaint_request(ctx);
        let worker_params = crate::pc88::libretro::Pc88WorkerParams {
            config: self.pc88.config.clone(),
            active_game_floppies: self.pc88.active_game_floppies.clone(),
            frame_tx,
            event_tx: event_tx.clone(),
            command_rx: cmd_rx,
            input_state,
            stop_requested,
            request_repaint: Arc::clone(&request_repaint),
            peak_amplitude: Arc::clone(&self.hardware.audio_peak_amplitude),
            audio_latency_ms: Arc::clone(&self.hardware.audio_latency_ms),
            replay_audio: self.replay.audio.clone(),
            master_volume: self.effective_local_volume(),
        };
        spawn_pc88_libretro_thread(worker_params, event_tx, request_repaint)
    }

    pub fn start_pc88_mode(&mut self, ctx: &egui::Context) {
        self.stop_stream_resources();
        self.prepare_pc88_session_state(ctx);
        self.pc88.worker_thread = self.spawn_pc88_worker_thread(ctx);
        self.open_video_window_for_stream();
        ctx.request_repaint();
    }

    pub fn stop_pc88_mode(&mut self) {
        if self.pc88.is_active {
            // Save PC-88 profile changes while PC-88 mode is still active
            self.pc88_profile = crate::config::build_profile_from_state(self);
            self.save_and_flush_config();
        }

        self.pc88.request_stop();
        if let Some(tx) = self.pc88.command_tx.take() {
            let _ = tx.send(Pc88Command::Stop);
        }
        if let Some(handle) = self.pc88.worker_thread.take() {
            reap_video_thread(handle);
        }

        if self.pc88.is_active {
            self.pc88.is_active = false;
            self.pc88.status_message = None;
            self.restore_capture_resolution_and_framerate();
            let prev_profile = self.previous_pc88_normal_profile.take();
            self.restore_normal_profile(prev_profile);
        }

        self.pc88.event_rx = None;
        self.frame_receiver = None;
        self.latest_frame = None;
    }

    fn apply_picked_pc88_drive_media(&mut self, slot: Pc88MediaSlot, path: PathBuf) {
        let path_str = path.to_string_lossy().to_string();
        match slot {
            Pc88MediaSlot::Fdd1 => {
                self.pc88.config.fdd1_path = path_str;
                self.pc88.send_command(Pc88Command::MountFdd {
                    drive: 0,
                    path: Some(path),
                });
            }
            Pc88MediaSlot::Fdd2 => {
                self.pc88.config.fdd2_path = path_str;
                self.pc88.send_command(Pc88Command::MountFdd {
                    drive: 1,
                    path: Some(path),
                });
            }
            Pc88MediaSlot::Tape => {
                self.pc88.config.tape_path = path_str;
                if self.pc88.is_active {
                    self.info("Tape image updated. Reboot PC-88 mode to apply tape changes.");
                }
            }
            Pc88MediaSlot::GamesDir => {}
        }
    }

    fn apply_picked_pc88_media(
        &mut self,
        slot: Pc88MediaSlot,
        raw_path: PathBuf,
        notify_ctx: Option<egui::Context>,
    ) {
        if slot == Pc88MediaSlot::GamesDir {
            self.pc88.config.games_dir = raw_path.to_string_lossy().to_string();
            if let Err(e) = self.pc88.start_background_library_scan(notify_ctx) {
                self.error(format!("Failed to scan PC-88 games folder: {e}"));
            }
        } else {
            self.apply_picked_pc88_drive_media(slot, raw_path);
        }
        crate::config::save_config(self);
    }

    fn poll_pc88_library_and_picker(&mut self, ctx: &egui::Context) -> bool {
        let mut handled = false;
        if let Some(scan_res) = self.pc88.poll_library_scan() {
            match scan_res {
                Ok(count) => {
                    self.info(format!("Scanned PC-88 games folder: found {count} games."));
                }
                Err(e) => {
                    self.error(format!("Failed to scan PC-88 games folder: {e}"));
                }
            }
            handled = true;
        }
        if let Some((slot, path)) = self
            .pc88
            .file_picker_rx
            .as_ref()
            .and_then(|rx| rx.try_recv().ok())
        {
            self.apply_picked_pc88_media(slot, path, Some(ctx.clone()));
            handled = true;
        }
        handled
    }

    fn handle_pc88_started(&mut self, resolution: (u32, u32), fps: f64) {
        self.pc88.status_message = None;
        self.pc88.resolution = resolution;
        self.hardware.selected_resolution = resolution;
        self.hardware.selected_framerate = (fps.round() as u32).max(1);
        if let Some(slot) = self.pc88.pending_boot_load_slot.take() {
            self.pc88.send_command(Pc88Command::LoadState { slot });
        } else {
            self.info(
                "NEC PC-88 booted! Keyboard/mouse passthrough active (Shift+Tab to release, F12 for Quasi88 menu).",
            );
        }
    }

    fn handle_pc88_failed(&mut self, err: String, ctx: &egui::Context) {
        self.release_cursor_capture(ctx);
        self.error(format!("PC-88 emulator error: {err}"));
        self.stop_pc88_mode();
        self.exit_video_window_to_controls(ctx);
    }

    fn dispatch_pc88_event(&mut self, event: Pc88Event, ctx: &egui::Context) {
        match event {
            Pc88Event::SyncProgress(msg) => {
                self.pc88.status_message = Some(msg.clone());
                self.info(msg);
            }
            Pc88Event::Started { width, height, fps } => {
                self.handle_pc88_started((width, height), fps);
            }
            Pc88Event::ResolutionChanged { width, height } => {
                self.pc88.resolution = (width, height);
                self.hardware.selected_resolution = (width, height);
            }
            Pc88Event::StateSaved { slot, meta } => {
                self.pc88.slot_textures.remove(&(meta.game_key, slot));
                self.pc88.refresh_slots_cache();
                self.info(format!(
                    "💾 Saved PC-88 state to Slot {slot} ({})",
                    meta.game_title
                ));
            }
            Pc88Event::StateLoaded { slot, meta } => {
                if !meta.fdd1_path.is_empty() {
                    self.pc88.config.fdd1_path = meta.fdd1_path;
                }
                if !meta.fdd2_path.is_empty() {
                    self.pc88.config.fdd2_path = meta.fdd2_path;
                }
                self.info(format!(
                    "📂 Loaded PC-88 state from Slot {slot} ({})",
                    meta.game_title
                ));
            }
            Pc88Event::Info(msg) => self.info(msg),
            Pc88Event::Failed(err) => self.handle_pc88_failed(err, ctx),
            Pc88Event::Stopped => {}
        }
    }

    pub fn handle_pc88_events(&mut self, ctx: &egui::Context) -> bool {
        let mut handled = self.poll_pc88_library_and_picker(ctx);
        while let Some(rx) = self.pc88.event_rx.as_ref() {
            let Ok(event) = rx.try_recv() else {
                break;
            };
            handled = true;
            self.dispatch_pc88_event(event, ctx);
        }
        if handled {
            ctx.request_repaint();
        }
        handled
    }

    pub fn validate_ps5_start(&self) -> Result<Ps5ConsoleEntry, String> {
        if !self.ps5.is_controller_connected() {
            return Err(crate::ps5::PS5_CONTROLLER_REQUIRED_ERROR.to_string());
        }
        if !crate::ps5::ffi::is_backend_compiled() {
            return Err(
                "PS5 Remote Play was disabled at compile time (built with --no-default-features)."
                    .to_string(),
            );
        }
        let console = self.ps5.selected_console().cloned().ok_or_else(|| {
            "No PS5 console selected. Discover/register a PS5 or sign in to PSN in the PS5 tab."
                .to_string()
        })?;
        let creds = Ps5CredentialsAvailability {
            has_local: console.has_local_registration(),
            has_psn: console.has_psn_target()
                && self.ps5.is_psn_signed_in()
                && self.ps5.effective_psn_account_id().is_some(),
        };
        validate_ps5_connection_mode(self.ps5.config.connection_mode, creds)?;
        Ok(console)
    }

    fn prepare_ps5_session_profile_and_viewport(
        &mut self,
        ctx: &egui::Context,
    ) -> ((u32, u32), u32) {
        self.previous_ps5_normal_profile = Some(self.stash_normal_profile());
        self.stash_capture_video_params();

        // Apply dedicated PS5 Remote Play rendering profile
        crate::config::apply_profile_to_state(self, &self.ps5_profile.clone());

        self.ps5.config.normalize_framegen();
        let resolution = self.ps5.config.resolution.dimensions();
        let req_fps = self.ps5.config.fps.as_u32();
        self.hardware.selected_resolution = resolution;
        self.hardware.selected_framerate = req_fps;
        self.ps5.active_session_fps = Some(self.ps5.config.fps);
        self.ps5_framegen_pacer.reset();

        if self.steam_deck.is_none() {
            let win_w = (resolution.0 as f32).min(1280.0);
            let win_h = (resolution.1 as f32).min(720.0);
            resize_root_viewport(ctx, egui::vec2(win_w, win_h));
        }
        self.reset_stream_frame_stats();
        self.replay.set_game_volume(self.hardware.master_volume);
        self.replay.sync_audio_filter();
        (resolution, req_fps)
    }

    fn init_ps5_active_state(&mut self, console: &Ps5ConsoleEntry, resolution: (u32, u32)) {
        self.ps5.is_active = true;
        self.ps5.is_connecting = true;
        self.ps5.connected_console_id = console.id.clone();
        self.ps5.connected_console_name = display_console_nickname(&console.nickname);
        self.ps5.status_message = format!("Connecting to {}...", self.ps5.connected_console_name);
        self.ps5.resolution = resolution;
        self.ps5.cant_display_warning = false;
        self.ps5.controller_disconnect_warned = false;
        self.ps5.auto_login_pin_attempted = false;
        self.ps5.keyboard_prompt_open = false;
        self.ps5.keyboard_text.clear();
        self.ps5.login_pin_prompt_open = false;
        self.ps5.login_pin_input.clear();
        self.ps5.login_pin_incorrect = false;
        self.ps5.audio_telemetry.reset();
        self.ps5
            .audio_telemetry
            .target_buffer_ms
            .store(self.ps5.config.clamped_audio_buffer_ms(), Ordering::Relaxed);
    }

    fn build_ps5_params(&self, launch: Ps5WorkerLaunch) -> Ps5SessionParams {
        Ps5SessionParams {
            console_name: self.ps5.connected_console_name.clone(),
            host: launch.console.host.clone(),
            regist_key: launch.console.regist_key_bytes(),
            morning: launch.console.rp_key_bytes(),
            psn_duid_hex: launch.console.psn_duid_hex.clone(),
            psn_token: self.ps5.psn_token.clone(),
            psn_account_id: self.ps5.effective_psn_account_id(),
            console_login_pin: trimmed_non_empty(&launch.console.console_pin),
            mode: self.ps5.config.connection_mode,
            auto_regist_only: false,
            width: launch.video.resolution.0,
            height: launch.video.resolution.1,
            max_fps: launch.video.max_fps,
            bitrate_kbps: self.ps5.config.clamped_bitrate_kbps(),
            codec: self.ps5.config.codec,
            enable_keyboard: self.ps5.config.enable_keyboard,
            enable_dualsense_haptics: self.ps5.config.enable_dualsense_haptics,
            allow_hwdec: self.hardware.video_hwdec,
            scaler_filter: Arc::clone(&self.scaler_filter),
            color_range: Arc::clone(&self.color_range),
            master_volume: self.effective_local_volume(),
            peak_amplitude: Arc::clone(&self.hardware.audio_peak_amplitude),
            audio_latency_ms: Arc::clone(&self.hardware.audio_latency_ms),
            audio_telemetry: Arc::clone(&self.ps5.audio_telemetry),
            queue_drops: Arc::clone(&self.hardware.video_queue_drops),
            replay_audio: self.replay.audio.clone(),
            frame_tx: launch.frame_tx,
            command_rx: launch.command_rx,
            event_tx: launch.event_tx,
            stop_requested: launch.stop_requested,
            request_repaint: launch.request_repaint,
            controller_handle: launch.controller_handle,
        }
    }

    fn init_ps5_worker_and_channels(
        &mut self,
        console: Ps5ConsoleEntry,
        video: Ps5SessionVideoSpec,
        ctx: &egui::Context,
    ) {
        let (frame_tx, frame_rx) = crossbeam_channel::bounded(4);
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let (cmd_tx, cmd_rx) = crossbeam_channel::unbounded();
        let stop_requested = Arc::new(AtomicBool::new(false));
        let request_repaint = repaint_request(ctx);

        self.ps5
            .ensure_controller_monitor(Some(Arc::clone(&request_repaint)));
        let controller_handle = self.ps5.controller_handle();

        self.frame_receiver = Some(frame_rx);
        self.ps5.event_rx = Some(event_rx);
        self.ps5.command_tx = Some(cmd_tx);
        self.ps5.stop_requested = Some(Arc::clone(&stop_requested));
        self.init_ps5_active_state(&console, video.resolution);

        let params = self.build_ps5_params(Ps5WorkerLaunch {
            console,
            video,
            frame_tx,
            command_rx: cmd_rx,
            event_tx,
            stop_requested,
            request_repaint,
            controller_handle,
        });
        self.ps5.worker_thread = spawn_ps5_session_thread(params);
    }

    pub fn start_ps5_mode(&mut self, ctx: &egui::Context) -> Result<(), String> {
        let console = match self.validate_ps5_start() {
            Ok(c) => c,
            Err(err) => {
                self.error(err.clone());
                return Err(err);
            }
        };

        self.stop_stream_resources();
        let (resolution, max_fps) = self.prepare_ps5_session_profile_and_viewport(ctx);
        let video = Ps5SessionVideoSpec {
            resolution,
            max_fps,
        };
        self.init_ps5_worker_and_channels(console, video, ctx);
        self.open_video_window_for_stream();
        ctx.request_repaint();
        Ok(())
    }

    fn reset_ps5_session_flags(&mut self) {
        self.ps5.is_active = false;
        self.ps5.audio_telemetry.reset();
        self.ps5.is_connecting = false;
        self.ps5.cant_display_warning = false;
        self.ps5.keyboard_prompt_open = false;
        self.ps5.login_pin_prompt_open = false;
        self.ps5.controller_disconnect_warned = false;
        self.ps5.auto_login_pin_attempted = false;
    }

    pub fn stop_ps5_mode(&mut self) {
        if self.ps5.is_active {
            // Save PS5 profile changes while PS5 mode is still active
            self.ps5_profile = crate::config::build_profile_from_state(self);
            self.save_and_flush_config();
        }

        if let Some(stop) = self.ps5.stop_requested.take() {
            stop.store(true, Ordering::Release);
        }
        if let Some(tx) = self.ps5.command_tx.take() {
            let _ = tx.send(Ps5Command::Stop);
        }
        if let Some(handle) = self.ps5.worker_thread.take() {
            reap_video_thread(handle);
        }

        if self.ps5.is_active {
            self.reset_ps5_session_flags();
            self.restore_capture_resolution_and_framerate();
            let prev_profile = self.previous_ps5_normal_profile.take();
            self.restore_normal_profile(prev_profile);
        }

        self.ps5.active_session_fps = None;
        self.ps5_framegen_pacer.reset();
        self.ps5.event_rx = None;
        self.frame_receiver = None;
        self.latest_frame = None;
    }

    fn poll_ps5_controller_status(&mut self) -> bool {
        let prev_status = self.ps5.controller_status.clone();
        self.ps5.refresh_controller_status();
        let mut handled = self.ps5.controller_status != prev_status;
        if !self.ps5.is_active {
            return handled;
        }
        if self.ps5.is_controller_connected() {
            self.ps5.controller_disconnect_warned = false;
            return handled;
        }
        if !self.ps5.controller_disconnect_warned {
            self.ps5.controller_disconnect_warned = true;
            self.error(crate::ps5::PS5_CONTROLLER_REQUIRED_ERROR);
            handled = true;
        }
        handled
    }

    fn poll_ps5_discovery(&mut self) -> bool {
        let Some(res) = self
            .ps5
            .discovery_rx
            .as_ref()
            .and_then(|rx| rx.try_recv().ok())
        else {
            return false;
        };
        self.ps5.discovery_in_progress = false;
        self.ps5.discovery_rx = None;
        match res {
            Ok(hosts) => {
                let count = hosts.len();
                self.ps5.merge_discovered_hosts_into_consoles(&hosts);
                self.ps5.discovered_consoles = hosts;
                if count == 0 {
                    self.ps5.status_message =
                        "No PS5 consoles found on the local network.".to_string();
                    self.info("No local PS5 consoles discovered.");
                } else {
                    self.ps5.status_message = format!("Discovered {count} local PS5 console(s).");
                    self.info(format!("Discovered {count} local PS5 console(s)."));
                    crate::config::save_config(self);
                }
            }
            Err(err) => {
                self.ps5.status_message = format!("Discovery failed: {err}");
                self.error(format!("PS5 discovery failed: {err}"));
            }
        }
        true
    }

    fn poll_ps5_psn_auth(&mut self, ctx: &egui::Context) -> bool {
        let Some(res) = self
            .ps5
            .psn_auth_rx
            .as_ref()
            .and_then(|rx| rx.try_recv().ok())
        else {
            return false;
        };
        self.ps5.psn_auth_in_progress = false;
        self.ps5.psn_auth_rx = None;
        match res {
            Ok(tok) => {
                self.ps5.config.psn_account_id_b64 = tok.account_id_b64.clone();
                self.ps5.psn_token = Some(tok);
                self.ps5.psn_login_url.clear();
                self.ps5.psn_redirect_input.clear();
                self.ps5.status_message = "Signed in to PlayStation Network!".to_string();
                self.info("Signed in to PlayStation Network!");
                crate::config::save_config(self);
                // Automatically fetch linked PS5 consoles from PSN
                let _ = self
                    .ps5
                    .start_psn_device_refresh(Some(repaint_request(ctx)));
            }
            Err(err) => {
                self.ps5.status_message = format!("PSN sign-in failed: {err}");
                self.error(format!("PSN sign-in failed: {err}"));
            }
        }
        true
    }

    fn poll_ps5_psn_devices(&mut self) -> bool {
        let Some(res) = self
            .ps5
            .psn_devices_rx
            .as_ref()
            .and_then(|rx| rx.try_recv().ok())
        else {
            return false;
        };
        self.ps5.psn_devices_in_progress = false;
        self.ps5.psn_devices_rx = None;
        match res {
            Ok((devices, updated_token)) => {
                if let Some(tok) = updated_token {
                    self.ps5.psn_token = Some(tok);
                }
                let count = devices.len();
                self.ps5.upsert_psn_devices_into_consoles(&devices);
                self.ps5.psn_devices = devices;
                self.ps5.status_message = format!("Loaded {count} PS5 console(s) from PSN.");
                self.info(format!("Loaded {count} PS5 console(s) from PSN."));
                crate::config::save_config(self);
            }
            Err(err) => {
                self.ps5.status_message = format!("PSN device list failed: {err}");
                self.error(format!("Failed to list PSN consoles: {err}"));
            }
        }
        true
    }

    fn poll_ps5_registration(&mut self) -> bool {
        let Some(res) = self
            .ps5
            .regist_rx
            .as_ref()
            .and_then(|rx| rx.try_recv().ok())
        else {
            return false;
        };
        self.ps5.regist_in_progress = false;
        self.ps5.regist_rx = None;
        match res {
            Ok((host, psn_duid_hex, console_pin, data)) => {
                let nick = display_console_nickname(&data.server_nickname);
                self.ps5.upsert_registered_console(
                    &ConsoleRegistrationMeta {
                        host,
                        psn_duid_hex,
                        console_pin,
                    },
                    &data,
                );
                self.ps5.regist_pin_input.clear();
                self.ps5.status_message = format!("Registered {nick} successfully!");
                self.info(format!("PS5 '{nick}' registered successfully!"));
                crate::config::save_config(self);
            }
            Err(err) => {
                self.ps5.status_message = format!("Registration failed: {err}");
                self.error(format!("PS5 registration failed: {err}"));
            }
        }
        true
    }

    fn poll_ps5_wakeup(&mut self) -> bool {
        let Some(res) = self
            .ps5
            .wakeup_rx
            .as_ref()
            .and_then(|rx| rx.try_recv().ok())
        else {
            return false;
        };
        self.ps5.wakeup_in_progress = false;
        self.ps5.wakeup_rx = None;
        match res {
            Ok(msg) => {
                self.ps5.status_message = msg.clone();
                self.info(msg);
            }
            Err(err) => {
                self.ps5.status_message = format!("Wake-Up failed: {err}");
                self.error(format!("PS5 Wake-Up failed: {err}"));
            }
        }
        true
    }

    fn handle_ps5_nickname_received(&mut self, nick: String) {
        self.ps5.connected_console_name = nick.clone();
        if let Some(entry) = self
            .ps5
            .config
            .consoles
            .iter_mut()
            .find(|c| c.id == self.ps5.connected_console_id)
            .filter(|e| e.nickname.trim().is_empty())
        {
            entry.nickname = nick;
            crate::config::save_config(self);
        }
    }

    fn handle_ps5_auto_regist_succeeded(&mut self, data: RegisteredConsoleData) {
        let (host, duid, pin) = self
            .ps5
            .config
            .consoles
            .iter()
            .find(|c| c.id == self.ps5.connected_console_id)
            .map(|c| {
                (
                    c.host.clone(),
                    c.psn_duid_hex.clone(),
                    c.console_pin.clone(),
                )
            })
            .unwrap_or_default();
        let new_id = self.ps5.upsert_registered_console(
            &ConsoleRegistrationMeta {
                host,
                psn_duid_hex: duid,
                console_pin: pin,
            },
            &data,
        );
        self.ps5.connected_console_id = new_id;
        crate::config::save_config(self);
    }

    fn handle_ps5_login_pin_requested(&mut self, incorrect: bool) {
        let saved_pin = self
            .ps5
            .config
            .consoles
            .iter()
            .find(|c| c.id == self.ps5.connected_console_id)
            .map(|c| c.console_pin.trim().to_string())
            .unwrap_or_default();
        if !incorrect && !self.ps5.auto_login_pin_attempted && saved_pin.len() == 4 {
            self.ps5.auto_login_pin_attempted = true;
            self.ps5.send_command(Ps5Command::SetLoginPin(saved_pin));
        } else {
            self.ps5.login_pin_prompt_open = true;
            self.ps5.login_pin_incorrect = incorrect;
            self.ps5.login_pin_input.clear();
            self.ps5.login_pin_needs_focus = true;
        }
    }

    fn handle_ps5_cant_display(&mut self, flag: bool) {
        let was_blocked = self.ps5.cant_display_warning;
        self.ps5.cant_display_warning = flag;
        if flag && !was_blocked && self.ps5.config.auto_go_home_on_cant_display {
            self.ps5.send_command(Ps5Command::GoHome);
            self.info("Protected content detected — returning PS5 to Home Screen.");
        }
    }

    fn handle_ps5_session_failed(&mut self, err: String, ctx: &egui::Context) {
        self.ps5.status_message = format!("Error: {err}");
        self.error(format!("PS5 Remote Play error: {err}"));
        self.stop_ps5_mode();
        self.exit_video_window_to_controls(ctx);
    }

    fn handle_ps5_session_stopped(&mut self, msg: String, ctx: &egui::Context) {
        if !self.ps5.is_active {
            return;
        }
        self.ps5.status_message = msg.clone();
        self.info(msg);
        self.stop_ps5_mode();
        self.exit_video_window_to_controls(ctx);
    }

    fn handle_ps5_connected(&mut self) {
        self.ps5.is_connecting = false;
        self.ps5.status_message = format!("Connected to {}", self.ps5.connected_console_name);
        self.info(format!(
            "PS5 Remote Play connected to {}!",
            self.ps5.connected_console_name
        ));
    }

    fn dispatch_ps5_session_event(&mut self, ev: Ps5SessionEvent, ctx: &egui::Context) {
        match ev {
            Ps5SessionEvent::Status(msg) => self.ps5.status_message = msg,
            Ps5SessionEvent::Connected => self.handle_ps5_connected(),
            Ps5SessionEvent::NicknameReceived(nick) => self.handle_ps5_nickname_received(nick),
            Ps5SessionEvent::ResolutionChanged(w, h) => {
                self.ps5.resolution = (w, h);
                self.hardware.selected_resolution = (w, h);
            }
            Ps5SessionEvent::PsnTokenRefreshed(tok) => self.ps5.psn_token = Some(tok),
            Ps5SessionEvent::AutoRegistSucceeded(data) => {
                self.handle_ps5_auto_regist_succeeded(data);
            }
            Ps5SessionEvent::LoginPinRequested { incorrect } => {
                self.handle_ps5_login_pin_requested(incorrect);
            }
            Ps5SessionEvent::KeyboardOpen(initial) => {
                self.ps5.keyboard_prompt_open = true;
                self.ps5.keyboard_text = initial;
                self.ps5.keyboard_needs_focus = true;
            }
            Ps5SessionEvent::KeyboardTextChange(updated) => {
                if self.ps5.keyboard_text != updated {
                    self.ps5.keyboard_text = updated;
                }
            }
            Ps5SessionEvent::KeyboardRemoteClose => self.ps5.keyboard_prompt_open = false,
            Ps5SessionEvent::CantDisplay(flag) => self.handle_ps5_cant_display(flag),
            Ps5SessionEvent::Failed(err) => self.handle_ps5_session_failed(err, ctx),
            Ps5SessionEvent::Stopped(msg) => self.handle_ps5_session_stopped(msg, ctx),
        }
    }

    pub fn handle_ps5_events(&mut self, ctx: &egui::Context) -> bool {
        let mut handled = self.poll_ps5_controller_status();
        handled |= self.poll_ps5_discovery();
        handled |= self.poll_ps5_psn_auth(ctx);
        handled |= self.poll_ps5_psn_devices();
        handled |= self.poll_ps5_registration();
        handled |= self.poll_ps5_wakeup();

        let events: Vec<Ps5SessionEvent> = self
            .ps5
            .event_rx
            .as_ref()
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default();

        for ev in events {
            handled = true;
            self.dispatch_ps5_session_event(ev, ctx);
        }

        if handled {
            ctx.request_repaint();
        }
        handled
    }

    pub fn open_pc88_media_dialog(&mut self, slot: Pc88MediaSlot, ctx: &egui::Context) {
        if let Some(deck) = &mut self.steam_deck {
            let (tx, rx) = crossbeam_channel::bounded(1);
            self.pc88.file_picker_rx = Some(rx);
            let mode = if slot == Pc88MediaSlot::GamesDir {
                crate::ui::file_picker::FilePickerMode::Folder
            } else {
                crate::ui::file_picker::FilePickerMode::File { extension: None }
            };
            deck.file_picker = Some(crate::ui::file_picker::FilePicker::new(
                crate::ui::file_picker::FilePickerConfig {
                    title: "Select PC-88 media or games folder".to_string(),
                    initial: PathBuf::from(&self.pc88.config.games_dir),
                    mode,
                },
                move |path| {
                    let _ = tx.send((slot, path));
                },
            ));
            return;
        }
        self.spawn_file_dialog(ctx, move || {
            pick_pc88_media_with_rfd(slot).map(|path| AsyncFileDialogResult::Pc88Media(slot, path))
        });
    }
}

fn repaint_request(ctx: &egui::Context) -> Arc<dyn Fn() + Send + Sync> {
    let ctx = ctx.clone();
    Arc::new(move || ctx.request_repaint())
}

fn optional_repaint_request(ctx: Option<&egui::Context>) -> Arc<dyn Fn() + Send + Sync> {
    let repaint_ctx = ctx.cloned();
    Arc::new(move || {
        if let Some(ctx) = &repaint_ctx {
            ctx.request_repaint();
        }
    })
}

fn resize_root_viewport(ctx: &egui::Context, size: egui::Vec2) {
    ctx.send_viewport_cmd_to(
        egui::ViewportId::ROOT,
        egui::ViewportCommand::InnerSize(size),
    );
}

fn spawn_video_decoder_thread(
    tx: crossbeam_channel::Sender<Arc<RawFrame>>,
    status_tx: crossbeam_channel::Sender<VideoThreadEvent>,
    video_config: video::decoder::VideoThreadConfig,
    notify_video_event: Arc<dyn Fn() + Send + Sync>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let result = video::decoder::video_thread_main(tx, status_tx.clone(), video_config);
        match result {
            Ok(()) => {
                let _ = status_tx.send(VideoThreadEvent::Stopped);
            }
            Err(e) => {
                let error = format!("{e:#}");
                tracing::error!("Video thread error: {}", error);
                let _ = status_tx.send(VideoThreadEvent::Failed(error));
            }
        }
        notify_video_event();
    })
}

fn stop_video_player_thread(player: &mut VideoPlayerState) {
    player.stop_requested.store(true, Ordering::Relaxed);
    let _ = player.command_sender.send(PlayerCommand::Stop);
    if let Some(handle) = player.player_thread.take() {
        reap_video_thread(handle);
    }
}

fn release_deck_gamescope_inputs(
    deck: &mut crate::steam_deck::SteamDeckState,
    hook: &mut GamescopeHookState,
) {
    if let Some(client) = &mut hook.input_client {
        for code in deck
            .forwarded_keys
            .drain()
            .filter_map(crate::gamescope::input::egui_key_to_evdev)
        {
            client.send_key(code, false);
        }
        crate::steam_deck::release_forwarded_modifiers(client, &mut deck.forwarded_modifiers_mask);
    } else {
        deck.forwarded_modifiers_mask = 0;
    }
    hook.release_all_inputs();
    deck.mouse_buttons = [false; 3];
}

fn teardown_gamescope_hook_handles(hook: &mut GamescopeHookState) {
    hook.is_active = false;
    drop(hook.dma_handle.take());
    drop(hook.egl_importer.take());
    if let Some(mut video_handle) = hook.video_handle.take() {
        video_handle.stop();
    }
    drop(hook.audio_handle.take());
    drop(hook.input_client.take());
    drop(hook.x11_cursor_monitor.take());
}

fn spawn_v4l2_format_probe_worker(
    tx: crossbeam_channel::Sender<V4l2FormatProbeResult>,
    job: V4l2FormatProbeJob,
) -> std::io::Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name(job.thread_name.to_string())
        .spawn(move || {
            let formats =
                devices::video::find_video_formats(&job.device).map_err(|e| e.to_string());
            let _ = tx.send(V4l2FormatProbeResult {
                generation: job.generation,
                device: job.device,
                target: job.target,
                formats,
            });
            if let Some(ctx) = job.notify_ctx {
                ctx.request_repaint();
            }
        })
}

fn format_usb_reset_message(is_startup: bool, res: &Result<(), String>) -> String {
    match (is_startup, res) {
        (true, Ok(())) => "Auto-reset USB device successfully.".to_string(),
        (true, Err(e)) => format!("Failed to auto-reset USB: {e}"),
        (false, Ok(())) => "USB device reset successfully.".to_string(),
        (false, Err(e)) => format!("Failed to reset USB: {e}"),
    }
}

fn find_format_index(formats: &[VideoFormat], saved_fourcc: Option<&str>) -> Option<usize> {
    let fourcc = saved_fourcc?;
    formats.iter().position(|f| f.fourcc == fourcc)
}

struct FormatDefaults {
    fourcc: String,
    resolution: Option<(u32, u32)>,
    framerate: Option<u32>,
}

fn first_format_defaults(formats: &[VideoFormat]) -> Option<FormatDefaults> {
    let first_fmt = formats.first()?;
    let first_res = first_fmt.resolutions.first();
    let resolution = first_res.map(|r| (r.width, r.height));
    let framerate = first_res.and_then(|r| r.framerates.first().copied());
    Some(FormatDefaults {
        fourcc: first_fmt.fourcc.clone(),
        resolution,
        framerate,
    })
}

fn resolve_format_res_and_fps(
    format: &VideoFormat,
    saved_res: Option<(u32, u32)>,
    saved_fps: Option<u32>,
) -> Option<((u32, u32), u32)> {
    let matched_res = saved_res.and_then(|r| {
        format
            .resolutions
            .iter()
            .find(|ri| (ri.width, ri.height) == r)
    });
    let res_info = matched_res.or_else(|| format.resolutions.first())?;
    let default_fps = res_info.framerates.first().copied().unwrap_or(0);
    let fps = saved_fps
        .filter(|fps| matched_res.is_some() && res_info.framerates.contains(fps))
        .unwrap_or(default_fps);
    Some(((res_info.width, res_info.height), fps))
}

fn resolve_video_format_for_camera(
    supported: &[VideoFormat],
    selected_index: &mut usize,
    saved_fourcc: Option<&str>,
) -> VideoFormat {
    if let Some(idx) = find_format_index(supported, saved_fourcc) {
        *selected_index = idx;
    }
    if let Some(f) = supported.get(*selected_index) {
        return f.clone();
    }
    match saved_fourcc {
        Some(fourcc) => VideoFormat {
            fourcc: fourcc.to_string(),
            description: fourcc.to_string(),
            resolutions: Vec::new(),
        },
        None => VideoFormat::default(),
    }
}

fn connect_gamescope_input_if_desktop(
    is_deck: bool,
) -> Option<crate::gamescope::input::GamescopeInputClient> {
    if is_deck {
        return None;
    }
    match crate::gamescope::input::GamescopeInputClient::connect() {
        Ok(client) => Some(client),
        Err(e) => {
            tracing::warn!("Failed to initialize Gamescope EIS input client: {e}");
            None
        }
    }
}

fn refresh_gamescope_cursor_monitor(hook: &mut GamescopeHookState) {
    if hook
        .x11_cursor_monitor
        .as_ref()
        .is_some_and(|m| m.is_disconnected())
    {
        hook.x11_cursor_monitor = None;
        hook.cursor_texture = None;
    }
    if hook.x11_cursor_monitor.is_none() {
        let now = Instant::now();
        let ready = hook
            .last_cursor_retry
            .is_none_or(|last| now.duration_since(last) >= crate::gamescope::CURSOR_RETRY_COOLDOWN);
        if ready {
            hook.last_cursor_retry = Some(now);
            hook.x11_cursor_monitor =
                Some(crate::gamescope::x11_cursor::GamescopeX11CursorMonitor::start_auto());
        }
    }
}

fn check_existing_gamescope_dma(hook: &mut GamescopeHookState) -> DmaPollStatus {
    let Some(dma) = &hook.dma_handle else {
        return DmaPollStatus::NeedsRetry;
    };
    if dma.frames_imported() > 0 {
        hook.dma_retry_count = 0;
        return DmaPollStatus::ActiveOrPending;
    }
    let Some(reason) = dma.failure_reason() else {
        return DmaPollStatus::ActiveOrPending;
    };
    tracing::warn!("Gamescope DMA-BUF capture error ({reason}); resetting for retry");
    hook.dma_handle = None;
    hook.egl_importer = None;
    hook.current_dmabuf_frame = None;
    DmaPollStatus::NeedsRetry
}

fn spawn_video_file_worker(
    handles: VideoFilePlaybackHandles,
    config: VideoFileConfig,
    allow_hwdec: bool,
    notify_event: Arc<dyn Fn() + Send + Sync>,
) -> thread::JoinHandle<()> {
    let event_tx = handles.status_sender.clone();
    thread::spawn(move || {
        let result =
            crate::video::player::video_file_thread_main_with_hwdec(handles, config, allow_hwdec);
        match result {
            Ok(()) => {
                let _ = event_tx.send(PlayerEvent::Stopped);
            }
            Err(e) => {
                let error = format!("{e:#}");
                tracing::error!("Video file player error: {}", error);
                let _ = event_tx.send(PlayerEvent::Failed(error));
            }
        }
        notify_event();
    })
}

fn build_initial_video_player_state(
    file_path: PathBuf,
    command_sender: crossbeam_channel::Sender<PlayerCommand>,
    shared: VideoFileSharedState,
    handle: thread::JoinHandle<()>,
) -> VideoPlayerState {
    VideoPlayerState {
        file_path,
        duration_secs: 0.0,
        current_position_secs: 0.0,
        is_paused: false,
        is_eof: false,
        is_seeking: false,
        was_playing_before_scrub: false,
        command_sender,
        position_us: shared.position_us,
        is_paused_shared: shared.is_paused,
        is_eof_shared: shared.is_eof,
        stop_requested: shared.stop_requested,
        file_width: 0,
        file_height: 0,
        player_thread: Some(handle),
    }
}

fn spawn_pc98_libretro_thread(
    worker_params: crate::pc98::libretro::Pc98WorkerParams,
    event_tx: crossbeam_channel::Sender<Pc98Event>,
    request_repaint: Arc<dyn Fn() + Send + Sync>,
) -> Option<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("pc98-libretro-worker".to_string())
        .spawn(move || {
            match crate::pc98::libretro::run_pc98_worker(worker_params) {
                Ok(()) => {
                    let _ = event_tx.send(Pc98Event::Stopped);
                }
                Err(e) => {
                    let _ = event_tx.send(Pc98Event::Failed(format!("{e:#}")));
                }
            }
            request_repaint();
        })
        .ok()
}

fn spawn_pc88_libretro_thread(
    worker_params: crate::pc88::libretro::Pc88WorkerParams,
    event_tx: crossbeam_channel::Sender<Pc88Event>,
    request_repaint: Arc<dyn Fn() + Send + Sync>,
) -> Option<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("pc88-libretro-worker".to_string())
        .spawn(move || {
            match crate::pc88::libretro::run_pc88_worker(worker_params) {
                Ok(()) => {
                    let _ = event_tx.send(Pc88Event::Stopped);
                }
                Err(e) => {
                    let _ = event_tx.send(Pc88Event::Failed(format!("{e:#}")));
                }
            }
            request_repaint();
        })
        .ok()
}

fn pick_pc98_hdd_dialog(slot: Pc98MediaSlot) -> Option<PathBuf> {
    let title = if slot == Pc98MediaSlot::DosHdd {
        "Select Base Bootable MS-DOS Hard Disk Image"
    } else {
        "Select PC-98 Hard Disk Image"
    };
    rfd::FileDialog::new()
        .add_filter(
            "PC-98 Hard Disk Images (.hdi/.nhd/.thd)",
            &["hdi", "thd", "nhd", "vhd", "slh", "hdn"],
        )
        .add_filter("All files", &["*"])
        .set_title(title)
        .pick_file()
}

fn pick_pc98_media_with_rfd(slot: Pc98MediaSlot) -> Option<PathBuf> {
    match slot {
        Pc98MediaSlot::GamesDir => rfd::FileDialog::new()
            .set_title("Select PC-98 Root Games Directory")
            .pick_folder(),
        Pc98MediaSlot::Fdd1 | Pc98MediaSlot::Fdd2 => rfd::FileDialog::new()
            .add_filter(
                "PC-98 Floppy Disk Images (.d88/.fdi/.hdm/.nfd)",
                &[
                    "d88", "88d", "fdi", "hdm", "xdf", "dup", "2hd", "tfd", "nfd", "flp", "fdd",
                    "fim", "bin",
                ],
            )
            .add_filter("All files", &["*"])
            .set_title("Select PC-98 Floppy Disk Image")
            .pick_file(),
        Pc98MediaSlot::Hdd1 | Pc98MediaSlot::Hdd2 | Pc98MediaSlot::DosHdd => {
            pick_pc98_hdd_dialog(slot)
        }
        Pc98MediaSlot::CdRom => rfd::FileDialog::new()
            .add_filter(
                "CD-ROM Images (.cue/.ccd/.iso)",
                &["cue", "ccd", "cdm", "mds", "nrg", "iso"],
            )
            .add_filter("All files", &["*"])
            .set_title("Select PC-98 CD-ROM Image")
            .pick_file(),
    }
}

fn pick_pc88_media_with_rfd(slot: Pc88MediaSlot) -> Option<PathBuf> {
    match slot {
        Pc88MediaSlot::GamesDir => rfd::FileDialog::new()
            .set_title("Select PC-88 Root Games Directory")
            .pick_folder(),
        Pc88MediaSlot::Fdd1 | Pc88MediaSlot::Fdd2 => rfd::FileDialog::new()
            .add_filter(
                "PC-88 Floppy Disk Images (.d88/.88d)",
                &["d88", "88d", "d77", "2d"],
            )
            .add_filter("All files", &["*"])
            .set_title("Select PC-88 Floppy Disk Image")
            .pick_file(),
        Pc88MediaSlot::Tape => rfd::FileDialog::new()
            .add_filter("PC-88 Tape Images (.t88/.cmt)", &["t88", "cmt"])
            .add_filter("All files", &["*"])
            .set_title("Select PC-88 Tape Image")
            .pick_file(),
    }
}

fn validate_ps5_connection_mode(
    mode: Ps5ConnectionMode,
    creds: Ps5CredentialsAvailability,
) -> Result<(), String> {
    match mode {
        Ps5ConnectionMode::LocalLan if !creds.has_local => Err(
            "Selected PS5 is not registered for Local LAN streaming. Register it via 8-digit PIN in the PS5 tab."
                .to_string(),
        ),
        Ps5ConnectionMode::PsnRemote if !creds.has_psn => Err(
            "Selected PS5 is not ready for PSN Remote Play. Sign in to PSN and refresh PSN consoles in the PS5 tab."
                .to_string(),
        ),
        Ps5ConnectionMode::Auto if !creds.has_local && !creds.has_psn => Err(
            "Selected PS5 has neither local PIN registration nor PSN Remote Play credentials. Register it via PIN or sign in to PSN in the PS5 tab."
                .to_string(),
        ),
        _ => Ok(()),
    }
}

fn display_console_nickname(nickname: &str) -> String {
    trimmed_non_empty(nickname).unwrap_or_else(|| "PlayStation 5".to_string())
}

fn trimmed_non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn spawn_ps5_session_thread(params: Ps5SessionParams) -> Option<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("ps5-remote-play-worker".to_string())
        .spawn(move || {
            crate::ps5::session::run_ps5_session_worker(params);
        })
        .ok()
}

fn reap_video_thread(handle: thread::JoinHandle<()>) {
    if handle.is_finished() {
        if let Err(error) = handle.join() {
            tracing::warn!("Video thread join failed: {:?}", error);
        }
        return;
    }

    // A capture driver can remain stuck after the stop flag is set. Joining it on the UI thread
    // made the application itself unclosable during the exact failure we are trying to recover.
    if let Err(error) = thread::Builder::new()
        .name("video-capture-reaper".to_string())
        .spawn(move || {
            if let Err(error) = handle.join() {
                tracing::warn!("Video thread join failed: {:?}", error);
            }
        })
    {
        tracing::warn!("Could not start video capture reaper: {}", error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending_audio() -> PendingAudioStream {
        PendingAudioStream {
            source_name: "test-source".to_string(),
            buffer_size: 1024,
            sample_rate: 48_000,
            sample_format: "S16LE".to_string(),
        }
    }

    #[test]
    fn reaping_a_stuck_video_worker_does_not_block_the_caller() {
        let handle = thread::spawn(|| thread::sleep(Duration::from_secs(1)));
        let started = Instant::now();

        reap_video_thread(handle);

        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn video_start_failure_restores_retryable_state() {
        let mut state = AppState::default();
        let (status_tx, status_rx) = crossbeam_channel::unbounded();
        let (_frame_tx, frame_rx) = crossbeam_channel::bounded(1);
        let stop_requested = Arc::new(AtomicBool::new(false));
        state.video_status_receiver = Some(status_rx);
        state.frame_receiver = Some(frame_rx);
        state.video_stop_requested = Some(Arc::clone(&stop_requested));
        state.pending_audio_stream = Some(pending_audio());
        state.fullscreen_toggle_frame_count = Some(1);
        state.ui.video_window_open = true;
        state.ui.control_window_open = false;

        status_tx
            .send(VideoThreadEvent::Failed("capture unavailable".to_string()))
            .unwrap();

        assert!(state.handle_video_thread_events(&egui::Context::default()));
        assert!(state.video_status_receiver.is_none());
        assert!(state.frame_receiver.is_none());
        assert!(state.pending_audio_stream.is_none());
        assert!(state.hardware.active_audio_stream.is_none());
        assert!(state.video_thread.is_none());
        assert!(state.video_stop_requested.is_none());
        assert!(stop_requested.load(Ordering::Relaxed));
        assert!(state.fullscreen_toggle_frame_count.is_none());
        assert!(!state.ui.video_window_open);
        assert!(state.ui.control_window_open);
    }

    #[test]
    fn disconnected_video_status_channel_restores_retryable_state() {
        let mut state = AppState::default();
        let (status_tx, status_rx) = crossbeam_channel::unbounded();
        state.video_status_receiver = Some(status_rx);
        state.pending_audio_stream = Some(pending_audio());
        state.ui.video_window_open = true;
        state.ui.control_window_open = false;
        drop(status_tx);

        assert!(state.handle_video_thread_events(&egui::Context::default()));
        assert!(state.video_status_receiver.is_none());
        assert!(state.pending_audio_stream.is_none());
        assert!(!state.ui.video_window_open);
        assert!(state.ui.control_window_open);
    }

    #[test]
    fn stop_video_file_cleans_resources_and_resets_state() {
        let mut state = AppState::default();
        let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded();
        let (_frame_tx, frame_rx) = crossbeam_channel::bounded(1);
        let stop_requested = Arc::new(AtomicBool::new(false));

        state.frame_receiver = Some(frame_rx);
        state.video_player = Some(VideoPlayerState {
            file_path: PathBuf::from("test.mp4"),
            duration_secs: 120.0,
            current_position_secs: 15.0,
            is_paused: false,
            is_eof: false,
            is_seeking: false,
            was_playing_before_scrub: false,
            command_sender: cmd_tx,
            position_us: Arc::new(AtomicI64::new(15_000_000)),
            is_paused_shared: Arc::new(AtomicBool::new(false)),
            is_eof_shared: Arc::new(AtomicBool::new(false)),
            stop_requested: Arc::clone(&stop_requested),
            file_width: 640,
            file_height: 480,
            player_thread: None,
        });

        state.stop_video_file();

        assert!(state.video_player.is_none());
        assert!(state.frame_receiver.is_none());
        assert!(state.latest_frame.is_none());
        assert!(stop_requested.load(Ordering::Relaxed));
    }

    #[test]
    fn video_file_player_events_update_state() {
        let mut state = AppState::default();
        let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();

        state.video_player_event_receiver = Some(event_rx);
        state.video_player = Some(VideoPlayerState {
            file_path: PathBuf::from("movie.mkv"),
            duration_secs: 0.0,
            current_position_secs: 0.0,
            is_paused: false,
            is_eof: false,
            is_seeking: false,
            was_playing_before_scrub: false,
            command_sender: cmd_tx,
            position_us: Arc::new(AtomicI64::new(0)),
            is_paused_shared: Arc::new(AtomicBool::new(false)),
            is_eof_shared: Arc::new(AtomicBool::new(false)),
            stop_requested: Arc::new(AtomicBool::new(false)),
            file_width: 640,
            file_height: 480,
            player_thread: None,
        });

        event_tx
            .send(PlayerEvent::Started {
                width: 1280,
                height: 720,
                duration_secs: 300.0,
                framerate: 60.0,
            })
            .unwrap();

        assert!(state.handle_video_file_player_events(&egui::Context::default()));
        assert_eq!(state.video_player.as_ref().unwrap().duration_secs, 300.0);

        event_tx.send(PlayerEvent::Eof).unwrap();
        assert!(state.handle_video_file_player_events(&egui::Context::default()));
        assert!(state.video_player.as_ref().unwrap().is_eof);
        assert!(state.video_player.as_ref().unwrap().is_paused);
    }

    #[test]
    fn test_video_mode_profile_and_resolution_restoration() {
        let mut state = AppState::default();
        let dreamcast_profile = crate::config::Profile {
            crt_hard_scan: Some(-12.0),
            brightness: Some(1.2),
            video_resolution: Some((640, 480)),
            ..Default::default()
        };
        state
            .profiles
            .insert("Dreamcast".to_string(), dreamcast_profile);
        state.active_profile = "Dreamcast".to_string();
        state.hardware.selected_resolution = (640, 480);
        state.hardware.selected_framerate = 60;
        let dreamcast = state.profiles.get("Dreamcast").unwrap().clone();
        crate::config::apply_profile_to_state(&mut state, &dreamcast);
        assert_eq!(state.crt.hard_scan, -12.0);
        assert_eq!(state.video.brightness, 1.2);

        // Simulate entering video mode
        let current_normal = crate::config::build_profile_from_state(&state);
        state
            .profiles
            .insert(state.active_profile.clone(), current_normal);
        state.previous_normal_profile = Some(state.active_profile.clone());
        state.previous_capture_resolution = state.hardware.selected_resolution;
        state.previous_capture_framerate = state.hardware.selected_framerate;

        // Apply dedicated video profile (starts with defaults)
        let vid_prof = state.video_profile.clone();
        crate::config::apply_profile_to_state(&mut state, &vid_prof);
        assert_eq!(state.crt.hard_scan, -8.0); // Default CRT scanline
        assert_eq!(state.video.brightness, 1.0); // Default brightness

        // Native video resolution (e.g., 1920x1080)
        state.hardware.selected_resolution = (1920, 1080);
        state.hardware.selected_framerate = 30;

        let (cmd_tx, _cmd_rx) = crossbeam_channel::unbounded();
        state.video_player = Some(VideoPlayerState {
            file_path: PathBuf::from("hd_video.mp4"),
            duration_secs: 60.0,
            current_position_secs: 0.0,
            is_paused: false,
            is_eof: false,
            is_seeking: false,
            was_playing_before_scrub: false,
            command_sender: cmd_tx,
            position_us: Arc::new(AtomicI64::new(0)),
            is_paused_shared: Arc::new(AtomicBool::new(false)),
            is_eof_shared: Arc::new(AtomicBool::new(false)),
            stop_requested: Arc::new(AtomicBool::new(false)),
            file_width: 1920,
            file_height: 1080,
            player_thread: None,
        });

        // User tweaks a source setting while watching video
        state.video.brightness = 1.6;

        // Stop video file
        state.stop_video_file();

        // 1. Video profile should have captured the video tweak
        assert_eq!(state.video_profile.brightness, Some(1.6));

        // 2. Active profile should be restored to Dreamcast
        assert_eq!(state.active_profile, "Dreamcast");

        // 3. Hardware capture resolution and framerate should be restored
        assert_eq!(state.hardware.selected_resolution, (640, 480));
        assert_eq!(state.hardware.selected_framerate, 60);

        // 4. Dreamcast profile settings should be intact and restored
        assert_eq!(state.crt.hard_scan, -12.0);
        assert_eq!(state.video.brightness, 1.2);
    }

    #[test]
    fn test_set_master_volume_clamps_and_syncs_replay() {
        let mut state = AppState::default();
        assert_eq!(state.hardware.master_volume, 1.0);
        state.set_master_volume(0.5);
        assert_eq!(state.hardware.master_volume, 0.5);
        assert_eq!(state.replay.audio.game_volume(), 0.5);
        assert_eq!(state.twitch.alert_player.volume(), 0.5);

        // Clamping bounds
        state.set_master_volume(-0.5);
        assert_eq!(state.hardware.master_volume, 0.0);
        assert_eq!(state.replay.audio.game_volume(), 0.0);
        assert_eq!(state.twitch.alert_player.volume(), 0.0);

        state.set_master_volume(1.5);
        assert_eq!(state.hardware.master_volume, 1.0);
        assert_eq!(state.replay.audio.game_volume(), 1.0);
        assert_eq!(state.twitch.alert_player.volume(), 1.0);
    }

    #[test]
    fn test_replay_scrub_mutes_only_local_playback_not_replay_or_twitch_stream() {
        let mut state = AppState::default();
        state.set_master_volume(0.8);
        assert_eq!(state.effective_local_volume(), 0.8);
        assert_eq!(state.replay.audio.game_volume(), 0.8);
        assert_eq!(state.twitch.alert_player.volume(), 0.8);

        state.replay_scrub.window_open = true;
        state.sync_local_audio_volume();

        // Local playback is muted while scrub window is open
        assert_eq!(state.effective_local_volume(), 0.0);
        assert_eq!(state.twitch.alert_player.volume(), 0.0);
        // Background replay buffer and Twitch stream audio remain at master_volume
        assert_eq!(state.replay.audio.game_volume(), 0.8);
        assert_eq!(state.hardware.master_volume, 0.8);

        state.replay_scrub.close();
        state.sync_local_audio_volume();

        // Local playback volume is restored when scrub window closes
        assert_eq!(state.effective_local_volume(), 0.8);
        assert_eq!(state.twitch.alert_player.volume(), 0.8);
        assert_eq!(state.replay.audio.game_volume(), 0.8);
    }

    #[test]
    fn stop_gamescope_hook_cleans_resources_and_closes_video_window() {
        let mut state = AppState::default();
        let (_frame_tx, frame_rx) = crossbeam_channel::bounded(1);

        state.ui.video_window_open = true;
        state.frame_receiver = Some(frame_rx);
        state.gamescope_hook = Some(GamescopeHookState {
            is_active: true,
            ..Default::default()
        });

        state.stop_gamescope_hook();

        assert!(state.gamescope_hook.is_none());
        assert!(state.frame_receiver.is_none());
        assert!(state.latest_frame.is_none());
        assert!(!state.ui.video_window_open);
    }

    #[test]
    fn test_pc98_mode_profile_and_resolution_restoration() {
        let mut state = AppState::default();
        // Default PC-98 profile has Halo CRT (2) and retro_pc_frame enabled
        assert_eq!(state.pc98_profile.crt_filter, Some(2));
        assert_eq!(state.pc98_profile.retro_pc_frame, Some(true));

        let saturn_profile = crate::config::Profile {
            crt_hard_scan: Some(-10.0),
            brightness: Some(1.3),
            video_resolution: Some((720, 480)),
            ..Default::default()
        };
        state.profiles.insert("Saturn".to_string(), saturn_profile);
        state.active_profile = "Saturn".to_string();
        state.hardware.selected_resolution = (720, 480);
        state.hardware.selected_framerate = 60;
        let saturn = state.profiles.get("Saturn").unwrap().clone();
        crate::config::apply_profile_to_state(&mut state, &saturn);

        // Simulate entering PC-98 mode
        let current_normal = crate::config::build_profile_from_state(&state);
        state
            .profiles
            .insert(state.active_profile.clone(), current_normal);
        state.previous_pc98_normal_profile = Some(state.active_profile.clone());
        state.previous_capture_resolution = state.hardware.selected_resolution;
        state.previous_capture_framerate = state.hardware.selected_framerate;

        let pc98_prof = state.pc98_profile.clone();
        crate::config::apply_profile_to_state(&mut state, &pc98_prof);
        assert!(state.video.retro_pc_frame);

        state.pc98.is_active = true;
        state.hardware.selected_resolution = (640, 400);
        state.hardware.selected_framerate = 56;

        // User tweaks brightness while in PC-98 mode
        state.video.brightness = 1.45;

        state.stop_pc98_mode();

        assert!(!state.pc98.is_active);
        assert_eq!(state.pc98_profile.brightness, Some(1.45));
        assert_eq!(state.active_profile, "Saturn");
        assert_eq!(state.hardware.selected_resolution, (720, 480));
        assert_eq!(state.hardware.selected_framerate, 60);
        assert_eq!(state.crt.hard_scan, -10.0);
        assert_eq!(state.video.brightness, 1.3);
    }

    #[test]
    fn test_async_hardware_probe_generation_filtering_and_dialog_polling() {
        let mut state = AppState::default();
        let ctx = egui::Context::default();

        // 1. Verify stale V4L2 probe generation is ignored while matching generation restores saved format
        state.hardware.selected_video_device = "/dev/video2".to_string();
        state.capture_format_probe_gen = 3;
        state.capture_format_probing = true;

        let stale_fmt = VideoFormat {
            fourcc: "YUYV".to_string(),
            description: "YUYV".to_string(),
            resolutions: vec![crate::video::types::Resolution {
                width: 640,
                height: 480,
                framerates: vec![30],
            }],
        };
        let fresh_fmt = VideoFormat {
            fourcc: "MJPG".to_string(),
            description: "Motion-JPEG".to_string(),
            resolutions: vec![crate::video::types::Resolution {
                width: 1920,
                height: 1080,
                framerates: vec![30, 60],
            }],
        };

        state
            .v4l2_format_probe_tx
            .send(V4l2FormatProbeResult {
                generation: 2,
                device: "/dev/video2".to_string(),
                target: V4l2FormatProbeTarget::Capture {
                    saved_fourcc: None,
                    saved_res: None,
                    saved_fps: None,
                    announce: false,
                },
                formats: Ok(vec![stale_fmt]),
            })
            .unwrap();
        assert!(!state.poll_async_hardware_tasks(&ctx));
        assert!(state.capture_format_probing);
        assert!(state.hardware.supported_formats.is_empty());

        state
            .v4l2_format_probe_tx
            .send(V4l2FormatProbeResult {
                generation: 3,
                device: "/dev/video2".to_string(),
                target: V4l2FormatProbeTarget::Capture {
                    saved_fourcc: Some("MJPG".to_string()),
                    saved_res: Some((1920, 1080)),
                    saved_fps: Some(60),
                    announce: false,
                },
                formats: Ok(vec![fresh_fmt]),
            })
            .unwrap();
        assert!(state.poll_async_hardware_tasks(&ctx));
        assert!(!state.capture_format_probing);
        assert_eq!(state.hardware.supported_formats.len(), 1);
        assert_eq!(state.hardware.selected_resolution, (1920, 1080));
        assert_eq!(state.hardware.selected_framerate, 60);

        // 2. Verify USB reset async completion clears in-progress flag
        let (usb_tx, usb_rx) = crossbeam_channel::bounded(1);
        state.usb_reset_in_progress = true;
        state.usb_reset_receiver = Some(usb_rx);
        usb_tx.send((false, Ok(()))).unwrap();
        assert!(state.poll_async_hardware_tasks(&ctx));
        assert!(!state.usb_reset_in_progress);
        assert!(state.usb_reset_receiver.is_none());
    }

    #[test]
    fn resolve_format_res_and_fps_prefers_saved_and_falls_back_cleanly() {
        let fmt = VideoFormat {
            fourcc: "MJPG".to_string(),
            description: "Motion-JPEG".to_string(),
            resolutions: vec![
                crate::video::types::Resolution {
                    width: 640,
                    height: 480,
                    framerates: vec![30],
                },
                crate::video::types::Resolution {
                    width: 1920,
                    height: 1080,
                    framerates: vec![30, 60],
                },
            ],
        };

        assert_eq!(
            resolve_format_res_and_fps(&fmt, Some((1920, 1080)), Some(60)),
            Some(((1920, 1080), 60))
        );
        assert_eq!(
            resolve_format_res_and_fps(&fmt, Some((1920, 1080)), Some(120)),
            Some(((1920, 1080), 30))
        );
        assert_eq!(
            resolve_format_res_and_fps(&fmt, Some((1280, 720)), Some(60)),
            Some(((640, 480), 30))
        );
        assert_eq!(
            resolve_format_res_and_fps(&VideoFormat::default(), None, None),
            None
        );
    }

    #[test]
    fn validate_ps5_connection_mode_enforces_required_credentials() {
        assert!(validate_ps5_connection_mode(
            Ps5ConnectionMode::LocalLan,
            Ps5CredentialsAvailability {
                has_local: true,
                has_psn: false,
            },
        )
        .is_ok());
        assert!(validate_ps5_connection_mode(
            Ps5ConnectionMode::LocalLan,
            Ps5CredentialsAvailability {
                has_local: false,
                has_psn: true,
            },
        )
        .is_err());
        assert!(validate_ps5_connection_mode(
            Ps5ConnectionMode::PsnRemote,
            Ps5CredentialsAvailability {
                has_local: true,
                has_psn: false,
            },
        )
        .is_err());
        assert!(validate_ps5_connection_mode(
            Ps5ConnectionMode::Auto,
            Ps5CredentialsAvailability {
                has_local: false,
                has_psn: false,
            },
        )
        .is_err());
        assert!(validate_ps5_connection_mode(
            Ps5ConnectionMode::Auto,
            Ps5CredentialsAvailability {
                has_local: false,
                has_psn: true,
            },
        )
        .is_ok());
    }

    #[test]
    fn format_usb_reset_message_covers_startup_and_manual_outcomes() {
        assert_eq!(
            format_usb_reset_message(true, &Ok(())),
            "Auto-reset USB device successfully."
        );
        assert_eq!(
            format_usb_reset_message(true, &Err("busy".to_string())),
            "Failed to auto-reset USB: busy"
        );
        assert_eq!(
            format_usb_reset_message(false, &Ok(())),
            "USB device reset successfully."
        );
        assert_eq!(
            format_usb_reset_message(false, &Err("denied".to_string())),
            "Failed to reset USB: denied"
        );
    }
}
